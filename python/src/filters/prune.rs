//! Only exclude a stripe when every alternative has an impossible condition.

use std::cmp::Ordering;

use protium::{LogicalType, MinMaxValue, Result, filter_might_contain_mmv};

use super::{Filters, Op, Predicate};
use crate::Reader;

impl Filters {
    pub(crate) fn candidates(&self, reader: &mut Reader, stripe: usize) -> Result<Vec<usize>> {
        let mut candidates = Vec::new();
        'groups: for (i, group) in self.0.iter().enumerate() {
            for condition in group {
                if !condition.might_match(reader, stripe)? {
                    continue 'groups;
                }
            }
            candidates.push(i);
        }
        Ok(candidates)
    }
}

impl Predicate {
    fn might_match(&self, reader: &mut Reader, stripe: usize) -> Result<bool> {
        let metadata = reader.metadata();
        let spec = &metadata.schema().columns[self.column];
        let rows = metadata.stripe_row_counts()[stripe];
        let stats = reader.stripe_column_stats(stripe, &spec.name)?;
        if let LogicalType::Nullable { inner } = &spec.logical_type {
            let nulls = stats.first().and_then(|leaf| leaf.null_count);
            if self.op == Op::IsNull {
                // A present row may refer to a null dictionary entry or union variant.
                // Only the decoded array knows all the nulls in these cases.
                return Ok(nulls != Some(0)
                    || matches!(
                        **inner,
                        LogicalType::Nullable { .. }
                            | LogicalType::Dictionary { .. }
                            | LogicalType::Union { .. }
                    ));
            }
            if nulls == Some(rows) {
                return Ok(false);
            }
        }
        let Some(keys) = &self.keys else {
            return Ok(true);
        };

        // Only scalar comparisons have keys. Structural leaves have no bounds.
        let lower = stats.iter().find_map(|s| s.lower_bound());
        let upper = stats.iter().find_map(|s| s.upper_bound());
        let possible = |key: &MinMaxValue| {
            let lo = lower.map(|v| compare(v, key));
            let hi = upper.map(|v| compare(v, key));
            match self.op {
                Op::Eq | Op::In => lo != Some(Ordering::Greater) && hi != Some(Ordering::Less),
                Op::Ne => lo != Some(Ordering::Equal) || hi != Some(Ordering::Equal),
                Op::Lt => lo.is_none_or(|o| o.is_lt()),
                Op::Le => lo != Some(Ordering::Greater),
                Op::Gt => hi.is_none_or(|o| o.is_gt()),
                Op::Ge => hi != Some(Ordering::Less),
                _ => true,
            }
        };
        if !matches!(self.op, Op::Eq | Op::In) {
            return Ok(keys.first().is_none_or(possible));
        }
        if !keys.iter().any(possible) {
            return Ok(false);
        }

        // Load a Bloom filter only for a remaining equality candidate. A hit
        // still needs an exact comparison on the decoded values.
        let filters = reader.stripe_column_filter(stripe, &spec.name)?;
        Ok(filters.iter().flatten().all(|filter| {
            keys.iter()
                .any(|key| possible(key) && filter_might_contain_mmv(filter, key))
        }))
    }
}

fn compare(value: &MinMaxValue, key: &MinMaxValue) -> Ordering {
    // The total order in file statistics distinguishes -0.0 from 0.0.
    if value == key {
        Ordering::Equal
    } else {
        value.total_cmp(key)
    }
}
