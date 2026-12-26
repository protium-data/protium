//! Files that replace others only when they are complete.

use std::fs::{self, File, Metadata, Permissions};
use std::io::{ErrorKind, Result};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

/// A file that is written under a temporary name next to its own, and renamed by
/// [`Output::commit`]. Without that, the temporary file is deleted.
pub(crate) struct Output {
    /// The path that the caller gave.
    path: PathBuf,
    /// The names of the file before and after, unless the caller writes to `path` directly.
    names: Option<(PathBuf, PathBuf)>,
}

impl Output {
    pub(crate) fn create(path: &Path) -> PyResult<(File, Self)> {
        let mut output = Self {
            path: path.to_owned(),
            names: None,
        };
        let (target, old) = match Target::of(path).map_err(|e| output.error("", e))? {
            Target::Open(file) => return Ok((file, output)),
            Target::Name(target, old) => (target, old),
        };
        let (file, temporary) = create_next_to(&target, old.as_ref())
            .map_err(|e| output.error("cannot create a temporary file next to it: ", e))?;
        output.names = Some((temporary, target));
        Ok((file, output))
    }

    /// Rename the file, which must be complete.
    pub(crate) fn commit(mut self) -> PyResult<()> {
        if let Some((temporary, target)) = &self.names {
            fs::rename(temporary, target).map_err(|e| self.error("", e))?;
        }
        self.names = None;
        Ok(())
    }

    fn error(&self, reason: &str, e: std::io::Error) -> PyErr {
        let path = self.path.display();
        PyRuntimeError::new_err(format!("cannot write '{path}': {reason}{e}"))
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some((temporary, _)) = &self.names {
            // The error that led here is the one to report.
            let _ = fs::remove_file(temporary);
        }
    }
}

enum Target {
    /// Pipes, devices and files without a name cannot be replaced.
    Open(File),
    /// With the metadata of the old file, if there is one.
    Name(PathBuf, Option<Metadata>),
}

impl Target {
    fn of(path: &Path) -> Result<Self> {
        // This is an error for write-protected files, but renaming would replace them.
        match File::options().write(true).open(path) {
            Ok(file) => {
                let old = file.metadata()?;
                if !old.is_file() {
                    return Ok(Self::Open(file));
                }
                Ok(match path.canonicalize() {
                    // On macOS, `/dev/fd/3` is not a link to the file.
                    Ok(name) if !name.starts_with("/dev/fd") => Self::Name(name, Some(old)),
                    _ => Self::Open(File::create(path)?),
                })
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Links can lead to a file that does not exist yet.
                let mut name = path.to_owned();
                while let Ok(link) = name.read_link() {
                    name.set_file_name(link);
                }
                Ok(Self::Name(name, None))
            }
            Err(e) => Err(e),
        }
    }
}

/// A new file in the directory of `target`, with the permissions of `old`.
fn create_next_to(target: &Path, old: Option<&Metadata>) -> Result<(File, PathBuf)> {
    let mut options = File::options();
    options.write(true).create_new(true);
    if old.is_some() {
        // Until it has the permissions of `old`.
        options.mode(0o600);
    }
    let mut number = 0;
    let (file, path) = loop {
        let name = format!(".pyprotium-{}-{number}.tmp", std::process::id());
        let path = target.with_file_name(name);
        match options.open(&path) {
            // Threads share the process ID, and so can processes in containers.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => number += 1,
            file => break (file?, path),
        }
    };
    if let Some(old) = old {
        copy_permissions(old, &file);
    }
    Ok((file, path))
}

/// Give `file` the owner, the group and the permissions of `old`, as far as that is allowed.
fn copy_permissions(old: &Metadata, file: &File) {
    let mut mode = old.mode() & 0o777;
    // Only root can give files to others.
    let group = fchown(file, Some(old.uid()), Some(old.gid()))
        .or_else(|_| fchown(file, None, Some(old.gid())));
    if group.is_err() {
        // The file has another group, which gets no more than everybody.
        mode = (mode & 0o707) | ((mode & 0o007) << 3);
    }
    let _ = file.set_permissions(Permissions::from_mode(mode));
}
