//! Schema — logical columns + physical decomposition.
//!
//! `ColumnSpec::encodings` has one `Vec<CoderSpec>` per entry returned by
//! [`LogicalType::expected_encodings_len`]:
//!
//! - Leaf types: one per physical leaf.
//! - `Struct`: **empty** — all leaf encodings live in [`FieldSpec::encodings`].
//! - `List { inner }`: 1 (lengths) + `inner.expected_encodings_len()`.
//! - `Map { key, value }`: 1 (lengths) + key + value.
//! - `Nullable { inner }`: 1 (present bitmap) + `inner.expected_encodings_len()`.
//! - `Union { variants }`: 1 (tag) + sum of each variant's `expected_encodings_len()`.
//! - `Dictionary { inner }`: `inner.expected_encodings_len()` + 1 (indices leaf).
//! - `Bool`: 1 — `[values: U8]`.
//! - `Decimal128`: 2 — `[high: I64, low: I64]`.
//! - `Date { Days }`: 1 — `[values: I32]`.
//! - `Date { Millis }`: 1 — `[values: I64]`.
//! - `Datetime`, `Time`, `Duration`: 1 — `[values: I64]`.
//! - `Decimal256`: 4 — `[high, mid_high, mid_low, low]`, all `I64`.
//! - `Uuid`: 1 — `[uuid: Bytes]`, 16 bytes per row.

mod column;
mod dictionary;
mod json;
mod layout;
mod physical;
mod pipelines;
mod slice;
mod spec;
mod types;
mod validation;

pub use column::LogicalColumn;
pub use layout::PhysicalField;
pub use spec::{CURRENT_SCHEMA_VERSION, ColumnSpec, FieldSpec, Schema};
pub use types::{DateUnit, LogicalType, MAX_NESTED_DEPTH, TimeUnit};

pub(super) use json::parse_json;
#[cfg(feature = "arrow")]
pub(super) use physical::bytes_to_bools;
pub(crate) use physical::{lengths, lengths_and_data};
pub(super) use pipelines::{build_physical_pipelines, build_single_pipeline};
