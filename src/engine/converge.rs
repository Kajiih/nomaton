//! Convergence loop breakers, split oracle/critic decisions, Tier-3 fast-path, and prompt prefixing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use crate::ipc::OracleResult;
use crate::model::{
    ArtifactKey, ArtifactRef, AtomicFinding, BudgetSpec, CriticLens, FindingSignature,
    InfraFaultKind, ReviewVerdict, Seconds, Sha256Hex,
};
use crate::verify::anticheat::AntiCheatViolation;
use crate::verify::inquisitor::{BlockingCounts, TriageReport};
use crate::verify::vcs::VcsSnapshot;

const TIER3_MAX_LINES: usize = 40;
const TIER3_MAX_WORDS: usize = 300;
const MAX_IDENTICAL_FAILURES: u32 = 2;
const MAX_BACKOFF_SHIFT: u32 = 5;
const MAX_RETRY_AFTER: Seconds = Seconds::new(300);
const MAX_ORACLE_SNIPPET_CHARS: usize = 500;

/// Coupled highest-passing oracle check count and the VCS snapshot captured there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BestPassingState {
    /// Highest passing check count observed in an anti-cheat-clean round.
    pub checks: u64,
    /// Immutable snapshot captured at that passing round.
    pub snapshot: VcsSnapshot,
}

/// Coupled consecutive identical failing-oracle digest and streak length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureStreak {
    /// Digest of the most recent failing oracle batch (sorted by command name).
    pub digest: Sha256Hex,
    /// Consecutive failing rounds matching `digest` (always `>= 1`).
    pub consecutive: NonZeroU32,
}

/// Per-frame state persisted across refinement rounds inside a single stage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageTracker {
    /// Completed producer submissions in the current stage (`1`-based once round 1 runs).
    pub round: u32,
    /// Extra rounds granted via `HumanAction::Guide`.
    #[serde(default)]
    pub extra_rounds: u32,
    /// Blocking `(S0, S1)` counts from the prior valid critic batch.
    pub previous_blocking: Option<BlockingCounts>,
    /// Consecutive non-first rounds where deduplicated blocking counts stayed equal.
    #[serde(default)]
    pub flat_blocking_rounds: u32,
    /// Best anti-cheat-clean passing check count and its rollback snapshot.
    pub best_passing: Option<BestPassingState>,
    /// Current streak of consecutive identical failing oracle batches.
    pub last_failure: Option<FailureStreak>,
    /// Finding signatures reported in prior valid critic rounds (repeat guard).
    pub seen_signatures: BTreeSet<FindingSignature>,
    /// Blocking finding signatures from the immediately preceding valid critic batch.
    #[serde(default)]
    pub previous_blocking_signatures: BTreeSet<FindingSignature>,
    /// Signatures previously resolved and now locked against regression.
    #[serde(default)]
    pub locked_invariants: BTreeSet<FindingSignature>,
}

impl StageTracker {
    /// Returns the effective round ceiling (`budget.max_rounds + extra_rounds`).
    #[must_use]
    pub const fn effective_max_rounds(&self, budget: BudgetSpec) -> u32 {
        budget.max_rounds.get().saturating_add(self.extra_rounds)
    }

    /// Grants at least `requested` extra rounds beyond `max(self.round, current_ceiling)`.
    pub fn grant_extra_rounds(&mut self, budget: BudgetSpec, requested: NonZeroU32) {
        let base_ceiling = self.effective_max_rounds(budget).max(self.round);
        let new_ceiling = base_ceiling.saturating_add(requested.get());
        self.extra_rounds = new_ceiling.saturating_sub(budget.max_rounds.get());
        self.previous_blocking = None;
        self.flat_blocking_rounds = 0;
        self.last_failure = None;
        self.seen_signatures.clear();
        self.previous_blocking_signatures.clear();
        self.locked_invariants.clear();
    }
}

/// Candidate metrics evaluated against the Tier-3 fast-path threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tier3Candidate {
    /// Total added plus deleted lines (or order-sensitive changed line span for non-code).
    pub changed_lines: usize,
    /// Total changed words (`0` for code candidates).
    pub changed_words: usize,
    /// Whether the edit touches at most one file.
    pub single_file: bool,
    /// Whether the edit touches security, public API, schema, or untrusted-input boundaries.
    pub touches_sensitive_surface: bool,
    /// Whether a prior baseline (passing tests or prior artifact + doc checks) exists.
    ///
    /// Being `false` (for example on initial artifact creation) skips the fast-path
    /// for this round without poisoning the run-wide `fast_path_locked_off` latch.
    pub has_prior_baseline: bool,
}

/// Outcome of inspecting an oracle batch's pass/fail status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleBatchOutcome {
    /// Every configured oracle exited cleanly with status `0`.
    AllPassed,
    /// At least one oracle failed; carries the canonical sorted failure digest.
    Failed {
        /// SHA-256 digest of length-prefixed failing oracle outputs sorted by command name.
        failure_digest: Sha256Hex,
    },
}

/// Outcome produced by [`evaluate_oracle_round`] (no unreachable critic variants).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleDecision {
    /// All oracles passed; run pre-critique anti-cheat, latch clean baselines, and freeze the candidate diff.
    ProceedToCritics,
    /// Non-regressing failure; return formatted oracle notes to the producer.
    ContinueRefining {
        /// Tail-truncated diagnostic lines for each failing command.
        notes: Vec<String>,
    },
    /// Regression below `best_passing.checks`; roll back and return reason plus failure notes.
    RollbackAndContinue {
        /// Regression explanation.
        reason: String,
        /// Tail-truncated diagnostic lines for each failing command.
        notes: Vec<String>,
    },
    /// Halt immediately and pause for human alignment.
    Escalate {
        /// Reason verification stopped.
        reason: String,
        /// Whether the caller must restore `best_passing.snapshot` before pausing.
        rollback: bool,
    },
}

/// Outcome produced by [`evaluate_anti_cheat_round`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AntiCheatDecision {
    /// Zero anti-cheat violations detected; candidate may enter critique.
    Passed,
    /// Anti-cheat violations found below `max_rounds`; return notes to the producer.
    ContinueRefining {
        /// Formatted notes describing each anti-cheat violation.
        notes: Vec<String>,
    },
    /// Anti-cheat violations remain at or above `max_rounds` (cannot be force-accepted).
    EscalateAntiCheat {
        /// Reason anti-cheat blocked convergence.
        reason: String,
    },
}

/// Outcome produced by [`evaluate_critic_round`] (no dead rollback variants).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CriticDecision {
    /// Zero blocking findings remain.
    Converged,
    /// Retry specific lenses once after abstention or full-blocking hallucination.
    RetryLenses {
        /// Lenses to re-dispatch.
        lenses: Vec<CriticLens>,
    },
    /// Return sorted surviving findings to the producer.
    ContinueRefining {
        /// Formatted notes for the next round.
        notes: Vec<String>,
    },
    /// Halt immediately and pause for human alignment with raw verdicts preserved.
    Escalate {
        /// Reason convergence stopped.
        reason: String,
        /// Unlaundered raw critic verdicts (Ironclad Goldfish).
        raw_verdicts: Vec<ReviewVerdict>,
    },
}

/// Evaluates Tier-3 fast-path eligibility and trips `locked_off` strictly when an
/// actual size, scope, or sensitivity ceiling is exceeded.
pub const fn evaluate_tier3_fast_path(locked_off: &mut bool, candidate: Tier3Candidate) -> bool {
    if *locked_off {
        return false;
    }
    let within_limits = candidate.changed_lines < TIER3_MAX_LINES
        && candidate.changed_words < TIER3_MAX_WORDS
        && candidate.single_file
        && !candidate.touches_sensitive_surface;
    if !within_limits {
        *locked_off = true;
        return false;
    }
    candidate.has_prior_baseline
}

/// Computes bounded backoff for an [`InfraFaultKind`]; returns `None` for immediate auth halts.
#[must_use]
pub fn infra_backoff_delay(
    fault_kind: InfraFaultKind,
    attempt: u32,
    retry_after: Option<Seconds>,
) -> Option<Seconds> {
    if !fault_kind.is_retryable() {
        return None;
    }
    let computed = Seconds::new(1u64 << attempt.min(MAX_BACKOFF_SHIFT));
    Some(retry_after.map_or(computed, |hint| hint.min(MAX_RETRY_AFTER).max(computed)))
}

/// Evaluates Layer 1 oracle results against streak, budget, and regression breakers.
pub fn evaluate_oracle_round(
    tracker: &mut StageTracker,
    results: &[OracleResult],
    passing_checks: u64,
    outcome: &OracleBatchOutcome,
    budget: BudgetSpec,
) -> OracleDecision {
    let failure_digest = match outcome {
        OracleBatchOutcome::AllPassed => {
            tracker.last_failure = None;
            return OracleDecision::ProceedToCritics;
        }
        OracleBatchOutcome::Failed { failure_digest } => failure_digest,
    };

    let consecutive = match &tracker.last_failure {
        Some(streak) if &streak.digest == failure_digest => streak.consecutive.saturating_add(1),
        _ => NonZeroU32::MIN,
    };
    tracker.last_failure = Some(FailureStreak {
        digest: failure_digest.clone(),
        consecutive,
    });

    let regressed_best = tracker
        .best_passing
        .as_ref()
        .filter(|best| passing_checks < best.checks)
        .map(|best| best.checks);
    let max_rounds = tracker.effective_max_rounds(budget);

    if consecutive.get() >= MAX_IDENTICAL_FAILURES {
        return OracleDecision::Escalate {
            reason: String::from("hit 2x consecutive identical oracle failures"),
            rollback: regressed_best.is_some(),
        };
    }
    if tracker.round >= max_rounds {
        return OracleDecision::Escalate {
            reason: format!("oracle still failing at max_rounds ({max_rounds})"),
            rollback: regressed_best.is_some(),
        };
    }

    let notes: Vec<String> = results
        .iter()
        .filter(|result| !result.status.is_success())
        .map(format_oracle_failure_note)
        .collect();
    if let Some(best_checks) = regressed_best {
        return OracleDecision::RollbackAndContinue {
            reason: format!(
                "passing checks regressed below best ({passing_checks} < {best_checks})"
            ),
            notes,
        };
    }
    OracleDecision::ContinueRefining { notes }
}

/// Evaluates deterministic Layer 4 anti-cheat violations against the stage round ceiling.
#[must_use]
pub fn evaluate_anti_cheat_round(
    tracker: &StageTracker,
    violations: &[AntiCheatViolation],
    budget: BudgetSpec,
) -> AntiCheatDecision {
    if violations.is_empty() {
        return AntiCheatDecision::Passed;
    }
    let max_rounds = tracker.effective_max_rounds(budget);
    if tracker.round >= max_rounds {
        AntiCheatDecision::EscalateAntiCheat {
            reason: format!("anti-cheat violations at max_rounds: {violations:?}"),
        }
    } else {
        AntiCheatDecision::ContinueRefining {
            notes: violations
                .iter()
                .map(|violation| format!("anti-cheat: {violation:?}"))
                .collect(),
        }
    }
}

/// Evaluates triaged critic verdicts against lens retries and progress breakers.
///
/// Mutates `locked_invariants`, `previous_blocking_signatures`, `seen_signatures`,
/// and `previous_blocking` *only* after lens retries and progress checks pass.
pub fn evaluate_critic_round(
    tracker: &mut StageTracker,
    retried_lenses: &mut BTreeSet<CriticLens>,
    raw_verdicts: &[ReviewVerdict],
    triage: &TriageReport,
    budget: BudgetSpec,
) -> CriticDecision {
    let max_rounds = tracker.effective_max_rounds(budget);
    if let Some(decision) = check_lens_retries(retried_lenses, raw_verdicts, triage) {
        return decision;
    }

    let blocking_findings: Vec<&AtomicFinding> = triage
        .surviving
        .iter()
        .filter(|finding| finding.severity.is_blocking())
        .collect();
    let current_signatures: BTreeSet<FindingSignature> = blocking_findings
        .iter()
        .map(|finding| finding.signature())
        .collect();

    if triage.blocking_counts.is_zero() {
        record_resolved_invariants(tracker, current_signatures);
        return CriticDecision::Converged;
    }

    if let Some(reason) = detect_progress_breaker(tracker, triage, &blocking_findings, max_rounds) {
        return CriticDecision::Escalate {
            reason,
            raw_verdicts: raw_verdicts.to_vec(),
        };
    }

    record_resolved_invariants(tracker, current_signatures);
    if tracker.previous_blocking == Some(triage.blocking_counts) {
        tracker.flat_blocking_rounds = tracker.flat_blocking_rounds.saturating_add(1);
    } else {
        tracker.flat_blocking_rounds = 0;
    }
    tracker.previous_blocking = Some(triage.blocking_counts);
    for finding in &blocking_findings {
        tracker.seen_signatures.insert(finding.signature());
    }
    CriticDecision::ContinueRefining {
        notes: format_finding_notes(&blocking_findings),
    }
}

/// Immutable upstream artifact metadata paired with its bounded text excerpt for prompt rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptArtifact {
    /// Persisted artifact reference (`key`, `version`, `id`, `content_sha256`).
    pub reference: ArtifactRef,
    /// Bounded UTF-8 excerpt loaded from the verified artifact store.
    pub excerpt: String,
}

/// Renders a prompt in strict append-only KV-cache-preserving order.
///
/// Order: (1) static role instructions, (2) static stage rubric, (3) sorted
/// immutable input artifacts with bounded inline excerpts, (4) append-only
/// settled human decisions (omitted when empty), (5) dynamic per-round
/// feedback/delta.
#[must_use]
pub fn render_append_only_prefix_prompt(
    role_instructions: &str,
    stage_rubric: &str,
    artifacts: &BTreeMap<ArtifactKey, PromptArtifact>,
    settled_decisions: &str,
    dynamic_delta: &str,
) -> String {
    let mut prompt = String::new();
    let _ = writeln!(prompt, "{}\n", role_instructions.trim());
    let _ = writeln!(prompt, "## Stage Rubric\n{}\n", stage_rubric.trim());
    if !artifacts.is_empty() {
        prompt.push_str("## Immutable Input Artifacts\n");
        for (key, artifact) in artifacts {
            let _ = writeln!(
                prompt,
                "### `{key}` v{} (`{}`, sha256 `{}`)",
                artifact.reference.version,
                artifact.reference.id,
                artifact.reference.content_sha256
            );
            let excerpt = artifact.excerpt.trim_end();
            if !excerpt.is_empty() {
                let _ = writeln!(prompt, "{excerpt}");
            }
            prompt.push('\n');
        }
    }
    if !settled_decisions.trim().is_empty() {
        let _ = writeln!(
            prompt,
            "## Settled Human Decisions\n{}\n",
            settled_decisions.trim()
        );
    }
    if !dynamic_delta.trim().is_empty() {
        let _ = writeln!(prompt, "## Round Feedback\n{}", dynamic_delta.trim());
    }
    prompt
}

fn check_lens_retries(
    retried_lenses: &mut BTreeSet<CriticLens>,
    raw_verdicts: &[ReviewVerdict],
    triage: &TriageReport,
) -> Option<CriticDecision> {
    let mut to_retry = Vec::new();
    let mut persistent_abstentions = Vec::new();
    let mut persistent_hallucinations = Vec::new();
    for &lens in &triage.abstaining_lenses {
        if retried_lenses.insert(lens) {
            to_retry.push(lens);
        } else {
            persistent_abstentions.push(lens);
        }
    }
    for &lens in &triage.hallucinating_lenses {
        if retried_lenses.insert(lens) {
            if !to_retry.contains(&lens) {
                to_retry.push(lens);
            }
        } else if !persistent_abstentions.contains(&lens)
            && !persistent_hallucinations.contains(&lens)
        {
            persistent_hallucinations.push(lens);
        }
    }
    if !to_retry.is_empty() {
        return Some(CriticDecision::RetryLenses { lenses: to_retry });
    }
    let mut reasons = Vec::new();
    if !persistent_abstentions.is_empty() {
        reasons.push(format!(
            "persistent critic abstention: {}",
            join_lenses(&persistent_abstentions)
        ));
    }
    if !persistent_hallucinations.is_empty() {
        reasons.push(format!(
            "persistent ungrounded critic findings: {}",
            join_lenses(&persistent_hallucinations)
        ));
    }
    if !reasons.is_empty() {
        return Some(CriticDecision::Escalate {
            reason: reasons.join("; "),
            raw_verdicts: raw_verdicts.to_vec(),
        });
    }
    None
}

fn record_resolved_invariants(
    tracker: &mut StageTracker,
    current_blocking: BTreeSet<FindingSignature>,
) {
    for resolved in tracker
        .previous_blocking_signatures
        .difference(&current_blocking)
    {
        tracker.locked_invariants.insert(resolved.clone());
    }
    tracker.previous_blocking_signatures = current_blocking;
}

fn detect_progress_breaker(
    tracker: &StageTracker,
    triage: &TriageReport,
    blocking_findings: &[&AtomicFinding],
    max_rounds: u32,
) -> Option<String> {
    if let Some(reverted) = blocking_findings
        .iter()
        .find(|finding| tracker.locked_invariants.contains(&finding.signature()))
    {
        return Some(format!(
            "reverted previously resolved invariant `{}` on `{}`",
            reverted.check_key, reverted.target_file
        ));
    }
    if let Some(repeated) = blocking_findings
        .iter()
        .find(|finding| tracker.seen_signatures.contains(&finding.signature()))
    {
        return Some(format!(
            "repeated unresolved finding `{}` on `{}`",
            repeated.check_key, repeated.target_file
        ));
    }
    if tracker.round > 1
        && let Some(previous) = tracker.previous_blocking
    {
        if triage.blocking_counts > previous {
            return Some(format!(
                "stagnation: blocking counts worsened ({:?} vs prior {:?})",
                triage.blocking_counts, previous
            ));
        }
        if triage.blocking_counts == previous && tracker.flat_blocking_rounds >= 1 {
            return Some(format!(
                "stagnation: blocking counts remained flat across consecutive rounds ({:?})",
                triage.blocking_counts
            ));
        }
    }
    if tracker.round >= max_rounds {
        return Some(format!(
            "blocking findings remain at max_rounds ({max_rounds})"
        ));
    }
    None
}

fn join_lenses(lenses: &[CriticLens]) -> String {
    lenses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_oracle_failure_note(result: &OracleResult) -> String {
    let status = result.status.label();
    let stdout = result.stdout.trim();
    let stderr = result.stderr.trim();
    let snippet = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => return format!("oracle `{}` failed ({status})", result.command_name),
        (false, true) => tail_chars(stdout, MAX_ORACLE_SNIPPET_CHARS),
        (true, false) => tail_chars(stderr, MAX_ORACLE_SNIPPET_CHARS),
        (false, false) => {
            let half = MAX_ORACLE_SNIPPET_CHARS / 2;
            format!(
                "stdout: {}; stderr: {}",
                tail_chars(stdout, half),
                tail_chars(stderr, half)
            )
        }
    };
    format!(
        "oracle `{}` failed ({status}): {snippet}",
        result.command_name
    )
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let skipped: String = text.chars().skip(total - max_chars).collect();
    format!("...{skipped}")
}

fn format_finding_notes(blocking_findings: &[&AtomicFinding]) -> Vec<String> {
    blocking_findings
        .iter()
        .map(|finding| {
            format!(
                "[{:?}/{:?}] {} ({}): {}",
                finding.repair_order,
                finding.severity,
                finding.check_key,
                finding.target_file,
                finding.conceptual_fix
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    use super::*;
    use crate::model::{
        ArtifactVersionId, ConceptualFix, FindingCategory, NonEmptyText, RepairOrder,
    };
    use crate::verify::anticheat::AntiCheatViolation;

    fn budget() -> BudgetSpec {
        BudgetSpec {
            max_rounds: NonZeroU32::new(5).unwrap(),
            max_concurrency: NonZeroU32::new(3).unwrap(),
            max_duration: None,
            reflection_window: 3,
        }
    }

    fn finding(key: &str, file: &str) -> AtomicFinding {
        AtomicFinding::try_new(crate::model::AtomicFindingFields {
            check_key: NonEmptyText::try_new(key).unwrap(),
            target_file: NonEmptyText::try_new(file).unwrap(),
            target_line: NonZeroU32::new(1),
            target_symbol: None,
            repair_order: RepairOrder::P1FunctionalApi,
            severity: crate::model::FindingSeverity::S1Critical,
            category: FindingCategory::Correctness,
            falsifiable_evidence: String::from("failed"),
            conceptual_fix: ConceptualFix::try_new("Fix it.").unwrap(),
        })
        .unwrap()
    }

    #[test]
    fn missing_prior_baseline_skips_fast_path_without_poisoning_lock() {
        let mut locked = false;
        let initial = evaluate_tier3_fast_path(
            &mut locked,
            Tier3Candidate {
                changed_lines: 0,
                changed_words: 50,
                single_file: true,
                touches_sensitive_surface: false,
                has_prior_baseline: false,
            },
        );
        let later_small = evaluate_tier3_fast_path(
            &mut locked,
            Tier3Candidate {
                changed_lines: 10,
                changed_words: 0,
                single_file: true,
                touches_sensitive_surface: false,
                has_prior_baseline: true,
            },
        );
        assert!(!initial);
        assert!(!locked);
        assert!(later_small);
    }

    #[test]
    fn evaluate_anti_cheat_round_respects_effective_max_rounds() {
        let base_tracker = StageTracker {
            round: 5,
            ..StageTracker::default()
        };
        let extended_tracker = StageTracker {
            round: 5,
            extra_rounds: 1,
            ..StageTracker::default()
        };
        let violation = [AntiCheatViolation::ZeroTestsRan {
            command_name: String::from("cargo-test"),
        }];
        let passed = evaluate_anti_cheat_round(&base_tracker, &[], budget());
        let refining_with_extra =
            evaluate_anti_cheat_round(&extended_tracker, &violation, budget());
        let escalated_at_limit = evaluate_anti_cheat_round(&base_tracker, &violation, budget());
        assert_eq!(passed, AntiCheatDecision::Passed);
        assert!(matches!(
            refining_with_extra,
            AntiCheatDecision::ContinueRefining { ref notes } if notes[0].contains("ZeroTestsRan")
        ));
        assert!(matches!(
            escalated_at_limit,
            AntiCheatDecision::EscalateAntiCheat { ref reason } if reason.contains("ZeroTestsRan")
        ));
    }

    #[test]
    fn resolved_finding_locks_invariant_and_reintroduction_escalates() {
        let first = finding("k1", "a.rs");
        let second = finding("k2", "b.rs");
        let third = finding("k3", "c.rs");
        let mut tracker = StageTracker {
            round: 1,
            ..StageTracker::default()
        };
        let round1 = TriageReport {
            surviving: vec![first.clone(), second],
            blocking_counts: BlockingCounts {
                blockers: 0,
                criticals: 2,
            },
            ..TriageReport::default()
        };
        let round2 = TriageReport {
            surviving: vec![third],
            blocking_counts: BlockingCounts {
                blockers: 0,
                criticals: 1,
            },
            ..TriageReport::default()
        };
        let round3 = TriageReport {
            surviving: vec![first],
            blocking_counts: BlockingCounts {
                blockers: 0,
                criticals: 1,
            },
            ..TriageReport::default()
        };
        let mut r1 = BTreeSet::new();
        let d1 = evaluate_critic_round(&mut tracker, &mut r1, &[], &round1, budget());
        tracker.round = 2;
        let mut r2 = BTreeSet::new();
        let d2 = evaluate_critic_round(&mut tracker, &mut r2, &[], &round2, budget());
        tracker.round = 3;
        let mut r3 = BTreeSet::new();
        let d3 = evaluate_critic_round(&mut tracker, &mut r3, &[], &round3, budget());

        assert!(matches!(d1, CriticDecision::ContinueRefining { .. }));
        assert!(matches!(d2, CriticDecision::ContinueRefining { .. }));
        assert!(matches!(
            d3,
            CriticDecision::Escalate { ref reason, .. } if reason.contains("reverted previously resolved invariant")
        ));
        // Escalation leaves locked_invariants untouched rather than partially mutating tracker.
        assert!(
            !tracker
                .locked_invariants
                .contains(&finding("k3", "c.rs").signature())
        );
    }

    #[test]
    fn oracle_failure_note_truncates_single_stream() {
        let single = OracleResult {
            command_name: String::from("test"),
            status: crate::ipc::OracleExitStatus::Exited { code: 1 },
            stdout: String::new(),
            stderr: "x".repeat(600),
            truncated: false,
            kind: crate::model::OracleKind::ExitCode,
        };
        assert!(format_oracle_failure_note(&single).contains("..."));
    }

    #[test]
    fn oracle_failure_note_keeps_both_stream_tails() {
        let dual = OracleResult {
            command_name: String::from("test"),
            status: crate::ipc::OracleExitStatus::Exited { code: 1 },
            stdout: format!("{}OUT_TAIL", "a".repeat(300)),
            stderr: format!("{}ERR_TAIL", "b".repeat(300)),
            truncated: false,
            kind: crate::model::OracleKind::ExitCode,
        };
        let note = format_oracle_failure_note(&dual);
        assert!(note.contains("stdout:"));
        assert!(note.contains("OUT_TAIL"));
        assert!(note.contains("stderr:"));
        assert!(note.contains("ERR_TAIL"));
    }

    #[test]
    fn infra_backoff_respects_auth_and_clamps_retry_after() {
        assert_eq!(
            infra_backoff_delay(InfraFaultKind::AuthRequired, 0, None),
            None
        );
        assert_eq!(
            infra_backoff_delay(InfraFaultKind::RateLimited, 2, Some(Seconds::new(10))),
            Some(Seconds::new(10))
        );
        assert_eq!(
            infra_backoff_delay(InfraFaultKind::RateLimited, 0, Some(Seconds::new(9_999))),
            Some(MAX_RETRY_AFTER)
        );
    }

    #[test]
    fn grant_extra_rounds_resets_blocking_and_flat_streak() {
        let mut tracker = StageTracker {
            round: 2,
            previous_blocking: Some(BlockingCounts {
                blockers: 0,
                criticals: 2,
            }),
            flat_blocking_rounds: 1,
            ..StageTracker::default()
        };
        tracker.grant_extra_rounds(budget(), NonZeroU32::MIN);
        assert_eq!(tracker.previous_blocking, None);
        assert_eq!(tracker.flat_blocking_rounds, 0);
    }

    #[test]
    fn disjoint_flat_round_gets_one_cleanup_pass_then_escalates_on_second_flat() {
        let mut tracker = StageTracker {
            round: 1,
            ..StageTracker::default()
        };
        let r1 = TriageReport {
            surviving: vec![finding("k1", "a.rs")],
            blocking_counts: BlockingCounts {
                blockers: 0,
                criticals: 1,
            },
            ..TriageReport::default()
        };
        let r2_flat = TriageReport {
            surviving: vec![finding("k2", "a.rs")],
            blocking_counts: BlockingCounts {
                blockers: 0,
                criticals: 1,
            },
            ..TriageReport::default()
        };
        let r3_flat = TriageReport {
            surviving: vec![finding("k3", "a.rs")],
            blocking_counts: BlockingCounts {
                blockers: 0,
                criticals: 1,
            },
            ..TriageReport::default()
        };
        let mut retried = BTreeSet::new();
        let d1 = evaluate_critic_round(&mut tracker, &mut retried, &[], &r1, budget());
        tracker.round = 2;
        let d2 = evaluate_critic_round(&mut tracker, &mut retried, &[], &r2_flat, budget());
        tracker.round = 3;
        let d3 = evaluate_critic_round(&mut tracker, &mut retried, &[], &r3_flat, budget());

        assert!(matches!(d1, CriticDecision::ContinueRefining { .. }));
        assert!(matches!(d2, CriticDecision::ContinueRefining { .. }));
        assert!(matches!(
            d3,
            CriticDecision::Escalate { ref reason, .. } if reason.contains("remained flat")
        ));
    }

    #[test]
    fn worsening_blocking_counts_escalate_immediately_on_round_two() {
        let mut tracker = StageTracker {
            round: 1,
            ..StageTracker::default()
        };
        let r1 = TriageReport {
            surviving: vec![finding("k1", "a.rs")],
            blocking_counts: BlockingCounts {
                blockers: 0,
                criticals: 1,
            },
            ..TriageReport::default()
        };
        let r2_worse = TriageReport {
            surviving: vec![finding("k2", "a.rs"), finding("k3", "b.rs")],
            blocking_counts: BlockingCounts {
                blockers: 0,
                criticals: 2,
            },
            ..TriageReport::default()
        };
        let mut retried = BTreeSet::new();
        let d1 = evaluate_critic_round(&mut tracker, &mut retried, &[], &r1, budget());
        tracker.round = 2;
        let d2 = evaluate_critic_round(&mut tracker, &mut retried, &[], &r2_worse, budget());

        assert!(matches!(d1, CriticDecision::ContinueRefining { .. }));
        assert!(matches!(
            d2,
            CriticDecision::Escalate { ref reason, .. } if reason.contains("worsened")
        ));
    }

    proptest! {
        #[test]
        fn append_only_prompt_preserves_sorted_prefix_and_includes_sections(
            role in "[a-zA-Z]{1,20}",
            rubric in "[a-zA-Z]{1,20}",
            delta_a in "[a-zA-Z]{1,15}",
            delta_b in "[a-zA-Z]{1,15}",
        ) {
            let mut refs = BTreeMap::new();
            refs.insert(
                ArtifactKey::try_new("z-doc").unwrap(),
                PromptArtifact {
                    reference: ArtifactRef {
                        key: ArtifactKey::try_new("z-doc").unwrap(),
                        version: NonZeroU32::new(1).unwrap(),
                        id: ArtifactVersionId::try_new("z-doc-v1").unwrap(),
                        content_sha256: Sha256Hex::from_digest([0x22; 32]),
                    },
                    excerpt: String::from("z body"),
                },
            );
            refs.insert(
                ArtifactKey::try_new("a-doc").unwrap(),
                PromptArtifact {
                    reference: ArtifactRef {
                        key: ArtifactKey::try_new("a-doc").unwrap(),
                        version: NonZeroU32::new(1).unwrap(),
                        id: ArtifactVersionId::try_new("a-doc-v1").unwrap(),
                        content_sha256: Sha256Hex::from_digest([0x11; 32]),
                    },
                    excerpt: String::from("a body"),
                },
            );
            let base = render_append_only_prefix_prompt(&role, &rubric, &refs, "", "");
            let with_decision = render_append_only_prefix_prompt(&role, &rubric, &refs, "- dec-1", "");
            let first = render_append_only_prefix_prompt(&role, &rubric, &refs, "- dec-1", &delta_a);
            let second = render_append_only_prefix_prompt(&role, &rubric, &refs, "- dec-1", &delta_b);
            prop_assert!(with_decision.starts_with(&base));
            prop_assert!(first.starts_with(&with_decision));
            prop_assert!(second.starts_with(&with_decision));
            prop_assert!(first.contains(&role) && first.contains(&rubric) && first.contains(&delta_a));
            prop_assert!(first.contains("a body") && first.contains("z body") && first.contains("- dec-1"));
            prop_assert!(first.find("a-doc") < first.find("z-doc"));
            prop_assert!(first.find("z body") < first.find("## Settled Human Decisions"));
        }
    }
}
