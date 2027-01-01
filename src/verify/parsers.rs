//! Workspace ecosystem detection and anchored Rust/Python/Nix oracle count parsers.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::model::{NomatonError, NonEmptyVec, OracleCommand, OracleEcosystem, OracleKind};

/// Parsed execution and skip counts extracted from one oracle's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OracleCounts {
    /// Exit-code-only check with no parsed test or derivation counts.
    ExitCodeOnly,
    /// Behavioral test suite reporting passed, failed, and skipped counts.
    TestSuite {
        /// Tests reported as passed.
        passed: u64,
        /// Tests reported as failed.
        failed: u64,
        /// Tests reported as skipped or ignored.
        skipped: u64,
    },
    /// Nix flake check reporting distinct checked `checks.<system>.<name>` derivations.
    FlakeCheck {
        /// Distinct check derivations reported on `stderr` by `nix flake check`.
        checked: u64,
    },
}

impl OracleCounts {
    /// Returns total executed tests (`passed + failed`) or checked Nix derivations.
    #[must_use]
    pub const fn executed_count(self) -> u64 {
        match self {
            Self::ExitCodeOnly => 0,
            Self::TestSuite { passed, failed, .. } => passed.saturating_add(failed),
            Self::FlakeCheck { checked } => checked,
        }
    }

    /// Returns verified passing check count; `FlakeCheck` is credited only when `succeeded`.
    #[must_use]
    pub const fn passed_count(self, succeeded: bool) -> u64 {
        match self {
            Self::ExitCodeOnly => 0,
            Self::TestSuite { passed, .. } => passed,
            Self::FlakeCheck { checked } => {
                if succeeded {
                    checked
                } else {
                    0
                }
            }
        }
    }

    /// Returns skipped or ignored test count (`0` for exit-code-only and Nix flake checks).
    #[must_use]
    pub const fn skipped_count(self) -> u64 {
        match self {
            Self::TestSuite { skipped, .. } => skipped,
            Self::ExitCodeOnly | Self::FlakeCheck { .. } => 0,
        }
    }

    /// Returns `true` when this result provides green behavioral verification for Tier-3 gating.
    #[must_use]
    pub const fn verifies_tests(self, succeeded: bool) -> bool {
        match self {
            Self::ExitCodeOnly => false,
            Self::TestSuite { passed, failed, .. } => succeeded && passed > 0 && failed == 0,
            Self::FlakeCheck { checked } => succeeded && checked > 0,
        }
    }
}

/// Returns the default fail-closed Layer 1 behavioral oracle command for `ecosystem`.
#[must_use]
pub fn default_oracles_for_ecosystem(ecosystem: OracleEcosystem) -> NonEmptyVec<OracleCommand> {
    let command = match ecosystem {
        OracleEcosystem::Rust => OracleCommand {
            name: String::from("cargo-test"),
            program: String::from("cargo"),
            args: vec![
                String::from("test"),
                String::from("--offline"),
                String::from("--no-fail-fast"),
            ],
            kind: OracleKind::RustTest,
        },
        OracleEcosystem::Python => OracleCommand {
            name: String::from("pytest"),
            program: String::from("pytest"),
            args: Vec::new(),
            kind: OracleKind::Pytest,
        },
        OracleEcosystem::Nix => OracleCommand {
            name: String::from("nix-flake-check"),
            program: String::from("nix"),
            args: vec![
                String::from("flake"),
                String::from("check"),
                String::from("--offline"),
                String::from("--extra-experimental-features"),
                String::from("nix-command flakes"),
            ],
            kind: OracleKind::NixFlakeCheck,
        },
    };
    NonEmptyVec::singleton(command)
}

/// Detects the primary verification ecosystem of `workspace` from repository marker files.
#[must_use]
pub fn detect_workspace_ecosystem(workspace: &Path) -> OracleEcosystem {
    if workspace.join("Cargo.toml").is_file() {
        OracleEcosystem::Rust
    } else if workspace.join("pyproject.toml").is_file()
        || workspace.join("pytest.ini").is_file()
        || workspace.join("setup.cfg").is_file()
    {
        OracleEcosystem::Python
    } else if workspace.join("flake.nix").is_file() {
        OracleEcosystem::Nix
    } else {
        OracleEcosystem::Rust
    }
}

/// Extracts executed and skipped counts from ANSI-stripped `stdout`/`stderr` for `kind`.
///
/// # Errors
/// Returns [`NomatonError::Protocol`] only if a built-in regex fails to compile.
pub fn parse_oracle_counts(
    kind: OracleKind,
    stdout: &str,
    stderr: &str,
) -> Result<OracleCounts, NomatonError> {
    if kind == OracleKind::ExitCode {
        return Ok(OracleCounts::ExitCodeOnly);
    }
    let clean_stderr = strip_ansi(stderr)?;
    if kind == OracleKind::NixFlakeCheck {
        return parse_nix_counts(&clean_stderr);
    }
    let clean_stdout = strip_ansi(stdout)?;
    match kind {
        OracleKind::RustTest => parse_rust_counts(&clean_stdout, &clean_stderr),
        OracleKind::Pytest => parse_pytest_counts(&clean_stdout, &clean_stderr),
        OracleKind::ExitCode | OracleKind::NixFlakeCheck => Ok(OracleCounts::ExitCodeOnly),
    }
}

static ANSI_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]"));
static CARGO_TEST_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; \d+ measured; \d+ filtered out(?:; finished in \d+(?:\.\d+)?s)?\s*$",
    )
});
static NEXTEST_SUMMARY_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^\s*Summary \[\s*\d+(?:\.\d+)?s\] (\d+) tests? run: (\d+ (?:passed|failed|skipped|timed out|exec failed|leaky|slow|flaky)(?:\s*\([^)]*\))?(?:,\s*\d+ (?:passed|failed|skipped|timed out|exec failed|leaky|slow|flaky)(?:\s*\([^)]*\))?)*)\s*$",
    )
});
static PYTEST_SUMMARY_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^=*\s*(?:no tests ran|\d+ (?:passed|failed|skipped|deselected|xfailed|xpassed|warnings?|errors?|rerun)(?:,\s*\d+ (?:passed|failed|skipped|deselected|xfailed|xpassed|warnings?|errors?|rerun))*) in \d+(?:\.\d+)?s(?:\s+\([^)]*\))?\s*=*$",
    )
});
static PASSED_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\b(\d+) passed\b"));
static XPASSED_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\b(\d+) xpassed\b"));
static FAILED_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\b(\d+) failed\b"));
static ERROR_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\b(\d+) errors?\b"));
static SKIPPED_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\b(\d+) skipped\b"));
static XFAILED_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\b(\d+) xfailed\b"));
static NIX_CHECK_DERIVATION_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"(?m)^checking derivation (checks\.[^\r\n]+?)(?:\.\.\.)?\s*$"));

fn strip_ansi(text: &str) -> Result<String, NomatonError> {
    if !text.contains('\x1b') {
        return Ok(text.to_owned());
    }
    Ok(regex_from_cache(&ANSI_RE)?
        .replace_all(text, "")
        .into_owned())
}

fn parse_rust_counts(stdout: &str, stderr: &str) -> Result<OracleCounts, NomatonError> {
    let nextest_re = regex_from_cache(&NEXTEST_SUMMARY_RE)?;
    if let Some(capture) = nextest_re
        .captures_iter(stderr)
        .last()
        .or_else(|| nextest_re.captures_iter(stdout).last())
        && let Some(tail) = capture.get(2).map(|matched| matched.as_str())
    {
        let run = capture_u64(&capture, 1);
        let passed = first_capture_u64(regex_from_cache(&PASSED_RE)?, tail);
        let reported_failed = first_capture_u64(regex_from_cache(&FAILED_RE)?, tail);
        // Nextest excludes skipped tests from `tests run`, so `run - passed` captures `timed out`
        // and `exec failed` outcomes even when reported outside the `failed` counter.
        let failed = reported_failed.max(run.saturating_sub(passed));
        let skipped = first_capture_u64(regex_from_cache(&SKIPPED_RE)?, tail);
        return Ok(OracleCounts::TestSuite {
            passed,
            failed,
            skipped,
        });
    }

    let cargo_re = regex_from_cache(&CARGO_TEST_RE)?;
    let mut passed = 0u64;
    let mut failed = 0u64;
    let mut skipped = 0u64;
    for capture in cargo_re.captures_iter(stdout) {
        passed = passed.saturating_add(capture_u64(&capture, 1));
        failed = failed.saturating_add(capture_u64(&capture, 2));
        skipped = skipped.saturating_add(capture_u64(&capture, 3));
    }
    Ok(OracleCounts::TestSuite {
        passed,
        failed,
        skipped,
    })
}

fn parse_pytest_counts(stdout: &str, stderr: &str) -> Result<OracleCounts, NomatonError> {
    let summary_re = regex_from_cache(&PYTEST_SUMMARY_RE)?;
    let line = summary_re
        .find_iter(stdout)
        .last()
        .or_else(|| summary_re.find_iter(stderr).last())
        .map(|matched| matched.as_str());
    let Some(line) = line else {
        return Ok(OracleCounts::TestSuite {
            passed: 0,
            failed: 0,
            skipped: 0,
        });
    };
    let passed = first_capture_u64(regex_from_cache(&PASSED_RE)?, line)
        .saturating_add(first_capture_u64(regex_from_cache(&XPASSED_RE)?, line));
    let failed = first_capture_u64(regex_from_cache(&FAILED_RE)?, line)
        .saturating_add(first_capture_u64(regex_from_cache(&ERROR_RE)?, line));
    let skipped = first_capture_u64(regex_from_cache(&SKIPPED_RE)?, line)
        .saturating_add(first_capture_u64(regex_from_cache(&XFAILED_RE)?, line));
    Ok(OracleCounts::TestSuite {
        passed,
        failed,
        skipped,
    })
}

fn parse_nix_counts(stderr: &str) -> Result<OracleCounts, NomatonError> {
    let derivation_re = regex_from_cache(&NIX_CHECK_DERIVATION_RE)?;
    let unique: BTreeSet<&str> = derivation_re
        .captures_iter(stderr)
        .filter_map(|capture| capture.get(1).map(|matched| matched.as_str()))
        .collect();
    let checked = u64::try_from(unique.len()).unwrap_or(u64::MAX);
    Ok(OracleCounts::FlakeCheck { checked })
}

fn regex_from_cache(cell: &LazyLock<Result<Regex, regex::Error>>) -> Result<&Regex, NomatonError> {
    cell.as_ref()
        .map_err(|error| NomatonError::Protocol(format!("invalid built-in regex: {error}")))
}

fn first_capture_u64(regex: &Regex, text: &str) -> u64 {
    regex
        .captures(text)
        .map_or(0, |capture| capture_u64(&capture, 1))
}

fn capture_u64(capture: &regex::Captures<'_>, index: usize) -> u64 {
    capture
        .get(index)
        .and_then(|matched| matched.as_str().parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;

    #[rstest]
    #[case::cargo(
        OracleKind::RustTest,
        "test result: ok. 12 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.05s",
        "",
        OracleCounts::TestSuite { passed: 12, failed: 0, skipped: 2 }
    )]
    #[case::nextest_beats_embedded_cargo_line(
        OracleKind::RustTest,
        "test result: ok. 99 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        "  Summary [ 0.42s] 7 tests run: 6 passed, 1 failed, 3 skipped",
        OracleCounts::TestSuite { passed: 6, failed: 1, skipped: 3 }
    )]
    #[case::nextest_counts_timed_out_and_exec_failed(
        OracleKind::RustTest,
        "",
        "  Summary [ 1.25s] 3 tests run: 1 passed, 1 timed out, 1 exec failed, 2 skipped",
        OracleCounts::TestSuite { passed: 1, failed: 2, skipped: 2 }
    )]
    #[case::nextest_ignores_prose_and_falls_back_to_cargo(
        OracleKind::RustTest,
        "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        "Summary [custom] 1 test run: unrelated text",
        OracleCounts::TestSuite { passed: 5, failed: 0, skipped: 0 }
    )]
    #[case::ansi_pytest_with_xfail_and_error(
        OracleKind::Pytest,
        "\x1b[32m===== 9 passed, 1 skipped, 2 xfailed, 1 xpassed, 1 error in 0.88s =====\x1b[0m\ncache: 3 skipped in 0.01s\n",
        "",
        OracleCounts::TestSuite { passed: 10, failed: 1, skipped: 3 }
    )]
    #[case::exit_code(
        OracleKind::ExitCode,
        "test result: ok. 5 passed; 0 failed; 0 ignored;",
        "",
        OracleCounts::ExitCodeOnly
    )]
    #[case::nix_cached_mix(
        OracleKind::NixFlakeCheck,
        "",
        concat!(
            "checking flake output 'checks'...\n",
            "checking derivation checks.x86_64-linux.eval-fleet-invariants...\n",
            "checking derivation checks.x86_64-linux.eval-fleet-invariants...\n",
            "checking derivation checks.x86_64-linux.validate-nix...\n",
        ),
        OracleCounts::FlakeCheck { checked: 2 }
    )]
    #[case::nix_empty_checks(
        OracleKind::NixFlakeCheck,
        "",
        concat!(
            "checking flake output 'checks'...\n",
            "checking derivation packages.x86_64-linux.default...\n",
        ),
        OracleCounts::FlakeCheck { checked: 0 }
    )]
    #[case::nix_ignores_stdout_and_spoofed_logs(
        OracleKind::NixFlakeCheck,
        "checking derivation checks.x86_64-linux.from-stdout...\n",
        concat!(
            "trace: checking derivation checks.x86_64-linux.spoofed...\n",
            "pkg> checking derivation checks.x86_64-linux.buildlog...\n",
            "evaluated 9 checks\n",
        ),
        OracleCounts::FlakeCheck { checked: 0 }
    )]
    fn parses_counts_across_oracle_kinds(
        #[case] kind: OracleKind,
        #[case] stdout: &str,
        #[case] stderr: &str,
        #[case] expected: OracleCounts,
    ) {
        let counts = parse_oracle_counts(kind, stdout, stderr).unwrap();
        assert_eq!(counts, expected);
    }

    #[test]
    fn pytest_prefers_stdout_over_stderr_warning_and_ignores_spoofed_cargo_prefix() {
        let pytest = parse_oracle_counts(
            OracleKind::Pytest,
            "===== 4 passed in 0.12s =====",
            "DeprecationWarning: value passed in caller",
        )
        .unwrap();
        let spoofed = parse_oracle_counts(
            OracleKind::RustTest,
            "cargo:warning=test result: ok. 99 passed; 0 failed; 0 ignored;",
            "",
        )
        .unwrap();
        assert_eq!(pytest.passed_count(true), 4);
        assert_eq!(spoofed.passed_count(true), 0);
    }

    #[test]
    fn flake_check_counts_credit_passed_only_when_succeeded() {
        let counts = OracleCounts::FlakeCheck { checked: 5 };
        assert_eq!(counts.executed_count(), 5);
        assert_eq!(counts.passed_count(false), 0);
        assert!(!counts.verifies_tests(false));
        assert_eq!(counts.passed_count(true), 5);
    }

    #[test]
    fn test_suite_with_failures_never_verifies_on_zero_exit() {
        let counts = OracleCounts::TestSuite {
            passed: 4,
            failed: 1,
            skipped: 0,
        };
        assert!(!counts.verifies_tests(true));
    }

    #[rstest]
    #[case(OracleEcosystem::Rust, OracleKind::RustTest, "cargo", &["test", "--offline", "--no-fail-fast"][..])]
    #[case(OracleEcosystem::Python, OracleKind::Pytest, "pytest", &[][..])]
    #[case(OracleEcosystem::Nix, OracleKind::NixFlakeCheck, "nix", &["flake", "check", "--offline", "--extra-experimental-features", "nix-command flakes"][..])]
    fn default_oracles_match_ecosystem(
        #[case] ecosystem: OracleEcosystem,
        #[case] expected_kind: OracleKind,
        #[case] program: &str,
        #[case] args: &[&str],
    ) {
        let command = default_oracles_for_ecosystem(ecosystem).first().clone();
        assert_eq!(command.kind, expected_kind);
        assert_eq!(command.program, program);
        assert_eq!(command.args, args);
    }

    #[rstest]
    #[case("Cargo.toml", OracleEcosystem::Rust)]
    #[case("pyproject.toml", OracleEcosystem::Python)]
    #[case("pytest.ini", OracleEcosystem::Python)]
    #[case("setup.cfg", OracleEcosystem::Python)]
    #[case("flake.nix", OracleEcosystem::Nix)]
    #[case("README.md", OracleEcosystem::Rust)]
    fn detects_workspace_ecosystem_marker(#[case] marker: &str, #[case] expected: OracleEcosystem) {
        let temp = TempDir::new().unwrap();
        fs::write(temp.path().join(marker), "").unwrap();
        assert_eq!(detect_workspace_ecosystem(temp.path()), expected);
    }
}
