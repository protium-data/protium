//! Opening the `.protium` files that a command reads.

use std::fs::File;
use std::path::Path;

use anyhow::Context;
use protium::catalog::Catalog;
use protium::{CoderRegistry, ProtiumReader};

/// Open a `.protium` file, whose schema can be in the catalog in `catalog_dir`.
pub fn open(path: &Path, catalog_dir: Option<&Path>) -> anyhow::Result<ProtiumReader<File>> {
    let file = File::open(path).with_context(|| format!("opening '{}'", path.display()))?;
    let registry = CoderRegistry::default();
    let reader = match catalog_dir.map(open_catalog).transpose()? {
        Some(catalog) => ProtiumReader::new_with_resolver(file, &registry, catalog.resolver()),
        None => ProtiumReader::new(file, &registry),
    };
    reader.with_context(|| format!("reading '{}'", path.display()))
}

/// Open a catalog that must exist.
pub fn open_catalog(dir: &Path) -> anyhow::Result<Catalog> {
    Catalog::open_existing(dir).with_context(|| format!("opening catalog at '{}'", dir.display()))
}
