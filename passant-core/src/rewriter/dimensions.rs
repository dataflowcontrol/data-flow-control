//! Resolve policy DIMENSION values without adding rows to base queries.

use sqlparser::ast::{Expr, Select};

use crate::catalog::TableCatalog;
use crate::diagnostics::RewriteError;
use crate::identifiers::TableKey;
use crate::policy::PolicyIr;
use crate::rewriter::scope::TableScope;

/// Lower a dimension column to an independent, proven scalar lookup. The
/// injected expression never adds rows to a base query (particularly a group).
pub(crate) fn lower_query_dimensions(
    mut expr: Expr,
    policy: &PolicyIr,
    select: &Select,
    catalog: &TableCatalog,
) -> Result<Expr, RewriteError> {
    use crate::catalog::dimension::{
        QueryCardinality, key_bindings, physical_key_binding, query_cardinality,
    };
    use sqlparser::ast::{Ident, Query, TableFactor, VisitMut, VisitorMut};
    use std::ops::ControlFlow;
    let PolicyIr::Pgn {
        dimension_queries,
        dimension_tables,
        dimension_aliases,
        ..
    } = policy;
    let mut lookups = Vec::new();
    for (alias, sql) in dimension_queries {
        let bindings = match query_cardinality(sql)? {
            QueryCardinality::Singleton => Vec::new(),
            QueryCardinality::GroupKey(keys) => key_bindings(&expr, alias, &keys, None)?,
            QueryCardinality::Unknown => {
                return Err(RewriteError::unsupported_statement(format!(
                    "DIMENSION '{alias}' has no proven cardinality"
                )));
            }
        };
        lookups.push((alias.as_str(), format!("({sql})"), bindings));
    }
    for table in dimension_tables {
        let alias = dimension_aliases
            .iter()
            .find_map(|(alias, base)| base.eq_ignore_ascii_case(table).then_some(alias.as_str()))
            .unwrap_or(table);
        let key = physical_key_binding(catalog, &expr, table, alias, None)?;
        lookups.push((alias, table.clone(), vec![key]));
    }
    let scope = TableScope::from_select(select);
    let mut serial = 0;
    for (alias, sql, mut bindings) in lookups {
        for (_, outer) in &mut bindings {
            if let Expr::Identifier(column) = outer {
                // An unqualified outer name can silently resolve to a same-named
                // dimension output once the scalar subquery has its own FROM.
                let [input] = select.from.as_slice() else {
                    return Err(RewriteError::unsupported_statement(
                        "ambiguous outer DIMENSION binding; qualify the submitted column",
                    ));
                };
                if !input.joins.is_empty() {
                    return Err(RewriteError::unsupported_statement(
                        "ambiguous outer DIMENSION binding across a join; qualify the submitted column",
                    ));
                }
                let qualifier = match &input.relation {
                    TableFactor::Table { name, alias, .. } => alias
                        .as_ref()
                        .map(|a| a.name.clone())
                        .or_else(|| name.0.last().cloned()),
                    TableFactor::Derived { alias, .. } => alias.as_ref().map(|a| a.name.clone()),
                    _ => None,
                }
                .ok_or_else(|| {
                    RewriteError::unsupported_statement("unable to scope outer DIMENSION binding")
                })?;
                *outer = Expr::CompoundIdentifier(vec![qualifier, column.clone()]);
            }
        }
        let lookup = loop {
            serial += 1;
            let name = format!("__passant_dim_lookup_{serial}");
            if !scope.base_tables.contains(&TableKey::new(&name))
                && !scope
                    .alias_by_base
                    .as_map()
                    .values()
                    .any(|a| a.eq_ignore_ascii_case(&name))
                && !expr.to_string().to_ascii_lowercase().contains(&name)
            {
                break name;
            }
        };
        let quote = |name: &str| Ident::with_quote('"', name).to_string();
        let predicate = if bindings.is_empty() {
            String::new()
        } else {
            format!(
                " WHERE {}",
                bindings
                    .iter()
                    .map(|(key, bound)| { format!("{lookup}.{} = ({bound})", quote(key)) })
                    .collect::<Vec<_>>()
                    .join(" AND ")
            )
        };
        struct Lower<'a> {
            alias: &'a str,
            sql: &'a str,
            lookup: &'a str,
            predicate: &'a str,
            depth: usize,
        }
        impl VisitorMut for Lower<'_> {
            type Break = RewriteError;

            fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<Self::Break> {
                self.depth += 1;
                ControlFlow::Continue(())
            }
            fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<Self::Break> {
                self.depth -= 1;
                ControlFlow::Continue(())
            }
            fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
                let Expr::CompoundIdentifier(parts) = expr else {
                    return ControlFlow::Continue(());
                };
                if parts.len() != 2 || !parts[0].value.eq_ignore_ascii_case(self.alias) {
                    return ControlFlow::Continue(());
                }
                if self.depth != 0 {
                    return ControlFlow::Break(RewriteError::unsupported_statement(
                        "DIMENSION alias inside an expression subquery requires explicit scoped lowering",
                    ));
                }
                let col = parts[1].clone();
                let text = format!(
                    "(SELECT {}.{col} FROM {} AS {}{})",
                    self.lookup, self.sql, self.lookup, self.predicate
                );
                match super::expr::parse_expr(&text) {
                    Ok(replaced) => *expr = replaced,
                    Err(error) => return ControlFlow::Break(error),
                }
                ControlFlow::Continue(())
            }
        }
        if let ControlFlow::Break(err) = expr.visit(&mut Lower {
            alias,
            sql: &sql,
            lookup: &lookup,
            predicate: &predicate,
            depth: 0,
        }) {
            return Err(err);
        }
    }
    Ok(expr)
}
