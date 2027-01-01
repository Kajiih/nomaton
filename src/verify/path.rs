//! Workspace-confined relative path resolution and bounded text reading.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};

use crate::model::WorkspaceRelPath;

/// Outcome of resolving a relative candidate path against a canonical workspace root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfinedPathError {
    /// Path was invalid, absolute, escaped `workspace_root`, or did not exist.
    MissingOrEscaping,
    /// Target or an intermediate directory was a symlink resolving to a regular file inside `canonical_root`.
    Symlink,
    /// Filesystem metadata lookup failed for a non-`NotFound` reason (for example, permissions).
    Unreadable,
}

/// Resolved regular file verified to lie strictly beneath `canonical_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinedFile {
    /// Normalized `/`-separated workspace-relative path.
    pub normalized: String,
    /// Canonical filesystem path of the target regular file.
    pub canonical: PathBuf,
}

/// Resolves `raw` strictly inside `canonical_root` without silently escaping symlinks.
pub fn resolve_confined_file(
    canonical_root: &Path,
    raw: &str,
) -> Result<ConfinedFile, ConfinedPathError> {
    let relative =
        WorkspaceRelPath::try_new(raw).map_err(|_| ConfinedPathError::MissingOrEscaping)?;
    let full_path = canonical_root.join(relative.as_str());
    let mut cursor = canonical_root.to_path_buf();
    let mut saw_symlink = false;
    let mut components = Path::new(relative.as_str()).components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(segment) = component else {
            return Err(ConfinedPathError::MissingOrEscaping);
        };
        cursor.push(segment);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    saw_symlink = true;
                    break;
                }
                if components.peek().is_some() && !meta.is_dir() {
                    return Err(ConfinedPathError::MissingOrEscaping);
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(ConfinedPathError::MissingOrEscaping);
            }
            Err(_) => return Err(ConfinedPathError::Unreadable),
        }
    }
    let canonical =
        fs::canonicalize(&full_path).map_err(|_| ConfinedPathError::MissingOrEscaping)?;
    if !canonical.starts_with(canonical_root) || !canonical.is_file() {
        return Err(ConfinedPathError::MissingOrEscaping);
    }
    if saw_symlink {
        return Err(ConfinedPathError::Symlink);
    }
    Ok(ConfinedFile {
        normalized: relative.as_str().to_owned(),
        canonical,
    })
}

/// Reads at most `max_bytes` of UTF-8 (lossy) text from a non-symlink regular file strictly
/// inside `workspace_root`, returning `None` if missing, escaping, symlinked, or unreadable.
#[must_use]
pub fn read_confined_text_bounded(
    workspace_root: &Path,
    raw: &str,
    max_bytes: u64,
) -> Option<String> {
    let canonical_root = fs::canonicalize(workspace_root).ok()?;
    let confined = resolve_confined_file(&canonical_root, raw).ok()?;
    let file = File::open(&confined.canonical).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}
