//! Sorts that are missing above a projection.
//!
//! Rows in the order of a unique column `n` are in the order of `n, k` too, so DataFusion leaves out
//! this sort. It knows the unique columns by their places. DataFusion 56 does not change the places
//! if a projection moves the columns: in `SELECT count(*) AS n, k FROM t GROUP BY k` it takes `n`
//! for unique instead of `k`. The development version has a correction.

use std::fmt;
use std::sync::Arc;

use ::datafusion::common::config::ConfigOptions;
use ::datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use ::datafusion::common::{Constraint, Constraints, Statistics};
use ::datafusion::error::Result as DfResult;
use ::datafusion::execution::TaskContext;
use ::datafusion::physical_expr::PhysicalExpr;
use ::datafusion::physical_expr::expressions::Column;
use ::datafusion::physical_optimizer::PhysicalOptimizerRule;
use ::datafusion::physical_optimizer::output_requirements::OutputRequirementExec;
use ::datafusion::physical_plan::aggregates::AggregateExec;
use ::datafusion::physical_plan::filter_pushdown::{
    ChildPushdownResult, FilterDescription, FilterPushdownPhase, FilterPushdownPropagation,
};
use ::datafusion::physical_plan::projection::ProjectionExec;
use ::datafusion::physical_plan::sorts::sort::SortExec;
use ::datafusion::physical_plan::statistics::{ChildStats, StatisticsArgs};
use ::datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, ExecutionPlanProperties, PlanProperties,
    SendableRecordBatchStream,
};

/// Hides the unique columns from the parts of a plan that mix them up.
#[derive(Debug)]
pub(super) struct HideMovedKeys;

impl PhysicalOptimizerRule for HideMovedKeys {
    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _: &ConfigOptions,
    ) -> DfResult<Arc<dyn ExecutionPlan>> {
        let mut count = 0;
        plan.apply(|part| {
            count += lengths_of_orders(part).len();
            Ok(TreeNodeRecursion::Continue)
        })?;
        // A sort is left out only if the rows are in another order already.
        if count < 2 {
            return Ok(plan);
        }
        Ok(hide_moved_keys(plan, false)?.data)
    }

    fn name(&self) -> &str {
        "hide_moved_keys"
    }

    fn schema_check(&self) -> bool {
        true
    }
}

/// `is_sorted` tells whether a part above needs an order of several columns.
fn hide_moved_keys(
    plan: Arc<dyn ExecutionPlan>,
    is_sorted: bool,
) -> DfResult<Transformed<Arc<dyn ExecutionPlan>>> {
    let is_sorted = is_sorted || lengths_of_orders(&plan).iter().any(|length| *length > 1);
    let plan = plan.map_children(|input| hide_moved_keys(input, is_sorted))?;
    if !is_sorted || !mixes_up_keys(&plan.data) {
        return Ok(plan);
    }
    let hide = |input| Ok(Transformed::yes(Arc::new(WithoutKeys::new(input)) as _));
    plan.data.map_children(hide)
}

/// The number of columns of each order that this part of a plan makes or needs.
fn lengths_of_orders(part: &Arc<dyn ExecutionPlan>) -> Vec<usize> {
    let mut lengths = Vec::new();
    let is_unordered = |input: &&Arc<dyn ExecutionPlan>| input.output_ordering().is_none();
    if let Some(sort) = part.downcast_ref::<SortExec>() {
        lengths.push(sort.expr().len());
    } else if part.children().iter().all(is_unordered) {
        // Files and window functions can have an order of their own.
        lengths.extend(part.output_ordering().map(|order| order.len()));
    }
    if let Some(aggregate) = part.downcast_ref::<AggregateExec>() {
        let functions = aggregate.aggr_expr().iter();
        let orders = functions.map(|function| function.order_bys().len());
        lengths.extend(orders.filter(|length| *length > 0));
    }
    // This part only repeats the last sort of the query.
    if !part.is::<OutputRequirementExec>() {
        let needed = part.required_input_ordering().into_iter().flatten();
        lengths.extend(needed.map(|order| order.first().len()));
    }
    lengths
}

/// Whether a projection or a `GROUP BY` has a unique column that is another one in its input.
fn mixes_up_keys(plan: &Arc<dyn ExecutionPlan>) -> bool {
    let (columns, groups): (Vec<&Arc<dyn PhysicalExpr>>, _) =
        if let Some(projection) = plan.downcast_ref::<ProjectionExec>() {
            let columns = projection.expr().iter().map(|column| &column.expr);
            (columns.collect(), None)
        } else if let Some(aggregate) = plan.downcast_ref::<AggregateExec>() {
            let groups = aggregate.group_expr().expr();
            let columns = groups.iter().map(|(column, _)| column);
            (columns.collect(), Some(groups.len()))
        } else {
            return false;
        };
    let is_from = |place: &usize, column: usize| {
        let source = columns
            .get(*place)
            .and_then(|it| it.downcast_ref::<Column>());
        source.is_some_and(|source| source.index() == column)
    };
    let input = plan.children().into_iter().next();
    let input_keys = input.map(|input| input.equivalence_properties().constraints());
    let is_right = |key: &[usize]| {
        // The groups are different ones, so all their columns together are unique.
        groups == Some(key.len())
            || input_keys
                .into_iter()
                .flat_map(|keys| keys.iter())
                .any(|input_key| {
                    let mut input_columns = places(input_key).iter();
                    input_columns.all(|column| key.iter().any(|place| is_from(place, *column)))
                })
    };
    let keys = plan.equivalence_properties().constraints();
    keys.iter().any(|key| !is_right(places(key)))
}

fn places(key: &Constraint) -> &[usize] {
    match key {
        Constraint::PrimaryKey(places) | Constraint::Unique(places) => places,
    }
}

/// Has the rows of its input, and no unique columns.
#[derive(Debug)]
struct WithoutKeys {
    input: Arc<dyn ExecutionPlan>,
    properties: Arc<PlanProperties>,
}

impl WithoutKeys {
    fn new(input: Arc<dyn ExecutionPlan>) -> Self {
        let properties = input.properties().as_ref().clone();
        let properties = Arc::new(properties.with_constraints(Constraints::default()));
        Self { input, properties }
    }
}

impl DisplayAs for WithoutKeys {
    fn fmt_as(&self, _: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl ExecutionPlan for WithoutKeys {
    fn name(&self) -> &str {
        "WithoutKeys"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    fn maintains_input_order(&self) -> Vec<bool> {
        vec![true]
    }

    fn benefits_from_input_partitioning(&self) -> Vec<bool> {
        vec![false]
    }

    fn apply_expressions(
        &self,
        _: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DfResult<TreeNodeRecursion>,
    ) -> DfResult<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn child_stats_requests(&self, partition: Option<usize>) -> Vec<ChildStats> {
        vec![ChildStats::At(partition)]
    }

    fn statistics_from_inputs(
        &self,
        inputs: &[Arc<Statistics>],
        _: &StatisticsArgs,
    ) -> DfResult<Arc<Statistics>> {
        let input = inputs.first().cloned();
        Ok(input.unwrap_or_else(|| Arc::new(Statistics::new_unknown(&self.schema()))))
    }

    fn gather_filters_for_pushdown(
        &self,
        _: FilterPushdownPhase,
        filters: Vec<Arc<dyn PhysicalExpr>>,
        _: &ConfigOptions,
    ) -> DfResult<FilterDescription> {
        FilterDescription::from_children(filters, &self.children())
    }

    fn handle_child_pushdown_result(
        &self,
        _: FilterPushdownPhase,
        result: ChildPushdownResult,
        _: &ConfigOptions,
    ) -> DfResult<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        Ok(FilterPushdownPropagation::if_all(result))
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DfResult<Arc<dyn ExecutionPlan>> {
        let input = children.into_iter().next();
        Ok(input.map_or(self, |input| Arc::new(Self::new(input))))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DfResult<SendableRecordBatchStream> {
        self.input.execute(partition, context)
    }
}
