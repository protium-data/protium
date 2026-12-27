//! Conversions between typed numbers. Text parsing has separate rules for the printed digits.

use super::{ColumnData, DataType, ProtiumError, Result, TimeUnit, f16};

impl TimeUnit {
    /// Number of decimal places of a second stored in this unit.
    pub(crate) fn digits(self) -> u8 {
        match self {
            Self::Seconds => 0,
            Self::Millis => 3,
            Self::Micros => 6,
            Self::Nanos => 9,
        }
    }

    /// How many ticks of this unit make one second.
    pub(crate) fn ticks_per_second(self) -> i64 {
        10_i64.pow(u32::from(self.digits()))
    }

    /// Convert a count of this unit to another unit. Return `None` on overflow or if
    /// the result would have a fraction of a tick.
    pub fn convert_exact(self, value: i64, to: Self) -> Option<i64> {
        let (from, to) = (self.ticks_per_second(), to.ticks_per_second());
        if from <= to {
            value.checked_mul(to / from)
        } else {
            let factor = from / to;
            (value % factor == 0).then_some(value / factor)
        }
    }
}

impl ColumnData {
    /// Convert a numeric column, preserving each value. NaNs stay NaNs, but their payload
    /// may change. A float converted to an integer loses the sign of zero.
    ///
    /// Fails for byte buffers and reports the first zero-based row that would lose precision
    /// or exceed the range of `to`.
    pub fn cast_exact(self, to: DataType) -> Result<Self> {
        if to == DataType::Bytes {
            return Err(ProtiumError::Format("expected numeric types".into()));
        }
        if self.data_type() == to {
            return Ok(self);
        }
        match self {
            Self::I8(v) => integers(v, to),
            Self::I16(v) => integers(v, to),
            Self::I32(v) => integers(v, to),
            Self::I64(v) => integers(v, to),
            Self::U8(v) => integers(v, to),
            Self::U16(v) => integers(v, to),
            Self::U32(v) => integers(v, to),
            Self::U64(v) => integers(v, to),
            Self::F16(v) => floats(v, to),
            Self::F32(v) => floats(v, to),
            Self::F64(v) => floats(v, to),
            Self::Bytes(_) => Err(ProtiumError::Format("expected a numeric column".into())),
        }
    }
}

fn integers<T: Into<i128>>(values: Vec<T>, to: DataType) -> Result<ColumnData> {
    cast(values.into_iter().map(|n| Number::Integer(n.into())), to)
}

fn floats<T: Into<f64>>(values: Vec<T>, to: DataType) -> Result<ColumnData> {
    cast(values.into_iter().map(|n| Number::Float(n.into())), to)
}

// Both signed and unsigned 64-bit integers fit in i128. It also gives us room to
// check the result of a saturating float cast before narrowing to the destination.
#[derive(Clone, Copy)]
enum Number {
    Integer(i128),
    Float(f64),
}

impl Number {
    fn integer<T: TryFrom<i128>>(self) -> Option<T> {
        let n = match self {
            Self::Integer(n) => n,
            Self::Float(x) if x.fract() == 0.0 => x as i128,
            Self::Float(_) => return None,
        };
        T::try_from(n).ok()
    }

    fn float(self) -> Option<f64> {
        match self {
            Self::Integer(n) => {
                let x = n as f64;
                (x as i128 == n).then_some(x)
            }
            Self::Float(x) => Some(x),
        }
    }

    fn narrow<T: Copy + Into<f64>>(self, convert: impl FnOnce(f64) -> T) -> Option<T> {
        let x = self.float()?;
        let y = convert(x);
        (x.is_nan() || y.into() == x).then_some(y)
    }

    fn error(self, row: usize, to: DataType) -> ProtiumError {
        let value = match self {
            Self::Float(x) => x.to_string(),
            Self::Integer(n) => n.to_string(),
        };
        ProtiumError::Format(format!("row {row}: {value} does not fit {to:?}"))
    }
}

fn cast(values: impl Iterator<Item = Number>, to: DataType) -> Result<ColumnData> {
    macro_rules! convert {
        ($variant:ident, $cast:expr) => {{
            let converted = values
                .enumerate()
                .map(|(row, x)| ($cast)(x).ok_or_else(|| x.error(row, to)));
            ColumnData::$variant(converted.collect::<Result<_>>()?)
        }};
    }
    Ok(match to {
        DataType::I8 => convert!(I8, Number::integer),
        DataType::I16 => convert!(I16, Number::integer),
        DataType::I32 => convert!(I32, Number::integer),
        DataType::I64 => convert!(I64, Number::integer),
        DataType::U8 => convert!(U8, Number::integer),
        DataType::U16 => convert!(U16, Number::integer),
        DataType::U32 => convert!(U32, Number::integer),
        DataType::U64 => convert!(U64, Number::integer),
        DataType::F16 => convert!(F16, |n: Number| n.narrow(f16::from_f64)),
        DataType::F32 => convert!(F32, |n: Number| n.narrow(|x| x as f32)),
        DataType::F64 => convert!(F64, Number::float),
        DataType::Bytes => return Err(ProtiumError::Format("expected a numeric type".into())),
    })
}
