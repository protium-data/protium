//! Match decoded Arrow values without calling Python for each row.

use std::borrow::Borrow;
use std::cmp::Ordering;

use arrow::array::*;
use arrow::buffer::BooleanBuffer;
use arrow::datatypes::{DataType, TimeUnit};
use arrow::pyarrow::{FromPyArrow, ToPyArrow};
use protium::{I256, LogicalType, MinMaxValue as Key, ProtiumError, f16};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyList};

use super::{Op, Test};

// Numeric comparisons use IEEE equality, including for the two zeroes.
// In particular an unordered comparison never satisfies an ordering test.
fn matches<T: PartialOrd + ?Sized>(op: Op, item: &T, values: &[impl Borrow<T>]) -> bool {
    if matches!(op, Op::In | Op::NotIn) {
        let found = item.partial_cmp(item).is_some()
            && values
                .binary_search_by(|v| v.borrow().partial_cmp(item).unwrap_or(Ordering::Less))
                .is_ok();
        return found == (op == Op::In);
    }
    let value = values[0].borrow();
    match op {
        Op::Eq => item == value,
        Op::Ne => item != value,
        Op::Lt => item < value,
        Op::Le => item <= value,
        Op::Gt => item > value,
        Op::Ge => item >= value,
        _ => false,
    }
}

fn prepare<T: PartialOrd>(op: Op, values: &mut Vec<T>) {
    if matches!(op, Op::In | Op::NotIn) {
        // NaN equals no member, and cannot participate in a binary search.
        values.retain(|v| v.partial_cmp(v).is_some());
        values.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        values.dedup();
    }
}

fn typed<A: Array + 'static>(array: &dyn Array) -> protium::Result<&A> {
    array.as_any().downcast_ref().ok_or_else(|| {
        ProtiumError::Format(format!("unexpected filter type {}", array.data_type()))
    })
}

type Compiled = (Option<Vec<Key>>, Test);

fn exact_float(value: &Bound<'_, PyAny>) -> PyResult<f64> {
    let number = value.extract::<f64>()?;
    // NumPy may round an integer to f64 on both sides of an equality check.
    // Python's int compares with a float without losing the low bits.
    let exact = if value.hasattr("__index__")? {
        value.call_method0("__index__")?.eq(number)?
    } else {
        number.is_nan() || value.eq(number)?
    };
    if !exact {
        return Err(PyValueError::new_err(
            "value cannot be represented as a float",
        ));
    }
    Ok(number)
}

// PyArrow converts literals to the unit of the field. Keep that unit and the
// time zone from the file when comparing them with a stripe's bounds.
fn temporal_key(ty: &LogicalType, value: i64) -> Option<Key> {
    match ty {
        LogicalType::Nullable { inner } | LogicalType::Dictionary { inner } => {
            temporal_key(inner, value)
        }
        LogicalType::Date { unit } => Some(Key::Date { value, unit: *unit }),
        LogicalType::Datetime { unit, timezone } => Some(Key::Datetime {
            value,
            unit: *unit,
            timezone: timezone.clone(),
        }),
        LogicalType::Duration { unit } => Some(Key::Duration { value, unit: *unit }),
        LogicalType::Time { unit } => Some(Key::Time { value, unit: *unit }),
        _ => None,
    }
}

pub(super) fn compile(
    py: Python<'_>,
    ty: &DataType,
    logical: &LogicalType,
    op: Op,
    input: &[Bound<'_, PyAny>],
) -> PyResult<Compiled> {
    if *ty != DataType::Boolean && input.iter().any(|v| v.is_instance_of::<PyBool>()) {
        return Err(PyValueError::new_err("expected a non-boolean value"));
    }
    // The column type is fixed before the first stripe. Keep literals in that type
    // and borrow string and binary values directly from the decoded buffers.
    macro_rules! compile_test {
        ($array:ty, $values:expr, $key:expr, |$v:ident| $item:expr) => {{
            let mut values = $values;
            prepare(op, &mut values);
            let keys = values.iter().map($key).collect::<Option<Vec<Key>>>();
            let test: Test = Box::new(move |array| {
                let array = typed::<$array>(array)?;
                Ok(BooleanBuffer::collect_bool(array.len(), |i| {
                    if array.is_null(i) {
                        return false;
                    }
                    let $v = array.value(i);
                    matches(op, $item, &values)
                }))
            });
            Ok((keys, test))
        }};
    }
    macro_rules! number {
        ($array:ty, $native:ty, $key:ident) => {{
            let values = input
                .iter()
                .map(|v| v.extract::<$native>())
                .collect::<PyResult<Vec<_>>>()?;
            compile_test!($array, values, |n| Some(Key::$key(*n)), |v| &v)
        }};
    }
    macro_rules! semantic {
        ($array:ty) => {
            semantic!($array, |&value| temporal_key(logical, i64::from(value)))
        };
        ($array:ty, $key:expr) => {{
            let array = semantic_values(py, ty, input)?;
            let array = typed::<$array>(&array).map_err(crate::protium_err)?;
            compile_test!($array, array.values().to_vec(), $key, |v| &v)
        }};
    }
    match ty {
        DataType::Int8 => number!(Int8Array, i8, I8),
        DataType::Int16 => number!(Int16Array, i16, I16),
        DataType::Int32 => number!(Int32Array, i32, I32),
        DataType::Int64 => number!(Int64Array, i64, I64),
        DataType::UInt8 => number!(UInt8Array, u8, U8),
        DataType::UInt16 => number!(UInt16Array, u16, U16),
        DataType::UInt32 => number!(UInt32Array, u32, U32),
        DataType::UInt64 => number!(UInt64Array, u64, U64),
        DataType::Boolean => number!(BooleanArray, bool, Bool),
        DataType::Utf8 => {
            let values = input
                .iter()
                .map(|v| v.extract::<String>())
                .collect::<PyResult<Vec<_>>>()?;
            compile_test!(StringArray, values, |s| Some(Key::Utf8(s.clone())), |v| v)
        }
        DataType::Binary | DataType::FixedSizeBinary(16) => {
            let values = input
                .iter()
                .map(|v| Ok(v.extract::<&[u8]>()?.to_vec()))
                .collect::<PyResult<Vec<_>>>()?;
            if *ty == DataType::Binary {
                compile_test!(BinaryArray, values, |s| Some(Key::Binary(s.clone())), |v| v)
            } else {
                if values.iter().any(|v| v.len() != 16) {
                    return Err(PyValueError::new_err("a UUID needs 16 bytes"));
                }
                compile_test!(
                    FixedSizeBinaryArray,
                    values,
                    |bytes| {
                        Some(Key::Uuid(u128::from_be_bytes(
                            bytes.as_slice().try_into().ok()?,
                        )))
                    },
                    |v| v
                )
            }
        }
        // Widen the data for comparison. Rounding a Python float to the column's
        // width could change both comparisons and the decision to skip a stripe.
        DataType::Float16 | DataType::Float32 | DataType::Float64 => {
            let values = input
                .iter()
                .map(exact_float)
                .collect::<PyResult<Vec<_>>>()?;
            match ty {
                DataType::Float16 => compile_test!(
                    Float16Array,
                    values,
                    |&n| {
                        let h = f16::from_f64(n);
                        (h.to_f64() == n).then(|| Key::F16(h.to_f32()))
                    },
                    |v| &v.to_f64()
                ),
                DataType::Float32 => compile_test!(
                    Float32Array,
                    values,
                    |&n| { (f64::from(n as f32) == n).then_some(Key::F32(n as f32)) },
                    |v| &f64::from(v)
                ),
                _ => compile_test!(
                    Float64Array,
                    values,
                    |&n| (!n.is_nan()).then_some(Key::F64(n)),
                    |v| &v
                ),
            }
        }
        DataType::Date32 => semantic!(Date32Array),
        DataType::Date64 => semantic!(Date64Array),
        DataType::Timestamp(TimeUnit::Second, _) => semantic!(TimestampSecondArray),
        DataType::Timestamp(TimeUnit::Millisecond, _) => semantic!(TimestampMillisecondArray),
        DataType::Timestamp(TimeUnit::Microsecond, _) => semantic!(TimestampMicrosecondArray),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => semantic!(TimestampNanosecondArray),
        DataType::Time32(TimeUnit::Second) => semantic!(Time32SecondArray),
        DataType::Time32(TimeUnit::Millisecond) => semantic!(Time32MillisecondArray),
        DataType::Time64(TimeUnit::Microsecond) => semantic!(Time64MicrosecondArray),
        DataType::Time64(TimeUnit::Nanosecond) => semantic!(Time64NanosecondArray),
        DataType::Duration(TimeUnit::Second) => semantic!(DurationSecondArray),
        DataType::Duration(TimeUnit::Millisecond) => semantic!(DurationMillisecondArray),
        DataType::Duration(TimeUnit::Microsecond) => semantic!(DurationMicrosecondArray),
        DataType::Duration(TimeUnit::Nanosecond) => semantic!(DurationNanosecondArray),
        DataType::Decimal128(precision, scale) => semantic!(Decimal128Array, |&value| {
            Some(Key::Decimal128 {
                high: (value >> 64) as i64,
                low: value as i64,
                precision: *precision,
                scale: u8::try_from(*scale).ok()?,
            })
        }),
        DataType::Decimal256(precision, scale) => semantic!(Decimal256Array, |&value| {
            Some(Key::Decimal256 {
                value: I256::from_be_bytes(value.to_be_bytes()),
                precision: *precision,
                scale: u8::try_from(*scale).ok()?,
            })
        }),
        _ => Err(PyValueError::new_err(format!("cannot compare {ty} values"))),
    }
}

// PyArrow knows Python's date, datetime, time, timedelta and Decimal objects.
// Check the round trip because some conversions silently discard precision.
fn semantic_values(
    py: Python<'_>,
    ty: &DataType,
    input: &[Bound<'_, PyAny>],
) -> PyResult<ArrayRef> {
    let values = PyList::new(py, input)?;
    let array = py
        .import("pyarrow")?
        .call_method1("array", (&values, ty.to_pyarrow(py)?))?;
    if !values.eq(array.call_method0("to_pylist")?)? {
        return Err(PyValueError::new_err(format!(
            "value cannot be represented as {ty}"
        )));
    }
    Ok(make_array(ArrayData::from_pyarrow_bound(&array)?))
}
