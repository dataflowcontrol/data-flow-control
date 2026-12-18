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


@pytest.mark.parametrize(
    "kind, outcomes",
    [
        ("source", ("allowed", "retry")),
        ("dimension", ("allowed", "allowed")),
    ],
)
def test_verified_income_independent_lookup_vs_actual_contributors(kind, outcomes):
    raw = duckdb.connect()
    raw.execute("""
      CREATE TABLE deposits(id INT, account_id INT, amount INT, verified INT);
      CREATE TABLE income(account_id INT, qualifies BOOLEAN);
      INSERT INTO deposits VALUES (1, 9, 5000, 1), (2, 9, 5000, 0),
                                  (3, 10, 1, 0);
    """)
    conn = dfc(raw)
    premise = {
        "source": """
          SOURCE REQUIRED deposits AS d
          SINK income AS s
          CONSTRAINT MIN(d.account_id) = s.account_id AND MIN(d.verified) = 1
        """,
        "dimension": """
          SINK income AS s
          DIMENSION (
            SELECT v.account_id AS account_id,
                   SUM(CASE WHEN v.verified = 1 THEN v.amount ELSE 0 END) AS available
            FROM deposits AS v GROUP BY v.account_id
          ) AS d
          CONSTRAINT d.account_id = s.account_id AND s.qualifies AND d.available >= 5000
        """,
    }[kind]
    conn.register_policy(
        Policy.from_pgn(premise + " ON FAIL RETRY('regz experiment policy violation')")
    )
    for dep, expected in enumerate(outcomes, 1):
        raw.execute("DELETE FROM income")
        result = conn.execute(f"""INSERT INTO income
            SELECT account_id, SUM(amount) >= 5000 AS qualifies
            FROM deposits WHERE id = {dep} GROUP BY account_id""")
        assert result.status == expected
        assert raw.execute("SELECT * FROM income").fetchall() == (
            [(9, True)] if expected == "allowed" else []
        )


def test_physical_dimension_needs_enforced_unique_key_and_keeps_missing_row_visible():
    raw = duckdb.connect()
    raw.execute("""
      CREATE TABLE inputs(id INT);
      CREATE TABLE target(id INT);
      CREATE TABLE dim(id INT, valid BOOLEAN);
      CREATE TABLE unique_dim(id INT PRIMARY KEY, valid BOOLEAN);
      INSERT INTO inputs VALUES (1), (2);
      INSERT INTO unique_dim VALUES (1, TRUE);
    """)
    conn = dfc(raw)
    policy = """SINK target AS s DIMENSION {} AS d
       CONSTRAINT d.id = s.id AND d.valid ON FAIL RETRY('regz experiment policy violation')"""
    with pytest.raises(Exception, match="unique key"):
        conn.register_policy(Policy.from_pgn(policy.format("dim")))
    conn.register_policy(Policy.from_pgn(policy.format("unique_dim")))
    assert conn.execute("INSERT INTO target SELECT id FROM inputs").status == "retry"
    assert raw.execute("SELECT * FROM target").fetchall() == []
    assert conn.execute("INSERT INTO target SELECT id FROM inputs WHERE id = 1").status == "allowed"


def test_composite_primary_key_is_not_single_column_uniqueness():
    raw = duckdb.connect()
    raw.execute("""
      CREATE TABLE target(id INT);
      CREATE TABLE dim(id INT, slot INT, valid BOOLEAN, PRIMARY KEY (id, slot));
      INSERT INTO dim VALUES (1, 1, TRUE), (1, 2, FALSE);
    """)
    conn = dfc(raw)
    with pytest.raises(Exception, match="unique key"):
        conn.register_policy(
            Policy.from_pgn(
                "SINK target AS s DIMENSION dim AS d "
                "CONSTRAINT d.id = s.id AND d.valid ON FAIL RETRY('regz experiment policy violation')"
            )
        )


def test_alternative_unique_key_does_not_hide_ambiguous_binding():
    raw = duckdb.connect()
    raw.execute("""
      CREATE TABLE target(a INT, b INT, c INT);
      CREATE TABLE dim(id INT PRIMARY KEY, alt INT UNIQUE);
    """)
    conn = dfc(raw)
    with pytest.raises(Exception, match="d.id.*ambiguous"):
        conn.register_policy(
            Policy.from_pgn(
                "SINK target AS s DIMENSION dim AS d "
                "CONSTRAINT d.id = s.a AND d.id = s.b AND d.alt = s.c "
                "ON FAIL RETRY('regz experiment policy violation')"
            )
        )
    assert conn.policies() == []
