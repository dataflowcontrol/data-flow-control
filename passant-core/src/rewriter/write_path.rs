use std::collections::{HashMap, HashSet};

use sqlparser::ast::{
    Assignment, Expr, MergeAction, SetExpr, Statement, TableFactor, TableWithJoins,
};

use crate::source_sets::table_factor_source_tables;

use super::RewriteError;
use super::expr::{filter_table_factor, join_conjuncts};
use super::helpers::{insert_select_mapping, update_output_column_mapping, update_target_name};
use super::insert_output_policy::plan_insert_output_policy;
use super::plan::{
    apply_update_scope_plan, plan_merge_source_filters, plan_policy_filter_actions,
    plan_update_scope, relation_udf_names, relation_violation_filters,
};
use super::resolution::{combine_violation_exprs, wrap_query_with_relation_resolution};
use super::scope::TableScope;
use super::types::{PassantRewriter, RewriteContext, RewriteOptions, UiResolutionMode};

impl PassantRewriter {
    fn rewrite_merge(
        &self,
        _target: &TableFactor,
        source: &mut TableFactor,
        _on: &mut Expr,
        clauses: &mut [sqlparser::ast::MergeClause],
        collect_stats: bool,
    ) -> Result<(), RewriteError> {
        self.rewrite_derived_table_factor(source, &mut RewriteContext::default())?;
        let source_tables = table_factor_source_tables(source);
        let stats = collect_stats.then_some(&self.stats);
        let merge_plan = plan_merge_source_filters(&self.store, stats, &source_tables)?;
        self.statement_summary
            .record_scope(merge_plan.diagnostics.clone());
        if collect_stats {
            self.stats.accumulate_scope_diagnostics(
                merge_plan.diagnostics.candidate_policies,
                merge_plan.diagnostics.applicable_policies,
                0,
            );
        }
        if !merge_plan.filters.is_empty() {
            filter_table_factor(source, join_conjuncts(merge_plan.filters))?;
        }
        for clause in clauses {
            if let MergeAction::Update { assignments } = &mut clause.action {
                for assignment in assignments {
                    self.rewrite_expr_subqueries(
                        &mut assignment.value,
                        &mut RewriteContext::default(),
                    )?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn rewrite_statement(
        &self,
        statement: &mut Statement,
        options: &RewriteOptions,
    ) -> Result<(), RewriteError> {
        let statement_sink = crate::statement_tables::statement_sink_key(statement);
        let statement_sources = match statement {
            Statement::Insert(insert) => {
                insert.source.as_ref().map_or_else(HashSet::new, |source| {
                    crate::statement_tables::statement_table_keys(&Statement::Query(source.clone()))
                })
            }
            _ => crate::statement_tables::statement_table_keys(statement),
        };
        use crate::policy::Resolution;
        let mut has_retry = false;
        let mut has_notify = false;
        for index in self.store.policy_indices() {
            let Some(compiled) = self.store.compiled(index) else {
                continue;
            };
            let resolution = compiled.policy.resolution();
            if matches!(resolution, Resolution::Retry(_) | Resolution::Notify(_))
                && super::policy_expr::compiled_policy_applicability(
                    compiled,
                    &statement_sources,
                    statement_sink.as_ref(),
                    true,
                )
                .is_some()
            {
                has_retry |= matches!(resolution, Resolution::Retry(_));
                has_notify |= matches!(resolution, Resolution::Notify(_));
            }
        }
        if has_notify
            && (self.parse_dialect != crate::sql::SqlDialect::DuckDb
                || !matches!(statement, Statement::Insert(insert) if insert.source.as_ref().is_some_and(|query| matches!(query.body.as_ref(), sqlparser::ast::SetExpr::Select(_)))))
        {
            return Err(RewriteError::unsupported_statement(
                "native NOTIFY requires DuckDB INSERT SELECT",
            ));
        }
        if has_retry && !matches!(statement, Statement::Query(_) | Statement::Insert(_)) {
            return Err(RewriteError::unsupported_statement(
                "native RETRY currently requires SELECT or INSERT SELECT",
            ));
        }
        let collect_stats = options.collect_stats;
        match statement {
            Statement::Query(query) => {
                let ui_mode = if self.has_ui_policies() {
                    UiResolutionMode::SelectResult
                } else {
                    UiResolutionMode::Disabled
                };
                let mut context = RewriteContext {
                    aggregate_registry: self.aggregate_registry.clone(),
                    resolution_registry: self.resolution_registry.clone(),
                    sink: None,
                    sink_expr_by_column: HashMap::new(),
                    ambiguous_output_columns: HashSet::new(),
                    allow_partial_source_visibility: false,
                    defer_policy_for_outer_limit: false,
                    collect_stats,
                    ui_mode,
                    ui_stream_endpoint: options.ui_stream_endpoint.clone(),
                    ..RewriteContext::default()
                };
                self.rewrite_query_with_context(query, &mut context)
            }
            Statement::Insert(insert) => {
                let sink = insert.table_name.to_string();
                if insert.source.is_none() {
                    return Ok(());
                }
                self.expand_insert_columns_from_catalog(insert, &sink);
                let output_mapping = insert_select_mapping(insert)?;
                let insert_output_plan = if let Some(source) = insert.source.as_ref() {
                    plan_insert_output_policy(
                        &self.store,
                        &self.catalog,
                        source,
                        &output_mapping,
                        &self.aggregate_registry,
                        Some(&sink),
                    )?
                } else {
                    None
                };
                let mut context = RewriteContext {
                    aggregate_registry: self.aggregate_registry.clone(),
                    resolution_registry: self.resolution_registry.clone(),
                    sink: Some(sink.clone()),
                    sink_output_columns: insert.columns.clone(),
                    sink_expr_by_column: output_mapping.expr_by_column,
                    ambiguous_output_columns: output_mapping.ambiguous_columns,
                    allow_partial_source_visibility: false,
                    defer_policy_for_outer_limit: false,
                    collect_stats,
                    ui_mode: UiResolutionMode::InsertSelect,
                    ui_stream_endpoint: options.ui_stream_endpoint.clone(),
                    insert_output_policy: insert_output_plan,
                    ..RewriteContext::default()
                };
                if let Some(source) = insert.source.as_mut() {
                    self.rewrite_query_with_context(source, &mut context)?;
                    self.apply_insert_relation_resolution(source, &context)?;
                }
                Ok(())
            }
            Statement::Update {
                table,
                assignments,
                from,
                selection,
                ..
            } => self.rewrite_update(table, assignments, from.as_ref(), selection, options),
            Statement::Merge {
                table,
                source,
                on,
                clauses,
                ..
            } => self.rewrite_merge(table, source, on, clauses, collect_stats),
            _ => Ok(()),
        }
    }

    fn apply_insert_relation_resolution(
        &self,
        query: &mut sqlparser::ast::Query,
        context: &RewriteContext,
    ) -> Result<(), RewriteError> {
        self.apply_query_relation_resolution(query, context)
    }

    pub(crate) fn apply_query_relation_resolution(
        &self,
        query: &mut sqlparser::ast::Query,
        context: &RewriteContext,
    ) -> Result<(), RewriteError> {
        let SetExpr::Select(select) = query.body.as_ref() else {
            return Ok(());
        };
        if super::resolution::is_joint_resolution_wrapped_select(select) {
            return Ok(());
        }
        let mut plan_select = select.as_ref().clone();
        let table_scope = TableScope::from_select(&plan_select);
        let is_aggregation =
            super::projection::select_is_aggregation(&plan_select, &context.aggregate_registry);
        let stats = context.collect_stats.then_some(&self.stats);
        let (actions, _) = plan_policy_filter_actions(
            &self.store,
            &self.catalog,
            stats,
            &mut plan_select,
            &table_scope.direct_base_tables,
            context.sink.as_deref(),
            context,
            is_aggregation,
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        )?;
        let violation_filters = relation_violation_filters(&actions);
        if violation_filters.is_empty() {
            return Ok(());
        }
        let udf_names = relation_udf_names(&actions);
        if udf_names.len() != 1 {
            return Err(RewriteError::unsupported_statement(
                "multiple relation UDF resolutions in one scope are not supported",
            ));
        }
        let violation = combine_violation_exprs(violation_filters);
        let inner = query.clone();
        *query = wrap_query_with_relation_resolution(inner, violation, &udf_names[0])?;
        Ok(())
    }

    fn expand_insert_columns_from_catalog(&self, insert: &mut sqlparser::ast::Insert, sink: &str) {
        if !insert.columns.is_empty() {
            return;
        }
        let Some(source) = insert.source.as_ref() else {
            return;
        };
        if !matches!(source.body.as_ref(), SetExpr::Select(_)) {
            return;
        }
        let Some(catalog_columns) = self.catalog.columns(sink) else {
            return;
        };
        insert.columns = catalog_columns
            .iter()
            .map(|column| sqlparser::ast::Ident::new(column.as_str()))
            .collect();
    }

    fn rewrite_update(
        &self,
        table: &TableWithJoins,
        assignments: &mut [Assignment],
        from: Option<&TableWithJoins>,
        selection: &mut Option<Expr>,
        options: &RewriteOptions,
    ) -> Result<(), RewriteError> {
        let collect_stats = options.collect_stats;
        let sink = update_target_name(table);
        let mut table_scope = TableScope::default();
        table_scope.add_table_with_joins(table);
        if let Some(from) = from {
            table_scope.add_table_with_joins(from);
        }
        let output_mapping = update_output_column_mapping(table, assignments, &self.catalog)?;
        let ui_mode = if self.has_ui_policies() {
            match options.ui_update_mode {
                crate::rewriter::types::UiUpdateMode::EditedRows => {
                    UiResolutionMode::UpdateEditedRows
                }
                crate::rewriter::types::UiUpdateMode::ApprovalOnly => {
                    UiResolutionMode::UpdateApprovalOnly
                }
            }
        } else {
            UiResolutionMode::Disabled
        };
        let context = RewriteContext {
            resolution_registry: self.resolution_registry.clone(),
            sink: sink.clone(),
            sink_expr_by_column: output_mapping.expr_by_column,
            ambiguous_output_columns: output_mapping.ambiguous_columns,
            allow_partial_source_visibility: false,
            defer_policy_for_outer_limit: false,
            collect_stats,
            ui_mode,
            ui_stream_endpoint: options.ui_stream_endpoint.clone(),
            ..RewriteContext::default()
        };
        let stats = context.collect_stats.then_some(&self.stats);
        let update_plan = plan_update_scope(
            &self.store,
            &self.catalog,
            stats,
            &table_scope,
            sink.as_deref(),
            &context,
        )?;
        self.statement_summary
            .record_scope(update_plan.diagnostics.clone());
        if context.collect_stats {
            self.stats.accumulate_scope_diagnostics(
                update_plan.diagnostics.candidate_policies,
                update_plan.diagnostics.applicable_policies,
                update_plan.diagnostics.dominated_policies,
            );
        }
        let target_table = sink.clone().unwrap_or_default();
        apply_update_scope_plan(
            &update_plan,
            assignments,
            selection,
            &context,
            &self.store,
            &table_scope,
            &self.catalog,
            &target_table,
            &self.ui_followup,
        )?;
        Ok(())
    }
}
