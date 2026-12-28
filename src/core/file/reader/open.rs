//! Read and validate the header, schema and footer, or reuse parsed metadata.

use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::sync::Arc;

use crate::coders::zstd_coder::decompress_frame;
use crate::core::coder::DataType;
use crate::core::error::{ProtiumError, Result};
use crate::core::file::footer::{Footer, Tail};
use crate::core::file::values::leaf_types;
use crate::core::file::writer::file_pipelines;
use crate::core::file::{
    CATALOG_SCHEMA_SLOT_LEN, FLAG_EXTERNAL_SCHEMA, FLAGS_AT, FLAGS_INCOMPAT_MASK, HEADER_LEN,
    KNOWN_INCOMPAT_FLAGS, MAGIC, MAX_FORMAT_VERSION, SchemaResolver, TRAILER_LEN, VERSION_AT,
    check_crc32c,
};
use crate::core::pages::paged_leaves;
use crate::core::registry::CoderRegistry;
use crate::core::rows::can_group;
use crate::core::schema::{Schema, build_single_pipeline};

use super::{COLUMN_GROUP, FileMetadata, MetadataInner, ProtiumReader};

/// How much of the end of a file is read at once when it is opened.
const TAIL_LEN: u64 = 64 * 1024;

impl<R: Read + Seek> ProtiumReader<R> {
    /// Open a self-contained `.protium` file (schema embedded in the header).
    ///
    /// **Catalog-mode files (external schema, opt-in) require
    /// [`new_with_resolver`].** Such a file seen by this constructor surfaces as
    /// `ProtiumError::Format("catalog-mode file requires a schema resolver but none was provided")`
    /// — never silent corruption.
    ///
    /// [`new_with_resolver`]: ProtiumReader::new_with_resolver
    pub fn new(inner: R, registry: &CoderRegistry) -> Result<Self> {
        Self::new_inner(inner, registry, None)
    }

    /// Open a `.protium` file with a schema resolver for catalog-mode files.
    ///
    /// For self-contained files the resolver is ignored — the schema is embedded
    /// in the header. For catalog-mode files, the resolver is called with the
    /// 32-byte BLAKE3 hash from the schema slot and must return the matching
    /// `Schema` (typically by looking it up in a catalog directory).
    ///
    /// Resolver-returned errors propagate as-is.
    pub fn new_with_resolver<F>(inner: R, registry: &CoderRegistry, resolver: F) -> Result<Self>
    where
        F: Fn(&blake3::Hash) -> Result<Schema>,
    {
        Self::new_inner(inner, registry, Some(&resolver))
    }

    fn new_inner(
        mut inner: R,
        registry: &CoderRegistry,
        resolver: Option<SchemaResolver<'_>>,
    ) -> Result<Self> {
        // What a writer has given back is at the end of the file.
        inner.seek(SeekFrom::Start(0)).map_err(|e| match e.kind() {
            ErrorKind::NotSeekable => ProtiumError::Format(
                "a pipe cannot be read, because the parts of a file are read in any order".into(),
            ),
            _ => e.into(),
        })?;
        let mut header = Vec::with_capacity(HEADER_LEN);
        let mut start = inner.by_ref().take(HEADER_LEN as u64);
        start.read_to_end(&mut header)?;
        let header: [u8; HEADER_LEN] = header.try_into().map_err(|header: Vec<u8>| {
            ProtiumError::Format(match header.len() {
                0 => "the file is empty".into(),
                bytes => format!("not a Protium file: it has only {bytes} bytes"),
            })
        })?;
        if &header[..VERSION_AT] != MAGIC {
            return Err(ProtiumError::Format(format!(
                "not a Protium file: bad magic {:02x?}",
                &header[..VERSION_AT]
            )));
        }
        let version = header[VERSION_AT];
        if version == 0 || version > MAX_FORMAT_VERSION {
            return Err(ProtiumError::Format(format!(
                "unsupported .protium format generation {version}: this build reads up to \
                 {MAX_FORMAT_VERSION}, a newer one is needed"
            )));
        }
        let flags = header[FLAGS_AT];
        // An incompatible flag we don't understand means we cannot parse the
        // file safely; compatible (high-nibble) flags are ignored if unknown.
        let unknown_incompat = flags & FLAGS_INCOMPAT_MASK & !KNOWN_INCOMPAT_FLAGS;
        if unknown_incompat != 0 {
            return Err(ProtiumError::Format(format!(
                "unsupported .protium format features (incompatible flags \
                 {unknown_incompat:#010b}): a newer build is needed"
            )));
        }
        let external_schema = flags & FLAG_EXTERNAL_SCHEMA != 0;

        let file_len = inner.seek(SeekFrom::End(0))?;
        inner.seek(SeekFrom::Start(HEADER_LEN as u64))?;

        // The checksum of an embedded schema is in the footer. Until that is read,
        // keep an error in the schema, which the checksum explains better.
        let (schema, schema_bytes) = if external_schema {
            // Catalog mode: a 36-byte schema slot (32-byte BLAKE3 + 4-byte
            // CRC32C of the hash), resolved out-of-band via the resolver.
            let resolver = resolver.ok_or_else(|| {
                ProtiumError::Format(
                    "catalog-mode file requires a schema resolver but none was provided".into(),
                )
            })?;
            let mut slot = [0u8; CATALOG_SCHEMA_SLOT_LEN];
            inner.read_exact(&mut slot)?;
            let mut hash_bytes = [0u8; 32];
            hash_bytes.copy_from_slice(&slot[..32]);
            // slot is exactly CATALOG_SCHEMA_SLOT_LEN=36 bytes; [32..36] is 4 bytes.
            let stored_crc = u32::from_le_bytes(
                slot[32..36]
                    .try_into()
                    .map_err(|_| ProtiumError::Format("catalog schema-slot read failed".into()))?,
            );
            check_crc32c(&hash_bytes, stored_crc).map_err(|actual| {
                ProtiumError::Format(format!(
                    "catalog schema-slot CRC mismatch: stored {stored_crc:#x}, computed {actual:#x}"
                ))
            })?;
            let hash = blake3::Hash::from_bytes(hash_bytes);
            (Ok(resolver(&hash)?), None)
        } else {
            // Self-contained mode: schema_len (u32 LE) + zstd-compressed schema.
            let mut len_buf = [0u8; 4];
            inner.read_exact(&mut len_buf)?;
            let schema_len = u64::from(u32::from_le_bytes(len_buf));
            let start = inner.stream_position()?;
            if schema_len > file_len.saturating_sub(start) {
                return Err(ProtiumError::Format("file truncated: no schema".into()));
            }
            let schema_bytes = read_range(&mut inner, start, start + schema_len)?;
            let schema = decompress_frame(&schema_bytes).and_then(|json| Schema::from_file(&json));
            (schema, Some(schema_bytes))
        };
        let body_start = inner.stream_position()?;

        if file_len < body_start + TRAILER_LEN {
            return Err(ProtiumError::Format("file truncated: no footer".into()));
        }
        // The metadata is usually short enough to come with this first read.
        let tail_start = file_len.saturating_sub(TAIL_LEN).max(body_start);
        let mut tail = read_range(&mut inner, tail_start, file_len)?;
        let trailer = tail.split_off(tail.len() - TRAILER_LEN as usize);
        let (footer_len, rest) = trailer.split_at(8);
        let (stored_crc, end_magic) = rest.split_at(4);
        if end_magic != header {
            return Err(ProtiumError::Format(format!(
                "the end of the file is missing or damaged: bad end magic {end_magic:02x?}"
            )));
        }
        let footer_len = u64::from_le_bytes(footer_len.try_into().unwrap_or_default());
        let stored_crc = u32::from_le_bytes(stored_crc.try_into().unwrap_or_default());
        let footer_end = file_len - TRAILER_LEN;
        if footer_len > footer_end - body_start {
            return Err(ProtiumError::Format(format!(
                "the end of the file is damaged: footer length {footer_len} overruns body"
            )));
        }
        let mut tail = Tail {
            start: tail_start,
            bytes: tail,
        };
        if footer_len > tail.bytes.len() as u64 {
            tail.start = footer_end - footer_len;
            tail.bytes = read_range(&mut inner, tail.start, footer_end)?;
        }
        let footer_len = footer_len as usize;
        let footer = &tail.bytes[tail.bytes.len() - footer_len..];
        check_crc32c(footer, stored_crc).map_err(|actual| ProtiumError::Corrupted {
            coder: "<footer>".into(),
            reason: format!("footer CRC32C mismatch: stored {stored_crc:#x}, computed {actual:#x}"),
        })?;
        if let Some(bytes) = schema_bytes {
            let stored = Footer::schema_checksum(footer)?;
            check_crc32c(&bytes, stored).map_err(|actual| ProtiumError::Corrupted {
                coder: "<schema>".into(),
                reason: format!("schema CRC32C mismatch: stored {stored:#x}, computed {actual:#x}"),
            })?;
        }
        let schema = schema?;
        // A file of a later version may have coders and types that this one does not know.
        // The other columns can be read.
        let pipelines = schema
            .columns
            .iter()
            .map(|spec| file_pipelines(spec, registry).map_err(reason_of));
        let pipelines = pipelines.collect();
        let types = schema.columns.iter().map(|c| leaf_types(&c.logical_type));
        let paged = schema.columns.iter().map(|c| paged_leaves(&c.logical_type));
        let footer = Footer::parse(
            tail,
            footer_len,
            body_start,
            types.collect(),
            paged.collect(),
        )?;
        let groups = footer.groups(&mut inner)?;

        let mut group_pipelines = Vec::with_capacity(groups.len());
        for (s_idx, (groups, &row_count)) in groups.iter().zip(&footer.row_counts).enumerate() {
            let mut used = HashSet::new();
            let mut pipelines = Vec::with_capacity(groups.len());
            for group in groups {
                let valid = group.distinct <= row_count
                    && group.columns.iter().all(|&column| {
                        used.insert(column)
                            && schema
                                .columns
                                .get(column)
                                .is_some_and(|spec| can_group(&spec.logical_type))
                    });
                if !valid {
                    return Err(ProtiumError::Format(format!(
                        "stripe {s_idx} has a column group that is not valid"
                    )));
                }
                let pipeline =
                    build_single_pipeline(DataType::U32, &group.encoding, COLUMN_GROUP, registry);
                pipelines.push(pipeline.map_err(reason_of));
            }
            group_pipelines.push(pipelines);
        }

        Ok(Self {
            inner,
            row_numbers: HashMap::new(),
            distinct_rows: None,
            meta: Arc::new(MetadataInner {
                schema,
                pipelines,
                body_start,
                file_len,
                footer,
                groups,
                group_pipelines,
                version,
                external_schema,
            }),
        })
    }

    /// The parsed header and footer, for sharing with other readers of the
    /// same file via [`from_metadata`](ProtiumReader::from_metadata).
    pub fn metadata(&self) -> FileMetadata {
        FileMetadata(Arc::clone(&self.meta))
    }

    /// Open another reader over a file whose metadata is already parsed.
    ///
    /// `inner` must be the file `metadata` came from. No header or footer bytes
    /// are read; only the length is checked, so a file that was replaced by one
    /// of a different size is rejected here. Changed column data of the same
    /// size is caught by the per-column CRC32C when it is read.
    ///
    /// # Errors
    ///
    /// Returns [`ProtiumError::Format`] if the length of `inner` differs from
    /// the length recorded in `metadata`.
    pub fn from_metadata(mut inner: R, metadata: FileMetadata) -> Result<Self> {
        let len = inner.seek(SeekFrom::End(0))?;
        let expected = metadata.0.file_len;
        if len != expected {
            return Err(ProtiumError::Format(format!(
                "file changed since its metadata was read: expected {expected} bytes, found {len}"
            )));
        }
        Ok(Self {
            inner,
            row_numbers: HashMap::new(),
            distinct_rows: None,
            meta: metadata.0,
        })
    }
}

/// Why something in the schema cannot be used, without the name of the column.
fn reason_of(error: ProtiumError) -> String {
    match error {
        ProtiumError::Schema { reason, .. } => reason,
        error => error.to_string(),
    }
}

fn read_range<R: Read + Seek>(inner: &mut R, start: u64, end: u64) -> Result<Vec<u8>> {
    inner.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0u8; (end - start) as usize];
    inner.read_exact(&mut bytes)?;
    Ok(bytes)
}
