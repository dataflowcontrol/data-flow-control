//! Conservative, non-executing binding for DIMENSION SELECT dependencies.
use super::TableCatalog;
use crate::{
    ErrorKind, RewriteError,
    identifiers::{ColumnName, TableKey},
};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, JoinConstraint, JoinOperator, Query,
    SelectItem, SetExpr, SetQuantifier, Statement, TableFactor, Visit, Visitor,
};
use std::{collections::HashSet, ops::ControlFlow};

#[derive(Default)]
struct Relation {
    qualifiers: HashSet<TableKey>,
    columns: HashSet<String>,
}

pub(super) fn bound_projection(
    catalog: &TableCatalog,
    sql: &str,
) -> Result<Vec<String>, RewriteError> {
    let Statement::Query(query) = crate::parser::parse_query(sql)? else {
        return Err(unsupported("requires a SELECT query"));
    };
    bind_query(catalog, &query, &[], true)
}

fn unsupported(detail: &str) -> RewriteError {
    RewriteError::unsupported_statement(format!("DIMENSION catalog binding {detail}"))
}
fn unknown(kind: ErrorKind, detail: String) -> RewriteError {
    RewriteError::catalog_with_context(
        kind,
        detail,
        None,
        None,
        None,
        Some("dimension_catalog_validation"),
    )
}

// The last scope is the nearest enclosing SELECT. A derived table is bound
// independently unless LATERAL is explicitly supported.
type OuterScopes<'a> = [&'a [Relation]];

fn bind_query(
    catalog: &TableCatalog,
    query: &Query,
    outer: &OuterScopes<'_>,
    named_outputs: bool,
) -> Result<Vec<String>, RewriteError> {
    if query.with.is_some()
        || !query.locks.is_empty()
        || query.for_clause.is_some()
        || query.settings.is_some()
    {
        return Err(unsupported(
            "does not yet support CTEs, locking, or dialect-specific query clauses",
        ));
    }
    let (relations, outputs) = bind_body(catalog, query.body.as_ref(), outer, named_outputs)?;
    let output_names = outputs.iter().cloned().collect();
    check(catalog, &query.order_by, &relations, outer, &output_names)?;
    check(catalog, &query.limit, &relations, outer, &HashSet::new())?;
    check(catalog, &query.limit_by, &relations, outer, &HashSet::new())?;
    check(catalog, &query.offset, &relations, outer, &HashSet::new())?;
    check(catalog, &query.fetch, &relations, outer, &HashSet::new())?;
    Ok(outputs)
}

fn bind_body(
    catalog: &TableCatalog,
    body: &SetExpr,
    outer: &OuterScopes<'_>,
    named_outputs: bool,
) -> Result<(Vec<Relation>, Vec<String>), RewriteError> {
    match body {
        SetExpr::Query(inner) => {
            let outputs = bind_query(catalog, inner, outer, named_outputs)?;
            Ok((Vec::new(), outputs))
        }
        SetExpr::SetOperation {
            set_quantifier,
            left,
            right,
            ..
        } => {
            if !matches!(
                set_quantifier,
                SetQuantifier::None | SetQuantifier::All | SetQuantifier::Distinct
            ) {
                return Err(unsupported(
                    "does not yet bind non-positional set operations",
                ));
            }
            let (_, left) = bind_body(catalog, left, outer, named_outputs)?;
            let (_, right) = bind_body(catalog, right, outer, false)?;
            if left.len() != right.len() {
                return Err(unsupported(
                    "requires equal projection widths in set operations",
                ));
            }
            // Set result names come from the left arm. Arm relations are not
            // visible to the compound query's ORDER BY or enclosing query.
            Ok((Vec::new(), left))
        }
        SetExpr::Select(select) => {
            if select.into.is_some()
                || !select.lateral_views.is_empty()
                || select.connect_by.is_some()
            {
                return Err(unsupported(
                    "does not support INTO, lateral views or hierarchical queries",
                ));
            }
            let mut relations = Vec::new();
            for from in &select.from {
                relations.push(bind_table(catalog, &from.relation)?);
                for join in &from.joins {
                    let constraint = match &join.join_operator {
                        JoinOperator::Inner(c)
                        | JoinOperator::LeftOuter(c)
                        | JoinOperator::RightOuter(c)
                        | JoinOperator::FullOuter(c) => Some(c),
                        JoinOperator::CrossJoin => None,
                        _ => {
                            return Err(unsupported(
                                "supports INNER/LEFT/RIGHT/FULL ON joins and CROSS JOIN only",
                            ));
                        }
                    };
                    if constraint
                        .is_some_and(|c| !matches!(c, JoinConstraint::On(_) | JoinConstraint::None))
                    {
                        return Err(unsupported("does not yet bind NATURAL or USING joins"));
                    }
                    relations.push(bind_table(catalog, &join.relation)?);
                    // ON can see only the accumulated left side and this right side,
                    // never a relation introduced by a later JOIN.
                    if let Some(JoinConstraint::On(expr)) = constraint {
                        check(catalog, expr, &relations, outer, &HashSet::new())?;
                    }
                }
            }
            // FROM dependencies and ON predicates were checked in their own scopes.
            // Do not revisit ON with the final scope: later relations can both hide
            // an invalid forward reference and make an earlier valid name ambiguous.
            let mut final_expressions = select.as_ref().clone();
            final_expressions.from.clear();
            check(
                catalog,
                &final_expressions,
                &relations,
                outer,
                &HashSet::new(),
            )?;
            let mut outputs = Vec::new();
            for projection in &select.projection {
                let name = match projection {
                    SelectItem::ExprWithAlias { alias, .. } => alias.value.clone(),
                    SelectItem::UnnamedExpr(Expr::Identifier(ident)) => ident.value.clone(),
                    SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => {
                        parts.last().unwrap().value.clone()
                    }
                    SelectItem::UnnamedExpr(_) if !named_outputs => {
                        // Expression subqueries need their dependencies and arity
                        // checked, but SELECT 1 in EXISTS exports no column name.
                        outputs.push(String::new());
                        continue;
                    }
                    _ => {
                        return Err(unsupported(
                            "requires explicitly named projection expressions and does not expand wildcards",
                        ));
                    }
                };
                let name = ColumnName::new(name).key();
                if named_outputs && outputs.contains(&name) {
                    return Err(unsupported("requires unambiguous output column names"));
                }
                outputs.push(name);
            }
            Ok((relations, outputs))
        }
        _ => Err(unsupported(
            "does not yet bind this query body (including VALUES)",
        )),
    }
}

fn bind_table(catalog: &TableCatalog, factor: &TableFactor) -> Result<Relation, RewriteError> {
    if let TableFactor::Derived {
        lateral: false,
        subquery,
        alias: Some(alias),
    } = factor
    {
        if !alias.columns.is_empty() {
            return Err(unsupported(
                "does not yet bind derived table column alias lists",
            ));
        }
        let outputs = bind_query(catalog, subquery, &[], true)?;
        return Ok(Relation {
            qualifiers: HashSet::from([TableKey::new(&alias.name.value)]),
            columns: outputs.into_iter().collect(),
        });
    }

    let TableFactor::Table {
        name,
        alias,
        args,
        version,
        ..
    } = factor
    else {
        return Err(unsupported(
            "does not yet bind unaliased derived tables, table functions, or LATERAL relations",
        ));
    };
    if args.is_some() || version.is_some() || alias.as_ref().is_some_and(|a| !a.columns.is_empty())
    {
        return Err(unsupported(
            "does not yet bind table arguments, temporal versions, or column alias lists",
        ));
    }
    let Some(columns) = catalog.columns(&name.to_string()) else {
        return Err(unknown(
            ErrorKind::UnknownTable,
            format!("Dimension dependency table '{name}' does not exist in the explicit catalog"),
        ));
    };
    let qualifiers = if let Some(alias) = alias {
        HashSet::from([TableKey::new(&alias.name.value)])
    } else {
        HashSet::from([
            TableKey::new(&name.to_string()),
            TableKey::new(&name.0.last().unwrap().value),
        ])
    };
    Ok(Relation {
        qualifiers,
        columns: columns.iter().map(|c| ColumnName::new(c).key()).collect(),
    })
}

fn check<T: Visit>(
    catalog: &TableCatalog,
    node: &T,
    relations: &[Relation],
    outer: &OuterScopes<'_>,
    outputs: &HashSet<String>,
) -> Result<(), RewriteError> {
    struct Binder<'a> {
        catalog: &'a TableCatalog,
        relations: &'a [Relation],
        outer: &'a OuterScopes<'a>,
        outputs: &'a HashSet<String>,
        nested_queries: usize,
    }
    impl Binder<'_> {
        fn column(&self, qualifier: Option<TableKey>, column: &str) -> Result<(), RewriteError> {
            let key = ColumnName::new(column).key();
            if qualifier.is_none() && self.outputs.contains(&key) {
                return Ok(());
            }
            let mut count = 0;
            for scope in std::iter::once(self.relations).chain(self.outer.iter().rev().copied()) {
                let mut qualifiers = 0;
                for relation in scope {
                    if qualifier
                        .as_ref()
                        .is_none_or(|q| relation.qualifiers.contains(q))
                    {
                        qualifiers += 1;
                        count += usize::from(relation.columns.contains(&key));
                    }
                }
                // A local qualifier shadows an outer qualifier, even if the
                // requested column is absent. Unqualified columns use the
                // nearest scope with a matching column.
                if count != 0 || (qualifier.is_some() && qualifiers != 0) {
                    if count == 1 && (qualifier.is_none() || qualifiers == 1) {
                        return Ok(());
                    }
                    if qualifiers > 1 && qualifier.is_some() {
                        count = qualifiers;
                    }
                    break;
                }
            }
            Err(unknown(
                ErrorKind::UnknownColumn,
                format!(
                    "Dimension dependency column '{}{}' is {}",
                    qualifier
                        .map(|q| format!("{}.", q.as_str()))
                        .unwrap_or_default(),
                    column,
                    if count == 0 {
                        "not bound to an explicit catalog column"
                    } else {
                        "ambiguous across input relations"
                    }
                ),
            ))
        }
        fn qualifier(&self, name: &sqlparser::ast::ObjectName) -> Result<(), RewriteError> {
            let key = TableKey::new(&name.to_string());
            for scope in std::iter::once(self.relations).chain(self.outer.iter().rev().copied()) {
                match scope.iter().filter(|r| r.qualifiers.contains(&key)).count() {
                    0 => continue,
                    1 => return Ok(()),
                    _ => break,
                }
            }
            Err(unknown(
                ErrorKind::UnknownTable,
                format!("Dimension wildcard qualifier '{name}' is not bound unambiguously"),
            ))
        }
    }
    impl Visitor for Binder<'_> {
        type Break = RewriteError;
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            if self.nested_queries == 0 {
                let mut visible = self.outer.to_vec();
                visible.push(self.relations);
                if let Err(error) = bind_query(self.catalog, query, &visible, false) {
                    return ControlFlow::Break(error);
                }
            }
            // bind_query checks this subtree in its own scope. The generic
            // visitor still traverses it; skip those duplicate visits here.
            self.nested_queries += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
            self.nested_queries -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            if self.nested_queries != 0 {
                return ControlFlow::Continue(());
            }
            let result = match expr {
                Expr::Identifier(ident) => self.column(None, &ident.value),
                Expr::CompoundIdentifier(parts) if parts.len() >= 2 => self.column(
                    Some(TableKey::new(
                        &parts[..parts.len() - 1]
                            .iter()
                            .map(|i| i.to_string())
                            .collect::<Vec<_>>()
                            .join("."),
                    )),
                    &parts.last().unwrap().value,
                ),
                Expr::QualifiedWildcard(name, _) => self.qualifier(name),
                Expr::Function(function) => {
                    if let FunctionArguments::List(args) = &function.args {
                        for arg in &args.args {
                            let arg = match arg {
                                FunctionArg::Unnamed(arg)
                                | FunctionArg::Named { arg, .. }
                                | FunctionArg::ExprNamed { arg, .. } => arg,
                            };
                            if let FunctionArgExpr::QualifiedWildcard(name) = arg
                                && let Err(error) = self.qualifier(name)
                            {
                                return ControlFlow::Break(error);
                            }
                        }
                    }
                    Ok(())
                }
                _ => Ok(()),
            };
            match result {
                Ok(()) => ControlFlow::Continue(()),
                Err(error) => ControlFlow::Break(error),
            }
        }
    }
    match node.visit(&mut Binder {
        catalog,
        relations,
        outer,
        outputs,
        nested_queries: 0,
    }) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn catalog() -> TableCatalog {
        let mut c = TableCatalog::default();
        c.register_table("s.users", vec!["id".into(), "display name".into()]);
        c.register_table("roles", vec!["id".into(), "enabled".into()]);
        c
    }
    #[test]
    fn dependencies_are_checked_before_output_aliases_are_trusted() {
        let c = catalog();
        for sql in [
            "SELECT ghost.id AS id FROM ghost",
            "SELECT u.missing AS id FROM s.users u",
            "SELECT u.id AS id FROM s.users u WHERE u.missing > 0",
            "SELECT u.id AS id FROM s.users u JOIN roles r ON u.id=r.missing",
            "SELECT u.id AS id FROM s.users u ORDER BY absent",
            "SELECT id AS output FROM s.users u JOIN roles r ON u.id=r.id",
            "SELECT COUNT(ghost.*) AS total FROM s.users",
            "SELECT a.id AS id FROM s.users a JOIN roles b ON c.id=a.id JOIN s.users c ON TRUE",
        ] {
            assert!(bound_projection(&c, sql).is_err(), "{sql}");
        }
    }
    #[test]
    fn proven_physical_scopes_and_output_order_aliases_bind() {
        let c = catalog();
        for sql in [
            "(SELECT id FROM s.users WHERE id > 0)",
            "SELECT u.\"display name\" AS label FROM \"s\".\"users\" AS u ORDER BY label",
            "SELECT u.id AS uid FROM s.users u JOIN roles r ON u.id=r.id WHERE r.enabled",
            "SELECT MAX(id) AS id FROM s.users HAVING MAX(id) > 0",
            "SELECT 1 AS id",
            "SELECT id FROM s.users UNION SELECT id FROM roles",
            "SELECT d.uid FROM (SELECT id AS uid FROM s.users UNION ALL SELECT id FROM roles) d",
            "SELECT u.id FROM s.users u WHERE NOT EXISTS (SELECT 1 FROM roles r WHERE r.id=u.id)",
            "SELECT u.id FROM s.users u WHERE EXISTS (SELECT 1 FROM roles r WHERE EXISTS (SELECT 1 FROM roles t WHERE t.id=r.id AND t.id=u.id))",
            "SELECT u.id FROM s.users u WHERE EXISTS (SELECT 1 FROM roles r WHERE r.id = u.id AND EXISTS (SELECT 1 WHERE enabled))",
            "SELECT a.id AS id FROM s.users a JOIN roles b ON b.id=a.id JOIN s.users c ON c.id=b.id",
            "SELECT a.id AS id FROM s.users a JOIN roles b ON enabled JOIN roles c ON c.id=b.id",
        ] {
            assert!(bound_projection(&c, sql).is_ok(), "{sql}");
        }
    }
    #[test]
    fn unknown_scope_shapes_do_not_silently_skip_dependency_validation() {
        let c = catalog();
        for sql in [
            "WITH d AS (SELECT id FROM ghost) SELECT id FROM d",
            "SELECT d.id FROM (SELECT id FROM ghost) d",
            "SELECT (SELECT ghost.id FROM ghost) AS id",
            "SELECT id FROM s.users UNION SELECT missing FROM roles",
            "SELECT id FROM s.users UNION SELECT id, enabled FROM roles",
            "SELECT id FROM s.users UNION BY NAME SELECT id FROM roles",
            "SELECT u.id FROM s.users u WHERE EXISTS (SELECT 1 FROM roles u WHERE u.\"display name\" IS NOT NULL)",
            "SELECT u.id FROM s.users u WHERE EXISTS (SELECT 1 FROM roles r WHERE r.id = u.missing)",
            "SELECT u.id FROM s.users u WHERE EXISTS (SELECT 1 FROM roles r WHERE EXISTS (SELECT 1 FROM ghost g WHERE g.id = r.id))",
            "SELECT d.id FROM s.users u CROSS JOIN (SELECT u.id AS id) d",
            "SELECT d.id FROM s.users u CROSS JOIN LATERAL (SELECT u.id AS id) d",
            "SELECT u.id FROM s.users u JOIN roles r USING (id)",
        ] {
            assert!(bound_projection(&c, sql).is_err(), "{sql}");
        }
    }
}

/// Cardinality evidence inferred from the syntax, not a mutable row count.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QueryCardinality {
    Singleton,
    GroupKey(Vec<String>),
    Unknown,
}

pub(crate) fn query_cardinality(sql: &str) -> Result<QueryCardinality, RewriteError> {
    let Statement::Query(query) = crate::parser::parse_query(sql)? else {
        return Ok(QueryCardinality::Unknown);
    };
    classify_query(&query)
}

fn classify_query(query: &Query) -> Result<QueryCardinality, RewriteError> {
    use sqlparser::ast::GroupByExpr;
    if query.with.is_some()
        || query.limit.is_some()
        || query.offset.is_some()
        || query.fetch.is_some()
        || !query.limit_by.is_empty()
    {
        return Ok(QueryCardinality::Unknown);
    }
    let select = match query.body.as_ref() {
        SetExpr::Query(inner) => return classify_query(inner),
        SetExpr::Select(select) => select,
        _ => return Ok(QueryCardinality::Unknown),
    };
    if select.having.is_some() || select.qualify.is_some() {
        return Ok(QueryCardinality::Unknown);
    }
    // SQL set-returning functions in a target list can multiply even a
    // global aggregate or a single group. Only scalar forms we recognise
    // are accepted here; names outside the whitelist are not guessed.
    struct ScalarProjection;
    impl Visitor for ScalarProjection {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(f)
                    if f.over.is_some()
                        || !matches!(
                            f.name.to_string().to_ascii_uppercase().as_str(),
                            "COUNT" | "MIN" | "MAX" | "SUM" | "AVG" | "COALESCE"
                        ) =>
                {
                    return ControlFlow::Break(());
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    if select
        .projection
        .iter()
        .any(|item| !matches!(item.visit(&mut ScalarProjection), ControlFlow::Continue(())))
    {
        return Ok(QueryCardinality::Unknown);
    }
    let GroupByExpr::Expressions(groups, modifiers) = &select.group_by else {
        return Ok(QueryCardinality::Unknown);
    };
    if !modifiers.is_empty() {
        return Ok(QueryCardinality::Unknown);
    }
    if groups.is_empty() {
        let root_aggregate = select.projection.iter().any(|item| {
            let expr = match item {
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => expr,
                _ => return false,
            };
            let Expr::Function(f) = expr else {
                return false;
            };
            f.over.is_none()
                && matches!(
                    f.name.to_string().to_ascii_uppercase().as_str(),
                    "COUNT" | "MIN" | "MAX" | "SUM" | "AVG"
                )
        });
        let no_from_scalar = select.from.is_empty()
            && select.selection.is_none()
            && select.projection.iter().all(|item| {
                matches!(
                    item,
                    SelectItem::UnnamedExpr(Expr::Value(_))
                        | SelectItem::ExprWithAlias {
                            expr: Expr::Value(_),
                            ..
                        }
                )
            });
        return Ok(if root_aggregate || no_from_scalar {
            QueryCardinality::Singleton
        } else {
            QueryCardinality::Unknown
        });
    }
    let mut keys = Vec::new();
    for group in groups {
        // Reject grouping sets, positional/group aliases, and computed expressions
        // unless a later explicit proof can establish their binding.
        if !matches!(group, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            return Ok(QueryCardinality::Unknown);
        }
        let matches: Vec<_> = select
            .projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::ExprWithAlias { expr, alias } if expr == group => {
                    Some(alias.value.clone())
                }
                SelectItem::UnnamedExpr(expr) if expr == group => match expr {
                    Expr::Identifier(id) => Some(id.value.clone()),
                    Expr::CompoundIdentifier(parts) => parts.last().map(|id| id.value.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        if matches.len() != 1 {
            return Ok(QueryCardinality::Unknown);
        }
        keys.push(matches[0].clone());
    }
    Ok(QueryCardinality::GroupKey(keys))
}

#[cfg(test)]
mod cardinality_tests {
    use super::{QueryCardinality, query_cardinality};

    #[test]
    fn proves_only_uncapped_singletons_and_exact_projected_group_keys() {
        let cases = [
            ("SELECT 1 AS x", QueryCardinality::Singleton),
            (
                "SELECT COUNT(*) AS n FROM t WHERE FALSE",
                QueryCardinality::Singleton,
            ),
            ("SELECT 1 AS x WHERE FALSE", QueryCardinality::Unknown),
            ("SELECT 1 AS x LIMIT 0", QueryCardinality::Unknown),
            (
                "SELECT COUNT(*) AS n FROM t HAVING COUNT(*) > 0",
                QueryCardinality::Unknown,
            ),
            (
                "SELECT COUNT(*) OVER () AS n FROM t",
                QueryCardinality::Unknown,
            ),
            (
                "SELECT t.x AS k, COUNT(*) AS n FROM t GROUP BY t.x",
                QueryCardinality::GroupKey(vec!["k".to_string()]),
            ),
            (
                "SELECT COUNT(*) AS n FROM t GROUP BY t.x",
                QueryCardinality::Unknown,
            ),
            (
                "SELECT x AS a, x AS b, COUNT(*) AS n FROM t GROUP BY x",
                QueryCardinality::Unknown,
            ),
        ];
        for (sql, want) in cases {
            assert_eq!(query_cardinality(sql).unwrap(), want, "{sql}");
        }
    }
}

/// Extract a single unambiguous top-level conjunctive binding per proved key.
pub(crate) fn key_bindings(
    expr: &Expr,
    alias: &str,
    keys: &[String],
    allowed_qualifiers: Option<&HashSet<TableKey>>,
) -> Result<Vec<(String, Expr)>, RewriteError> {
    key_bindings_inner(expr, alias, keys, allowed_qualifiers, false)
}

fn key_bindings_inner(
    expr: &Expr,
    alias: &str,
    keys: &[String],
    allowed_qualifiers: Option<&HashSet<TableKey>>,
    allow_missing: bool,
) -> Result<Vec<(String, Expr)>, RewriteError> {
    use sqlparser::ast::BinaryOperator;
    fn collect<'a>(expr: &'a Expr, xs: &mut Vec<(&'a Expr, &'a Expr)>) {
        match expr {
            Expr::Nested(child) => collect(child, xs),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                collect(left, xs);
                collect(right, xs);
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } => xs.push((left, right)),
            _ => {}
        }
    }
    fn qualified(expr: &Expr) -> Option<(&str, &str)> {
        let Expr::CompoundIdentifier(parts) = expr else {
            return None;
        };
        if parts.len() != 2 {
            return None;
        }
        Some((&parts[0].value, &parts[1].value))
    }
    let mut equalities = Vec::new();
    collect(expr, &mut equalities);
    let mut resolved = Vec::new();
    for key in keys {
        let mut matches = Vec::new();
        for (left, right) in &equalities {
            for (dim, bound) in [(*left, *right), (*right, *left)] {
                if !qualified(dim).is_some_and(|(table, col)| {
                    table.eq_ignore_ascii_case(alias) && col.eq_ignore_ascii_case(key)
                }) {
                    continue;
                }
                if let Some(allowed) = allowed_qualifiers
                    && !qualified(bound)
                        .is_some_and(|(table, _)| allowed.contains(&TableKey::new(table)))
                {
                    continue;
                }
                matches.push(bound.clone());
            }
        }
        match matches.as_slice() {
            [found] => resolved.push((key.clone(), found.clone())),
            [] if allow_missing => continue,
            [] => {
                return Err(unsupported(&format!(
                    "'{alias}.{key}' needs an explicit conjunctive equality to a SOURCE or pre-write SINK column"
                )));
            }
            _ => {
                return Err(unsupported(&format!(
                    "'{alias}.{key}' has an ambiguous policy key binding"
                )));
            }
        }
    }
    Ok(resolved)
}

/// Metadata proves uniqueness; a mutable row-count sample never does.
pub(crate) fn physical_key_binding(
    catalog: &TableCatalog,
    expr: &Expr,
    table: &str,
    alias: &str,
    allowed: Option<&HashSet<TableKey>>,
) -> Result<(String, Expr), RewriteError> {
    let mut candidates = Vec::new();
    for key in catalog.unique_column_names(table) {
        candidates.extend(key_bindings_inner(expr, alias, &[key], allowed, true)?);
    }
    if candidates.len() != 1 {
        return Err(unsupported(&format!(
            "'{alias}' needs one unambiguous equality on an enforced unique key"
        )));
    }
    Ok(candidates.remove(0))
}

/// The scalar lookup lowerer does not rewrite aliases inside policy-owned
/// expression subqueries: those may be shadowed. Reject use of a DIMENSION
/// qualifier there before registration rather than failing on the first write.
pub(crate) fn check_constraint_scope(
    expr: &Expr,
    aliases: &HashSet<TableKey>,
) -> Result<(), RewriteError> {
    struct Scope<'a> {
        aliases: &'a HashSet<TableKey>,
        depth: usize,
    }
    impl Visitor for Scope<'_> {
        type Break = RewriteError;
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<Self::Break> {
            self.depth += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<Self::Break> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            if self.depth > 0
                && let Expr::CompoundIdentifier(parts) = expr
                && parts.len() == 2
                && self.aliases.contains(&TableKey::new(&parts[0].value))
            {
                return ControlFlow::Break(unsupported(
                    "does not support DIMENSION qualifiers inside authored expression subqueries",
                ));
            }
            ControlFlow::Continue(())
        }
    }
    match expr.visit(&mut Scope { aliases, depth: 0 }) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}
