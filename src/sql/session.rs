//! A session without those errors of DataFusion 56 that can be avoided.
//!
//! `tests/sql/session.rs` has queries for each of them. It fails as soon as DataFusion answers them
//! right, so that the code for this error can go.

use std::sync::Arc;

use ::datafusion::common::config::ConfigOptions;
use ::datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use ::datafusion::common::{Dependency, NullEquality};
use ::datafusion::error::Result as DfResult;
use ::datafusion::execution::SessionStateBuilder;
use ::datafusion::logical_expr::{Aggregate, Distinct, Expr, JoinType, LogicalPlan};
use ::datafusion::optimizer::{ApplyOrder, Optimizer, OptimizerConfig, OptimizerRule};
use ::datafusion::physical_optimizer::PhysicalOptimizerRule;
use ::datafusion::physical_optimizer::optimizer::{
    ConfigOnlyContext, PhysicalOptimizer, PhysicalOptimizerContext,
};
use ::datafusion::physical_plan::ExecutionPlan;
use ::datafusion::prelude::{SessionConfig, SessionContext};

/// A session with this configuration in which DataFusion 56 gives fewer wrong answers. It avoids
/// these errors:
///
/// - If the result of a `GROUP BY` is joined and grouped again, a later `ORDER BY` ignores columns,
///   `DISTINCT` does nothing, and joins lose rows. See
///   <https://github.com/apache/datafusion/issues/27112>.
/// - Nulls match in `a = b` if the query also has a join with `IS NOT DISTINCT FROM`. See
///   <https://github.com/apache/datafusion/issues/25704> and
///   <https://github.com/apache/datafusion/issues/27215>.
/// - A condition without columns, such as `0 < (SELECT count(*) FROM t)`, does not remove the row
///   of an aggregate without `GROUP BY`. See
///   <https://github.com/apache/datafusion/issues/26545>.
/// - Window functions with `ROWS` do not count all rows if the query has a `LIMIT`. See
///   <https://github.com/apache/datafusion/issues/27457>.
/// - `GROUP BY` with `ORDER BY` and `LIMIT` returns the wrong groups if a number is `NaN`.
/// - The sum of a constant column after a join is the one from before the join. See
///   <https://github.com/apache/datafusion/pull/28730>.
///
/// For this it turns off the options `optimizer.enable_window_limits` and
/// `optimizer.enable_topk_aggregation`, and changes the rules of the optimizer. Rules that you add
/// to the session are not changed.
pub fn session_context(mut config: SessionConfig) -> SessionContext {
    let optimizer = &mut config.options_mut().optimizer;
    optimizer.enable_window_limits = false;
    optimizer.enable_topk_aggregation = false;
    let state = SessionStateBuilder::new()
        .with_config(config)
        .with_default_features()
        .with_optimizer_rules(logical_rules())
        .with_physical_optimizer_rules(physical_rules())
        .build();
    SessionContext::new_with_state(state)
}

fn logical_rules() -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    let mut rules = Optimizer::new().rules;
    for rule in &mut rules {
        let is_wrong_for = match rule.name() {
            "eliminate_cross_join" => has_inner_join_with_equal_nulls,
            "eliminate_duplicated_expr" => is_sort,
            "eliminate_join" => has_doubtful_key,
            "extract_equijoin_predicate" => is_join_with_equal_nulls,
            "push_down_filter" => is_condition_on_total,
            "replace_distinct_aggregate" => {
                *rule = Arc::new(ReplaceDistinct(Arc::clone(rule)));
                continue;
            }
            _ => continue,
        };
        *rule = Arc::new(Except {
            rule: Arc::clone(rule),
            is_wrong_for,
        });
    }
    rules
}

/// A rule that is not applied to the parts of a plan for which it is wrong.
#[derive(Debug)]
struct Except {
    rule: Arc<dyn OptimizerRule + Send + Sync>,
    is_wrong_for: fn(&LogicalPlan) -> DfResult<bool>,
}

impl OptimizerRule for Except {
    fn name(&self) -> &str {
        self.rule.name()
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        self.rule.apply_order()
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> DfResult<Transformed<LogicalPlan>> {
        if (self.is_wrong_for)(&plan)? {
            return Ok(Transformed::no(plan));
        }
        self.rule.rewrite(plan, config)
    }
}

/// Replaces `DISTINCT` by `GROUP BY` even if DataFusion takes the rows for different ones already.
#[derive(Debug)]
struct ReplaceDistinct(Arc<dyn OptimizerRule + Send + Sync>);

impl OptimizerRule for ReplaceDistinct {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        self.0.apply_order()
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> DfResult<Transformed<LogicalPlan>> {
        match plan {
            LogicalPlan::Distinct(Distinct::All(input)) if has_doubtful_key(&input)? => {
                let columns = input.schema().columns().into_iter().map(Expr::Column);
                let groups = Aggregate::try_new(input, columns.collect(), Vec::new())?;
                Ok(Transformed::yes(LogicalPlan::Aggregate(groups)))
            }
            plan => self.0.rewrite(plan, config),
        }
    }
}

/// Whether DataFusion takes some of the columns of a `GROUP BY` for unique.
///
/// It does so if one of them was unique before a join, although the other ones can have several
/// values for it now.
fn has_doubtful_key(plan: &LogicalPlan) -> DfResult<bool> {
    any_part(plan, |part| {
        let LogicalPlan::Aggregate(aggregate) = part else {
            return false;
        };
        let keys = aggregate.schema.functional_dependencies();
        keys.iter().any(|key| {
            key.mode == Dependency::Single && key.source_indices.len() < aggregate.group_expr.len()
        })
    })
}

/// The rule leaves out the columns after one that DataFusion takes for unique.
fn is_sort(plan: &LogicalPlan) -> DfResult<bool> {
    Ok(matches!(plan, LogicalPlan::Sort(_)))
}

/// Such a join has the keys of `IS NOT DISTINCT FROM`. The rule would add those of `=` to them.
fn is_join_with_equal_nulls(plan: &LogicalPlan) -> DfResult<bool> {
    Ok(
        matches!(plan, LogicalPlan::Join(join) if join.null_equality == NullEquality::NullEqualsNull),
    )
}

/// The rule compares nulls in all joins of a query as in the last one.
fn has_inner_join_with_equal_nulls(plan: &LogicalPlan) -> DfResult<bool> {
    any_part(plan, |part| {
        matches!(part, LogicalPlan::Join(join)
            if join.join_type == JoinType::Inner
                && join.null_equality == NullEquality::NullEqualsNull)
    })
}

fn any_part(plan: &LogicalPlan, is_it: impl Fn(&LogicalPlan) -> bool) -> DfResult<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|part| {
        found = is_it(part);
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// An aggregate without `GROUP BY`, or with a total from `ROLLUP`, has a row for no input too. So
/// the rule must not apply a condition on its result to its input.
fn is_condition_on_total(plan: &LogicalPlan) -> DfResult<bool> {
    let LogicalPlan::Filter(filter) = plan else {
        return Ok(false);
    };
    let mut input = &filter.input;
    while let LogicalPlan::Filter(filter) = input.as_ref() {
        input = &filter.input;
    }
    Ok(matches!(
        input.as_ref(),
        LogicalPlan::Aggregate(aggregate)
            if matches!(aggregate.group_expr[..], [] | [Expr::GroupingSet(_)])
    ))
}

fn physical_rules() -> Vec<Arc<dyn PhysicalOptimizerRule + Send + Sync>> {
    let mut rules = PhysicalOptimizer::new().rules;
    for rule in &mut rules {
        if rule.name() == "aggregate_statistics" {
            *rule = Arc::new(NotAboveJoins(Arc::clone(rule)));
        }
    }
    rules
}

/// Applies a rule to the parts of a plan that have no join in them.
#[derive(Debug)]
struct NotAboveJoins(Arc<dyn PhysicalOptimizerRule + Send + Sync>);

impl PhysicalOptimizerRule for NotAboveJoins {
    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        config: &ConfigOptions,
    ) -> DfResult<Arc<dyn ExecutionPlan>> {
        self.optimize_with_context(plan, &ConfigOnlyContext::new(config))
    }

    fn optimize_with_context(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        context: &dyn PhysicalOptimizerContext,
    ) -> DfResult<Arc<dyn ExecutionPlan>> {
        if !plan.exists(|part| Ok(part.name().ends_with("JoinExec")))? {
            return self.0.optimize_with_context(plan, context);
        }
        let plan = plan.map_children(|child| {
            let child = self.optimize_with_context(child, context)?;
            Ok(Transformed::yes(child))
        })?;
        Ok(plan.data)
    }

    fn name(&self) -> &str {
        self.0.name()
    }

    fn schema_check(&self) -> bool {
        self.0.schema_check()
    }
}
