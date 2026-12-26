//! Opt-in shared-schema catalog for `.protium` files.
//!
//! A directory of schema-hash-keyed JSON files plus a
//! filesystem-backed resolver suitable for [`crate::ProtiumReader::new_with_resolver`].
//!
//! # Why catalog mode
//!
//! For workloads that produce many `.protium` files all sharing the same logical
//! schema (canonical example: the Avro-replacement 5G MR pipeline writing one
//! file per partition × per day), embedding the schema JSON in every file's
//! header is wasted bytes. The self-contained format already compresses the
//! schema, but a 32-byte hash reference is still ~10–100× smaller than even a
//! compressed schema for many real shapes.
//!
//! Catalog mode is **opt-in**: the default [`ProtiumWriter::new`] continues to
//! embed the (compressed) schema in every file. Catalog mode is for
//! deployments that have a stable schema across many files and own a writable
//! catalog directory.
//!
//! # Architecture
//!
//! - **Catalog format** — a flat directory of `<blake3-hex>.json` files, one
//!   per registered schema. Content-addressed; same schema → same hash → same
//!   bytes; idempotent writes; no lock file (POSIX `tmpfile + rename` is
//!   crash-safe per file).
//! - **Canonicalization** — [`canonicalize_json`] produces the bit-stable JSON
//!   bytes that BLAKE3 hashes over (lex-sorted keys, no whitespace,
//!   NFC-normalized keys, exact-decimal integers, shortest-float).
//!   See `canonicalize.rs` for the full contract.
//! - **Writer split** — [`crate::ProtiumWriter::with_catalog_ref`] takes a
//!   precomputed hash. [`crate::catalog::Catalog::add_schema`] computes the hash and persists
//!   the schema; [`crate::catalog::Catalog::open_writer`] is the convenience wrapper that does
//!   both in one call.
//! - **Reader split** — [`crate::ProtiumReader::new_with_resolver`] takes a closure
//!   `Fn(&blake3::Hash) -> Result<Schema>`. [`crate::catalog::Catalog::resolver`] provides
//!   the filesystem-backed default.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::{ProtiumError, ProtiumWriter, Result, Schema};

// The canonicalizer and schema_hash live in the core module so
// `ProtiumWriter::with_catalog_ref` can assert hash correctness without
// pulling extra dependencies into the format-only surface. They are
// re-exported here so users only need the catalog module for catalog admin work.
pub use crate::{canonicalize_json, schema_hash};

// ---------------------------------------------------------------------------
// Catalog (filesystem-backed)
// ---------------------------------------------------------------------------

/// A filesystem-backed schema catalog: a directory containing one
/// `<blake3-hex>.json` file per registered schema.
///
/// The catalog is a write/admin path; the read hot path can use direct
/// filesystem lookups via [`Catalog::resolver`].
#[derive(Debug, Clone)]
pub struct Catalog {
    dir: PathBuf,
}

impl Catalog {
    /// Open a catalog at `dir` to add schemas. Creates the directory if it doesn't exist.
    /// The directory is treated as the catalog's root — every file directly
    /// inside it whose name matches `<64-hex-chars>.json` is a schema file.
    pub fn open<P: AsRef<Path>>(dir: P) -> Result<Self> {
        if !dir.as_ref().exists() {
            fs::create_dir_all(&dir)?;
        }
        Self::open_existing(dir)
    }

    /// Open a catalog at `dir` to read schemas. An error if the directory doesn't exist.
    pub fn open_existing<P: AsRef<Path>>(dir: P) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        if !fs::metadata(&dir)?.is_dir() {
            return Err(ProtiumError::Format(format!(
                "catalog path is not a directory: {}",
                dir.display()
            )));
        }
        Ok(Self { dir })
    }

    /// Path of the schema file for a given hash within this catalog.
    pub fn path_for(&self, hash: &blake3::Hash) -> PathBuf {
        self.dir.join(format!("{}.json", hash.to_hex()))
    }

    /// Add `schema` to the catalog. Returns the BLAKE3 hash of the
    /// canonicalized schema JSON. Idempotent: adding the same schema twice
    /// is a no-op (same content → same hash → same bytes).
    ///
    /// Crash-safety: writes to a temporary file first, then atomically
    /// renames to `<hash>.json`. POSIX guarantees this rename is atomic
    /// within a single filesystem. Several threads and processes can add
    /// the same schema at the same time.
    pub fn add_schema(&self, schema: &Schema) -> Result<blake3::Hash> {
        let raw = schema.to_json()?;
        let canonical = canonicalize_json(&raw).map_err(|e| {
            ProtiumError::Format(format!("failed to canonicalize schema JSON: {e}"))
        })?;
        // Use the same hash function protium uses in `with_catalog_ref`'s
        // assertion, so registering and then writing-with-catalog-ref always
        // matches.
        let hash = schema_hash(schema)?;
        debug_assert_eq!(hash, blake3::hash(&canonical));
        let final_path = self.path_for(&hash);
        // Already registered, unless somebody changed the file. It can have another layout.
        let same =
            |json: Vec<u8>| json == canonical || check_hash(&hash, &json, &final_path).is_ok();
        if fs::read(&final_path).is_ok_and(same) {
            return Ok(hash);
        }
        let (process, thread) = (std::process::id(), std::thread::current().id());
        let tmp_path = final_path.with_extension(format!("{process}.{thread:?}.tmp"));
        let written = fs::File::create(&tmp_path).and_then(|mut file| {
            file.write_all(&canonical)?;
            file.sync_all()?;
            fs::rename(&tmp_path, &final_path)
        });
        if written.is_err() {
            // The error that led here is the one to report.
            let _ = fs::remove_file(&tmp_path);
        }
        written?;
        Ok(hash)
    }

    /// Look up a registered schema by hash. An error if there is none, or if the file
    /// was changed so that it does not have this hash any more.
    pub fn lookup_by_hash(&self, hash: &blake3::Hash) -> Result<Schema> {
        let path = self.path_for(hash);
        let bytes = fs::read(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => ProtiumError::Format(format!(
                "the catalog '{}' does not have the schema {}",
                self.dir.display(),
                hash.to_hex()
            )),
            kind => io::Error::new(kind, format!("{}: {e}", path.display())).into(),
        })?;
        check_hash(hash, &bytes, &path)?;
        Schema::from_file(&bytes).map_err(|e| {
            ProtiumError::Format(format!("{} has no usable schema: {e}", path.display()))
        })
    }

    /// List all registered schemas in the catalog by their BLAKE3 hash.
    /// Order is filesystem-dependent and not stable.
    pub fn list_schemas(&self) -> Result<Vec<blake3::Hash>> {
        let names = self.schema_files()?;
        Ok(names.iter().filter_map(|name| hash_of(name)).collect())
    }

    /// The names of all schema files without `.json`. No reader finds those that have
    /// digits in upper case.
    fn schema_files(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let name = entry?.file_name();
            let name = name.to_str().and_then(|name| name.strip_suffix(".json"));
            let name = name.filter(|name| blake3::Hash::from_hex(name).is_ok());
            names.extend(name.map(str::to_owned));
        }
        Ok(names)
    }

    /// Verify catalog consistency: every `<hash>.json` file in the directory can be read,
    /// has a schema that can be used, and has the hash of this schema as its name. The
    /// error names all files for which this is not so (the catalog should be repaired
    /// before further use).
    pub fn verify_consistency(&self) -> Result<()> {
        let mut names = self.schema_files()?;
        names.sort_unstable();
        let problems = names.iter().filter_map(|name| match hash_of(name) {
            Some(hash) => match self.lookup_by_hash(&hash).err()? {
                ProtiumError::Format(reason) => Some(reason),
                e => Some(e.to_string()),
            },
            None => Some(format!(
                "{} is never found, because its name is not in lower case",
                self.dir.join(name).with_extension("json").display()
            )),
        });
        let problems: Vec<String> = problems.collect();
        if problems.is_empty() {
            return Ok(());
        }
        Err(ProtiumError::Format(format!(
            "{} of {} schemas cannot be used:\n  {}",
            problems.len(),
            names.len(),
            problems.join("\n  ")
        )))
    }

    /// Return a closure suitable for [`crate::ProtiumReader::new_with_resolver`].
    /// Captures a clone of this catalog's directory path; safe to use across
    /// multiple reader opens.
    pub fn resolver(&self) -> impl Fn(&blake3::Hash) -> Result<Schema> + use<> {
        let catalog = self.clone();
        move |hash: &blake3::Hash| catalog.lookup_by_hash(hash)
    }

    /// Convenience: add `schema` (if not already present) and open a
    /// `ProtiumWriter` that emits a catalog-mode (external-schema) header pointing at the
    /// freshly registered schema.
    ///
    /// Equivalent to:
    /// ```ignore
    /// let hash = catalog.add_schema(&schema)?;
    /// ProtiumWriter::with_catalog_ref(file, schema, hash, registry)
    /// ```
    pub fn open_writer<W: std::io::Write>(
        &self,
        file: W,
        schema: Schema,
        registry: &crate::CoderRegistry,
    ) -> Result<ProtiumWriter<W>> {
        let hash = self.add_schema(&schema)?;
        ProtiumWriter::with_catalog_ref(file, schema, hash, registry)
    }
}

/// Compare the hash of the JSON in the file at `path` with the one in its name.
fn check_hash(hash: &blake3::Hash, json: &[u8], path: &Path) -> Result<()> {
    let canonical = canonicalize_json(json)
        .map_err(|e| ProtiumError::Format(format!("{} is not valid JSON: {e}", path.display())))?;
    let computed = blake3::hash(&canonical);
    if computed != *hash {
        return Err(ProtiumError::Format(format!(
            "{} was changed or renamed: the hash of its content is {}",
            path.display(),
            computed.to_hex(),
        )));
    }
    Ok(())
}

/// The hash in the name of a schema file, if it is written as readers look for it.
fn hash_of(name: &str) -> Option<blake3::Hash> {
    let hash = blake3::Hash::from_hex(name).ok()?;
    (hash.to_hex().as_str() == name).then_some(hash)
}
