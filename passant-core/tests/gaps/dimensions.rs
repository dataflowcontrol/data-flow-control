//! DIMENSION relation injection and catalog validation.

use std::collections::HashMap;

use passant_core::{PolicyIr, Resolution, TableCatalog};

use crate::common::rewrite_with_catalog;

fn dimension_policy(
    sources: &[&str],
    tables: &[&str],
    aliases: &[(&str, &str)],
    constraint: &str,
) -> PolicyIr {
    PolicyIr::Pgn {
        sources: sources.iter().map(|s| (*s).to_string()).collect(),
        required_sources: Vec::new(),
        dimension_tables: tables.iter().map(|t| (*t).to_string()).collect(),
        dimension_aliases: aliases
            .iter()
            .map(|(alias, base)| (alias.to_string(), base.to_string()))
            .collect(),
        dimension_queries: HashMap::new(),
        sink: None,
        sink_alias: None,
        source_aliases: HashMap::new(),
        constraint: constraint.to_string(),
        on_fail: Resolution::Remove,
        description: None,
    }
}

#[test]
fn singleton_dimension_is_an_independent_scalar() {
    let mut catalog = TableCatalog::new();
    catalog.register_table("foo", vec!["id".into()]);
    let mut r = passant_core::PassantRewriter::with_catalog(catalog);
    r.register_policy_text("SOURCE foo DIMENSION (SELECT 1 AS user_id) AS u CONSTRAINT max(foo.id) > 0 AND u.user_id = 1 ON FAIL REMOVE").unwrap();
    let sql = r.rewrite("SELECT foo.id FROM foo").unwrap();
    assert!(sql.contains("SELECT 1 AS user_id"), "{sql}");
    assert!(!sql.contains("CROSS JOIN"), "{sql}");
}

#[test]
fn rejects_unkeyed_or_nonunique_physical_dimensions_during_registration() {
    for sample_size in [1, 2] {
        for predicate in ["r.code = 'US'", "r.id = foo.id AND r.code = 'US'"] {
            let mut catalog = TableCatalog::new();
            catalog.register_table("foo", vec!["id".into()]);
            catalog.register_unique_column("foo", "id");
            catalog.register_table("regions", vec!["id".into(), "code".into()]);
            catalog.register_table_row_count("regions", sample_size);
            let policy = dimension_policy(&["foo"], &["regions"], &[("r", "regions")], predicate);
            let error = catalog
                .validate_policy(
                    &policy,
                    &passant_core::AggregateRegistry::for_dialect(passant_core::SqlDialect::DuckDb),
                )
                .expect_err(
                    "an observed row count and nonunique identifier do not prove cardinality",
                );
            assert!(error.to_string().contains("unique key"), "{error}");
        }
    }
}

#[test]
fn qualified_physical_lookup_does_not_add_joins_or_trust_existing_query_aliases() {
    let mut catalog = TableCatalog::new();
    catalog.register_table("foo", vec!["id".into(), "region_id".into()]);
    catalog.register_unique_column("foo", "region_id");
    catalog.register_table("regions", vec!["id".into(), "code".into()]);
    catalog.register_unique_column("regions", "id");
    let policy = dimension_policy(
        &["foo"],
        &["regions"],
        &[("r", "regions")],
        "foo.region_id = r.id AND r.code = 'US'",
    );
    let sql = rewrite_with_catalog(
        "SELECT foo.id FROM foo JOIN regions ON foo.region_id = regions.id",
        &[policy],
        catalog,
    );
    assert_eq!(sql.matches("JOIN regions").count(), 1, "{sql}");
    assert!(sql.contains("__passant_dim_lookup_"), "{sql}");
}

#[test]
fn catalog_rejects_unknown_dimension_table() {
    let mut catalog = TableCatalog::new();
    catalog.register_table("foo", vec!["id".to_string()]);
    catalog.load_snapshot(passant_core::CatalogSnapshot {
        tables: [(
            "foo".to_string(),
            passant_core::CatalogTableInfo {
                columns: vec!["id".to_string()],
                types: std::collections::HashMap::new(),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    });
    let policy = dimension_policy(&["foo"], &["missing_dim"], &[], "max(foo.id) > 0");
    let err = catalog
        .validate_policy(
            &policy,
            &passant_core::AggregateRegistry::for_dialect(passant_core::SqlDialect::DuckDb),
        )
        .expect_err("missing dimension table");
    assert!(err.to_string().contains("Dimension table 'missing_dim'"));
}
