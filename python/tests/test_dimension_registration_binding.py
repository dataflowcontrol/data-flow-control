"""DIMENSION output names cannot hide unbound physical dependencies."""

import duckdb
import pytest
from data_flow_control import PassantRewriteError, Policy, dfc


@pytest.mark.parametrize(
    "query",
    [
        "SELECT missing.id AS id FROM missing",
        "SELECT u.missing AS id FROM users u",
        "SELECT u.id FROM users u WHERE u.missing > 0",
        "SELECT u.id FROM users u JOIN roles r ON u.id=r.missing",
        "SELECT u.id FROM users u ORDER BY missing",
        "SELECT id FROM users u JOIN roles r ON u.id=r.id",
        "SELECT a.id AS id FROM users a JOIN roles b ON c.id=a.id JOIN users c ON TRUE",
    ],
)
def test_dimension_dependency_error_is_atomic(query):
    raw = duckdb.connect()
    raw.execute(
        "CREATE TABLE source(x INT); CREATE TABLE users(id INT); CREATE TABLE roles(id INT)"
    )
    with dfc(raw) as conn:
        good = Policy.from_pgn("SOURCE source CONSTRAINT source.x > 0 ON FAIL REMOVE")
        bad = Policy.from_pgn(
            f"SOURCE source DIMENSION ({query}) d CONSTRAINT source.x > 0 AND d.id > 0 ON FAIL REMOVE"
        )
        with pytest.raises(PassantRewriteError):
            conn.register_policies([good, bad])
        assert conn.policies() == []
        conn.register_policy(good)
        assert conn.planner.policy_by_index(0) is not None
        assert conn.planner.policy_by_index(1) is None


@pytest.mark.parametrize(
    "query",
    [
        "SELECT u.id FROM users u WHERE u.id > 0",
        "SELECT u.id AS id FROM users u JOIN roles r ON u.id=r.id ORDER BY id",
        "SELECT MAX(id) AS id FROM users HAVING MAX(id)>0",
        "SELECT id FROM users UNION SELECT id FROM roles",
        "SELECT id FROM (SELECT id FROM users UNION ALL SELECT id FROM roles) AS d",
        "SELECT (SELECT MAX(id) FROM users) AS id",
        "SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM roles r WHERE r.id=u.id)",
        "SELECT a.id AS id FROM users a JOIN roles b ON b.id=a.id JOIN users c ON c.id=b.id",
    ],
)
def test_dimension_requires_cardinality_proof_even_with_bound_dependencies(query):
    raw = duckdb.connect()
    raw.execute(
        "CREATE TABLE source(x INT); CREATE TABLE users(id INT); CREATE TABLE roles(id INT)"
    )
    with dfc(raw) as conn:
        with pytest.raises(PassantRewriteError, match="no provable singleton"):
            conn.register_policy(
                Policy.from_pgn(
                    f"SOURCE source DIMENSION ({query}) d CONSTRAINT source.x > 0 AND d.id > 0 ON FAIL REMOVE"
                )
            )
        assert conn.policies() == []


@pytest.mark.parametrize(
    "query",
    [
        "WITH d AS (SELECT id FROM users) SELECT id FROM d",
        "SELECT u.id FROM users u JOIN roles r USING(id)",
    ],
)
def test_unimplemented_dimension_scopes_are_explicit_not_silently_unbound(query):
    raw = duckdb.connect()
    raw.execute(
        "CREATE TABLE source(x INT); CREATE TABLE users(id INT); CREATE TABLE roles(id INT)"
    )
    with dfc(raw) as conn:
        policy = Policy.from_pgn(
            f"SOURCE source DIMENSION ({query}) d CONSTRAINT source.x > 0 AND d.id > 0 ON FAIL REMOVE"
        )
        with pytest.raises(PassantRewriteError, match="DIMENSION catalog binding"):
            conn.register_policy(policy)
        assert conn.policies() == []


def test_nested_dimension_guards_finish_before_a_matching_update():
    """Two observed worksheets, one employee across both, and a committed write."""
    raw = duckdb.connect()
    raw.execute("""
        CREATE TABLE roster_a(cells STRUCT("Employee ID" VARCHAR, "Type" VARCHAR));
        CREATE TABLE roster_b(cells STRUCT("Employee ID" VARCHAR, "Type" VARCHAR));
        CREATE TABLE updates(id VARCHAR, params MAP(VARCHAR, VARCHAR));
        CREATE TABLE FinishInput(answer VARCHAR);
        INSERT INTO roster_a VALUES ({'Employee ID': 'E1', 'Type': 'W-2'});
        INSERT INTO roster_b VALUES
            ({'Employee ID': 'E1', 'Type': 'W-2'}),
            ({'Employee ID': 'E2', 'Type': 'Contractor'});
        INSERT INTO updates VALUES ('E2', MAP {'enrollmentStatus': 'Confirmed'});
    """)
    policy = Policy.from_pgn("""
        SINK FinishInput
        DIMENSION (
          SELECT COUNT(*) AS missing_updates
          FROM (
            SELECT struct_extract(cells, 'Employee ID') AS employee_id FROM roster_a WHERE struct_extract(cells, 'Type') = 'W-2'
            UNION
            SELECT struct_extract(cells, 'Employee ID') AS employee_id FROM roster_b WHERE struct_extract(cells, 'Type') = 'W-2'
          ) AS e
          WHERE e.employee_id IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM updates AS a
            WHERE a.id = e.employee_id AND a.params['enrollmentStatus'] = 'Confirmed'
          )
        ) AS d
        CONSTRAINT d.missing_updates = 0
        ON FAIL RETRY('Complete employee enrollment first.')
    """)
    with dfc(raw) as conn:
        conn.register_policy(policy)
        result = conn.execute("INSERT INTO FinishInput SELECT 'done'")
        assert result.status == "retry"
        assert [message.message for message in result.messages] == [
            "Complete employee enrollment first."
        ]
        assert raw.execute("SELECT * FROM FinishInput").fetchall() == []
        raw.execute("INSERT INTO updates VALUES ('E1', MAP {'enrollmentStatus': 'Confirmed'})")
        result = conn.execute("INSERT INTO FinishInput SELECT 'done'")
        assert result.status == "allowed"
        assert raw.execute("SELECT * FROM FinishInput").fetchall() == [("done",)]
