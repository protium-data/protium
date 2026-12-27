//! Exact conversions at the limits of the source and destination types.

use protium::{ColumnData, DataType, TimeUnit, f16};

#[test]
fn integer_conversions_keep_every_bit_or_report_the_row() {
    let n = 1u64 << 63;
    let cast = ColumnData::U64(vec![n]).cast_exact(DataType::F64).unwrap();
    assert_eq!(cast, ColumnData::F64(vec![n as f64]));
    for ty in [DataType::F64, DataType::F32, DataType::I64] {
        let err = ColumnData::U64(vec![1, n + 1]).cast_exact(ty).unwrap_err();
        assert!(err.to_string().contains("row 1"), "{err}");
    }
    assert!(ColumnData::I8(vec![-1]).cast_exact(DataType::U64).is_err());
    assert!(
        ColumnData::I32(vec![2049])
            .cast_exact(DataType::F16)
            .is_err()
    );
    assert!(ColumnData::Bytes(vec![]).cast_exact(DataType::I8).is_err());
    assert!(ColumnData::I8(vec![]).cast_exact(DataType::Bytes).is_err());
    assert_eq!(
        ColumnData::I16(vec![]).cast_exact(DataType::I8).unwrap(),
        ColumnData::I8(vec![])
    );
}

#[test]
fn narrowing_floats_checks_range_and_fractions() {
    for number in [f64::NAN, f64::INFINITY, 0.125, 2f64.powi(63)] {
        assert!(
            ColumnData::F64(vec![number])
                .cast_exact(DataType::I64)
                .is_err()
        );
    }
    let floats = ColumnData::F32(vec![-0.0, f32::NAN, f32::INFINITY]);
    let ColumnData::F16(values) = floats.cast_exact(DataType::F16).unwrap() else {
        panic!()
    };
    assert_eq!(values[0].to_bits(), f16::NEG_ZERO.to_bits());
    assert!(values[1].is_nan());
    assert_eq!(values[2], f16::INFINITY);
    assert!(
        ColumnData::F64(vec![f64::MIN_POSITIVE])
            .cast_exact(DataType::F32)
            .is_err()
    );
}

#[test]
fn changing_time_units_preserves_negative_times_and_checks_overflow() {
    use TimeUnit::{Micros, Millis, Nanos, Seconds};
    assert_eq!(Micros.convert_exact(-1000, Millis), Some(-1));
    assert_eq!(Micros.convert_exact(-1001, Millis), None);
    assert_eq!(Millis.convert_exact(i64::MAX, Nanos), None);
    assert_eq!(Seconds.convert_exact(i64::MIN, Seconds), Some(i64::MIN));
    assert_eq!(Seconds.convert_exact(-1, Nanos), Some(-1_000_000_000));
}
