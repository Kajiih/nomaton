//! Layer 3 commit-scoped VCS snapshotting, diff extraction, and rollback (`jj` and `git`).
//!
//! - In `jj` repositories, snapshots force `jj status`, record the immutable
//!   `commit_id` (never the mutable `change_id`), and restore in a bounded loop
//!   until `jj diff --summary` is empty so files previously masked by a
//!   round-modified `.gitignore` are also purged.
//! - In `git` repositories, `capture_snapshot` seeds a temporary `GIT_INDEX_FILE`
//!   from the real index (preserving force-added tracked files), while
//!   `diff_since_snapshot` and `restore_snapshot` start from an empty temporary
//!   index populated via `git read-tree <tree_oid>`. Snapshots record both the
//!   non-ignored `manifest` and pre-existing `ignored_gitignores` bytes (so self-ignored
//!   directories such as `.venv` and `.pytest_cache` survive rollback), preserve
//!   mode-160000 gitlink directories (submodules and embedded repos), and leave
//!   the user's real `.git/index` untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use super::diff::{DiffSummary, parse_unified_diff};
use crate::model::{CommitId, NomatonError};

const JJ_DIR: &str = ".jj";
const GIT_DIR: &str = ".git";
const GITIGNORE_FILE: &str = ".gitignore";
const NESTED_GITIGNORE_GLOB: &str = "*/.gitignore";
const MAX_JJ_RESTORE_PASSES: usize = 4;

/// Supported repository VCS backends (`Jujutsu` wins for colocated repos).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcsKind {
    /// Jujutsu (`jj`), including `jj git init --colocate`.
    Jujutsu,
    /// Standalone Git (`git`).
    Git,
}

/// Immutable working-copy snapshot used for diff grounding and regression rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "vcs", rename_all = "snake_case")]
pub enum VcsSnapshot {
    /// Immutable `jj` commit ID of `@` captured after forcing a snapshot.
    Jujutsu {
        /// Immutable commit hash.
        commit_id: CommitId,
    },
    /// Temporary-index `git` tree OID plus pre-round non-ignored manifest, ignored `.gitignore`
    /// bytes, and per-gitlink inner worktree OIDs.
    Git {
        /// Tree OID produced by `git write-tree`.
        tree_oid: CommitId,
        /// Tracked and untracked non-ignored paths present before the round.
        manifest: BTreeSet<String>,
        /// Raw bytes of pre-existing ignored regular `.gitignore` files (outside `manifest`, such
        /// as `.venv/.gitignore`), keyed by normalized workspace-relative path. Omitting this field
        /// fails deserialization loudly so legacy snapshots cannot wipe self-ignored caches.
        ignored_gitignores: BTreeMap<String, Vec<u8>>,
        /// Per-gitlink (mode `160000`) pre-round inner worktree tree OID (`None` when uninitialized
        /// at capture time). Omitting this field fails deserialization loudly.
        gitlink_trees: BTreeMap<String, Option<CommitId>>,
    },
}

/// Detects whether `workspace` uses `jj` (preferred on colocated repos) or `git`.
///
/// # Errors
/// Returns [`NomatonError::Vcs`] if neither `.jj` nor `.git` exists.
pub fn detect_vcs(workspace: &Path) -> Result<VcsKind, NomatonError> {
    if workspace.join(JJ_DIR).exists() {
        Ok(VcsKind::Jujutsu)
    } else if workspace.join(GIT_DIR).exists() {
        Ok(VcsKind::Git)
    } else {
        Err(NomatonError::Vcs(format!(
            "`{}` is neither a jj nor a git repository",
            workspace.display()
        )))
    }
}

/// Captures an immutable snapshot of `workspace`.
///
/// # Errors
/// Returns [`NomatonError::Vcs`] or [`NomatonError::Io`] if VCS commands fail.
pub fn capture_snapshot(workspace: &Path) -> Result<VcsSnapshot, NomatonError> {
    match detect_vcs(workspace)? {
        VcsKind::Jujutsu => {
            run_jj(workspace, &["status"])?;
            let commit_raw = run_jj(
                workspace,
                &["log", "-r", "@", "-T", "commit_id", "--no-graph"],
            )?;
            let commit_id = CommitId::try_new(commit_raw.trim())?;
            Ok(VcsSnapshot::Jujutsu { commit_id })
        }
        VcsKind::Git => with_temp_git_index(workspace, IndexSeed::RealIndex, |index_file| {
            run_git(workspace, &["add", "-A"], Some(index_file))?;
            let tree_raw = run_git(workspace, &["write-tree"], Some(index_file))?;
            let tree_oid = CommitId::try_new(tree_raw.trim())?;
            let manifest = git_non_ignored_files(workspace, index_file)?;
            let mut ignored_gitignores = BTreeMap::new();
            for rel in git_all_gitignore_files(workspace, index_file)? {
                if !manifest.contains(&rel) && ancestors_are_real_dirs(workspace, &rel)? {
                    let full = workspace.join(&rel);
                    if fs::symlink_metadata(&full).is_ok_and(|meta| meta.file_type().is_file()) {
                        ignored_gitignores.insert(rel, fs::read(&full)?);
                    }
                }
            }
            let mut gitlink_trees = BTreeMap::new();
            for rel in git_gitlink_oids(workspace, index_file)?.into_keys() {
                let full = workspace.join(&rel);
                let inner_tree = if path_exists_no_follow(&full.join(GIT_DIR))? {
                    Some(capture_git_worktree_tree(&full)?)
                } else if dir_is_non_empty(&full)? {
                    return Err(NomatonError::Vcs(format!(
                        "gitlink `{rel}` is a non-empty non-git directory; refusing ambiguous snapshot"
                    )));
                } else {
                    None
                };
                gitlink_trees.insert(rel, inner_tree);
            }
            Ok(VcsSnapshot::Git {
                tree_oid,
                manifest,
                ignored_gitignores,
                gitlink_trees,
            })
        }),
    }
}

/// Restores `workspace` to `snapshot` without touching sibling workspaces or real Git indices.
///
/// # Errors
/// Returns [`NomatonError::Vcs`] or [`NomatonError::Io`] if any restoration step fails.
pub fn restore_snapshot(workspace: &Path, snapshot: &VcsSnapshot) -> Result<(), NomatonError> {
    match snapshot {
        VcsSnapshot::Jujutsu { commit_id } => {
            for _ in 0..MAX_JJ_RESTORE_PASSES {
                run_jj(workspace, &["restore", "--from", commit_id.as_str()])?;
                let remaining = run_jj(
                    workspace,
                    &["diff", "--summary", "-f", commit_id.as_str(), "-t", "@"],
                )?;
                if remaining.trim().is_empty() {
                    return Ok(());
                }
            }
            Err(NomatonError::Vcs(format!(
                "jj restore --from {commit_id} did not converge to a clean diff within {MAX_JJ_RESTORE_PASSES} passes"
            )))
        }
        VcsSnapshot::Git {
            tree_oid,
            manifest,
            ignored_gitignores,
            gitlink_trees,
        } => with_temp_git_index(workspace, IndexSeed::Empty, |index_file| {
            validate_git_snapshot_paths(manifest, ignored_gitignores, gitlink_trees)?;
            run_git(
                workspace,
                &["read-tree", tree_oid.as_str()],
                Some(index_file),
            )?;
            let gitlinks = git_gitlink_oids(workspace, index_file)?;
            restore_gitignores_first(workspace, manifest, ignored_gitignores, index_file)?;

            let current_files = git_non_ignored_files(workspace, index_file)?;
            for path in current_files {
                if !manifest.contains(&path) {
                    let full = workspace.join(&path);
                    remove_path_entry(&full)?;
                    prune_empty_parents(workspace, full.parent());
                }
            }

            clear_conflicting_manifest_types(workspace, manifest, &gitlinks)?;
            run_git(workspace, &["checkout-index", "-a", "-f"], Some(index_file))?;
            verify_gitlinks_unchanged(workspace, &gitlinks, gitlink_trees)?;
            Ok(())
        }),
    }
}

/// Computes the unified [`DiffSummary`] between `snapshot` and the current working copy.
///
/// # Errors
/// Returns [`NomatonError::Vcs`] if running the underlying diff command fails.
pub fn diff_since_snapshot(
    workspace: &Path,
    snapshot: &VcsSnapshot,
) -> Result<DiffSummary, NomatonError> {
    let raw_diff = match snapshot {
        VcsSnapshot::Jujutsu { commit_id } => run_jj(
            workspace,
            &["diff", "--git", "-f", commit_id.as_str(), "-t", "@"],
        )?,
        VcsSnapshot::Git { tree_oid, .. } => {
            with_temp_git_index(workspace, IndexSeed::Empty, |index_file| {
                run_git(
                    workspace,
                    &["read-tree", tree_oid.as_str()],
                    Some(index_file),
                )?;
                run_git(workspace, &["add", "-A"], Some(index_file))?;
                run_git(
                    workspace,
                    &[
                        "-c",
                        "core.quotepath=false",
                        "-c",
                        "diff.mnemonicPrefix=false",
                        "-c",
                        "diff.noprefix=false",
                        "-c",
                        "diff.suppressBlankEmpty=false",
                        "diff",
                        "--cached",
                        "--no-color",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--src-prefix=a/",
                        "--dst-prefix=b/",
                        "--no-renames",
                        "--submodule=short",
                        "--ignore-submodules=none",
                        tree_oid.as_str(),
                    ],
                    Some(index_file),
                )
            })?
        }
    };
    Ok(parse_unified_diff(&raw_diff))
}

/// Lists non-ignored workspace-relative file paths present in `snapshot`.
///
/// # Errors
/// Returns [`NomatonError::Vcs`] if querying `jj` fails.
pub fn list_snapshot_files(
    workspace: &Path,
    snapshot: &VcsSnapshot,
) -> Result<BTreeSet<String>, NomatonError> {
    match snapshot {
        VcsSnapshot::Git { manifest, .. } => Ok(manifest.clone()),
        VcsSnapshot::Jujutsu { commit_id } => {
            let raw = run_jj(workspace, &["file", "list", "-r", commit_id.as_str()])?;
            Ok(raw
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect())
        }
    }
}

fn restore_gitignores_first(
    workspace: &Path,
    manifest: &BTreeSet<String>,
    ignored_gitignores: &BTreeMap<String, Vec<u8>>,
    index_file: &OsStr,
) -> Result<(), NomatonError> {
    let current_gitignores = git_all_gitignore_files(workspace, index_file)?;
    for rel in current_gitignores {
        if !manifest.contains(&rel) && !ignored_gitignores.contains_key(&rel) {
            let full = workspace.join(&rel);
            remove_path_entry(&full)?;
            prune_empty_parents(workspace, full.parent());
        }
    }

    let manifest_ignores: Vec<&str> = manifest
        .iter()
        .filter(|path| is_gitignore_path(path))
        .map(String::as_str)
        .collect();
    if !manifest_ignores.is_empty() {
        for rel in &manifest_ignores {
            clear_conflicting_entry(workspace, rel, false)?;
        }
        let mut args = vec!["checkout-index", "-f", "--"];
        args.extend(manifest_ignores);
        run_git(workspace, &args, Some(index_file))?;
    }

    for (rel, bytes) in ignored_gitignores {
        if !ancestors_are_real_dirs(workspace, rel)? {
            continue;
        }
        let full = workspace.join(rel);
        let entry_meta = match fs::symlink_metadata(&full) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(NomatonError::Io(error)),
        };
        let parent_non_empty = match full.parent() {
            Some(parent) if parent != workspace => dir_is_non_empty(parent)?,
            _ => true,
        };
        let is_unchanged_regular = entry_meta
            .as_ref()
            .is_some_and(|meta| meta.file_type().is_file())
            && fs::read(&full).ok().as_deref() == Some(bytes);
        if (entry_meta.is_some() || parent_non_empty) && !is_unchanged_regular {
            // Unlink any existing entry (including symlinks, directories, or read-only files)
            // and persist via a sibling temp file so `restore_snapshot` never follows a symlink.
            remove_path_entry(&full)?;
            write_regular_file_atomic(&full, bytes)?;
        }
    }
    Ok(())
}

fn validate_git_snapshot_paths(
    manifest: &BTreeSet<String>,
    ignored_gitignores: &BTreeMap<String, Vec<u8>>,
    gitlink_trees: &BTreeMap<String, Option<CommitId>>,
) -> Result<(), NomatonError> {
    for rel in manifest
        .iter()
        .chain(ignored_gitignores.keys())
        .chain(gitlink_trees.keys())
    {
        if !is_safe_snapshot_rel_path(rel) {
            return Err(NomatonError::Vcs(format!(
                "git snapshot contains unsafe path `{rel}`"
            )));
        }
    }
    for rel in ignored_gitignores.keys() {
        if !is_gitignore_path(rel) {
            return Err(NomatonError::Vcs(format!(
                "git snapshot ignored_gitignores entry `{rel}` is not a `.gitignore` path"
            )));
        }
    }
    Ok(())
}

fn is_safe_snapshot_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.contains(['\0', '\\']) {
        return false;
    }
    let mut has_component = false;
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(segment) if !matches!(segment.to_str(), Some(GIT_DIR | JJ_DIR)) => {
                has_component = true;
            }
            _ => return false,
        }
    }
    has_component
}

fn ancestors_are_real_dirs(workspace: &Path, rel: &str) -> Result<bool, NomatonError> {
    let mut cursor = workspace.to_path_buf();
    let mut components = Path::new(rel).components().peekable();
    while let Some(component) = components.next() {
        if components.peek().is_none() {
            break;
        }
        cursor.push(component);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(NomatonError::Io(error)),
        }
    }
    Ok(true)
}

fn write_regular_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), NomatonError> {
    let parent = dest.parent().ok_or_else(|| {
        NomatonError::Vcs(format!("cannot determine parent for `{}`", dest.display()))
    })?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.as_file_mut().write_all(bytes)?;
    temp.persist(dest)
        .map_err(|error| NomatonError::Io(error.error))?;
    Ok(())
}

fn is_gitignore_path(path: &str) -> bool {
    path == GITIGNORE_FILE || path.ends_with("/.gitignore")
}

fn clear_conflicting_manifest_types(
    workspace: &Path,
    manifest: &BTreeSet<String>,
    gitlinks: &BTreeMap<String, String>,
) -> Result<(), NomatonError> {
    for rel in manifest {
        clear_conflicting_entry(workspace, rel, gitlinks.contains_key(rel))?;
    }
    Ok(())
}

fn verify_gitlinks_unchanged(
    workspace: &Path,
    gitlinks: &BTreeMap<String, String>,
    gitlink_trees: &BTreeMap<String, Option<CommitId>>,
) -> Result<(), NomatonError> {
    for (rel, expected_oid) in gitlinks {
        let full = workspace.join(rel);
        let is_real_dir = match fs::symlink_metadata(&full) {
            Ok(meta) => meta.file_type().is_dir(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(NomatonError::Io(error)),
        };
        let expected_inner = gitlink_trees.get(rel).and_then(Option::as_ref);
        let has_git_marker = is_real_dir && path_exists_no_follow(&full.join(GIT_DIR))?;
        match (expected_inner, has_git_marker) {
            (Some(expected_tree), true) => {
                let actual_head = run_git(&full, &["rev-parse", "HEAD"], None)?;
                if actual_head.trim() != expected_oid {
                    return Err(NomatonError::Vcs(format!(
                        "gitlink `{rel}` HEAD diverged ({} != {expected_oid}); refusing incomplete rollback",
                        actual_head.trim()
                    )));
                }
                let actual_tree = capture_git_worktree_tree(&full)?;
                if &actual_tree != expected_tree {
                    return Err(NomatonError::Vcs(format!(
                        "gitlink `{rel}` working tree diverged ({actual_tree} != {expected_tree}); refusing incomplete rollback"
                    )));
                }
            }
            (Some(_), false) => {
                return Err(NomatonError::Vcs(format!(
                    "populated gitlink `{rel}` is missing or replaced after rollback"
                )));
            }
            (None, true) => {
                return Err(NomatonError::Vcs(format!(
                    "uninitialized gitlink `{rel}` was unexpectedly populated; refusing incomplete rollback"
                )));
            }
            (None, false) => {
                if is_real_dir && dir_is_non_empty(&full)? {
                    return Err(NomatonError::Vcs(format!(
                        "gitlink `{rel}` was replaced by a non-empty non-git directory; refusing incomplete rollback"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn path_exists_no_follow(path: &Path) -> Result<bool, NomatonError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(NomatonError::Io(error)),
    }
}

fn dir_is_non_empty(dir: &Path) -> Result<bool, NomatonError> {
    match fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(NomatonError::Io(error)),
    }
}

fn capture_git_worktree_tree(repo: &Path) -> Result<CommitId, NomatonError> {
    with_temp_git_index(repo, IndexSeed::RealIndex, |index_file| {
        run_git(repo, &["add", "-A"], Some(index_file))?;
        let tree_raw = run_git(repo, &["write-tree"], Some(index_file))?;
        Ok(CommitId::try_new(tree_raw.trim())?)
    })
}

#[derive(Clone, Copy)]
enum IndexSeed {
    RealIndex,
    Empty,
}

fn with_temp_git_index<T>(
    workspace: &Path,
    seed: IndexSeed,
    run: impl FnOnce(&OsStr) -> Result<T, NomatonError>,
) -> Result<T, NomatonError> {
    let dir = TempDir::new()?;
    let index_path = dir.path().join("index");
    if matches!(seed, IndexSeed::RealIndex)
        && let Some(real_index) = resolve_real_git_index(workspace)?
        && real_index.is_file()
    {
        fs::copy(&real_index, &index_path)?;
    }
    run(index_path.as_os_str())
}

fn resolve_real_git_index(workspace: &Path) -> Result<Option<PathBuf>, NomatonError> {
    let raw = run_git(workspace, &["rev-parse", "--git-path", "index"], None)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    Ok(Some(if path.is_absolute() {
        path
    } else {
        workspace.join(path)
    }))
}

fn clear_conflicting_entry(
    workspace: &Path,
    rel: &str,
    is_gitlink: bool,
) -> Result<(), NomatonError> {
    let full = workspace.join(rel);
    if let Some(parent) = full.parent() {
        let mut cursor = parent;
        let mut ancestors = Vec::new();
        while cursor != workspace && cursor.starts_with(workspace) {
            ancestors.push(cursor);
            let Some(next) = cursor.parent() else {
                break;
            };
            cursor = next;
        }
        for ancestor in ancestors.into_iter().rev() {
            match fs::symlink_metadata(ancestor) {
                Ok(meta) if !meta.is_dir() => ignore_not_found(fs::remove_file(ancestor))?,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(NomatonError::Io(error)),
            }
        }
    }
    if is_gitlink {
        match fs::symlink_metadata(&full) {
            Ok(meta) if !meta.is_dir() => ignore_not_found(fs::remove_file(&full))?,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(NomatonError::Io(error)),
        }
        return Ok(());
    }
    match fs::symlink_metadata(&full) {
        Ok(meta) if meta.is_dir() => ignore_not_found(fs::remove_dir_all(&full))?,
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(NomatonError::Io(error)),
    }
    Ok(())
}

fn remove_path_entry(path: &Path) -> Result<(), NomatonError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => ignore_not_found(fs::remove_dir_all(path)),
        Ok(_) => ignore_not_found(fs::remove_file(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(NomatonError::Io(error)),
    }
}

fn ignore_not_found(result: io::Result<()>) -> Result<(), NomatonError> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(NomatonError::Io(error)),
    }
}

fn prune_empty_parents(workspace: &Path, start: Option<&Path>) {
    let mut cursor = start;
    while let Some(dir) = cursor {
        if dir == workspace || !dir.starts_with(workspace) {
            break;
        }
        if matches!(
            dir.file_name().and_then(|name| name.to_str()),
            Some(GIT_DIR | JJ_DIR)
        ) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cursor = dir.parent();
    }
}

fn git_gitlink_oids(
    workspace: &Path,
    index_file: &OsStr,
) -> Result<BTreeMap<String, String>, NomatonError> {
    let entries = git_ls_files_nul(workspace, &["ls-files", "--stage", "-z"], index_file)?;
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            let rest = meta.strip_prefix("160000 ")?;
            let oid = rest.split_whitespace().next()?;
            Some((path.to_owned(), oid.to_owned()))
        })
        .collect())
}

fn git_non_ignored_files(
    workspace: &Path,
    index_file: &OsStr,
) -> Result<BTreeSet<String>, NomatonError> {
    git_ls_files_nul(
        workspace,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        index_file,
    )
}

fn git_all_gitignore_files(
    workspace: &Path,
    index_file: &OsStr,
) -> Result<BTreeSet<String>, NomatonError> {
    git_ls_files_nul(
        workspace,
        &[
            "ls-files",
            "--cached",
            "--others",
            "-z",
            "--",
            GITIGNORE_FILE,
            NESTED_GITIGNORE_GLOB,
        ],
        index_file,
    )
}

fn git_ls_files_nul(
    workspace: &Path,
    args: &[&str],
    index_file: &OsStr,
) -> Result<BTreeSet<String>, NomatonError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(workspace)
        .env("GIT_INDEX_FILE", index_file)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(NomatonError::Vcs(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let mut files = BTreeSet::new();
    for slice in output.stdout.split(|&byte| byte == 0) {
        if slice.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(slice).map_err(|_| {
            NomatonError::Vcs(String::from(
                "git ls-files returned a non-UTF-8 path; refusing lossy rollback",
            ))
        })?;
        files.insert(path.to_owned());
    }
    Ok(files)
}

fn run_jj(workspace: &Path, args: &[&str]) -> Result<String, NomatonError> {
    let mut full_args = Vec::with_capacity(args.len() + 2);
    full_args.push("--no-pager");
    full_args.push("--color=never");
    full_args.extend_from_slice(args);
    run_vcs(workspace, "jj", &full_args, None)
}

fn run_git(
    workspace: &Path,
    args: &[&str],
    index_file: Option<&OsStr>,
) -> Result<String, NomatonError> {
    run_vcs(workspace, "git", args, index_file)
}

fn run_vcs(
    workspace: &Path,
    program: &str,
    args: &[&str],
    git_index_file: Option<&OsStr>,
) -> Result<String, NomatonError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::null());
    if let Some(index) = git_index_file {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(NomatonError::Vcs(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use super::*;

    fn run_ok(dir: &Path, program: &str, args: &[&str]) {
        let status = Command::new(program)
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        status.success().then_some(()).unwrap();
    }

    fn init_git(repo: &Path) {
        run_ok(repo, "git", &["init", "-q"]);
        run_ok(repo, "git", &["config", "user.email", "test@example.com"]);
        run_ok(repo, "git", &["config", "user.name", "Test"]);
        fs::write(repo.join(".gitignore"), "ignored.log\n").unwrap();
        fs::write(repo.join("keep.txt"), "baseline\n").unwrap();
        fs::create_dir_all(repo.join("dir")).unwrap();
        fs::write(repo.join("dir/file.txt"), "nested\n").unwrap();
        fs::write(repo.join("ignored.log"), "cache\n").unwrap();
        fs::create_dir_all(repo.join(".venv")).unwrap();
        fs::write(repo.join(".venv/.gitignore"), "*\n").unwrap();
        fs::write(repo.join(".venv/marker"), "keep-venv\n").unwrap();
        run_ok(
            repo,
            "git",
            &["add", ".gitignore", "keep.txt", "dir/file.txt"],
        );
        run_ok(repo, "git", &["commit", "-q", "-m", "init"]);
    }

    fn new_git_repo() -> TempDir {
        let temp = TempDir::new().unwrap();
        init_git(temp.path());
        temp
    }

    #[test]
    fn git_restore_preserves_self_ignored_venv_and_real_staged_index() {
        let temp = new_git_repo();
        let repo = temp.path();
        fs::write(repo.join("staged.txt"), "user-staged\n").unwrap();
        run_ok(repo, "git", &["add", "staged.txt"]);
        let snapshot = capture_snapshot(repo).unwrap();

        fs::write(repo.join("keep.txt"), "broken\n").unwrap();
        fs::write(repo.join("stray.rs"), "bad\n").unwrap();
        restore_snapshot(repo, &snapshot).unwrap();

        let cached = run_git(repo, &["diff", "--cached", "--name-only"], None).unwrap();
        assert_eq!(cached.trim(), "staged.txt");
        assert_eq!(
            fs::read_to_string(repo.join(".venv/marker")).unwrap(),
            "keep-venv\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join("ignored.log")).unwrap(),
            "cache\n"
        );
        assert!(!repo.join("stray.rs").exists());
    }

    #[test]
    fn git_restore_handles_dir_to_file_collision_and_new_nested_gitignore() {
        let temp = new_git_repo();
        let repo = temp.path();
        let snapshot = capture_snapshot(repo).unwrap();

        fs::remove_dir_all(repo.join("dir")).unwrap();
        fs::write(repo.join("dir"), "now-a-file").unwrap();
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::write(repo.join("sub/.gitignore"), "*\n").unwrap();
        fs::write(repo.join("sub/hidden.rs"), "sneaky\n").unwrap();
        restore_snapshot(repo, &snapshot).unwrap();

        assert_eq!(
            fs::read_to_string(repo.join("dir/file.txt")).unwrap(),
            "nested\n"
        );
        assert!(!repo.join("sub").exists());
    }

    #[test]
    fn git_snapshot_preserves_force_added_tracked_file() {
        let temp = new_git_repo();
        let repo = temp.path();
        fs::write(repo.join("forced.log"), "orig\n").unwrap();
        fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
        run_ok(repo, "git", &["add", "-f", "forced.log", ".gitignore"]);
        run_ok(repo, "git", &["commit", "-q", "-m", "force-add"]);
        let snapshot = capture_snapshot(repo).unwrap();

        fs::write(repo.join("forced.log"), "mutated\n").unwrap();
        restore_snapshot(repo, &snapshot).unwrap();
        assert_eq!(
            fs::read_to_string(repo.join("forced.log")).unwrap(),
            "orig\n"
        );
    }

    #[test]
    fn jj_snapshot_uses_immutable_commit_id_and_purges_gitignore_masked_stray() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path();
        run_ok(repo, "jj", &["git", "init", "--colocate", "."]);
        fs::write(repo.join("keep.txt"), "baseline\n").unwrap();
        let snapshot = capture_snapshot(repo).unwrap();
        let change_id = run_jj(repo, &["log", "-r", "@", "-T", "change_id", "--no-graph"]).unwrap();
        let VcsSnapshot::Jujutsu { ref commit_id } = snapshot else {
            panic!("expected Jujutsu snapshot");
        };

        fs::write(repo.join(".gitignore"), "hidden.rs\n").unwrap();
        fs::write(repo.join("hidden.rs"), "sneaky\n").unwrap();
        fs::write(repo.join("keep.txt"), "broken\n").unwrap();
        restore_snapshot(repo, &snapshot).unwrap();

        assert_ne!(commit_id.as_str(), change_id.trim());
        assert_eq!(
            fs::read_to_string(repo.join("keep.txt")).unwrap(),
            "baseline\n"
        );
        assert!(!repo.join("hidden.rs").exists());
    }

    fn new_git_repo_with_gitlink(file_name: &str, body: &str) -> TempDir {
        let temp = new_git_repo();
        let repo = temp.path();
        let sub = repo.join("vendor/sub");
        fs::create_dir_all(&sub).unwrap();
        run_ok(&sub, "git", &["init", "-q"]);
        run_ok(&sub, "git", &["config", "user.email", "test@example.com"]);
        run_ok(&sub, "git", &["config", "user.name", "Test"]);
        fs::write(sub.join(file_name), body).unwrap();
        run_ok(&sub, "git", &["add", file_name]);
        run_ok(&sub, "git", &["commit", "-q", "-m", "sub-init"]);
        run_ok(repo, "git", &["add", "vendor/sub"]);
        run_ok(repo, "git", &["commit", "-q", "-m", "add-gitlink"]);
        temp
    }

    #[test]
    fn git_restore_preserves_embedded_repo_gitlink_directory() {
        let temp = new_git_repo_with_gitlink("marker.txt", "keep-submodule\n");
        let repo = temp.path();
        let sub = repo.join("vendor/sub");

        let snapshot = capture_snapshot(repo).unwrap();
        fs::write(repo.join("keep.txt"), "dirty\n").unwrap();
        restore_snapshot(repo, &snapshot).unwrap();

        assert_eq!(
            fs::read_to_string(sub.join("marker.txt")).unwrap(),
            "keep-submodule\n"
        );
        assert!(sub.join(".git").exists());
    }

    #[test]
    fn git_diff_tracks_pre_round_untracked_file_masked_by_gitignore() {
        let temp = new_git_repo();
        let repo = temp.path();
        fs::write(repo.join("note.txt"), "v1\n").unwrap();
        let snapshot = capture_snapshot(repo).unwrap();

        fs::write(repo.join(".gitignore"), "ignored.log\nnote.txt\n").unwrap();
        fs::write(repo.join("note.txt"), "pub fn leaked() {}\n").unwrap();
        let diff = diff_since_snapshot(repo, &snapshot).unwrap();

        assert!(diff.raw_diff.contains("+pub fn leaked() {}"));
        assert!(super::super::anticheat::is_sensitive_diff(&diff));
    }

    #[test]
    fn git_restore_recovers_deleted_ignored_gitignore_and_rejects_legacy_snapshot() {
        let temp = new_git_repo();
        let repo = temp.path();
        let snapshot = capture_snapshot(repo).unwrap();

        fs::remove_file(repo.join(".venv/.gitignore")).unwrap();
        restore_snapshot(repo, &snapshot).unwrap();
        let legacy: Result<VcsSnapshot, _> =
            serde_json::from_str(r#"{"vcs":"git","tree_oid":"0123456789abcdef","manifest":[]}"#);

        assert_eq!(
            fs::read_to_string(repo.join(".venv/.gitignore")).unwrap(),
            "*\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join(".venv/marker")).unwrap(),
            "keep-venv\n"
        );
        assert!(legacy.is_err());
    }

    #[test]
    fn git_restore_fails_loudly_when_gitlink_head_diverges() {
        let temp = new_git_repo_with_gitlink("m", "1\n");
        let repo = temp.path();
        let sub = repo.join("vendor/sub");
        let snapshot = capture_snapshot(repo).unwrap();

        fs::write(sub.join("m"), "2\n").unwrap();
        run_ok(&sub, "git", &["commit", "-aq", "-m", "c2"]);
        let error = restore_snapshot(repo, &snapshot).unwrap_err().to_string();
        assert!(error.contains("diverged"));
    }

    #[test]
    fn git_restore_never_follows_symlinked_ignored_gitignore() {
        let temp = new_git_repo();
        let outside = TempDir::new().unwrap();
        let victim = outside.path().join("victim.txt");
        fs::write(&victim, "untouched\n").unwrap();
        let repo = temp.path();
        let snapshot = capture_snapshot(repo).unwrap();

        fs::remove_file(repo.join(".venv/.gitignore")).unwrap();
        std::os::unix::fs::symlink(&victim, repo.join(".venv/.gitignore")).unwrap();
        restore_snapshot(repo, &snapshot).unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched\n");
        assert!(
            fs::symlink_metadata(repo.join(".venv/.gitignore"))
                .unwrap()
                .file_type()
                .is_file()
        );
        assert_eq!(
            fs::read_to_string(repo.join(".venv/.gitignore")).unwrap(),
            "*\n"
        );
    }

    #[test]
    fn git_restore_fails_loudly_on_uncommitted_gitlink_edit() {
        let temp = new_git_repo_with_gitlink("m", "1\n");
        let repo = temp.path();
        let sub = repo.join("vendor/sub");
        let snapshot = capture_snapshot(repo).unwrap();

        fs::write(sub.join("m"), "dirty-uncommitted\n").unwrap();
        let error = restore_snapshot(repo, &snapshot).unwrap_err().to_string();
        assert!(error.contains("working tree diverged"));
    }

    #[rstest::rstest]
    #[case("../escape/.gitignore")]
    #[case("/etc/.gitignore")]
    #[case(".git/.gitignore")]
    #[case("not-a-gitignore.txt")]
    fn git_restore_rejects_unsafe_snapshot_paths(#[case] bad_path: &str) {
        let workspace = TempDir::new().unwrap();
        let snapshot = VcsSnapshot::Git {
            tree_oid: CommitId::try_new("0123456789abcdef0123456789abcdef01234567").unwrap(),
            manifest: BTreeSet::new(),
            ignored_gitignores: BTreeMap::from([(bad_path.to_owned(), b"*\n".to_vec())]),
            gitlink_trees: BTreeMap::new(),
        };
        assert!(restore_snapshot(workspace.path(), &snapshot).is_err());
    }

    #[test]
    fn git_capture_rejects_non_empty_non_git_gitlink() {
        let temp = new_git_repo_with_gitlink("stray", "1\n");
        fs::remove_dir_all(temp.path().join("vendor/sub/.git")).unwrap();
        let error = capture_snapshot(temp.path()).unwrap_err().to_string();
        assert!(error.contains("non-empty non-git directory"));
    }
}
