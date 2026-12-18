"""DIMENSION policy relations: parsing, catalog validation, rewrite, and execution."""

import pytest

from data_flow_control import PassantRewriteError, Policy, Resolution, dfc


def test_policy_accepts_dimension_tables_and_aliases():
    policy = Policy(
        sources=["foo"],
        dimensions=["catalog_users", "catalog_roles"],
        dimension_aliases={"u": "catalog_users", "r": "catalog_roles"},
        constraint="max(foo.id) > 1",
        on_fail=Resolution.REMOVE,
    )
    assert policy.dimensions == ["catalog_users", "catalog_roles"]
    assert policy.dimension_aliases == {"u": "catalog_users", "r": "catalog_roles"}


def test_keyed_dimension_is_scalar_without_row_multiplication():
    conn = duckdb_connect()
    conn.execute("CREATE TABLE foo (id INTEGER, region_id INTEGER UNIQUE)")
    conn.execute("CREATE TABLE regions (id INTEGER PRIMARY KEY, code VARCHAR)")
    conn.execute("INSERT INTO foo VALUES (1, 10), (2, 20), (3, 30)")
    conn.execute("INSERT INTO regions VALUES (10, 'US'), (20, 'EU')")
    rewriter = dfc(conn)
    rewriter.register_policy(
        Policy.from_pgn(
            "SOURCE foo DIMENSION regions AS r "
            "CONSTRAINT foo.region_id = r.id AND r.code = 'US' ON FAIL REMOVE"
        )
    )
    sql = rewriter.transform_query("SELECT foo.id FROM foo ORDER BY 1")
    assert "JOIN regions" not in sql
    assert rewriter.fetchall("SELECT foo.id FROM foo ORDER BY 1") == [(1,)]


def test_singleton_dimension_alias_in_constraint():
    conn = duckdb_connect()
    conn.execute("CREATE TABLE foo (id INTEGER)")
    conn.execute("INSERT INTO foo VALUES (1), (2)")
    rewriter = dfc(conn)
    rewriter.register_policy(
        Policy.from_pgn(
            "SOURCE foo DIMENSION (SELECT 1 AS user_id) AS u "
            "CONSTRAINT max(foo.id) = 1 AND u.user_id = 1 ON FAIL REMOVE"
        )
    )
    assert rewriter.fetchall("SELECT foo.id FROM foo ORDER BY 1") == [(1,)]


@pytest.mark.parametrize(
    "constraint",
    [
        "max(foo.id) > 0 AND r.code = 'US'",
        "foo.id = r.id AND r.code = 'US'",
    ],
)
def test_unkeyed_or_nonunique_dimension_fails_at_registration(constraint):
    conn = duckdb_connect()
    conn.execute("CREATE TABLE foo (id INTEGER PRIMARY KEY)")
    conn.execute("CREATE TABLE regions (id INTEGER, code VARCHAR)")
    rewriter = dfc(conn)
    with pytest.raises(PassantRewriteError, match="unique key"):
        rewriter.register_policy(
            Policy.from_pgn(
                f"SOURCE foo DIMENSION regions AS r CONSTRAINT {constraint} ON FAIL REMOVE"
            )
        )
    assert rewriter.policies() == []


def duckdb_connect():
    import duckdb

    return duckdb.connect()
