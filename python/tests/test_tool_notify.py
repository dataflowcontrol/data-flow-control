"""Native DuckDB NOTIFY through the same tool entry point as RETRY."""

import pytest
from data_flow_control import ExecutionOutcome, Policy, PolicyMessage, Resolution
from data_flow_control.tools import RetryToolRunner, ToolSpec, ToolUseDatabase


def policy(constraint, resolution, message):
    return Policy.from_pgn(
        f"SINK SearchInput CONSTRAINT {constraint} ON FAIL {resolution}('{message}')"
    )


@pytest.fixture
def search():
    calls = []

    def run(query):
        calls.append(query)
        if query == "engine error":
            raise ValueError("search service rejected request")
        return {"answer": "hit:" + query}

    db = ToolUseDatabase(
        [ToolSpec("search", "Search", {"query": "VARCHAR"}, {"answer": "VARCHAR"}, run, None, None)]
    )
    yield db, calls
    db.close()


def test_notify_runs_one_call_and_retains_result_then_exposes_messages(search):
    db, calls = search
    db.register_policy(policy("SearchInput.query = 'quiet'", "NOTIFY", "Open the matching doc."))
    db.register_policy(policy("SearchInput.query <> 'open'", "NOTIFY", "Don''t rely on snippets."))
    runner = RetryToolRunner(db)
    outcome = runner.run("search", {"query": "open"})
    assert outcome["status"] == "executed"
    assert outcome["result"]["output"]["answer"] == "hit:open"
    assert outcome["result"]["notifications"] == [
        {"policy_index": 0, "message": "Open the matching doc."},
        {"policy_index": 1, "message": "Don't rely on snippets."},
    ]
    assert "notifications" not in runner.run("search", {"query": "quiet"})["result"]
    assert calls == ["open", "quiet"]


@pytest.mark.parametrize("reverse", [False, True])
def test_retry_suppresses_notice_independently_of_registration_order(search, reverse):
    db, calls = search
    policies = [
        policy("FALSE", "NOTIFY", "Never send with retry"),
        policy("SearchInput.query <> 'stop'", "RETRY", "Choose another query"),
    ]
    for rule in reversed(policies) if reverse else policies:
        db.register_policy(rule)
    runner = RetryToolRunner(db)
    blocked = runner.run("search", {"query": "stop"})
    assert blocked["status"] == "retry"
    assert blocked["messages"] == ["Choose another query"]
    assert "notifications" not in blocked["result"]
    assert calls == []
    allowed = runner.run("search", {"query": "ok"})
    assert allowed["result"]["notifications"] == [
        {"policy_index": int(reverse), "message": "Never send with retry"}
    ]
    assert calls == ["ok"]


def test_notice_is_not_delivered_after_unexecuted_or_failed_call(search):
    db, calls = search
    db.register_policy(policy("FALSE", "NOTIFY", "Only after successful calls"))
    runner = RetryToolRunner(db)
    failed = runner.run("search", {"query": "engine error"})
    assert failed["status"] == "tool_error"
    assert "notifications" not in failed["result"]
    empty = runner.run_sql("search", "INSERT INTO SearchInput(query) SELECT 'x' WHERE FALSE")
    assert empty["status"] == "no_action"
    assert "notifications" not in empty["result"]
    assert calls == ["engine error"]


def test_kill_and_remove_do_not_deliver_pending_notice(search):
    db, calls = search
    db.register_policy(policy("FALSE", "NOTIFY", "Never send on hard denial"))
    db.register_policy(Policy.from_pgn("SINK SearchInput CONSTRAINT FALSE ON FAIL REMOVE"))
    outcome = RetryToolRunner(db).run("search", {"query": "x"})
    assert outcome["status"] == "no_action"
    assert "notifications" not in outcome["result"]
    db.register_policy(Policy.from_pgn("SINK SearchInput CONSTRAINT FALSE ON FAIL KILL"))
    outcome = RetryToolRunner(db).run("search", {"query": "x"})
    assert outcome["status"] == "hard_stop"
    assert "notifications" not in outcome["result"]
    assert calls == []


def test_execute_returns_pending_notifications_without_dispatching_tool(search):
    db, calls = search
    rule = policy("FALSE", "NOTIFY", "Don''t silently drop this message.")
    assert rule.on_fail is Resolution.NOTIFY
    assert rule.on_fail_label == "NOTIFY('Don''t silently drop this message.')"
    db.register_policy(rule)
    insert = "INSERT INTO SearchInput(query) SELECT 'x'"
    with pytest.raises(Exception, match="NOTIFY requires Connection.execute"):
        db.conn.fetchall(insert)
    assert db.conn.fetchall("SELECT query FROM SearchInput") == []
    outcome = db.conn.execute(insert)
    assert isinstance(outcome, ExecutionOutcome)
    assert outcome.status == "allowed"
    assert outcome.sql_result is not None
    assert outcome.messages == (PolicyMessage(0, "Don't silently drop this message.", rule),)
    next_ = db.conn.execute("SELECT query FROM SearchInput")
    assert next_.status == "allowed"
    assert next_.sql_result.fetchall() == [("x",)]
    assert next_.messages == ()
    assert calls == []


def test_bulk_rejected_by_runner_does_not_deliver_or_leak_notice(search):
    db, calls = search
    db.register_policy(policy("SearchInput.query = 'quiet'", "NOTIFY", "Use the full document"))
    db.conn.execute("CREATE TABLE FixtureQueries(query VARCHAR)")
    db.conn.execute("INSERT INTO FixtureQueries VALUES ('a'), ('b')")
    runner = RetryToolRunner(db, readable_tables=["FixtureQueries"])
    bulk = runner.run_sql(
        "search", "INSERT INTO SearchInput(query) SELECT query FROM FixtureQueries"
    )
    assert bulk["status"] == "invalid_sql"
    assert "notifications" not in bulk["result"]
    followup = runner.run("search", {"query": "quiet"})
    assert followup["status"] == "executed"
    assert "notifications" not in followup["result"]
    assert calls == ["quiet"]


def test_statement_rejects_values_for_notify_sink(search):
    from data_flow_control import PassantRewriteError

    db, calls = search
    db.register_policy(policy("FALSE", "NOTIFY", "Use the full document"))
    with pytest.raises(PassantRewriteError, match="NOTIFY requires DuckDB INSERT SELECT"):
        db.conn.execute("INSERT INTO SearchInput(query) VALUES ('x')")
    assert calls == []


def test_execute_returns_only_retry_and_never_commits_rejected_insert(search):
    from data_flow_control import RetryViolation

    db, calls = search
    db.register_policy(policy("FALSE", "NOTIFY", "Not after a rejected call"))
    retry = policy("FALSE", "RETRY", "Don't allow this call.".replace("'", "''"))
    db.register_policy(retry)
    insert = "INSERT INTO SearchInput(query) SELECT 'blocked'"
    outcome = db.conn.execute(insert)
    assert outcome == ExecutionOutcome(
        "retry", None, (PolicyMessage(1, "Don't allow this call.", retry),)
    )
    with pytest.raises(RetryViolation, match="Don't allow this call"):
        db.conn.fetchone(insert)
    assert db.conn.fetchall("SELECT query FROM SearchInput") == []
    assert calls == []
