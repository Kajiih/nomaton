//! Layer 1 crash-safe single-file checkpoint persistence and exclusive run-dir lock guard.
//!
//! [`LockedRunStore`] binds the exclusive `fs2` OS lock on `<run_dir>/run.lock`
//! directly to `run_dir` so cross-directory lock mismatches are unrepresentable,
//! and requires `&mut self` on all mutating operations so Rust's borrow checker
//! prevents concurrent in-process writes.
//!
//! All mutable run state commits through a single atomically renamed
//! `checkpoint.json` (`NamedTempFile` -> `write_all` -> `sync_all` -> `persist`
//! -> `sync_dir`). Immutable version-addressed artifact payload bytes
//! (`artifacts/<key>/v<N>.bin`) are written and `fsync`ed *before*
//! `checkpoint.json` is replaced.

omnicoach_arch::architecture_component!(Storage);

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use fs2::FileExt as _;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use crate::model::{ArtifactKey, ArtifactRef, NomatonError, Sha256Hex};

const LOCK_FILE_NAME: &str = "run.lock";
const CHECKPOINT_FILE_NAME: &str = "checkpoint.json";
const DISMISSED_LOG_NAME: &str = "dismissed_findings.jsonl";

/// Exclusively locked storage handle bound to a single nomaton `run_dir`.
#[derive(Debug)]
pub struct LockedRunStore {
    run_dir: PathBuf,
    lock_file: File,
}

impl LockedRunStore {
    /// Blocks until an exclusive lock on `<run_dir>/run.lock` is acquired,
    /// creating `run_dir` (and syncing parent entries) if absent.
    ///
    /// # Errors
    /// Returns [`NomatonError::Io`] if creating or locking the file fails.
    pub fn open(run_dir: &Path) -> Result<Self, NomatonError> {
        let lock_file = open_lock_file_rw(run_dir)?;
        lock_file.lock_exclusive()?;
        Ok(Self {
            run_dir: run_dir.to_path_buf(),
            lock_file,
        })
    }

    /// Attempts to open and exclusively lock `run_dir` without blocking.
    ///
    /// Returns `Ok(None)` when another handle currently holds the lock.
    ///
    /// # Errors
    /// Returns [`NomatonError::Io`] on non-contention filesystem failures.
    #[cfg(test)]
    pub fn try_open(run_dir: &Path) -> Result<Option<Self>, NomatonError> {
        let lock_file = open_lock_file_rw(run_dir)?;
        match lock_file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self {
                run_dir: run_dir.to_path_buf(),
                lock_file,
            })),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(NomatonError::Io(error)),
        }
    }

    /// Returns the path to `checkpoint.json`.
    #[must_use]
    pub fn checkpoint_path(&self) -> PathBuf {
        self.run_dir.join(CHECKPOINT_FILE_NAME)
    }

    /// Returns the path to the append-only dismissed-findings audit log.
    #[must_use]
    pub fn dismissed_log_path(&self) -> PathBuf {
        self.run_dir.join(DISMISSED_LOG_NAME)
    }

    /// Loads `checkpoint.json`, returning `Ok(None)` strictly on `ErrorKind::NotFound`.
    ///
    /// # Errors
    /// Propagates all non-`NotFound` I/O errors and JSON decoding errors.
    pub fn load_checkpoint_opt<T: DeserializeOwned>(&self) -> Result<Option<T>, NomatonError> {
        match fs::read_to_string(self.checkpoint_path()) {
            Ok(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(NomatonError::Io(error)),
        }
    }

    /// Loads an existing `checkpoint.json`, failing if it does not exist.
    ///
    /// # Errors
    /// Returns [`NomatonError::Io`] or [`NomatonError::Json`].
    pub fn load_checkpoint<T: DeserializeOwned>(&self) -> Result<T, NomatonError> {
        let raw = fs::read_to_string(self.checkpoint_path())?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Atomically replaces `checkpoint.json` via a sibling temp file and directory `fsync`.
    ///
    /// # Errors
    /// Returns [`NomatonError::Io`] or [`NomatonError::Json`].
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "exclusive borrow prevents concurrent in-process checkpoint writes"
    )]
    pub fn save_checkpoint<T: Serialize>(&mut self, value: &T) -> Result<(), NomatonError> {
        let mut bytes = serde_json::to_vec_pretty(value)?;
        bytes.push(b'\n');
        write_bytes_atomic(&self.checkpoint_path(), &bytes)
    }

    /// Writes immutable version-addressed artifact payload bytes prior to committing
    /// the referencing `checkpoint.json`, syncing both `artifacts/<key>` and `artifacts`.
    ///
    /// # Errors
    /// Returns [`NomatonError::Io`] if directory creation or atomic persistence fails.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "exclusive borrow prevents concurrent in-process artifact writes"
    )]
    pub fn write_artifact_payload(
        &mut self,
        key: &ArtifactKey,
        version: NonZeroU32,
        bytes: &[u8],
    ) -> Result<(), NomatonError> {
        let payload_path = self.artifact_payload_path(key, version);
        write_bytes_atomic(&payload_path, bytes)?;
        sync_dir(&self.run_dir.join("artifacts"))?;
        sync_dir(&self.run_dir)?;
        Ok(())
    }

    /// Reads artifact bytes and verifies their ID format and SHA-256 digest.
    ///
    /// # Errors
    /// Returns [`NomatonError::Protocol`] on ID/digest mismatch or [`NomatonError::Io`].
    pub fn read_verified_artifact(&self, reference: &ArtifactRef) -> Result<Vec<u8>, NomatonError> {
        let expected_id = format!("{}-v{}", reference.key, reference.version);
        if reference.id.as_str() != expected_id {
            return Err(NomatonError::Protocol(format!(
                "artifact id `{}` does not match `{expected_id}`",
                reference.id
            )));
        }
        let bytes = fs::read(self.artifact_payload_path(&reference.key, reference.version))?;
        let actual = sha256_hex(&bytes);
        if actual != reference.content_sha256 {
            return Err(NomatonError::Protocol(format!(
                "artifact `{}` digest mismatch: expected {}, got {actual}",
                reference.id, reference.content_sha256
            )));
        }
        Ok(bytes)
    }

    /// Appends one compact JSON line to `dismissed_findings.jsonl`, truncating any
    /// crash-torn trailing partial line first and rolling back on write/`fsync` failure.
    ///
    /// # Errors
    /// Returns [`NomatonError::Io`], [`NomatonError::Json`], or [`NomatonError::Protocol`]
    /// if both persistence and rollback fail.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "exclusive borrow prevents concurrent in-process audit-log appends"
    )]
    pub fn append_dismissed<T: Serialize>(&mut self, value: &T) -> Result<(), NomatonError> {
        let path = self.dismissed_log_path();
        fs::create_dir_all(&self.run_dir)?;
        let mut buffer = serde_json::to_vec(value)?;
        buffer.push(b'\n');

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let offset = trim_torn_trailing_line(&mut file)?;
        file.seek(SeekFrom::Start(offset))?;

        let write_result = file
            .write_all(&buffer)
            .and_then(|()| file.sync_data())
            .and_then(|()| sync_dir_io(&self.run_dir));
        if let Err(error) = write_result {
            let rollback = file.set_len(offset).and_then(|()| file.sync_data());
            if let Err(rollback_error) = rollback {
                return Err(NomatonError::Protocol(format!(
                    "failed to append dismissed log ({error}) and rollback failed ({rollback_error})"
                )));
            }
            return Err(NomatonError::Io(error));
        }
        Ok(())
    }

    fn artifact_payload_path(&self, key: &ArtifactKey, version: NonZeroU32) -> PathBuf {
        self.run_dir
            .join("artifacts")
            .join(key.as_str())
            .join(format!("v{version}.bin"))
    }
}

impl Drop for LockedRunStore {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.lock_file);
    }
}

/// Computes the infallible lowercase 64-character SHA-256 hex digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> Sha256Hex {
    Sha256Hex::from_digest(Sha256::digest(bytes).into())
}

fn open_lock_file_rw(run_dir: &Path) -> Result<File, NomatonError> {
    let mut to_sync = Vec::new();
    let mut cursor = run_dir;
    while !cursor.exists() {
        to_sync.push(cursor.to_path_buf());
        let parent = parent_dir(cursor);
        if parent == cursor {
            break;
        }
        cursor = parent;
    }
    if !to_sync.is_empty() {
        fs::create_dir_all(run_dir)?;
        for created in &to_sync {
            sync_dir(created)?;
        }
        sync_dir(cursor)?;
    }
    let lock_path = run_dir.join(LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    sync_dir(run_dir)?;
    Ok(file)
}

fn trim_torn_trailing_line(file: &mut File) -> io::Result<u64> {
    let length = file.seek(SeekFrom::End(0))?;
    if length == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::Start(length - 1))?;
    let mut trailer = [0u8; 1];
    file.read_exact(&mut trailer)?;
    if trailer[0] == b'\n' {
        return Ok(length);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    let valid_end = contents
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1);
    let valid_len = u64::try_from(valid_end).unwrap_or(0);
    file.set_len(valid_len)?;
    file.sync_data()?;
    Ok(valid_len)
}

fn write_bytes_atomic(dest: &Path, bytes: &[u8]) -> Result<(), NomatonError> {
    let dir = parent_dir(dest);
    fs::create_dir_all(dir)?;
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.as_file_mut().write_all(bytes)?;
    temp.as_file_mut().sync_all()?;
    temp.persist(dest)
        .map_err(|error| NomatonError::Io(error.error))?;
    sync_dir(dir)?;
    Ok(())
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sync_dir(dir: &Path) -> Result<(), NomatonError> {
    sync_dir_io(dir)?;
    Ok(())
}

#[cfg(unix)]
fn sync_dir_io(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
const fn sync_dir_io(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use super::*;
    use crate::model::ArtifactVersionId;

    #[test]
    fn exclusive_lock_blocks_competing_try_open_until_dropped() {
        let temp = TempDir::new().unwrap();
        let exclusive = LockedRunStore::try_open(temp.path()).unwrap().unwrap();
        let contested = LockedRunStore::try_open(temp.path()).unwrap();
        drop(exclusive);
        let reacquired = LockedRunStore::try_open(temp.path()).unwrap();

        assert!(contested.is_none());
        assert!(reacquired.is_some());
    }

    #[test]
    fn artifact_payload_round_trips_and_rejects_tampering_or_id_mismatch() {
        let temp = TempDir::new().unwrap();
        let mut store = LockedRunStore::open(temp.path()).unwrap();
        let key = ArtifactKey::try_new("design").unwrap();
        let version = NonZeroU32::new(1).unwrap();
        store
            .write_artifact_payload(&key, version, b"v1 body")
            .unwrap();
        let reference = ArtifactRef {
            key,
            version,
            id: ArtifactVersionId::try_new("design-v1").unwrap(),
            content_sha256: sha256_hex(b"v1 body"),
        };
        let mismatched = ArtifactRef {
            id: ArtifactVersionId::try_new("design-v2").unwrap(),
            ..reference.clone()
        };
        let ok = store.read_verified_artifact(&reference).unwrap();
        fs::write(temp.path().join("artifacts/design/v1.bin"), b"tampered").unwrap();
        let bad_digest = store.read_verified_artifact(&reference);
        let bad_id = store.read_verified_artifact(&mismatched);

        assert_eq!(ok, b"v1 body");
        assert!(bad_digest.is_err());
        assert!(bad_id.is_err());
    }

    #[test]
    fn append_dismissed_trims_torn_trailing_line_before_appending() {
        let temp = TempDir::new().unwrap();
        let mut store = LockedRunStore::open(temp.path()).unwrap();
        fs::write(store.dismissed_log_path(), "{\"ok\":1}\n{\"torn\":").unwrap();
        store
            .append_dismissed(&serde_json::json!({"ok": 2}))
            .unwrap();
        let text = fs::read_to_string(store.dismissed_log_path()).unwrap();
        assert_eq!(text, "{\"ok\":1}\n{\"ok\":2}\n");
    }
}
