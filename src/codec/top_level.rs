//! Public compress/decompress functions — implementations for `src/codec/mod.rs`.

use crate::core::coder::{ColumnData, DataType};
use crate::core::error::{ProtiumError, Result};
use crate::core::pipeline::Pipeline;

use super::default::{build_pipeline, default_pipeline_for};
use super::header::{Ptc0Header, read_header, write_header};

// ---------------------------------------------------------------------------
// The default pipeline of the type
// ---------------------------------------------------------------------------

/// Compress typed column data into a self-describing PTC0 byte buffer.
///
/// The default pipeline for the data's type is selected automatically:
///
/// | DataType                 | Pipeline        |
/// |--------------------------|-----------------|
/// | I8 – I64, U16 – U64, F16 | pcodec          |
/// | U8                       | leb128 → zstd   |
/// | F32 / F64                | decimal_float   |
/// | Bytes                    | zstd            |
///
/// The output starts with the 4-byte magic `PTC0` and is round-trippable
/// with [`decompress`] without any out-of-band metadata.
pub fn compress(data: ColumnData) -> Result<Vec<u8>> {
    let data_type = data.data_type();
    let pipeline = default_pipeline_for(data_type)?;
    compress_with(data, &pipeline)
}

/// Decompress a PTC0 buffer back to typed column data.
///
/// Reads the type tag and pipeline definition from the embedded header; no
/// out-of-band metadata is required.  The buffer must have been produced by
/// [`compress`] or [`compress_with`].
pub fn decompress(bytes: &[u8]) -> Result<ColumnData> {
    let (header, value_count, body_offset) = read_header(bytes)?;
    let body = &bytes[body_offset..];

    let pipeline = build_pipeline(header.data_type, &header.stages)?;

    // Feed the body through the pipeline in reverse.
    let body_data = ColumnData::Bytes(body.to_vec());
    let decoded = pipeline.decode(body_data)?;

    // Sanity-check the recovered row count.
    let recovered_len = decoded.len() as u64;
    if recovered_len != value_count {
        return Err(ProtiumError::Corrupted {
            coder: "PTC0".into(),
            reason: format!("decoded {recovered_len} values but header says {value_count}"),
        });
    }

    Ok(decoded)
}

// ---------------------------------------------------------------------------
// Another pipeline, with the same header
// ---------------------------------------------------------------------------

/// Compress typed column data using a caller-chosen pipeline.
///
/// The output is still self-describing: the pipeline's stages are embedded in
/// the PTC0 header so [`decompress`] can reconstruct everything from the bytes
/// alone. The header has the names and parameters of the coders.
///
/// # Errors
///
/// Returns an error if the pipeline's input type does not match `data`'s type,
/// or if the pipeline output is not `DataType::Bytes`. Your own coders are an error
/// too, because [`decompress`] does not know them: use [`compress_with_pipeline`].
pub fn compress_with(data: ColumnData, pipeline: &Pipeline) -> Result<Vec<u8>> {
    if pipeline.output_type() != DataType::Bytes {
        return Err(ProtiumError::Format(format!(
            "compress_with: pipeline output type must be Bytes, got {:?}",
            pipeline.output_type()
        )));
    }

    let data_type = data.data_type();
    let value_count = data.len() as u64;

    let stages = pipeline.specs();
    // Better an error here than in `decompress`, which builds the pipeline like this.
    build_pipeline(pipeline.input_type(), &stages).map_err(|e| match e {
        ProtiumError::UnknownCoder(id) => ProtiumError::Format(format!(
            "compress_with: decompress does not know the coder '{id}'; use compress_with_pipeline"
        )),
        other => other,
    })?;

    // Encode through the pipeline.
    let encoded = pipeline.encode(data)?;
    let ColumnData::Bytes(body) = encoded else {
        // The output_type() check above makes this unreachable in correct code.
        return Err(ProtiumError::Format(
            "compress_with: pipeline did not produce Bytes".into(),
        ));
    };

    let header = Ptc0Header { data_type, stages };

    let mut out = write_header(&header, value_count)?;
    out.extend_from_slice(&body);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Only the encoded bytes: the caller must know the pipeline to decode them
// ---------------------------------------------------------------------------

/// Compress typed column data through an explicit pipeline — **no header**.
///
/// The output is raw encoded bytes with **no PTC0 magic or header**.  The
/// caller is responsible for using the same pipeline at decompress time.
///
/// Prefer [`compress_with`] (self-describing) unless you have a strong reason
/// to avoid the ~20-byte header overhead.
pub fn compress_with_pipeline(data: ColumnData, pipeline: &Pipeline) -> Result<Vec<u8>> {
    let encoded = pipeline.encode(data)?;
    match encoded {
        ColumnData::Bytes(v) => Ok(v),
        other => Err(ProtiumError::Format(format!(
            "compress_with_pipeline: pipeline produced {:?} instead of Bytes",
            other.data_type()
        ))),
    }
}

/// Decompress raw bytes through an explicit pipeline — **no header expected**.
///
/// The `pipeline` must be the same one used to compress the data.  Use
/// [`decompress`] for self-describing (PTC0) buffers.
pub fn decompress_with_pipeline(bytes: &[u8], pipeline: &Pipeline) -> Result<ColumnData> {
    let body_data = ColumnData::Bytes(bytes.to_vec());
    pipeline.decode(body_data)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::registry::CoderSpec;

    // Helper: build a pipeline directly from spec list (same as default::build_pipeline).
    fn make_pipeline(input_type: DataType, ids: &[&str]) -> Pipeline {
        let specs: Vec<CoderSpec> = ids.iter().map(|id| CoderSpec::new(*id)).collect();
        build_pipeline(input_type, &specs).unwrap()
    }

    // -----------------------------------------------------------------------
    // Round-trip every DataType through compress / decompress.
    // -----------------------------------------------------------------------

    #[test]
    fn round_trip_i8() {
        let values: Vec<i8> = (-50..50).collect();
        let data = ColumnData::I8(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::I8(values));
    }

    #[test]
    fn round_trip_i16() {
        let values: Vec<i16> = (-100..100).collect();
        let data = ColumnData::I16(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::I16(values));
    }

    #[test]
    fn round_trip_i32() {
        let values: Vec<i32> = (0..200).map(|i| i * 1000).collect();
        let data = ColumnData::I32(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::I32(values));
    }

    #[test]
    fn round_trip_i64() {
        let values: Vec<i64> = (0..200).map(|i| i * 1_000_000).collect();
        let data = ColumnData::I64(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::I64(values));
    }

    #[test]
    fn round_trip_u8() {
        let values: Vec<u8> = (0..200).map(|i| i as u8).collect();
        let data = ColumnData::U8(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::U8(values));
    }

    #[test]
    fn round_trip_u16() {
        let values: Vec<u16> = (0..200).map(|i| i as u16 * 100).collect();
        let data = ColumnData::U16(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::U16(values));
    }

    #[test]
    fn round_trip_u32() {
        let values: Vec<u32> = (0..200).map(|i| i * 1000).collect();
        let data = ColumnData::U32(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::U32(values));
    }

    #[test]
    fn round_trip_u64() {
        let values: Vec<u64> = (0..200).map(|i| i * 1_000_000_000).collect();
        let data = ColumnData::U64(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::U64(values));
    }

    #[test]
    fn round_trip_f32() {
        let values: Vec<f32> = (0..200).map(|i| i as f32 * 0.1).collect();
        let data = ColumnData::F32(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::F32(values));
    }

    #[test]
    fn round_trip_f64() {
        let values: Vec<f64> = (0..200).map(|i| i as f64 * 0.01).collect();
        let data = ColumnData::F64(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::F64(values));
    }

    #[test]
    fn round_trip_bytes() {
        let values = b"hello world from protium codec test payload bytes".to_vec();
        let data = ColumnData::Bytes(values.clone());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::Bytes(values));
    }

    // -----------------------------------------------------------------------
    // Empty columns
    // -----------------------------------------------------------------------

    #[test]
    fn empty_i32_round_trip() {
        let data = ColumnData::I32(Vec::new());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::I32(Vec::new()));
    }

    #[test]
    fn empty_bytes_round_trip() {
        let data = ColumnData::Bytes(Vec::new());
        let compressed = compress(data).unwrap();
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::Bytes(Vec::new()));
    }

    // -----------------------------------------------------------------------
    // compress_with: another pipeline, with the same header
    // -----------------------------------------------------------------------

    #[test]
    fn compress_with_custom_pipeline_round_trips() {
        let pipeline = make_pipeline(DataType::I64, &["delta", "leb128", "zstd"]);
        let values: Vec<i64> = (0..100).map(|i| i * 999).collect();
        let data = ColumnData::I64(values.clone());
        let compressed = compress_with(data, &pipeline).unwrap();
        // Self-describing: decompress without pipeline.
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::I64(values));
    }

    #[test]
    fn compress_with_self_describing_across_runs() {
        // Compress, then decode without the original pipeline object — only bytes.
        let pipeline = make_pipeline(DataType::F64, &["gorilla", "zstd"]);
        let values: Vec<f64> = (0..50).map(|i| (i as f64).sin()).collect();
        let compressed = compress_with(ColumnData::F64(values.clone()), &pipeline).unwrap();
        // Drop the pipeline — only bytes remain.
        drop(pipeline);
        let recovered = decompress(&compressed).unwrap();
        assert_eq!(recovered, ColumnData::F64(values));
    }

    // -----------------------------------------------------------------------
    // compress_with_pipeline / decompress_with_pipeline: only the encoded bytes
    // -----------------------------------------------------------------------

    #[test]
    fn bare_pipeline_round_trip() {
        let pipeline = make_pipeline(DataType::I32, &["delta", "leb128", "zstd"]);
        let values: Vec<i32> = (0..100).map(|i| i * 7).collect();
        let data = ColumnData::I32(values.clone());
        let raw = compress_with_pipeline(data, &pipeline).unwrap();
        let recovered = decompress_with_pipeline(&raw, &pipeline).unwrap();
        assert_eq!(recovered, ColumnData::I32(values));
    }

    #[test]
    fn bare_bytes_no_magic_cannot_be_decoded_by_decompress() {
        // compress_with_pipeline produces raw bytes (no PTC0 header).
        // Feeding them to decompress() must fail.
        let pipeline = make_pipeline(DataType::I32, &["delta", "leb128", "zstd"]);
        let values: Vec<i32> = (0..50).collect();
        let raw = compress_with_pipeline(ColumnData::I32(values), &pipeline).unwrap();
        let err = decompress(&raw).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("magic") || msg.contains("PTC0") || msg.contains("format"),
            "expected magic/format error, got: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // Magic mismatch
    // -----------------------------------------------------------------------

    #[test]
    fn magic_mismatch_error() {
        let bad = b"FOOO\x01\x03\x00";
        let err = decompress(bad).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("magic") || msg.contains("PTC0") || msg.contains("format"),
            "expected magic error, got: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // compress_with rejects non-Bytes-producing pipeline
    // -----------------------------------------------------------------------

    #[test]
    fn compress_with_non_bytes_pipeline_errors() {
        // delta alone: I64 → I64, not Bytes.
        use crate::core::registry::CoderRegistry;
        let reg = CoderRegistry::with_builtins();
        let spec = CoderSpec::new("delta");
        let stage = reg.build(&spec, DataType::I64).unwrap();
        let pipeline = Pipeline::new(DataType::I64, vec![stage]).unwrap();
        let err = compress_with(ColumnData::I64(vec![1, 2, 3]), &pipeline).unwrap_err();
        assert!(err.to_string().contains("Bytes") || err.to_string().contains("format"));
    }

    // -----------------------------------------------------------------------
    // Magic bytes are at offset 0..4
    // -----------------------------------------------------------------------

    #[test]
    fn magic_at_start_of_compressed_buffer() {
        let compressed = compress(ColumnData::I32(vec![1, 2, 3, 4, 5])).unwrap();
        assert_eq!(&compressed[0..4], b"PTC0");
    }
}
