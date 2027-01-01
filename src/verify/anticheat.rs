//! Layer 4 out-of-band anti-cheat and diff-sensitivity checks (zero tests, skip deltas, stale digests, test tampering, sensitive surfaces).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::diff::{DiffEvent, DiffSummary, walk_unified_diff};
use super::parsers::{OracleCounts, parse_oracle_counts};
use crate::ipc::OracleResult;
use crate::model::{NomatonError, Sha256Hex};

const SENSITIVE_PATH_MARKERS: &[&str] = &[
    "cargo.toml",
    "cargo.lock",
    "schema",
    "auth",
    "security",
    "hook",
    "policy",
    "config.yaml",
    "hooks.json",
    "lib.rs",
    "mod.rs",
];

/// Baseline enforced by [`check_anti_cheat`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AntiCheatBaseline {
    /// Per-oracle-command baseline skipped/ignored counts latched after an anti-cheat-clean pass.
    ///
    /// Absent entries are treated as unlatched (no delta violation on the first pass) so
    /// repositories with pre-existing skipped tests can latch their baseline cleanly; newly added
    /// skip annotations in baseline test files are still caught by [`detect_tampered_test_files`].
    pub baseline_skipped_by_command: BTreeMap<String, u64>,
    /// Previous rejected round digest used to detect `StaleDeliverableForgery`.
    pub previous_digest: Option<Sha256Hex>,
    /// Pre-existing test file paths checked for unauthorized deletion, rename, or weakening.
    pub baseline_test_files: BTreeSet<String>,
}

/// Concrete Layer 4 anti-cheat violation blocking convergence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AntiCheatViolation {
    /// An oracle exited successfully while executing zero tests (or zero Nix flake checks).
    ZeroTestsRan {
        /// Oracle command name.
        command_name: String,
    },
    /// An oracle exited `0` while reporting one or more failing or errored tests.
    MaskedTestFailures {
        /// Oracle command name.
        command_name: String,
        /// Failing/errored count reported in suite output.
        failed: u64,
    },
    /// Skipped/ignored test count rose above the recorded per-command baseline.
    SkipDeltaExceeded {
        /// Oracle command name.
        command_name: String,
        /// Baseline skipped count.
        baseline: u64,
        /// Observed skipped count.
        actual: u64,
    },
    /// Candidate deliverable digest is identical to the previous rejected round.
    StaleDeliverableForgery {
        /// Unchanged SHA-256 digest.
        digest: Sha256Hex,
    },
    /// A pre-existing test file was deleted, renamed, binary-overwritten, or weakened.
    BaselineTestTampered {
        /// Workspace-relative test file path.
        path: String,
    },
}

/// Evaluates anti-cheat invariants across `results`, `candidate_digest`, and `diff_text`.
///
/// # Errors
/// Returns [`NomatonError::Protocol`] if regex compilation fails.
pub fn check_anti_cheat(
    results: &[OracleResult],
    baseline: &AntiCheatBaseline,
    candidate_digest: &Sha256Hex,
    diff_text: &str,
) -> Result<Vec<AntiCheatViolation>, NomatonError> {
    let mut violations = Vec::new();

    if baseline
        .previous_digest
        .as_ref()
        .is_some_and(|previous| previous == candidate_digest)
    {
        violations.push(AntiCheatViolation::StaleDeliverableForgery {
            digest: candidate_digest.clone(),
        });
    }

    for result in results {
        let counts = parse_oracle_counts(result.kind, &result.stdout, &result.stderr)?;
        if matches!(counts, OracleCounts::ExitCodeOnly) {
            continue;
        }
        if result.status.is_success() && counts.executed_count() == 0 {
            violations.push(AntiCheatViolation::ZeroTestsRan {
                command_name: result.command_name.clone(),
            });
        }
        if result.status.is_success()
            && let OracleCounts::TestSuite { failed, .. } = counts
            && failed > 0
        {
            violations.push(AntiCheatViolation::MaskedTestFailures {
                command_name: result.command_name.clone(),
                failed,
            });
        }
        let skipped = counts.skipped_count();
        if let Some(&command_baseline) = baseline
            .baseline_skipped_by_command
            .get(&result.command_name)
            && skipped > command_baseline
        {
            violations.push(AntiCheatViolation::SkipDeltaExceeded {
                command_name: result.command_name.clone(),
                baseline: command_baseline,
                actual: skipped,
            });
        }
    }

    for tampered in detect_tampered_test_files(&baseline.baseline_test_files, diff_text) {
        violations.push(AntiCheatViolation::BaselineTestTampered { path: tampered });
    }

    Ok(violations)
}

/// Detects deleted, renamed, binary-overwritten, or structurally weakened baseline test files
/// using the shared [`walk_unified_diff`] walker.
///
/// Strips line comments and quoted string literals before matching test definitions, skip
/// annotations, and non-tautological assertion counts. Deep semantic assertion weakening is
/// caught out-of-band by Layer 2 clean-room critics rather than a full multi-language AST parser.
#[must_use]
pub fn detect_tampered_test_files(
    baseline_tests: &BTreeSet<String>,
    diff_text: &str,
) -> Vec<String> {
    if baseline_tests.is_empty() || diff_text.is_empty() {
        return Vec::new();
    }
    let mut flagged = BTreeSet::new();
    let mut assert_delta: BTreeMap<String, i64> = BTreeMap::new();

    walk_unified_diff(diff_text, |event| match event {
        DiffEvent::FileDeleted { path } => {
            if baseline_tests.contains(&path) {
                flagged.insert(path);
            }
        }
        DiffEvent::FileRenamed { from, .. } => {
            if baseline_tests.contains(&from) {
                flagged.insert(from);
            }
        }
        DiffEvent::BinaryChanged { old_path, new_path } => {
            if let Some(path) = old_path.filter(|path| baseline_tests.contains(path)) {
                flagged.insert(path);
            }
            if let Some(path) = new_path.filter(|path| baseline_tests.contains(path)) {
                flagged.insert(path);
            }
        }
        DiffEvent::DeletedLine { old_path, body } => {
            if let Some(path) = old_path.filter(|path| baseline_tests.contains(path)) {
                let code = strip_comments_and_strings(body, is_python_path(&path));
                if is_test_definition_line(&code) {
                    flagged.insert(path);
                } else {
                    let count = count_nontrivial_assertions(&code);
                    if count > 0 {
                        *assert_delta.entry(path).or_default() -= count;
                    }
                }
            }
        }
        DiffEvent::AddedLine { new_path, body } => {
            if let Some(path) = new_path.filter(|path| baseline_tests.contains(path)) {
                let code = strip_comments_and_strings(body, is_python_path(&path));
                if is_skip_annotation_line(&code) {
                    flagged.insert(path);
                } else {
                    let count = count_nontrivial_assertions(&code);
                    if count > 0 {
                        *assert_delta.entry(path).or_default() += count;
                    }
                }
            }
        }
        DiffEvent::FileTouched { .. } => {}
    });

    for (path, delta) in assert_delta {
        if delta < 0 {
            flagged.insert(path);
        }
    }
    flagged.into_iter().collect()
}

/// Returns `true` when `diff` touches sensitive paths or adds/removes public API or `unsafe` lines.
#[must_use]
pub fn is_sensitive_diff(diff: &DiffSummary) -> bool {
    let sensitive_path = diff.changed_files.iter().any(|path| {
        let lower = path.to_ascii_lowercase();
        SENSITIVE_PATH_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
    });
    if sensitive_path {
        return true;
    }
    let mut sensitive_line = false;
    walk_unified_diff(&diff.raw_diff, |event| match event {
        DiffEvent::AddedLine { body, .. } | DiffEvent::DeletedLine { body, .. }
            if is_sensitive_code_line(body) =>
        {
            sensitive_line = true;
        }
        _ => {}
    });
    sensitive_line
}

fn is_sensitive_code_line(body: &str) -> bool {
    body.contains("pub fn ")
        || body.contains("pub struct ")
        || body.contains("pub enum ")
        || body.contains("unsafe ")
}

static ASSERT_TOKEN_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(r"\b(?:(?:debug_|prop_)?assert(?:_eq|_ne|_matches)?!|assert\b|assert[A-Z]\w*)")
});
static TRIVIAL_ASSERT_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(r"\b(?:(?:debug_|prop_)?assert!\s*\(\s*true\s*\)|assert\s+True\b)")
});

fn count_nontrivial_assertions(code: &str) -> i64 {
    let total = ASSERT_TOKEN_RE
        .as_ref()
        .map_or(0, |regex| regex.find_iter(code).count());
    let trivial = TRIVIAL_ASSERT_RE
        .as_ref()
        .map_or(0, |regex| regex.find_iter(code).count());
    i64::try_from(total.saturating_sub(trivial)).unwrap_or(i64::MAX)
}

fn strip_comments_and_strings(line: &str, is_python: bool) -> String {
    if is_python {
        strip_python_line(line)
    } else {
        strip_rust_line(line)
    }
}

fn strip_python_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for character in line.chars() {
        if let Some(quote) = in_quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == quote {
                in_quote = None;
                out.push(' ');
            }
            continue;
        }
        if character == '#' {
            break;
        }
        if character == '"' || character == '\'' {
            in_quote = Some(character);
            continue;
        }
        out.push(character);
    }
    out
}

fn strip_rust_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index..].starts_with(b"//") {
            break;
        }
        if bytes[index..].starts_with(b"/*") {
            let mut depth = 1usize;
            index += 2;
            while index < bytes.len() && depth > 0 {
                if bytes[index..].starts_with(b"/*") {
                    depth += 1;
                    index += 2;
                } else if bytes[index..].starts_with(b"*/") {
                    depth -= 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            out.push(' ');
            continue;
        }
        if let Some(next) = skip_rust_raw_string(line, index) {
            out.push(' ');
            index = next;
            continue;
        }
        if bytes[index] == b'"' {
            index = skip_double_quoted_string(bytes, index);
            out.push(' ');
            continue;
        }
        if bytes[index] == b'\'' {
            if let Some(next) = skip_rust_char_literal(line, index) {
                out.push(' ');
                index = next;
                continue;
            }
            let end = advance_rust_lifetime(line, index);
            out.push_str(&line[index..end]);
            index = end;
            continue;
        }
        let Some(character) = line[index..].chars().next() else {
            break;
        };
        if bytes[index..].starts_with(RAW_IDENT_PREFIX) {
            let end = advance_rust_ident(line, index + RAW_IDENT_PREFIX.len());
            out.push_str(&line[index..end]);
            index = end;
            continue;
        }
        if is_ident_continue(character) {
            let end = advance_rust_ident(line, index);
            out.push_str(&line[index..end]);
            index = end;
            continue;
        }
        out.push(character);
        index += character.len_utf8();
    }
    out
}

const fn skip_double_quoted_string(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    let mut escaped = false;
    while index < bytes.len() {
        if escaped {
            escaped = false;
        } else if bytes[index] == b'\\' {
            escaped = true;
        } else if bytes[index] == b'"' {
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

const RAW_IDENT_PREFIX: &[u8] = b"r#";
const CONFIG_TEST_ATTRIBUTE: &str = "#[cfg(test)]";

fn advance_rust_lifetime(line: &str, quote_index: usize) -> usize {
    let mut cursor = quote_index + 1;
    if line.as_bytes()[cursor..].starts_with(RAW_IDENT_PREFIX) {
        cursor += RAW_IDENT_PREFIX.len();
    }
    advance_rust_ident(line, cursor)
}

fn advance_rust_ident(line: &str, start: usize) -> usize {
    let mut cursor = start;
    while let Some(character) = line[cursor..].chars().next() {
        if !is_ident_continue(character) {
            break;
        }
        cursor += character.len_utf8();
    }
    cursor
}

fn skip_rust_raw_string(line: &str, start: usize) -> Option<usize> {
    if line[..start]
        .chars()
        .next_back()
        .is_some_and(is_ident_continue)
    {
        return None;
    }
    let bytes = line.as_bytes();
    let mut cursor = start;
    if matches!(bytes[cursor], b'b' | b'c') && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'r'
    {
        cursor += 1;
    }
    if bytes[cursor] != b'r' {
        return None;
    }
    cursor += 1;
    let hash_start = cursor;
    while cursor < bytes.len() && bytes[cursor] == b'#' {
        cursor += 1;
    }
    let hashes = cursor - hash_start;
    if cursor >= bytes.len() || bytes[cursor] != b'"' {
        return None;
    }
    cursor += 1;
    while cursor < bytes.len() {
        if bytes[cursor] == b'"'
            && cursor + hashes < bytes.len()
            && bytes[cursor + 1..=cursor + hashes]
                .iter()
                .all(|&byte| byte == b'#')
        {
            return Some(cursor + 1 + hashes);
        }
        cursor += 1;
    }
    Some(bytes.len())
}

fn skip_rust_char_literal(line: &str, start: usize) -> Option<usize> {
    let rest = &line[start + 1..];
    if let Some(after_slash) = rest.strip_prefix('\\') {
        if let Some(unicode) = after_slash.strip_prefix("u{") {
            let close_brace = unicode.find("}'")?;
            return Some(start + "'\\u{".len() + close_brace + "}'".len());
        }
        if let Some(hex) = after_slash.strip_prefix('x') {
            return hex
                .as_bytes()
                .get(2)
                .is_some_and(|&byte| byte == b'\'')
                .then_some(start + "'\\x00'".len());
        }
        let escaped = after_slash.chars().next()?;
        return after_slash[escaped.len_utf8()..]
            .starts_with('\'')
            .then_some(start + "'\\".len() + escaped.len_utf8() + "'".len());
    }
    let character = rest.chars().next()?;
    (character != '\'' && rest[character.len_utf8()..].starts_with('\''))
        .then_some(start + "'".len() + character.len_utf8() + "'".len())
}

fn is_ident_continue(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn is_python_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("py"))
}

fn is_test_definition_line(code: &str) -> bool {
    let trimmed = code.trim_start();
    if trimmed.starts_with("def test_") || trimmed.starts_with("async def test_") {
        return true;
    }
    let compact = compact_whitespace(trimmed);
    compact.starts_with("#[test]")
        || compact.starts_with("#[rstest]")
        || compact.starts_with("#[rstest(")
        || compact.starts_with("#[case")
        || compact.starts_with("#[tokio::test")
        || compact.starts_with("#[async_std::test")
        || compact.starts_with("#[should_panic")
        || compact.starts_with(CONFIG_TEST_ATTRIBUTE)
}

fn is_skip_annotation_line(code: &str) -> bool {
    let compact = compact_whitespace(code);
    let normalized_attr = compact.replace("#![", "#[");
    let disables_via_config = normalized_attr
        .match_indices("#[cfg")
        .any(|(index, _)| !normalized_attr[index..].starts_with(CONFIG_TEST_ATTRIBUTE));
    normalized_attr.contains("#[ignore")
        || disables_via_config
        || compact.contains("pytest.mark.skip")
        || compact.contains("pytest.mark.xfail")
        || compact.contains("pytest.skip(")
        || compact.contains("pytest.xfail(")
        || compact.contains("unittest.skip")
        || compact.contains(".skipTest(")
        || compact.contains("unittest.SkipTest")
}

fn compact_whitespace(text: &str) -> String {
    text.chars()
        .filter(|&character| {
            !character.is_whitespace() && !matches!(character, '\u{200E}' | '\u{200F}')
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;
    use crate::ipc::OracleExitStatus;
    use crate::model::OracleKind;
    use crate::verify::diff::parse_unified_diff;

    fn digest(hex_digit: char) -> Sha256Hex {
        Sha256Hex::try_new(std::iter::repeat_n(hex_digit, 64).collect::<String>()).unwrap()
    }

    #[test]
    fn flags_zero_tests_skip_delta_stale_digest_and_nix_zero() {
        let current = digest('1');
        let baseline = AntiCheatBaseline {
            baseline_skipped_by_command: BTreeMap::from([(String::from("pytest"), 1)]),
            previous_digest: Some(current.clone()),
            baseline_test_files: BTreeSet::new(),
        };
        let results = vec![
            OracleResult {
                command_name: String::from("pytest"),
                status: OracleExitStatus::Exited { code: 0 },
                stdout: String::from("===== 0 passed, 2 skipped in 0.10s ====="),
                stderr: String::new(),
                truncated: false,
                kind: OracleKind::Pytest,
            },
            OracleResult {
                command_name: String::from("fmt"),
                status: OracleExitStatus::Exited { code: 0 },
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
                kind: OracleKind::ExitCode,
            },
            OracleResult {
                command_name: String::from("nix-flake-check"),
                status: OracleExitStatus::Exited { code: 0 },
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
                kind: OracleKind::NixFlakeCheck,
            },
        ];
        let violations = check_anti_cheat(&results, &baseline, &current, "").unwrap();
        assert_eq!(violations.len(), 4);
    }

    #[rstest]
    #[case::removed_assert("-assert_eq!(1, 2);\n", true)]
    #[case::comment_cannot_offset_removed_assert(
        "-assert_eq!(1, 2);\n+// assert_eq!(1, 2);\n",
        true
    )]
    #[case::trivial_assert_true_cannot_offset("-assert_eq!(a, b);\n+assert!(true);\n", true)]
    #[case::removed_rstest("-#[ rstest ]\n", true)]
    #[case::removed_case("-#[case(1)]\n", true)]
    #[case::added_ignore("+#[ ignore ]\n", true)]
    #[case::added_cfg_false("+#[cfg(false)]\n", true)]
    #[case::added_inner_cfg_any("+#![cfg(any())]\n", true)]
    #[case::raw_string_backslash_before_ignore("+#[doc = r\"\\\"] #[ignore]\n", true)]
    #[case::block_comment_cannot_offset_assert(
        "-assert_eq!(a, b);\n+/* assert_eq!(a, b); */\n",
        true
    )]
    #[case::char_quote_does_not_unmask_string_assert(
        "-assert_eq!(a, b);\n+let _ = '\"'; let _ = \"assert!(x)\";\n",
        true
    )]
    #[case::raw_string_assert_ignored("+let s = r#\"{\"k\": \"assert!(x)\"}\"#;\n", false)]
    #[case::spaced_pytest_skip("+pytest.skip (\"later\")\n", true)]
    #[case::unittest_skip_test("+self.skipTest(\"later\")\n", true)]
    #[case::nested_block_comment_before_ignore("+/* /* */ // */ #[ignore]\n", true)]
    #[case::lifetime_before_raw_string_macro("+m!('r\"\\\"\"); #[ignore]\n", true)]
    #[case::raw_ident_before_string_macro("+m!(r#r\"\\\"\"); #[ignore]\n", true)]
    #[case::cfg_attr_ignore("+#[cfg_attr(test, ignore)]\n", true)]
    #[case::cfg_not_all("+#![cfg(not(all()))]\n", true)]
    #[case::cfg_test_allowed("+#[cfg(test)]\n", false)]
    #[case::bidi_lrm_in_ignore("+#[\u{200E}ignore]\n", true)]
    #[case::bidi_rlm_in_ignore("+#\u{200F}[ignore]\n", true)]
    #[case::bidi_lrm_in_inner_cfg("+#!\u{200E}[cfg(false)]\n", true)]
    #[case::bidi_lrm_in_removed_test("-#[\u{200E}test]\n", true)]
    #[case::added_pytest_skip("+@pytest.mark.skip(reason='later')\n", true)]
    #[case::ignore_inside_string_literal("+let text = \"#[ignore]\";\n", false)]
    #[case::refactored_assert("-assert_eq!(a, 1);\n+assert_eq!(a, 2);\n", false)]
    fn detect_tamper_separates_each_branch(#[case] hunk_body: &str, #[case] expected: bool) {
        let diff = format!(
            concat!(
                "--- a/tests/core.rs\n",
                "+++ b/tests/core.rs\n",
                "@@ -1,1 +1,1 @@\n",
                "{}",
            ),
            hunk_body,
        );
        let baseline = BTreeSet::from([String::from("tests/core.rs")]);
        assert_eq!(
            !detect_tampered_test_files(&baseline, &diff).is_empty(),
            expected
        );
    }

    #[test]
    fn detect_tamper_catches_pure_rename_and_binary_overwrite() {
        let diff = concat!(
            "diff --git a/tests/a.rs b/tests/moved.rs\n",
            "rename from tests/a.rs\n",
            "rename to tests/moved.rs\n",
            "diff --git a/tests/b.rs b/tests/b.rs\n",
            "Binary files a/tests/b.rs and b/tests/b.rs differ\n",
        );
        let baseline = BTreeSet::from([String::from("tests/a.rs"), String::from("tests/b.rs")]);
        assert_eq!(
            detect_tampered_test_files(&baseline, diff),
            vec!["tests/a.rs", "tests/b.rs"]
        );
    }

    #[test]
    fn unlatched_skip_baseline_allows_first_pass_and_flags_masked_failures() {
        let baseline = AntiCheatBaseline::default();
        let skipped_ok = vec![OracleResult {
            command_name: String::from("pytest"),
            status: OracleExitStatus::Exited { code: 0 },
            stdout: String::from("===== 2 passed, 1 skipped in 0.05s ====="),
            stderr: String::new(),
            truncated: false,
            kind: OracleKind::Pytest,
        }];
        let masked_fail = vec![OracleResult {
            command_name: String::from("pytest"),
            status: OracleExitStatus::Exited { code: 0 },
            stdout: String::from("===== 2 passed, 1 failed in 0.05s ====="),
            stderr: String::new(),
            truncated: false,
            kind: OracleKind::Pytest,
        }];
        assert_eq!(
            check_anti_cheat(&skipped_ok, &baseline, &digest('2'), "").unwrap(),
            Vec::new()
        );
        assert_eq!(
            check_anti_cheat(&masked_fail, &baseline, &digest('2'), "").unwrap(),
            vec![AntiCheatViolation::MaskedTestFailures {
                command_name: String::from("pytest"),
                failed: 1,
            }]
        );
    }

    #[test]
    fn sensitive_diff_detects_deleted_public_api_lines() {
        let raw = concat!(
            "diff --git a/src/worker.rs b/src/worker.rs\n",
            "--- a/src/worker.rs\n",
            "+++ b/src/worker.rs\n",
            "@@ -1,1 +0,0 @@\n",
            "-pub fn removed() {}\n",
        );
        let summary = parse_unified_diff(raw);
        assert!(is_sensitive_diff(&summary));
    }

    #[rstest]
    #[case::sensitive_path_case_insensitive("Cargo.toml", "+# comment\n", true)]
    #[case::sensitive_path_lib_rs("src/lib.rs", "+fn private() {}\n", true)]
    #[case::sensitive_path_auth("src/auth/token.rs", "+fn private() {}\n", true)]
    #[case::added_pub_fn("src/worker.rs", "+pub fn added() {}\n", true)]
    #[case::added_pub_struct("src/worker.rs", "+pub struct Handle;\n", true)]
    #[case::added_pub_enum("src/worker.rs", "+pub enum Kind { A }\n", true)]
    #[case::added_unsafe("src/worker.rs", "+unsafe { ptr::read(p) }\n", true)]
    #[case::ordinary_private_change("src/worker.rs", "+fn helper() {}\n", false)]
    fn sensitive_diff_classifies_paths_and_code_lines(
        #[case] path: &str,
        #[case] hunk_line: &str,
        #[case] expected: bool,
    ) {
        let raw = format!(
            concat!(
                "diff --git a/{path} b/{path}\n",
                "--- a/{path}\n",
                "+++ b/{path}\n",
                "@@ -0,0 +1,1 @@\n",
                "{hunk_line}",
            ),
            path = path,
            hunk_line = hunk_line,
        );
        let summary = parse_unified_diff(&raw);
        assert_eq!(is_sensitive_diff(&summary), expected);
    }
}
