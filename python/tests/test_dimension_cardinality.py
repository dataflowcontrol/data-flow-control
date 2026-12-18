import duckdb
import pytest

from data_flow_control import Policy, dfc

POLICY = """
SINK posted AS s
DIMENSION (
 SELECT p.account_id AS account_id,
        COUNT(CASE WHEN p.kind = 'pricing' THEN p.id END) AS prices
 FROM components AS p GROUP BY p.account_id
) AS d
CONSTRAINT d.account_id = s.account_id AND d.prices = 1
ON FAIL RETRY('regz experiment policy violation')
"""


def test_grouped_dimension_preserves_candidates_and_rejects_missing():
    raw = duckdb.connect()
    raw.execute("""
      CREATE TABLE components(id INT, account_id INT, kind VARCHAR);
      CREATE TABLE posted(account_id INT, amount INT);
      CREATE TABLE inputs(account_id INT, amount INT);
      INSERT INTO components VALUES (1, 1, 'pricing'), (2, 1, 'body'), (3, 2, 'body');
      INSERT INTO inputs VALUES (1, 25), (1, 75), (2, 100), (3, 100);
    """)
    conn = dfc(raw)
    conn.register_policy(Policy.from_pgn(POLICY))
    sql = """INSERT INTO posted
      SELECT account_id, SUM(amount) AS amount FROM inputs
      WHERE account_id {} GROUP BY account_id"""
    assert conn.execute(sql.format("= 1")).status == "allowed"
    assert raw.execute("SELECT * FROM posted").fetchall() == [(1, 100)]
    for predicate in ("= 2", "= 3", "IN (1, 2)"):
        assert conn.execute(sql.format(predicate)).status == "retry"
        assert raw.execute("SELECT * FROM posted").fetchall() == [(1, 100)]


@pytest.mark.parametrize(
    "constraint",
    [
        "d.prices = 1",
        "d.account_id = s.account_id OR d.prices = 1",
        "d.account_id = s.account_id AND d.account_id = s.amount",
    ],
)
def test_dimension_ambiguous_or_missing_binding_fails_at_registration(constraint):
    raw = duckdb.connect()
    raw.execute(
        "CREATE TABLE components(id INT, account_id INT, kind VARCHAR); CREATE TABLE posted(account_id INT, amount INT)"
    )
    conn = dfc(raw)
    with pytest.raises(Exception, match="DIMENSION"):
        conn.register_policy(
            Policy.from_pgn(
                POLICY.replace("d.account_id = s.account_id AND d.prices = 1", constraint)
            )
        )
    assert conn.policies() == []
