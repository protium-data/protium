//! `protium verify` — read everything in a `.protium` file and verify integrity.

use std::fs::File;
use std::path::Path;

use anyhow::Context;
use protium::catalog::Catalog;
use protium::{CoderRegistry, ProtiumReader};

/// Run the `verify` subcommand.
///
/// Opens the `.protium` file, and reads the values and the metadata of every column, see
/// [`ProtiumReader::verify_column`].
///
/// When `catalog_dir` is `Some`, uses [`ProtiumReader::new_with_resolver`] so
/// catalog-mode files are readable.
///
/// On success, prints a summary:
/// ```text
/// OK: 42 columns × 100000 rows (3 stripes)
/// ```
pub fn run(path: &Path, catalog_dir: Option<&Path>) -> anyhow::Result<()> {
    let registry = CoderRegistry::default();
    let file = File::open(path).with_context(|| format!("opening '{}'", path.display()))?;

    let mut reader = if let Some(cat_dir) = catalog_dir {
        let catalog = Catalog::open(cat_dir)
            .with_context(|| format!("opening catalog at '{}'", cat_dir.display()))?;
        ProtiumReader::new_with_resolver(file, &registry, catalog.resolver())
            .with_context(|| format!("reading '{}' with catalog resolver", path.display()))?
    } else {
        ProtiumReader::new(file, &registry)
            .with_context(|| format!("reading '{}'", path.display()))?
    };

    let columns: Vec<String> = reader.column_names().map(str::to_owned).collect();
    let mut failed = 0usize;
    for name in &columns {
        if let Err(e) = reader.verify_column(name) {
            eprintln!("  FAIL column '{name}': {e}");
            failed += 1;
        }
    }
    if failed > 0 {
        anyhow::bail!(
            "{failed} column(s) failed verification in '{}'",
            path.display()
        );
    }

    super::stdout::print(|out| {
        writeln!(
            out,
            "OK: {} column(s) × {} rows ({} stripe(s)) — '{}'",
            columns.len(),
            reader.row_count(),
            reader.stripe_count(),
            path.display()
        )
    })
}
