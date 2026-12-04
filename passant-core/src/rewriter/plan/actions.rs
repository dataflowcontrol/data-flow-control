use std::collections::HashSet;

use sqlparser::ast::{Expr, Select};

use crate::catalog::TableCatalog;
use crate::identifiers::{AliasByBase, TableKey};
use crate::policy::{PolicyIr, Resolution};
use crate::policy_store::PolicyStore;
use crate::rewrite_stats::RewriteStatsCell;
use crate::rewriter::columns::rewrite_column_qualifiers;
use crate::rewriter::dimensions::{
    constraint_references_skipped_dimensions, inject_policy_dimensions,
};
use crate::rewriter::expr::bool_literal;
use crate::rewriter::expr::{add_filter, and_expr};
use crate::rewriter::insert_output_policy::{
    build_insert_body_policy_filter, should_defer_insert_output_policy,
};
use crate::rewriter::policy_expr::{
    ConstraintExprCtx, build_pgn_filter_expr, unique_column_guard_from_constraint,
};
use crate::rewriter::resolution::{
    PASSANT_KILL_UDF, PASSANT_REMOVE_OUTPUT, UiResolutionSpec, ui_pass_filter,
    wrap_select_with_tuple_resolution,
};
use crate::rewriter::scope::TableScope;
use crate::rewriter::types::{PolicyApplicability, RewriteContext, UiResolutionMode};
use crate::sql::function_call;

use super::applicability::{ScopePlanDiagnostics, resolve_scope_policies};

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum PolicyResolutionAction {
    Message {
        filter: Expr,
        policy_index: usize,
        notify: bool,
    },
    Filter {
        filter: Expr,
        #[allow(dead_code)]
        description: Option<String>,
    },
    TupleUdf {
        filter: Expr,
        udf_name: String,
        #[allow(dead_code)]
        description: Option<String>,
    },
    RelationUdf {
        filter: Expr,
        udf_name: String,
        #[allow(dead_code)]
        description: Option<String>,
    },
    Ui {
        filter: Expr,
        spec: UiResolutionSpec,
        policy: PolicyIr,
    },
}

pub(crate) fn action_for_resolution(
    filter: Expr,
    on_fail: &Resolution,
    description: Option<String>,
    policy: &PolicyIr,
    policy_index: usize,
) -> Result<PolicyResolutionAction, crate::diagnostics::RewriteError> {
    match on_fail {
        Resolution::Retry(_) | Resolution::Notify(_) => Ok(PolicyResolutionAction::Message {
            filter,
            policy_index,
            notify: matches!(on_fail, Resolution::Notify(_)),
        }),
        Resolution::Remove => Ok(PolicyResolutionAction::Filter {
            filter,
            description,
        }),
        Resolution::Kill => Ok(PolicyResolutionAction::TupleUdf {
            filter,
            udf_name: PASSANT_KILL_UDF.to_string(),
            description,
        }),
        Resolution::Udf(name) => Ok(PolicyResolutionAction::TupleUdf {
            filter,
            udf_name: name.clone(),
            description,
        }),
        Resolution::RelationUdf(name) => Ok(PolicyResolutionAction::RelationUdf {
            filter,
            udf_name: name.clone(),
            description,
        }),
        Resolution::Ui => Ok(PolicyResolutionAction::Ui {
            filter,
            spec: UiResolutionSpec {
                constraint: policy.constraint().to_string(),
                description,
                sink: policy.sink().map(str::to_string),
                policy_index,
            },
            policy: policy.clone(),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_policy_resolution_actions(
    store: &PolicyStore,
    catalog: &TableCatalog,
    stats: Option<&RewriteStatsCell>,
    select: &mut Select,
    context: &RewriteContext,
    is_aggregation: bool,
    applicable: Vec<(usize, &PolicyIr, PolicyApplicability)>,
    diagnostics: &mut ScopePlanDiagnostics,
) -> Result<Vec<PolicyResolutionAction>, crate::diagnostics::RewriteError> {
    if is_aggregation
        && applicable
            .iter()
            .any(|(_, policy, _)| policy.resolution() == Resolution::Ui)
    {
        return Err(crate::diagnostics::RewriteError::unsupported_statement(
            "UI resolution for aggregate INSERT ... SELECT is not supported yet",
        ));
    }

    let mut actions = Vec::new();
    for (index, policy, applicability) in applicable {
        if context.defer_policy_for_outer_limit || context.deferred_policy_indices.contains(&index)
        {
            continue;
        }
        if let (Some(plan), Some(site)) = (
            context.insert_output_policy.as_ref(),
            context.insert_rewrite_site.as_ref(),
        ) && should_defer_insert_output_policy(plan, site, index)
        {
            continue;
        }
        let cached_dimension_plan = store
            .compiled(index)
            .and_then(|entry| entry.dimension_join_plan.as_ref());
        let skipped_dimensions = inject_policy_dimensions(
            select,
            policy,
            catalog,
            &mut diagnostics.warnings,
            cached_dimension_plan,
        )?;
        let table_scope = TableScope::from_select(select);
        let constraint_ctx = ConstraintExprCtx {
            store,
            index,
            stats,
        };
        let PolicyIr::Pgn {
            sources,
            constraint,
            on_fail,
            sink_alias,
            source_aliases,
            description,
            dimension_aliases,
            ..
        } = policy;
        let mut expr = if constraint_references_skipped_dimensions(
            constraint,
            &skipped_dimensions,
            dimension_aliases,
        ) {
            bool_literal(false)
        } else if let (Some(plan), Some(crate::rewriter::types::InsertRewriteSite::Body)) = (
            context.insert_output_policy.as_ref(),
            context.insert_rewrite_site.as_ref(),
        ) && plan.policy_indices.contains(&index)
        {
            build_insert_body_policy_filter(
                store,
                catalog,
                index,
                policy,
                applicability,
                context,
                &table_scope,
                plan,
            )?
        } else {
            build_pgn_filter_expr(
                sources,
                constraint,
                sink_alias,
                source_aliases,
                applicability,
                context,
                &table_scope,
                is_aggregation,
                &constraint_ctx,
            )?
        };
        if is_aggregation
            && let Some(guard) =
                unique_column_guard_from_constraint(constraint, sources, &constraint_ctx)
        {
            let guard = if matches!(on_fail, Resolution::Udf(name)
                if name.eq_ignore_ascii_case(PASSANT_REMOVE_OUTPUT))
            {
                // Preserve the scalar policy's implicit UNIQUE check. The
                // bare predicate cannot be projected from a grouped input;
                // every original contributor must pass before a fixed tool
                // payload survives, including contributors whose value is NULL.
                expr = function_call("bool_and", vec![Expr::IsTrue(Box::new(expr))]);
                let aliases = sources.first().and_then(|source| {
                    (sources.len() == 1)
                        .then(|| {
                            table_scope
                                .aliases_by_base
                                .get(&source.to_ascii_lowercase())
                        })
                        .flatten()
                });
                if let Some(aliases) = aliases.filter(|aliases| aliases.len() > 1) {
                    aliases
                        .iter()
                        .map(|alias| {
                            let mut mapped = guard.clone();
                            rewrite_column_qualifiers(
                                &mut mapped,
                                &AliasByBase::single(&sources[0], alias),
                            );
                            mapped
                        })
                        .reduce(and_expr)
                        .expect("multiple source aliases")
                } else {
                    let mut mapped = guard;
                    rewrite_column_qualifiers(&mut mapped, &table_scope.alias_by_base);
                    mapped
                }
            } else {
                guard
            };
            expr = and_expr(guard, expr);
        }
        let mut action = action_for_resolution(expr, on_fail, description.clone(), policy, index)?;
        if let PolicyResolutionAction::Message { policy_index, .. } = &mut action {
            *policy_index = store.original_policy_index(index).unwrap_or(index);
        }
        actions.push(action);
    }
    Ok(actions)
}

/// Build policy filter actions for a scope (shared by Full-Push, Partial-Push, HAVING).
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_policy_filter_actions(
    store: &PolicyStore,
    catalog: &TableCatalog,
    stats: Option<&RewriteStatsCell>,
    select: &mut Select,
    direct_tables: &HashSet<TableKey>,
    sink: Option<&str>,
    context: &RewriteContext,
    is_aggregation: bool,
    exclude_pushdown: &HashSet<usize>,
    exclude_exists: &HashSet<usize>,
) -> Result<(Vec<PolicyResolutionAction>, ScopePlanDiagnostics), crate::diagnostics::RewriteError> {
    let (applicable, mut diagnostics) = resolve_scope_policies(
        store,
        direct_tables,
        sink,
        context.allow_partial_source_visibility,
        exclude_pushdown,
        exclude_exists,
    );
    if applicable.is_empty() {
        return Ok((Vec::new(), diagnostics));
    }
    let actions = build_policy_resolution_actions(
        store,
        catalog,
        stats,
        select,
        context,
        is_aggregation,
        applicable,
        &mut diagnostics,
    )?;
    Ok((actions, diagnostics))
}

pub(crate) fn apply_policy_resolution_actions(
    select: &mut Select,
    actions: &[PolicyResolutionAction],
    is_aggregation: bool,
    context: &RewriteContext,
    store: &PolicyStore,
    catalog: &TableCatalog,
) -> Result<(), crate::diagnostics::RewriteError> {
    let ui_count = actions
        .iter()
        .filter(|action| matches!(action, PolicyResolutionAction::Ui { .. }))
        .count();
    if ui_count > 1 {
        return Err(crate::diagnostics::RewriteError::unsupported_statement(
            "multiple UI resolution policies in one SELECT scope are not supported yet",
        ));
    }

    let kinds = actions
        .iter()
        .map(|action| match action {
            PolicyResolutionAction::Filter { .. } => 0,
            PolicyResolutionAction::TupleUdf { udf_name, .. }
                if udf_name.eq_ignore_ascii_case(PASSANT_KILL_UDF) =>
            {
                1
            }
            PolicyResolutionAction::Message { .. } => 2,
            PolicyResolutionAction::TupleUdf { .. } => 3,
            PolicyResolutionAction::RelationUdf { .. } => 4,
            PolicyResolutionAction::Ui { .. } => 5,
        })
        .collect::<HashSet<_>>();
    let repeated_udf = actions.len() > 1 && (kinds.contains(&3) || kinds.contains(&4));
    // Whole-output removal must evaluate every policy on the same original
    // candidate set, even for a singleton policy. Never sequence its filtering
    // before another policy's aggregate/frame calculation.
    let removes_outputs = actions.iter().any(|action| {
        matches!(action,
        PolicyResolutionAction::TupleUdf { udf_name, .. }
            if udf_name.eq_ignore_ascii_case(PASSANT_REMOVE_OUTPUT))
    });
    if removes_outputs
        || kinds.contains(&2)
        || ((kinds.len() > 1 || repeated_udf) && !kinds.contains(&5))
    {
        let inner = std::mem::replace(select, crate::sql::empty_select());
        *select = crate::rewriter::resolution::wrap_select_with_resolution_stages(
            inner,
            actions,
            &context.resolution_registry,
        )?;
        return Ok(());
    }
    let mut kill_filters = Vec::new();

    for action in actions {
        match action {
            PolicyResolutionAction::Message { .. } => {
                unreachable!("message resolution routed to joint stage")
            }
            PolicyResolutionAction::Filter { filter, .. } => {
                add_filter(select, filter.clone(), is_aggregation)?;
            }
            PolicyResolutionAction::TupleUdf {
                filter, udf_name, ..
            } if udf_name.eq_ignore_ascii_case(PASSANT_KILL_UDF) => {
                kill_filters.push(filter.clone());
            }
            PolicyResolutionAction::TupleUdf {
                filter, udf_name, ..
            } => {
                let inner = std::mem::replace(select, crate::sql::empty_select());
                *select = wrap_select_with_tuple_resolution(inner, filter.clone(), udf_name)?;
            }
            PolicyResolutionAction::RelationUdf { .. } => {}
            PolicyResolutionAction::Ui {
                filter,
                spec,
                policy,
            } => {
                validate_ui_resolution_context(context, spec.sink.as_deref())?;
                let table_scope = TableScope::from_select(select);
                let ui_filter = ui_pass_filter(
                    filter.clone(),
                    select,
                    spec,
                    store,
                    policy,
                    context,
                    &table_scope,
                    catalog,
                )?;
                add_filter(select, ui_filter, is_aggregation)?;
            }
        }
    }
    if let Some(combined) = kill_filters.into_iter().reduce(and_expr) {
        let inner = std::mem::replace(select, crate::sql::empty_select());
        *select = wrap_select_with_tuple_resolution(inner, combined, PASSANT_KILL_UDF)?;
    }
    Ok(())
}

fn validate_ui_resolution_context(
    context: &RewriteContext,
    policy_sink: Option<&str>,
) -> Result<(), crate::diagnostics::RewriteError> {
    match context.ui_mode {
        UiResolutionMode::InsertSelect => {
            let Some(insert_sink) = context.sink.as_deref() else {
                return Err(crate::diagnostics::RewriteError::unsupported_statement(
                    "UI resolution for INSERT ... SELECT requires an insert target",
                ));
            };
            let Some(policy_sink) = policy_sink else {
                return Err(crate::diagnostics::RewriteError::unsupported_statement(
                    "UI resolution for INSERT ... SELECT requires a policy sink",
                ));
            };
            if TableKey::new(insert_sink) != TableKey::new(policy_sink) {
                return Err(crate::diagnostics::RewriteError::unsupported_statement(
                    format!(
                        "UI policy sink {policy_sink} does not match insert target {insert_sink}"
                    ),
                ));
            }
            Ok(())
        }
        UiResolutionMode::SelectResult | UiResolutionMode::Disabled => Ok(()),
        UiResolutionMode::UpdateApprovalOnly | UiResolutionMode::UpdateEditedRows => {
            let Some(update_sink) = context.sink.as_deref() else {
                return Err(crate::diagnostics::RewriteError::unsupported_statement(
                    "UI resolution for UPDATE requires an update target table",
                ));
            };
            if let Some(policy_sink) = policy_sink
                && TableKey::new(update_sink) != TableKey::new(policy_sink)
            {
                return Err(crate::diagnostics::RewriteError::unsupported_statement(
                    format!(
                        "UI policy sink {policy_sink} does not match update target {update_sink}"
                    ),
                ));
            }
            Ok(())
        }
    }
}

pub(crate) fn relation_violation_filters(actions: &[PolicyResolutionAction]) -> Vec<Expr> {
    actions
        .iter()
        .filter_map(|action| match action {
            PolicyResolutionAction::RelationUdf { filter, .. } => Some(filter.clone()),
            _ => None,
        })
        .collect()
}

pub(crate) fn relation_udf_names(actions: &[PolicyResolutionAction]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|action| match action {
            PolicyResolutionAction::RelationUdf { udf_name, .. } => Some(udf_name.clone()),
            _ => None,
        })
        .collect()
}
