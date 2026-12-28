//! Compile Python conditions once. Keep the same groups for pruning and row checks.

mod literals;
mod prune;

use arrow::array::Array;
use arrow::buffer::BooleanBuffer;
use arrow::datatypes::DataType;
use protium::{MinMaxValue, Schema};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyList, PyTuple};

use crate::reader::decoded_schema;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    NotIn,
    IsNull,
    IsValid,
}

type Test = Box<dyn Fn(&dyn Array) -> protium::Result<BooleanBuffer> + Send + Sync>;

pub(crate) struct Predicate {
    pub(crate) column: usize,
    pub(crate) data_type: DataType,
    op: Op,
    // A literal may be valid for a comparison but not fit the index's narrower type.
    keys: Option<Vec<MinMaxValue>>,
    test: Test,
}

impl Predicate {
    pub(crate) fn evaluate(&self, array: &dyn Array) -> protium::Result<BooleanBuffer> {
        (self.test)(array)
    }
}

/// Each inner list is a conjunction. A row is returned once if any group matches.
#[derive(Default)]
pub(crate) struct Filters(Vec<Vec<Predicate>>);

impl Filters {
    pub(crate) fn parse(filters: Option<&Bound<'_, PyAny>>, schema: &Schema) -> PyResult<Self> {
        let Some(filters) = filters else {
            return Ok(Self::default());
        };
        let groups = nonempty_list(filters)?;
        if groups.get_item(0)?.is_instance_of::<PyTuple>() {
            return Ok(Self(vec![conjunction(groups, schema)?]));
        }
        let groups = groups
            .iter()
            .map(|group| conjunction(nonempty_list(&group)?, schema));
        Ok(Self(groups.collect::<PyResult<_>>()?))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn group(&self, index: usize) -> &[Predicate] {
        &self.0[index]
    }
}

fn nonempty_list<'py, 'a>(value: &'a Bound<'py, PyAny>) -> PyResult<&'a Bound<'py, PyList>> {
    value
        .cast::<PyList>()
        .ok()
        .filter(|list| !list.is_empty())
        .ok_or_else(|| {
            PyValueError::new_err("filters must be a nonempty list of tuples or lists of tuples")
        })
}

fn conjunction(list: &Bound<'_, PyList>, schema: &Schema) -> PyResult<Vec<Predicate>> {
    list.iter()
        .map(|item| {
            let tuple = item.cast::<PyTuple>().map_err(|_| {
                PyValueError::new_err("each filter must be a (column, operator, value) tuple")
            })?;
            let name = tuple
                .get_item(0)
                .and_then(|v| v.extract::<String>())
                .map_err(|_| PyValueError::new_err("a filter needs a column name"))?;
            let column = schema.column_index(&name).ok_or_else(|| {
                PyValueError::new_err(format!("filter column {name:?} not found"))
            })?;
            condition(tuple, schema, column).map_err(|error| {
                PyValueError::new_err(format!("invalid filter for column {name:?}: {error}"))
            })
        })
        .collect()
}

fn condition(tuple: &Bound<'_, PyTuple>, schema: &Schema, column: usize) -> PyResult<Predicate> {
    let op = match tuple.get_item(1)?.extract::<String>()?.as_str() {
        "==" => Op::Eq,
        "!=" => Op::Ne,
        "<" => Op::Lt,
        "<=" => Op::Le,
        ">" => Op::Gt,
        ">=" => Op::Ge,
        "in" => Op::In,
        "not in" => Op::NotIn,
        "is null" => Op::IsNull,
        "is not null" => Op::IsValid,
        other => return Err(PyValueError::new_err(format!("unknown operator {other:?}"))),
    };
    let spec = Schema::new(vec![schema.columns[column].clone()]);
    let data_type = decoded_schema(&spec)?.field(0).data_type().clone();
    let (keys, test): (_, Test) = if matches!(op, Op::IsNull | Op::IsValid) {
        if tuple.len() != 2 && !(tuple.len() == 3 && tuple.get_item(2)?.is_none()) {
            return Err(PyValueError::new_err("a null test takes no value or None"));
        }
        (
            None,
            Box::new(move |array| {
                let nulls = array.logical_nulls();
                Ok(BooleanBuffer::collect_bool(array.len(), |i| {
                    nulls.as_ref().is_some_and(|n| n.is_null(i)) == (op == Op::IsNull)
                }))
            }),
        )
    } else {
        if tuple.len() != 3 {
            return Err(PyValueError::new_err("expected one value"));
        }
        let value = tuple.get_item(2)?;
        let values = if matches!(op, Op::In | Op::NotIn) {
            if !value.is_instance_of::<PyList>() && !value.is_instance_of::<PyTuple>() {
                return Err(PyValueError::new_err("membership needs a list or tuple"));
            }
            value.try_iter()?.collect::<PyResult<Vec<_>>>()?
        } else {
            vec![value]
        };
        if values.iter().any(|v| v.is_none()) {
            return Err(PyValueError::new_err(
                "use 'is null' or 'is not null' for None",
            ));
        }
        literals::compile(
            tuple.py(),
            &data_type,
            &schema.columns[column].logical_type,
            op,
            &values,
        )?
    };
    Ok(Predicate {
        column,
        data_type,
        op,
        keys,
        test,
    })
}
