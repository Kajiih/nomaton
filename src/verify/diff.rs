//! Generic unified-diff parser and event walker shared by VCS summaries and anti-cheat.

use std::collections::BTreeSet;

const DIFF_NULL_PATH: &str = "/dev/null";
const OLD_PATH_PREFIX: &str = "a/";
const NEW_PATH_PREFIX: &str = "b/";
const BINARY_SEPARATOR: &str = " and ";
const OCTAL_ESCAPE_LEN: usize = 4;

/// Parsed summary of a unified diff against a baseline snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffSummary {
    /// Sorted workspace-relative paths modified, added, deleted, or renamed.
    pub changed_files: Vec<String>,
    /// Total added lines across all hunks.
    pub added_lines: usize,
    /// Total deleted lines across all hunks.
    pub deleted_lines: usize,
    /// Raw unified diff text.
    pub raw_diff: String,
}

impl DiffSummary {
    /// Returns total churn (`added_lines + deleted_lines`).
    #[must_use]
    pub const fn total_changed_lines(&self) -> usize {
        self.added_lines.saturating_add(self.deleted_lines)
    }
}

/// Structural event emitted while walking a Git-formatted unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffEvent<'a> {
    /// A file header (`diff --git`, `rename`, `Binary files`, `---`, or `+++`) referenced `path`.
    FileTouched {
        /// Workspace-relative path (unquoted, prefix-stripped).
        path: String,
    },
    /// A file was deleted (`deleted file mode` or `+++ /dev/null`).
    FileDeleted {
        /// Workspace-relative pre-image path.
        path: String,
    },
    /// A file was renamed from `from` to `to`.
    FileRenamed {
        /// Workspace-relative pre-image path.
        from: String,
        /// Workspace-relative post-image path.
        to: String,
    },
    /// A binary file changed contents without textual hunks.
    BinaryChanged {
        /// Workspace-relative pre-image path (if not `/dev/null`).
        old_path: Option<String>,
        /// Workspace-relative post-image path (if not `/dev/null`).
        new_path: Option<String>,
    },
    /// An added (`+`) line inside an active hunk.
    AddedLine {
        /// Workspace-relative post-image path.
        new_path: Option<String>,
        /// Line body excluding the leading `+`.
        body: &'a str,
    },
    /// A deleted (`-`) line inside an active hunk.
    DeletedLine {
        /// Workspace-relative pre-image path.
        old_path: Option<String>,
        /// Line body excluding the leading `-`.
        body: &'a str,
    },
}

/// Parses a Git-formatted unified diff into a [`DiffSummary`].
#[must_use]
pub fn parse_unified_diff(raw_diff: &str) -> DiffSummary {
    let mut changed_files = BTreeSet::new();
    let mut added_lines = 0usize;
    let mut deleted_lines = 0usize;

    walk_unified_diff(raw_diff, |event| match event {
        DiffEvent::FileTouched { path } | DiffEvent::FileDeleted { path } => {
            changed_files.insert(path);
        }
        DiffEvent::FileRenamed { from, to } => {
            changed_files.insert(from);
            changed_files.insert(to);
        }
        DiffEvent::BinaryChanged { old_path, new_path } => {
            if let Some(path) = old_path {
                changed_files.insert(path);
            }
            if let Some(path) = new_path {
                changed_files.insert(path);
            }
        }
        DiffEvent::AddedLine { .. } => {
            added_lines += 1;
        }
        DiffEvent::DeletedLine { .. } => {
            deleted_lines += 1;
        }
    });

    DiffSummary {
        changed_files: changed_files.into_iter().collect(),
        added_lines,
        deleted_lines,
        raw_diff: raw_diff.to_owned(),
    }
}

/// Walks a Git-formatted unified diff while tracking hunk line counts so body
/// lines beginning with `--- `, `+++ `, or `@@ ` cannot spoof headers.
pub fn walk_unified_diff<'a>(raw_diff: &'a str, mut emit: impl FnMut(DiffEvent<'a>)) {
    let mut state = WalkState::default();

    for line in raw_diff.lines() {
        if state.hunk.in_body() {
            if consume_hunk_line(&mut state, line, &mut emit) {
                continue;
            }
            state.hunk = HunkProgress::default();
        }

        if let Some(rest) = line.strip_prefix("diff --git ") {
            state.flush_file(&mut emit);
            state.reset_file();
            if let Some(pair) = parse_diff_git_paths(rest) {
                state.old_path = Some(pair.old_path.clone());
                state.new_path = Some(pair.new_path.clone());
                state.pending_git_pair = Some(pair);
            }
            continue;
        }
        if line.starts_with("deleted file mode ") {
            state.pending_deleted = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename from ") {
            state.rename_from = Some(unquote_git_path(rest));
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            let to = unquote_git_path(rest);
            let from = state
                .rename_from
                .take()
                .or_else(|| state.old_path.clone())
                .unwrap_or_else(|| to.clone());
            state.old_path = Some(from.clone());
            state.new_path = Some(to.clone());
            state.pending_git_pair = None;
            state.pending_old_path = None;
            state.renamed = true;
            emit(DiffEvent::FileRenamed { from, to });
            continue;
        }
        if let Some(binary) = parse_binary_diff_line(line) {
            if state.header_complete {
                state.flush_file(&mut emit);
                state.reset_file();
            }
            state.pending_git_pair = None;
            state.pending_old_path = None;
            let (old_path, new_path) = if state.renamed {
                (state.old_path.clone(), state.new_path.clone())
            } else if state.pending_deleted {
                state.pending_deleted = false;
                state.new_path = None;
                (state.old_path.clone().or(binary.old_path), None)
            } else {
                state.old_path.clone_from(&binary.old_path);
                state.new_path.clone_from(&binary.new_path);
                (binary.old_path, binary.new_path)
            };
            state.header_complete = true;
            emit(DiffEvent::BinaryChanged { old_path, new_path });
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            if state.header_complete || state.pending_old_path.is_some() {
                state.flush_file(&mut emit);
                state.reset_file();
            }
            let parsed = parse_header_path(rest, OLD_PATH_PREFIX);
            state.old_path.clone_from(&parsed);
            state.pending_git_pair = None;
            state.pending_old_path = parsed;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            state.handle_plus_header(rest, &mut emit);
            continue;
        }
        if let Some(header) = parse_hunk_header(line) {
            state.header_complete = true;
            state.hunk = HunkProgress::start(header);
        }
    }
    state.flush_file(&mut emit);
}

#[derive(Debug, Default)]
struct WalkState {
    old_path: Option<String>,
    new_path: Option<String>,
    rename_from: Option<String>,
    pending_git_pair: Option<GitPathPair>,
    pending_old_path: Option<String>,
    pending_deleted: bool,
    renamed: bool,
    header_complete: bool,
    hunk: HunkProgress,
}

impl WalkState {
    fn reset_file(&mut self) {
        self.old_path = None;
        self.new_path = None;
        self.rename_from = None;
        self.pending_git_pair = None;
        self.pending_old_path = None;
        self.pending_deleted = false;
        self.renamed = false;
        self.header_complete = false;
    }

    fn handle_plus_header<'a>(&mut self, rest: &str, emit: &mut impl FnMut(DiffEvent<'a>)) {
        let parsed = parse_header_path(rest, NEW_PATH_PREFIX);
        let pending_old = self.pending_old_path.take();
        self.pending_git_pair = None;
        self.header_complete = true;
        if let Some(path) = parsed {
            self.new_path = Some(path.clone());
            if !self.renamed {
                if let Some(old) = pending_old.filter(|old| old != &path) {
                    self.renamed = true;
                    emit(DiffEvent::FileRenamed {
                        from: old,
                        to: path,
                    });
                } else {
                    emit(DiffEvent::FileTouched { path });
                }
            }
        } else {
            self.new_path = None;
            self.pending_deleted = false;
            if let Some(old) = self.old_path.clone() {
                emit(DiffEvent::FileDeleted { path: old });
            }
        }
    }

    fn flush_file<'a>(&mut self, emit: &mut impl FnMut(DiffEvent<'a>)) {
        self.hunk = HunkProgress::default();
        let fallback_pair = self.pending_git_pair.take();
        let pending_old = self.pending_old_path.take();
        if self.pending_deleted {
            if let Some(old) = self.old_path.take() {
                emit(DiffEvent::FileDeleted { path: old });
            }
        } else if !self.renamed
            && let Some(old) = pending_old
        {
            emit(DiffEvent::FileTouched { path: old });
        } else if let Some(pair) = fallback_pair {
            let same = pair.old_path == pair.new_path;
            emit(DiffEvent::FileTouched {
                path: pair.old_path,
            });
            if !same {
                emit(DiffEvent::FileTouched {
                    path: pair.new_path,
                });
            }
        }
        self.pending_deleted = false;
    }
}

#[derive(Debug, Default)]
struct HunkProgress {
    old_remaining: usize,
    new_remaining: usize,
}

impl HunkProgress {
    const fn start(header: HunkHeader) -> Self {
        Self {
            old_remaining: header.old_count,
            new_remaining: header.new_count,
        }
    }

    const fn in_body(&self) -> bool {
        self.old_remaining > 0 || self.new_remaining > 0
    }
}

#[derive(Debug, Clone, Copy)]
struct HunkHeader {
    old_count: usize,
    new_count: usize,
}

fn consume_hunk_line<'a>(
    state: &mut WalkState,
    line: &'a str,
    emit: &mut impl FnMut(DiffEvent<'a>),
) -> bool {
    if let Some(body) = line.strip_prefix('+')
        && state.hunk.new_remaining > 0
    {
        emit(DiffEvent::AddedLine {
            new_path: state.new_path.clone(),
            body,
        });
        state.hunk.new_remaining -= 1;
        true
    } else if let Some(body) = line.strip_prefix('-')
        && state.hunk.old_remaining > 0
    {
        emit(DiffEvent::DeletedLine {
            old_path: state.old_path.clone(),
            body,
        });
        state.hunk.old_remaining -= 1;
        true
    } else if (line.starts_with(' ') || line.is_empty())
        && state.hunk.old_remaining > 0
        && state.hunk.new_remaining > 0
    {
        state.hunk.old_remaining -= 1;
        state.hunk.new_remaining -= 1;
        true
    } else {
        line.starts_with('\\')
    }
}

struct BinaryPaths {
    old_path: Option<String>,
    new_path: Option<String>,
}

#[derive(Debug)]
struct GitPathPair {
    old_path: String,
    new_path: String,
}

fn parse_hunk_header(line: &str) -> Option<HunkHeader> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, trailing) = rest.split_once(" @@")?;
    if !trailing.is_empty() && !trailing.starts_with(' ') {
        return None;
    }
    let (old_spec, new_spec) = ranges.split_once(" +")?;
    let old_count = parse_hunk_range_count(old_spec)?;
    let new_count = parse_hunk_range_count(new_spec)?;
    Some(HunkHeader {
        old_count,
        new_count,
    })
}

fn parse_hunk_range_count(spec: &str) -> Option<usize> {
    if let Some((raw_start, raw_count)) = spec.split_once(',') {
        let _ = raw_start.parse::<u32>().ok()?;
        raw_count.parse::<usize>().ok()
    } else {
        let _ = spec.parse::<u32>().ok()?;
        Some(1)
    }
}

fn parse_binary_diff_line(line: &str) -> Option<BinaryPaths> {
    let body = line
        .strip_prefix("Binary files ")?
        .strip_suffix(" differ")?;
    if let Some(right) = body.strip_prefix("/dev/null and ") {
        return Some(BinaryPaths {
            old_path: None,
            new_path: parse_header_path(right, NEW_PATH_PREFIX),
        });
    }
    if body.starts_with('"') {
        let first = take_quoted_token(body)?;
        let right = first.remainder.strip_prefix(BINARY_SEPARATOR)?;
        return Some(BinaryPaths {
            old_path: parse_unquoted_token(&first.value, OLD_PATH_PREFIX),
            new_path: parse_header_path(right, NEW_PATH_PREFIX),
        });
    }
    if let Some(shared) = split_symmetric_prefixed(body, BINARY_SEPARATOR) {
        return Some(BinaryPaths {
            old_path: Some(shared.to_owned()),
            new_path: Some(shared.to_owned()),
        });
    }
    if let Some(left) = body.strip_suffix(" and /dev/null") {
        return Some(BinaryPaths {
            old_path: parse_header_path(left, OLD_PATH_PREFIX),
            new_path: None,
        });
    }
    if let Some(split) = split_unquoted_then_quoted(body, BINARY_SEPARATOR) {
        return Some(BinaryPaths {
            old_path: parse_header_path(split.left, OLD_PATH_PREFIX),
            new_path: parse_unquoted_token(&split.right, NEW_PATH_PREFIX),
        });
    }
    let (left, right) = body.split_once(" and b/")?;
    Some(BinaryPaths {
        old_path: parse_header_path(left, OLD_PATH_PREFIX),
        new_path: Some(right.to_owned()),
    })
}

fn parse_header_path(raw: &str, prefix: &str) -> Option<String> {
    let without_tab = raw.split('\t').next().unwrap_or(raw);
    if without_tab == DIFF_NULL_PATH {
        return None;
    }
    parse_unquoted_token(&unquote_git_path(without_tab), prefix)
}

fn parse_unquoted_token(unquoted: &str, prefix: &str) -> Option<String> {
    if unquoted == DIFF_NULL_PATH {
        return None;
    }
    Some(unquoted.strip_prefix(prefix).unwrap_or(unquoted).to_owned())
}

fn parse_diff_git_paths(rest: &str) -> Option<GitPathPair> {
    if rest.starts_with('"') {
        let first = take_quoted_token(rest)?;
        let second_raw = first.remainder.strip_prefix(' ')?;
        let second = if second_raw.starts_with('"') {
            let token = take_quoted_token(second_raw)?;
            if !token.remainder.is_empty() {
                return None;
            }
            token.value
        } else {
            second_raw.to_owned()
        };
        return Some(GitPathPair {
            old_path: first
                .value
                .strip_prefix(OLD_PATH_PREFIX)
                .unwrap_or(&first.value)
                .to_owned(),
            new_path: second
                .strip_prefix(NEW_PATH_PREFIX)
                .unwrap_or(&second)
                .to_owned(),
        });
    }
    if let Some(shared) = split_symmetric_prefixed(rest, " ") {
        return Some(GitPathPair {
            old_path: shared.to_owned(),
            new_path: shared.to_owned(),
        });
    }
    if let Some(split) = split_unquoted_then_quoted(rest, " ") {
        return Some(GitPathPair {
            old_path: split
                .left
                .strip_prefix(OLD_PATH_PREFIX)
                .unwrap_or(split.left)
                .to_owned(),
            new_path: split
                .right
                .strip_prefix(NEW_PATH_PREFIX)
                .unwrap_or(&split.right)
                .to_owned(),
        });
    }
    let (left, right) = rest.split_once(" b/")?;
    Some(GitPathPair {
        old_path: left
            .strip_prefix(OLD_PATH_PREFIX)
            .unwrap_or(left)
            .to_owned(),
        new_path: right.to_owned(),
    })
}

fn split_symmetric_prefixed<'a>(input: &'a str, separator: &str) -> Option<&'a str> {
    let overhead = OLD_PATH_PREFIX.len() + separator.len() + NEW_PATH_PREFIX.len();
    if input.len() < overhead || !(input.len() - overhead).is_multiple_of(2) {
        return None;
    }
    let path_len = (input.len() - overhead) / 2;
    let mid_start = OLD_PATH_PREFIX.len() + path_len;
    let right_start = mid_start + separator.len() + NEW_PATH_PREFIX.len();
    if !input.is_char_boundary(mid_start) || !input.is_char_boundary(right_start) {
        return None;
    }
    if !input.starts_with(OLD_PATH_PREFIX) {
        return None;
    }
    let middle = &input[mid_start..right_start];
    let left = &input[OLD_PATH_PREFIX.len()..mid_start];
    let right = &input[right_start..];
    if middle.strip_prefix(separator) == Some(NEW_PATH_PREFIX) && left == right {
        Some(left)
    } else {
        None
    }
}

struct SplitQuoted<'a> {
    left: &'a str,
    right: String,
}

fn split_unquoted_then_quoted<'a>(input: &'a str, separator: &str) -> Option<SplitQuoted<'a>> {
    for (index, _) in input.match_indices(separator) {
        let candidate = &input[index + separator.len()..];
        if candidate.starts_with('"')
            && let Some(token) = take_quoted_token(candidate)
            && token.remainder.is_empty()
            && token.value.starts_with(NEW_PATH_PREFIX)
        {
            return Some(SplitQuoted {
                left: &input[..index],
                right: token.value,
            });
        }
    }
    None
}

struct QuotedToken<'a> {
    value: String,
    remainder: &'a str,
}

fn take_quoted_token(input: &str) -> Option<QuotedToken<'_>> {
    let bytes = input.as_bytes();
    if bytes.first().copied() != Some(b'"') {
        return None;
    }
    let mut index = 1usize;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            return Some(QuotedToken {
                value: unquote_git_path(&input[..=index]),
                remainder: &input[index + 1..],
            });
        }
        index += 1;
    }
    None
}

fn unquote_git_path(raw: &str) -> String {
    let Some(inner) = raw
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    else {
        return raw.to_owned();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\\' && index + 1 < bytes.len() {
            let next = bytes[index + 1];
            if (b'0'..=b'7').contains(&next)
                && index + OCTAL_ESCAPE_LEN <= bytes.len()
                && let Some(octal) =
                    std::str::from_utf8(&bytes[index + 1..index + OCTAL_ESCAPE_LEN])
                        .ok()
                        .and_then(|digits| u8::from_str_radix(digits, 8).ok())
            {
                out.push(octal);
                index += OCTAL_ESCAPE_LEN;
                continue;
            }
            let decoded = match next {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'\\' => b'\\',
                b'"' => b'"',
                other => other,
            };
            out.push(decoded);
            index += 2;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn handles_deletion_only_hunk_and_ignores_spoofed_hunk_headers() {
        let raw = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -4,2 +3,0 @@\n",
            "--- a/tests/core.rs\n",
            "-assert_eq!(1, 2);\n",
        );
        let summary = parse_unified_diff(raw);
        assert_eq!(summary.changed_files, vec![String::from("src/lib.rs")]);
        assert_eq!(summary.deleted_lines, 2);
        assert_eq!(summary.added_lines, 0);
        assert!(parse_hunk_header("@@ -bad,2 +3,0 @@").is_none());
    }

    #[test]
    fn captures_renames_binary_empty_deletes_and_quoted_paths() {
        let raw = concat!(
            "diff --git a/old.rs b/new.rs\n",
            "rename from old.rs\n",
            "rename to new.rs\n",
            "diff --git a/bin.dat b/bin.dat\n",
            "Binary files a/bin.dat and b/bin.dat differ\n",
            "diff --git a/empty.rs b/empty.rs\n",
            "deleted file mode 100644\n",
            "diff --git \"a/caf\\303\\251.rs\" \"b/caf\\303\\251.rs\"\n",
            "--- \"a/caf\\303\\251.rs\"\n",
            "+++ \"b/caf\\303\\251.rs\"\n",
            "@@ -1,0 +1,1 @@\n",
            "+fn ok() {}\n",
        );
        let summary = parse_unified_diff(raw);
        assert_eq!(
            summary.changed_files,
            vec!["bin.dat", "café.rs", "empty.rs", "new.rs", "old.rs"]
        );
    }

    #[test]
    fn handles_blank_context_lines_and_ambiguous_separators() {
        let raw = concat!(
            "diff --git a/dir b/file.rs b/dir b/file.rs\n",
            "--- a/dir b/file.rs\n",
            "+++ b/dir b/file.rs\n",
            "@@ -1,2 +1,3 @@\n",
            "\n",
            "+++ /dev/null\n",
            " keep\n",
            "diff --git a/a and b.png b/a and b.png\n",
            "Binary files a/a and b.png and b/a and b.png differ\n",
            "diff --git a/gone and now.png b/gone and now.png\n",
            "Binary files a/gone and now.png and /dev/null differ\n",
            "diff --git a/plain \"b/x\\ty\"\n",
            "rename from plain\n",
            "rename to \"x\\ty\"\n",
        );
        let summary = parse_unified_diff(raw);
        assert_eq!(
            summary.changed_files,
            vec![
                "a and b.png",
                "dir b/file.rs",
                "gone and now.png",
                "plain",
                "x\ty"
            ]
        );
        assert_eq!(summary.added_lines, 1);
        assert_eq!(summary.deleted_lines, 0);
    }

    #[test]
    fn excludes_deleted_and_renamed_preimages_and_guards_exhausted_hunk_sides() {
        let raw = concat!(
            "diff --git a/removed.rs b/removed.rs\n",
            "deleted file mode 100644\n",
            "--- a/removed.rs\n",
            "+++ /dev/null\n",
            "@@ -1,1 +0,0 @@\n",
            "-bye\n",
            "diff --git a/x b/y and b/z\n",
            "rename from x\n",
            "rename to y and /dev/null\n",
            "Binary files a/x and b/y and /dev/null differ\n",
            "diff --git a/x and /dev/null b/x and /dev/null\n",
            "Binary files a/x and /dev/null and b/x and /dev/null differ\n",
            "--- a/trunc.rs\n",
            "+++ b/trunc.rs\n",
            "@@ -0,0 +1,2 @@\n",
            "+a\n",
            "--- a/next.rs\n",
            "+++ b/next.rs\n",
        );
        let mut events = Vec::new();
        walk_unified_diff(raw, |event| events.push(event));
        assert!(events.contains(&DiffEvent::FileDeleted {
            path: String::from("removed.rs"),
        }));
        assert!(events.contains(&DiffEvent::FileRenamed {
            from: String::from("x"),
            to: String::from("y and /dev/null"),
        }));
        assert!(events.contains(&DiffEvent::FileTouched {
            path: String::from("next.rs"),
        }));
        assert!(!events.contains(&DiffEvent::FileTouched {
            path: String::from("removed.rs"),
        }));
    }

    #[test]
    fn plain_unified_diff_resets_rename_state_between_files() {
        let raw = concat!(
            "--- a/old.rs\n",
            "+++ b/new.rs\n",
            "@@ -1,1 +1,1 @@\n",
            "-a\n",
            "+b\n",
            "--- a/second.rs\n",
            "+++ b/second.rs\n",
            "@@ -1,1 +1,1 @@\n",
            "-c\n",
            "+d\n",
            "Binary files a/bin.dat and b/bin.dat differ\n",
        );
        let mut events = Vec::new();
        walk_unified_diff(raw, |event| events.push(event));
        assert!(events.contains(&DiffEvent::FileRenamed {
            from: String::from("old.rs"),
            to: String::from("new.rs"),
        }));
        assert!(events.contains(&DiffEvent::FileTouched {
            path: String::from("second.rs"),
        }));
        assert!(events.contains(&DiffEvent::BinaryChanged {
            old_path: Some(String::from("bin.dat")),
            new_path: Some(String::from("bin.dat")),
        }));
        assert!(!events.contains(&DiffEvent::FileTouched {
            path: String::from("old.rs"),
        }));
    }
}
