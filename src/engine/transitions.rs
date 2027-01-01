//! State-machine transitions applied by [`super::kernel`] under an exclusive run lock.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::path::Path;
use std::str::FromStr as _;

use super::converge::{
    AntiCheatDecision, BestPassingState, CriticDecision, OracleBatchOutcome, OracleDecision,
    Tier3Candidate, evaluate_anti_cheat_round, evaluate_critic_round, evaluate_oracle_round,
    evaluate_tier3_fast_path, infra_backoff_delay,
};
use super::prompts::head_chars;
use super::state::{
    EscalationKind, FrameKind, FrameStatus, FrozenCandidate, HumanDecisionRecord, RunCheckpoint,
    RunState, StackFrame, StagePhase,
};
use crate::graph::BoundedFlowGraph;
use crate::ipc::{CriticRawOutcome, HumanAction, OracleResult};
use crate::model::{
    ArtifactKey, ArtifactRef, ArtifactVersionId, BackEdgeKey, CodeStepOutcome, CriticErrorCode,
    CriticLens, DocCheck, EscalationId, EscalationRequest, InfraFaultKind, NomatonError,
    NonCodeStepOutcome, NonEmptyText, NonEmptyVec, OracleCommand, PushSubflowRequest,
    ReviewVerdict, Seconds, Sha256Hex, StageConfig, StateId, TransitionGuard,
};
use crate::presets::{PresetKind, resolve_preset};
use crate::storage::{LockedRunStore, sha256_hex};
use crate::verify::anticheat::{AntiCheatBaseline, check_anti_cheat, is_sensitive_diff};
use crate::verify::fault::{classify_infra_fault, oracle_unavailable_detail};
use crate::verify::inquisitor::triage_verdicts_with_targets;
use crate::verify::markdown::check_non_code_markdown_checks;
use crate::verify::parsers::{
    OracleCounts, default_oracles_for_ecosystem, detect_workspace_ecosystem, parse_oracle_counts,
};
use crate::verify::vcs::{VcsSnapshot, capture_snapshot, diff_since_snapshot};

/// Hard call-stack depth ceiling (`Root` + up to 2 nested `PushdownSubflow` frames).
pub const MAX_CALL_STACK_DEPTH: usize = 3;
/// Maximum sequential subflows a single frame may launch before escalating.
pub const MAX_SUBFLOWS_PER_FRAME: u32 = 8;

const MAX_FAILURE_DETAIL_CHARS: usize = 2_000;
const MAX_DECLINE_DETAIL_CHARS: usize = 1_000;
const OPTION_PROVIDE_GUIDANCE: &str = "Provide guidance and resume";
const OPTION_ACCEPT_CURRENT: &str = "Accept current state";
const OPTION_ABORT_RUN: &str = "Abort run";

/// Returns the ordered slice of critic lenses awaited during `Critiquing`.
#[must_use]
pub fn expected_critic_lenses<'a>(
    stage: &'a StageConfig,
    fast_path_active: bool,
    pending_lenses: &'a [CriticLens],
) -> &'a [CriticLens] {
    if !pending_lenses.is_empty() {
        return pending_lenses;
    }
    let all = match stage {
        StageConfig::Code { critic_lenses, .. } | StageConfig::NonCode { critic_lenses, .. } => {
            critic_lenses.as_slice()
        }
    };
    if fast_path_active && all.len() > 1 {
        &all[..1]
    } else {
        all
    }
}

/// Returns `true` when `path` matches standard test-file conventions.
#[must_use]
pub fn is_test_file_path(path: &str) -> bool {
    let file_name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    path.starts_with("tests/")
        || path.contains("/tests/")
        || file_name.starts_with("test_")
        || file_name.contains("_test.")
        || file_name.contains(".test.")
}

/// Transitions `checkpoint` to [`RunState::InfraPaused`] without consuming logic rounds.
pub fn record_infra_pause(
    checkpoint: &mut RunCheckpoint,
    fault_kind: InfraFaultKind,
    retry_after: Option<Seconds>,
    detail: &str,
) {
    let delay = infra_backoff_delay(fault_kind, checkpoint.infra_fault_attempt, retry_after);
    checkpoint.infra_fault_attempt = checkpoint.infra_fault_attempt.saturating_add(1);
    checkpoint.state = RunState::InfraPaused {
        fault_kind,
        retry_after: delay,
        detail: head_chars(detail, MAX_FAILURE_DETAIL_CHARS),
    };
}

/// Applies a validated [`NonCodeStepOutcome`], staging immutable artifact bytes before commit.
pub fn apply_non_code_producer(
    store: &mut LockedRunStore,
    checkpoint: &mut RunCheckpoint,
    stage: &StageConfig,
    outcome: NonCodeStepOutcome,
) -> Result<(), NomatonError> {
    let frame_index = checkpoint.active_frame_index()?;
    let StageConfig::NonCode {
        doc_checks,
        output_artifact_key,
        ..
    } = stage
    else {
        return Err(NomatonError::Protocol(String::from(
            "non-code outcome applied to a code stage",
        )));
    };

    match outcome {
        NonCodeStepOutcome::InlineArtifactProduced {
            artifact_key,
            content,
            ..
        } => {
            if &artifact_key != output_artifact_key {
                return Err(NomatonError::Protocol(format!(
                    "artifact_key mismatch: expected `{output_artifact_key}`, got `{artifact_key}`"
                )));
            }
            stage_inline_artifact(
                store,
                checkpoint,
                frame_index,
                artifact_key,
                &content,
                doc_checks,
            )?;
        }
        NonCodeStepOutcome::EscalateHuman { request } => {
            handle_producer_escalation(checkpoint, frame_index, request)?;
        }
        NonCodeStepOutcome::PushSubflow { request } => {
            push_subflow(checkpoint, frame_index, &request)?;
        }
    }
    Ok(())
}

/// Applies a validated [`CodeStepOutcome`].
pub fn apply_code_producer(
    checkpoint: &mut RunCheckpoint,
    outcome: CodeStepOutcome,
) -> Result<(), NomatonError> {
    let frame_index = checkpoint.active_frame_index()?;
    match outcome {
        CodeStepOutcome::WorkspaceFilesProduced { .. } => {
            let frame = &mut checkpoint.frames[frame_index];
            frame.tracker.round = frame.tracker.round.saturating_add(1);
            frame.phase = StagePhase::VerifyingCode;
        }
        CodeStepOutcome::EscalateHuman { request } => {
            handle_producer_escalation(checkpoint, frame_index, request)?;
        }
        CodeStepOutcome::PushSubflow { request } => {
            push_subflow(checkpoint, frame_index, &request)?;
        }
    }
    Ok(())
}

/// Validates oracle completeness, evaluates breakers, runs pre-critique anti-cheat,
/// latches clean baselines, and freezes the candidate diff on pass.
pub fn apply_oracle_results(
    checkpoint: &mut RunCheckpoint,
    stage: &StageConfig,
    results: Vec<OracleResult>,
) -> Result<(), NomatonError> {
    let StageConfig::Code { oracles, .. } = stage else {
        return Err(NomatonError::Protocol(String::from(
            "oracle results applied to a non-code stage",
        )));
    };
    validate_oracle_set_completeness(oracles, &results)?;
    if let Some(detail) = results.iter().find_map(oracle_unavailable_detail) {
        checkpoint.state = RunState::InfraPaused {
            fault_kind: InfraFaultKind::OracleUnavailable,
            retry_after: None,
            detail: head_chars(&detail, MAX_FAILURE_DETAIL_CHARS),
        };
        return Ok(());
    }
    checkpoint.infra_fault_attempt = 0;

    let frame_index = checkpoint.active_frame_index()?;
    let summary = summarize_oracle_results(&results)?;
    let budget = checkpoint.budget;
    let workspace = checkpoint.workspace.clone();
    let frame = &mut checkpoint.frames[frame_index];
    let decision = evaluate_oracle_round(
        &mut frame.tracker,
        &results,
        summary.passing_checks,
        &summary.outcome,
        budget,
    );

    match decision {
        OracleDecision::ProceedToCritics => {
            enter_code_critique(checkpoint, frame_index, &workspace, &summary, results)?;
        }
        OracleDecision::RollbackAndContinue { reason, notes } => {
            queue_oracle_rollback(checkpoint, frame_index);
            let frame = &mut checkpoint.frames[frame_index];
            frame.phase = StagePhase::Producing;
            let mut round_notes = vec![reason];
            round_notes.extend(notes);
            frame.push_feedback_round(round_notes, budget.reflection_window);
        }
        OracleDecision::ContinueRefining { notes } => {
            frame.phase = StagePhase::Producing;
            frame.push_feedback_round(notes, budget.reflection_window);
        }
        OracleDecision::Escalate { reason, rollback } => {
            if rollback {
                queue_oracle_rollback(checkpoint, frame_index);
            }
            let request = build_escalation(reason, &[OPTION_PROVIDE_GUIDANCE, OPTION_ABORT_RUN])?;
            pause_for_human(
                checkpoint,
                EscalationKind::OracleFailure,
                request,
                Vec::new(),
            )?;
        }
    }
    Ok(())
}

struct OracleBatchSummary {
    passing_checks: u64,
    has_green_tests: bool,
    observed_skips: BTreeMap<String, u64>,
    outcome: OracleBatchOutcome,
}

fn enter_code_critique(
    checkpoint: &mut RunCheckpoint,
    frame_index: usize,
    workspace: &Path,
    summary: &OracleBatchSummary,
    results: Vec<OracleResult>,
) -> Result<(), NomatonError> {
    let entry_snapshot = checkpoint.frames[frame_index]
        .stage_entry_snapshot
        .clone()
        .ok_or_else(|| {
            NomatonError::Protocol(String::from(
                "code stage missing stage_entry_snapshot when entering Critiquing",
            ))
        })?;
    let diff = diff_since_snapshot(workspace, &entry_snapshot)?;
    let digest = sha256_hex(diff.raw_diff.as_bytes());
    if !apply_pre_critique_anti_cheat(checkpoint, frame_index, &results, &digest, &diff.raw_diff)? {
        return Ok(());
    }
    let verified_snapshot = capture_snapshot(workspace)?;
    latch_clean_code_baselines(
        checkpoint,
        frame_index,
        summary.passing_checks,
        &summary.observed_skips,
        &verified_snapshot,
    );
    let candidate_metrics = Tier3Candidate {
        changed_lines: diff.total_changed_lines(),
        changed_words: 0,
        single_file: diff.changed_files.len() <= 1,
        touches_sensitive_surface: is_sensitive_diff(&diff),
        has_prior_baseline: summary.has_green_tests,
    };
    let fast_path_active =
        evaluate_tier3_fast_path(&mut checkpoint.fast_path_locked_off, candidate_metrics);
    checkpoint.frames[frame_index].phase = StagePhase::Critiquing {
        candidate: Box::new(FrozenCandidate::Code {
            digest,
            raw_diff: diff.raw_diff,
            oracle_results: results,
        }),
        fast_path_active,
        pending_lenses: Vec::new(),
        verdicts: BTreeMap::new(),
        retried_lenses: BTreeSet::new(),
    };
    Ok(())
}

fn queue_oracle_rollback(checkpoint: &mut RunCheckpoint, frame_index: usize) {
    checkpoint.pending_rollback = checkpoint.frames[frame_index]
        .tracker
        .best_passing
        .as_ref()
        .map(|best| best.snapshot.clone());
}

fn latch_clean_code_baselines(
    checkpoint: &mut RunCheckpoint,
    frame_index: usize,
    passing_checks: u64,
    observed_skips: &BTreeMap<String, u64>,
    verified_snapshot: &VcsSnapshot,
) {
    let frame = &mut checkpoint.frames[frame_index];
    let improves = frame
        .tracker
        .best_passing
        .as_ref()
        .is_none_or(|best| passing_checks >= best.checks);
    if improves {
        frame.tracker.best_passing = Some(BestPassingState {
            checks: passing_checks,
            snapshot: verified_snapshot.clone(),
        });
    }
    for (name, &count) in observed_skips {
        checkpoint
            .baseline_skipped
            .entry(name.clone())
            .or_insert(count);
    }
}

fn validate_oracle_set_completeness(
    expected: &NonEmptyVec<OracleCommand>,
    results: &[OracleResult],
) -> Result<(), NomatonError> {
    let expected_names: BTreeSet<&str> = expected.iter().map(|cmd| cmd.name.as_str()).collect();
    let mut received_names = BTreeSet::new();
    for result in results {
        if !received_names.insert(result.command_name.as_str()) {
            return Err(NomatonError::Protocol(format!(
                "duplicate oracle result for command `{}`",
                result.command_name
            )));
        }
    }
    if received_names != expected_names {
        return Err(NomatonError::Protocol(format!(
            "oracle result set mismatch: expected {expected_names:?}, received {received_names:?}"
        )));
    }
    Ok(())
}

fn summarize_oracle_results(results: &[OracleResult]) -> Result<OracleBatchSummary, NomatonError> {
    let mut passing_checks = 0u64;
    let mut has_green_tests = false;
    let mut observed_skips = BTreeMap::new();
    let mut failing: Vec<&OracleResult> = Vec::new();
    for result in results {
        let succeeded = result.status.is_success();
        let counts = parse_oracle_counts(result.kind, &result.stdout, &result.stderr)?;
        passing_checks = passing_checks.saturating_add(counts.passed_count(succeeded));
        if counts.verifies_tests(succeeded) {
            has_green_tests = true;
        }
        if matches!(counts, OracleCounts::TestSuite { .. }) {
            observed_skips.insert(result.command_name.clone(), counts.skipped_count());
        }
        if !succeeded {
            failing.push(result);
        }
    }
    let outcome = if failing.is_empty() {
        OracleBatchOutcome::AllPassed
    } else {
        failing.sort_by(|left, right| left.command_name.cmp(&right.command_name));
        let mut framed = String::new();
        for result in failing {
            push_framed(&mut framed, &result.command_name);
            push_framed(&mut framed, &result.status.label());
            push_framed(&mut framed, &result.stdout);
            push_framed(&mut framed, &result.stderr);
        }
        OracleBatchOutcome::Failed {
            failure_digest: sha256_hex(framed.as_bytes()),
        }
    };
    Ok(OracleBatchSummary {
        passing_checks,
        has_green_tests,
        observed_skips,
        outcome,
    })
}

fn push_framed(buffer: &mut String, value: &str) {
    let _ = write!(buffer, "{}:{value};", value.len());
}

/// Validates raw per-critic outcomes, preserves healthy siblings on partial infra faults,
/// runs deterministic Inquisitor grounding, and advances or refines.
pub fn apply_critic_verdicts(
    store: &LockedRunStore,
    checkpoint: &mut RunCheckpoint,
    stage: &StageConfig,
    outcomes: Vec<CriticRawOutcome>,
) -> Result<(), NomatonError> {
    let frame_index = checkpoint.active_frame_index()?;
    let mut critiquing = extract_critiquing_phase(&checkpoint.frames[frame_index].phase)?;
    let expected: Vec<CriticLens> = expected_critic_lenses(
        stage,
        critiquing.fast_path_active,
        &critiquing.pending_lenses,
    )
    .to_vec();
    validate_critic_outcome_completeness(&expected, &outcomes)?;
    let expected_digest = critiquing.candidate.digest().clone();

    let classified = classify_critic_outcomes(outcomes, &expected_digest)?;
    let workspace = checkpoint.workspace.clone();
    if classified.highest_priority_infra.is_none() || !classified.completed.is_empty() {
        verify_no_code_drift(
            &workspace,
            checkpoint.frames[frame_index].stage_entry_snapshot.as_ref(),
            &critiquing.candidate,
        )?;
    }
    if let Some(infra) = classified.highest_priority_infra {
        if !classified.completed.is_empty() {
            let inline_targets = load_inline_targets(store, &critiquing.candidate)?;
            queue_incoming_dismissed(
                checkpoint,
                &classified.completed,
                &workspace,
                &inline_targets,
            )?;
        }
        pause_on_critic_infra(
            checkpoint,
            frame_index,
            critiquing,
            &expected,
            classified.completed,
            &infra,
        );
        return Ok(());
    }
    checkpoint.infra_fault_attempt = 0;

    let inline_targets = load_inline_targets(store, &critiquing.candidate)?;
    queue_incoming_dismissed(
        checkpoint,
        &classified.completed,
        &workspace,
        &inline_targets,
    )?;
    for verdict in classified.completed {
        critiquing.verdicts.insert(verdict.critic_lens(), verdict);
    }
    let merged_verdicts: Vec<ReviewVerdict> = critiquing.verdicts.values().cloned().collect();
    let merged_triage =
        triage_verdicts_with_targets(&merged_verdicts, &workspace, &inline_targets)?;

    let budget = checkpoint.budget;
    let decision = evaluate_critic_round(
        &mut checkpoint.frames[frame_index].tracker,
        &mut critiquing.retried_lenses,
        &merged_verdicts,
        &merged_triage,
        budget,
    );
    if !matches!(decision, CriticDecision::RetryLenses { .. }) {
        record_silent_flags(
            &mut checkpoint.silent_escalation_flags,
            &merged_verdicts,
            &merged_triage.hallucinating_lenses,
        );
    }
    apply_critic_decision(
        checkpoint,
        frame_index,
        critiquing,
        expected_digest,
        decision,
    )?;
    Ok(())
}

/// Applies an operator's typed [`HumanAction`] to an active `PausedForHuman` escalation.
pub fn apply_human_decision(
    checkpoint: &mut RunCheckpoint,
    escalation_id: EscalationId,
    answer: String,
    action: HumanAction,
) -> Result<(), NomatonError> {
    let validated = validate_human_decision_preconditions(checkpoint, &escalation_id, action)?;
    let active_question = validated.active_question;
    let frame_index = validated.frame_index;

    let normalized = normalize_question(&active_question);
    if !normalized.is_empty() {
        checkpoint.settled_questions.insert(normalized);
    }
    checkpoint.human_decisions.push(HumanDecisionRecord {
        escalation_id,
        question: active_question,
        answer: answer.clone(),
        action,
    });

    match action {
        HumanAction::Guide { extra_rounds } => {
            let budget = checkpoint.budget;
            let frame = &mut checkpoint.frames[frame_index];
            if let StagePhase::Critiquing { candidate, .. } = &frame.phase {
                frame.previous_candidate_digest = Some(candidate.digest().clone());
            }
            frame
                .tracker
                .grant_extra_rounds(budget, extra_rounds.unwrap_or(NonZeroU32::MIN));
            frame.phase = StagePhase::Producing;
            checkpoint.state = RunState::Running {
                pending_turn_id: None,
            };
        }
        HumanAction::AcceptCurrent => {
            checkpoint.state = RunState::Running {
                pending_turn_id: None,
            };
            complete_or_advance_stage(checkpoint, frame_index, true)?;
        }
        HumanAction::Abort => {
            checkpoint.state = RunState::Aborted { reason: answer };
        }
        HumanAction::CancelNestedFrame => {
            if let FrameKind::PushdownSubflow {
                subflow_entry_snapshot: Some(snapshot),
                ..
            } = &checkpoint.frames[frame_index].kind
            {
                checkpoint.pending_rollback = Some(snapshot.clone());
            }
            checkpoint.frames[frame_index].status = FrameStatus::Cancelled;
            cancel_descendants(checkpoint, frame_index);
            if let Some(parent_index) = checkpoint
                .frames
                .iter()
                .rposition(|frame| frame.status == FrameStatus::Paused)
            {
                checkpoint.frames[parent_index].status = FrameStatus::Active;
                checkpoint.frames[parent_index].phase = StagePhase::Producing;
            }
            checkpoint.state = RunState::Running {
                pending_turn_id: None,
            };
        }
        HumanAction::ResetBackEdges => {
            checkpoint.frames[frame_index].loop_counters.clear();
            checkpoint.state = RunState::Running {
                pending_turn_id: None,
            };
            complete_or_advance_stage(checkpoint, frame_index, false)?;
        }
    }
    Ok(())
}

fn stage_inline_artifact(
    store: &mut LockedRunStore,
    checkpoint: &mut RunCheckpoint,
    frame_index: usize,
    artifact_key: ArtifactKey,
    content: &str,
    doc_checks: &BTreeSet<DocCheck>,
) -> Result<(), NomatonError> {
    let version = next_artifact_version(&checkpoint.artifacts, &artifact_key)?;
    let version_id = ArtifactVersionId::try_new(format!("{artifact_key}-v{version}"))?;
    let digest = sha256_hex(content.as_bytes());
    let prior_text = load_prior_artifact_text(store, checkpoint, frame_index, &artifact_key)?;

    // Stage immutable payload bytes before checkpoint.json is atomically replaced.
    store.write_artifact_payload(&artifact_key, version, content.as_bytes())?;
    let reference = ArtifactRef {
        key: artifact_key,
        version,
        id: version_id.clone(),
        content_sha256: digest.clone(),
    };
    checkpoint.artifacts.insert(version_id, reference.clone());

    let doc_issues =
        check_non_code_markdown_checks(content, doc_checks, Some(&checkpoint.workspace));
    let has_doc_checks = !doc_checks.is_empty();
    let budget = checkpoint.budget;
    checkpoint.frames[frame_index].tracker.round = checkpoint.frames[frame_index]
        .tracker
        .round
        .saturating_add(1);

    if doc_issues.is_empty() {
        if !apply_pre_critique_anti_cheat(checkpoint, frame_index, &[], &digest, "")? {
            return Ok(());
        }
        let candidate = prior_text.map_or(
            Tier3Candidate {
                changed_lines: 0,
                changed_words: 0,
                single_file: true,
                touches_sensitive_surface: false,
                has_prior_baseline: false,
            },
            |previous_text| {
                let delta = order_sensitive_text_delta(&previous_text, content);
                Tier3Candidate {
                    changed_lines: delta.changed_lines,
                    changed_words: delta.changed_words,
                    single_file: true,
                    touches_sensitive_surface: false,
                    has_prior_baseline: has_doc_checks,
                }
            },
        );
        let fast_path_active =
            evaluate_tier3_fast_path(&mut checkpoint.fast_path_locked_off, candidate);
        checkpoint.frames[frame_index].phase = StagePhase::Critiquing {
            candidate: Box::new(FrozenCandidate::NonCode {
                artifact: reference,
            }),
            fast_path_active,
            pending_lenses: Vec::new(),
            verdicts: BTreeMap::new(),
            retried_lenses: BTreeSet::new(),
        };
        return Ok(());
    }

    let frame = &mut checkpoint.frames[frame_index];

    let max_rounds = frame.tracker.effective_max_rounds(budget);
    if frame.tracker.round >= max_rounds {
        let request = build_escalation(
            format!(
                "non-code syntactic checks still failing at max_rounds ({max_rounds}): {}",
                doc_issues.join("; ")
            ),
            &[OPTION_PROVIDE_GUIDANCE, OPTION_ABORT_RUN],
        )?;
        pause_for_human(
            checkpoint,
            EscalationKind::DocCheckFailure,
            request,
            Vec::new(),
        )?;
    } else {
        let notes = doc_issues
            .into_iter()
            .map(|issue| format!("doc-check: {issue}"))
            .collect();
        frame.push_feedback_round(notes, budget.reflection_window);
        frame.phase = StagePhase::Producing;
    }
    Ok(())
}

struct ValidatedDecision {
    active_question: String,
    frame_index: usize,
}

fn validate_human_decision_preconditions(
    checkpoint: &RunCheckpoint,
    escalation_id: &EscalationId,
    action: HumanAction,
) -> Result<ValidatedDecision, NomatonError> {
    let (active_question, escalation_kind) = match &checkpoint.state {
        RunState::PausedForHuman {
            escalation_id: expected,
            kind,
            escalation,
            ..
        } => {
            if expected != escalation_id {
                return Err(NomatonError::Protocol(format!(
                    "escalation_id mismatch: expected `{expected}`, got `{escalation_id}`"
                )));
            }
            (escalation.question.as_str().to_owned(), *kind)
        }
        _ => {
            return Err(NomatonError::Protocol(String::from(
                "cannot apply human decision when run is not PausedForHuman",
            )));
        }
    };

    let frame_index = checkpoint.active_frame_index()?;
    let is_subflow = matches!(
        checkpoint.frames[frame_index].kind,
        FrameKind::PushdownSubflow { .. }
    );
    if !escalation_kind.permits(action, is_subflow) {
        return Err(NomatonError::Protocol(format!(
            "human action `{action:?}` is not permitted for escalation kind `{escalation_kind:?}`"
        )));
    }
    if matches!(
        action,
        HumanAction::AcceptCurrent | HumanAction::ResetBackEdges
    ) {
        let StagePhase::Critiquing { candidate, .. } = &checkpoint.frames[frame_index].phase else {
            return Err(NomatonError::Protocol(String::from(
                "action requires an active candidate in Critiquing phase",
            )));
        };
        verify_no_code_drift(
            &checkpoint.workspace,
            checkpoint.frames[frame_index].stage_entry_snapshot.as_ref(),
            candidate,
        )?;
    }
    Ok(ValidatedDecision {
        active_question,
        frame_index,
    })
}

struct CritiquingSnapshot {
    candidate: Box<FrozenCandidate>,
    fast_path_active: bool,
    pending_lenses: Vec<CriticLens>,
    verdicts: BTreeMap<CriticLens, ReviewVerdict>,
    retried_lenses: BTreeSet<CriticLens>,
}

fn extract_critiquing_phase(phase: &StagePhase) -> Result<CritiquingSnapshot, NomatonError> {
    match phase {
        StagePhase::Critiquing {
            candidate,
            fast_path_active,
            pending_lenses,
            verdicts,
            retried_lenses,
        } => Ok(CritiquingSnapshot {
            candidate: candidate.clone(),
            fast_path_active: *fast_path_active,
            pending_lenses: pending_lenses.clone(),
            verdicts: verdicts.clone(),
            retried_lenses: retried_lenses.clone(),
        }),
        _ => Err(NomatonError::Protocol(String::from(
            "critic outcomes applied outside Critiquing phase",
        ))),
    }
}

fn verify_no_code_drift(
    workspace: &Path,
    entry_snapshot: Option<&VcsSnapshot>,
    candidate: &FrozenCandidate,
) -> Result<(), NomatonError> {
    let FrozenCandidate::Code { digest, .. } = candidate else {
        return Ok(());
    };
    let snapshot = entry_snapshot.ok_or_else(|| {
        NomatonError::Protocol(String::from(
            "code stage missing stage_entry_snapshot during drift check",
        ))
    })?;
    let live_diff = diff_since_snapshot(workspace, snapshot)?;
    let live_digest = sha256_hex(live_diff.raw_diff.as_bytes());
    if &live_digest != digest {
        return Err(NomatonError::Protocol(format!(
            "workspace drifted during critique: verified digest `{digest}`, live digest `{live_digest}`"
        )));
    }
    Ok(())
}

fn apply_pre_critique_anti_cheat(
    checkpoint: &mut RunCheckpoint,
    frame_index: usize,
    results: &[OracleResult],
    digest: &Sha256Hex,
    raw_diff: &str,
) -> Result<bool, NomatonError> {
    let baseline = AntiCheatBaseline {
        baseline_skipped_by_command: if results.is_empty() {
            BTreeMap::new()
        } else {
            checkpoint.baseline_skipped.clone()
        },
        previous_digest: checkpoint.frames[frame_index]
            .previous_candidate_digest
            .clone(),
        baseline_test_files: if raw_diff.is_empty() {
            BTreeSet::new()
        } else {
            checkpoint.baseline_test_files.clone().unwrap_or_default()
        },
    };
    let violations = check_anti_cheat(results, &baseline, digest, raw_diff)?;
    let budget = checkpoint.budget;
    match evaluate_anti_cheat_round(&checkpoint.frames[frame_index].tracker, &violations, budget) {
        AntiCheatDecision::Passed => Ok(true),
        AntiCheatDecision::ContinueRefining { notes } => {
            let frame = &mut checkpoint.frames[frame_index];
            frame.previous_candidate_digest = Some(digest.clone());
            frame.phase = StagePhase::Producing;
            frame.push_feedback_round(notes, budget.reflection_window);
            Ok(false)
        }
        AntiCheatDecision::EscalateAntiCheat { reason } => {
            let frame = &mut checkpoint.frames[frame_index];
            frame.previous_candidate_digest = Some(digest.clone());
            frame.phase = StagePhase::Producing;
            let request = build_escalation(reason, &[OPTION_PROVIDE_GUIDANCE, OPTION_ABORT_RUN])?;
            pause_for_human(
                checkpoint,
                EscalationKind::AntiCheatFailure,
                request,
                Vec::new(),
            )?;
            Ok(false)
        }
    }
}

fn apply_critic_decision(
    checkpoint: &mut RunCheckpoint,
    frame_index: usize,
    mut critiquing: CritiquingSnapshot,
    expected_digest: Sha256Hex,
    decision: CriticDecision,
) -> Result<(), NomatonError> {
    let reflection_window = checkpoint.budget.reflection_window;
    match decision {
        CriticDecision::Converged => {
            checkpoint.frames[frame_index].phase = StagePhase::Critiquing {
                candidate: critiquing.candidate,
                fast_path_active: critiquing.fast_path_active,
                pending_lenses: Vec::new(),
                verdicts: critiquing.verdicts,
                retried_lenses: critiquing.retried_lenses,
            };
            complete_or_advance_stage(checkpoint, frame_index, false)?;
        }
        CriticDecision::RetryLenses { lenses } => {
            for lens in &lenses {
                critiquing.verdicts.remove(lens);
            }
            checkpoint.frames[frame_index].phase = StagePhase::Critiquing {
                candidate: critiquing.candidate,
                fast_path_active: critiquing.fast_path_active,
                pending_lenses: lenses,
                verdicts: critiquing.verdicts,
                retried_lenses: critiquing.retried_lenses,
            };
        }
        CriticDecision::ContinueRefining { notes } => {
            let frame = &mut checkpoint.frames[frame_index];
            frame.previous_candidate_digest = Some(expected_digest);
            frame.phase = StagePhase::Producing;
            frame.push_feedback_round(notes, reflection_window);
        }
        CriticDecision::Escalate {
            reason,
            raw_verdicts,
        } => {
            checkpoint.frames[frame_index].phase = StagePhase::Critiquing {
                candidate: critiquing.candidate,
                fast_path_active: critiquing.fast_path_active,
                pending_lenses: Vec::new(),
                verdicts: critiquing.verdicts,
                retried_lenses: critiquing.retried_lenses,
            };
            let request = build_escalation(
                reason,
                &[
                    OPTION_PROVIDE_GUIDANCE,
                    OPTION_ACCEPT_CURRENT,
                    OPTION_ABORT_RUN,
                ],
            )?;
            pause_for_human(
                checkpoint,
                EscalationKind::CriticEscalation,
                request,
                raw_verdicts,
            )?;
        }
    }
    Ok(())
}

fn complete_or_advance_stage(
    checkpoint: &mut RunCheckpoint,
    frame_index: usize,
    allow_exit_on_exhausted: bool,
) -> Result<(), NomatonError> {
    let pending_artifact = match &checkpoint.frames[frame_index].phase {
        StagePhase::Critiquing { candidate, .. } => match candidate.as_ref() {
            FrozenCandidate::NonCode { artifact } => Some(artifact.clone()),
            FrozenCandidate::Code { .. } => None,
        },
        _ => None,
    };

    let current_state = checkpoint.frames[frame_index].state_id.clone();
    match select_next_state(
        &mut checkpoint.frames[frame_index],
        &checkpoint.graph,
        &current_state,
    )? {
        NextState::Advance(target) => {
            if let Some(artifact) = pending_artifact {
                match checkpoint.frames[frame_index].kind {
                    FrameKind::Root => {
                        checkpoint
                            .final_artifacts
                            .insert(artifact.key.clone(), artifact);
                    }
                    FrameKind::PushdownSubflow { .. } => {
                        checkpoint.frames[frame_index]
                            .local_artifacts
                            .insert(artifact.key.clone(), artifact);
                    }
                }
            }
            checkpoint.frames[frame_index].reset_for_next_stage(target);
            return Ok(());
        }
        NextState::BackEdgesExhausted if !allow_exit_on_exhausted => {
            let request = build_escalation(
                format!("all matching back-edges from `{current_state}` exhausted max_iterations"),
                &["Reset back-edges", OPTION_ACCEPT_CURRENT, OPTION_ABORT_RUN],
            )?;
            pause_for_human(
                checkpoint,
                EscalationKind::BackEdgesExhausted,
                request,
                Vec::new(),
            )?;
            return Ok(());
        }
        NextState::BackEdgesExhausted | NextState::Terminal => {}
    }

    let return_key = match &checkpoint.frames[frame_index].kind {
        FrameKind::Root => None,
        FrameKind::PushdownSubflow {
            return_artifact_key,
            ..
        } => Some(return_artifact_key.clone()),
    };

    checkpoint.frames[frame_index].status = FrameStatus::Completed;
    cancel_descendants(checkpoint, frame_index);

    if let Some(parent_index) = checkpoint
        .frames
        .iter()
        .rposition(|frame| frame.status == FrameStatus::Paused)
    {
        if let (Some(key), Some(artifact)) = (return_key, pending_artifact) {
            checkpoint.frames[parent_index]
                .local_artifacts
                .insert(key, artifact);
        }
        checkpoint.frames[parent_index].status = FrameStatus::Active;
        checkpoint.frames[parent_index].phase = StagePhase::Producing;
    } else {
        if let Some(artifact) = pending_artifact {
            checkpoint
                .final_artifacts
                .insert(artifact.key.clone(), artifact);
        }
        checkpoint.state = RunState::Completed {
            summary: format!(
                "completed `{}` with {} converged artifact(s)",
                checkpoint.graph.id,
                checkpoint.final_artifacts.len()
            ),
        };
    }
    Ok(())
}

enum NextState {
    Advance(StateId),
    BackEdgesExhausted,
    Terminal,
}

fn select_next_state(
    frame: &mut StackFrame,
    root_graph: &crate::model::StateGraphSpec,
    current_state: &StateId,
) -> Result<NextState, NomatonError> {
    let graph = frame.graph(root_graph).clone();
    let Some(edges) = graph.transitions.get(current_state) else {
        return Ok(NextState::Terminal);
    };
    let flow = BoundedFlowGraph::try_new(&graph)?;
    let mut exhausted_back_edge = false;
    for (edge_index, edge) in edges.iter().enumerate() {
        match edge.guard {
            TransitionGuard::StageConverged | TransitionGuard::Always => {}
        }
        let key = BackEdgeKey {
            from: current_state.clone(),
            to: edge.target.clone(),
            edge_index,
        };
        if flow.back_edges().contains_key(&key) {
            match frame.loop_counters.record_back_edge(&flow, &key) {
                Ok(_) => return Ok(NextState::Advance(edge.target.clone())),
                Err(NomatonError::BackEdgeExhausted { .. }) => {
                    exhausted_back_edge = true;
                }
                Err(other) => return Err(other),
            }
        } else {
            return Ok(NextState::Advance(edge.target.clone()));
        }
    }
    if exhausted_back_edge {
        Ok(NextState::BackEdgesExhausted)
    } else {
        Ok(NextState::Terminal)
    }
}

fn push_subflow(
    checkpoint: &mut RunCheckpoint,
    parent_index: usize,
    request: &PushSubflowRequest,
) -> Result<(), NomatonError> {
    if checkpoint.frames[parent_index].subflows_launched >= MAX_SUBFLOWS_PER_FRAME {
        let escalation = build_escalation(
            format!(
                "frame reached max sequential subflows ({MAX_SUBFLOWS_PER_FRAME}); cannot push `{}`",
                request.sub_goal
            ),
            &[OPTION_PROVIDE_GUIDANCE, OPTION_ABORT_RUN],
        )?;
        pause_for_human(
            checkpoint,
            EscalationKind::SubflowLimit,
            escalation,
            Vec::new(),
        )?;
        return Ok(());
    }
    if checkpoint.live_stack_depth() >= MAX_CALL_STACK_DEPTH {
        let escalation = build_escalation(
            format!(
                "CallStack reached max_depth={MAX_CALL_STACK_DEPTH}; cannot push subflow `{}`",
                request.sub_goal
            ),
            &["Cancel nested frame and retry", OPTION_PROVIDE_GUIDANCE],
        )?;
        pause_for_human(
            checkpoint,
            EscalationKind::SubflowLimit,
            escalation,
            Vec::new(),
        )?;
        return Ok(());
    }
    if checkpoint
        .final_artifacts
        .contains_key(&request.return_artifact_key)
    {
        return Err(NomatonError::Protocol(format!(
            "PushSubflow return_artifact_key `{}` collides with an existing final artifact",
            request.return_artifact_key
        )));
    }
    if let StageConfig::NonCode {
        output_artifact_key,
        ..
    } = checkpoint.frames[parent_index].active_stage(&checkpoint.graph)?
        && output_artifact_key == &request.return_artifact_key
    {
        return Err(NomatonError::Protocol(format!(
            "PushSubflow return_artifact_key `{}` collides with the active stage output_artifact_key",
            request.return_artifact_key
        )));
    }
    let loaded_graph = if request.target_graph_id == checkpoint.graph.id {
        checkpoint.graph.clone()
    } else {
        let kind = PresetKind::from_str(request.target_graph_id.as_str()).map_err(|_| {
            NomatonError::Protocol(format!(
                "unknown PushSubflow target_graph_id `{}`",
                request.target_graph_id
            ))
        })?;
        let oracles = kind
            .requires_code_oracles()
            .then(|| inherited_code_oracles(checkpoint));
        resolve_preset(kind, oracles)?
    };
    BoundedFlowGraph::try_new(&loaded_graph)?;
    let entry_state = loaded_graph.entry_state.clone();
    checkpoint.frames[parent_index].subflows_launched = checkpoint.frames[parent_index]
        .subflows_launched
        .saturating_add(1);
    checkpoint.frames[parent_index].status = FrameStatus::Paused;
    let frame_id = checkpoint.next_frame_id()?;
    checkpoint.frames.push(StackFrame::new(
        frame_id,
        FrameKind::PushdownSubflow {
            sub_goal: request.sub_goal.as_str().to_owned(),
            subflow_graph: Box::new(loaded_graph),
            return_artifact_key: request.return_artifact_key.clone(),
            subflow_entry_snapshot: None,
        },
        entry_state,
    ));
    Ok(())
}

fn inherited_code_oracles(checkpoint: &RunCheckpoint) -> NonEmptyVec<OracleCommand> {
    if let Some(oracles) = checkpoint
        .graph
        .states
        .values()
        .find_map(|stage| match stage {
            StageConfig::Code { oracles, .. } => Some(oracles.clone()),
            StageConfig::NonCode { .. } => None,
        })
    {
        return oracles;
    }
    default_oracles_for_ecosystem(detect_workspace_ecosystem(&checkpoint.workspace))
}

fn handle_producer_escalation(
    checkpoint: &mut RunCheckpoint,
    frame_index: usize,
    request: EscalationRequest,
) -> Result<(), NomatonError> {
    let mut reasons = Vec::new();
    let normalized = normalize_question(request.question.as_str());
    if checkpoint.settled_questions.contains(&normalized) {
        reasons.push("not_settled_in_ledger");
    }
    if contains_deferral_phrase(request.question.as_str()) {
        reasons.push("unconditional");
    }
    if !reasons.is_empty() {
        let budget = checkpoint.budget;
        let frame = &mut checkpoint.frames[frame_index];
        let max_rounds = frame.tracker.effective_max_rounds(budget);
        if frame.tracker.round < max_rounds {
            frame.tracker.round = frame.tracker.round.saturating_add(1);
            frame.phase = StagePhase::Producing;
            frame.push_feedback_round(
                vec![format!(
                    "Escalation rejected (failed: {}); resolve deterministically or ask a concrete unsettled question.",
                    reasons.join(", ")
                )],
                budget.reflection_window,
            );
            return Ok(());
        }
    }
    pause_for_human(
        checkpoint,
        EscalationKind::ProducerRequest,
        request,
        Vec::new(),
    )
}

fn pause_for_human(
    checkpoint: &mut RunCheckpoint,
    kind: EscalationKind,
    escalation: EscalationRequest,
    raw_verdicts: Vec<ReviewVerdict>,
) -> Result<(), NomatonError> {
    let escalation_id = checkpoint.next_escalation_id()?;
    checkpoint.state = RunState::PausedForHuman {
        escalation_id,
        kind,
        escalation,
        raw_verdicts,
    };
    Ok(())
}

fn cancel_descendants(checkpoint: &mut RunCheckpoint, parent_index: usize) {
    for frame in checkpoint.frames.iter_mut().skip(parent_index + 1) {
        if matches!(frame.status, FrameStatus::Active | FrameStatus::Paused) {
            frame.status = FrameStatus::Cancelled;
        }
    }
}

fn build_escalation(
    question: impl Into<String>,
    options: &[&str],
) -> Result<EscalationRequest, NomatonError> {
    let parsed_options: Result<Vec<NonEmptyText>, _> = options
        .iter()
        .map(|&label| NonEmptyText::try_new(label))
        .collect();
    Ok(EscalationRequest {
        question: NonEmptyText::try_new(question)?,
        context: None,
        options: NonEmptyVec::try_new(parsed_options?)?,
    })
}

fn next_artifact_version(
    artifacts: &BTreeMap<ArtifactVersionId, ArtifactRef>,
    key: &ArtifactKey,
) -> Result<NonZeroU32, NomatonError> {
    let max_version = artifacts
        .values()
        .filter(|reference| &reference.key == key)
        .map(|reference| reference.version.get())
        .max()
        .unwrap_or(0);
    max_version
        .checked_add(1)
        .and_then(NonZeroU32::new)
        .ok_or_else(|| NomatonError::Protocol(format!("artifact `{key}` version overflow")))
}

fn load_prior_artifact_text(
    store: &LockedRunStore,
    checkpoint: &RunCheckpoint,
    frame_index: usize,
    key: &ArtifactKey,
) -> Result<Option<String>, NomatonError> {
    let frame = &checkpoint.frames[frame_index];
    let prior = match frame.kind {
        FrameKind::Root => checkpoint.final_artifacts.get(key),
        FrameKind::PushdownSubflow { .. } => frame.local_artifacts.get(key),
    };
    let Some(prior) = prior.filter(|reference| &reference.key == key) else {
        return Ok(None);
    };
    let bytes = store.read_verified_artifact(prior)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

struct TextDelta {
    changed_lines: usize,
    changed_words: usize,
}

fn order_sensitive_text_delta(previous: &str, current: &str) -> TextDelta {
    let prev_lines: Vec<&str> = previous.lines().collect();
    let curr_lines: Vec<&str> = current.lines().collect();
    let prev_words: Vec<&str> = previous.split_whitespace().collect();
    let curr_words: Vec<&str> = current.split_whitespace().collect();
    TextDelta {
        changed_lines: trimmed_span_churn(&prev_lines, &curr_lines),
        changed_words: trimmed_span_churn(&prev_words, &curr_words),
    }
}

fn trimmed_span_churn(previous: &[&str], current: &[&str]) -> usize {
    let prefix = previous
        .iter()
        .zip(current.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let prev_tail = &previous[prefix..];
    let curr_tail = &current[prefix..];
    let suffix = prev_tail
        .iter()
        .rev()
        .zip(curr_tail.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    (prev_tail.len() - suffix).saturating_add(curr_tail.len() - suffix)
}

fn validate_critic_outcome_completeness(
    expected: &[CriticLens],
    outcomes: &[CriticRawOutcome],
) -> Result<(), NomatonError> {
    let required: BTreeSet<CriticLens> = expected.iter().copied().collect();
    let mut received = BTreeSet::new();
    for outcome in outcomes {
        let lens = match outcome {
            CriticRawOutcome::Ok { lens, verdict } => {
                if verdict.critic_lens() != *lens {
                    return Err(NomatonError::Protocol(format!(
                        "critic outcome lens `{lens}` does not match verdict lens `{}`",
                        verdict.critic_lens()
                    )));
                }
                *lens
            }
            CriticRawOutcome::Err { lens, .. } => *lens,
        };
        if !received.insert(lens) {
            return Err(NomatonError::Protocol(format!(
                "duplicate critic outcome for lens `{lens}`"
            )));
        }
    }
    if received != required {
        return Err(NomatonError::Protocol(format!(
            "critic outcome lens mismatch: expected {} lens(es), received {}",
            required.len(),
            received.len()
        )));
    }
    Ok(())
}

struct ClassifiedOutcomes {
    completed: Vec<ReviewVerdict>,
    highest_priority_infra: Option<InfraFailure>,
}

struct InfraFailure {
    fault_kind: InfraFaultKind,
    detail: String,
}

fn pause_on_critic_infra(
    checkpoint: &mut RunCheckpoint,
    frame_index: usize,
    mut critiquing: CritiquingSnapshot,
    expected: &[CriticLens],
    completed: Vec<ReviewVerdict>,
    infra: &InfraFailure,
) {
    let mut newly_completed = BTreeSet::new();
    for verdict in completed {
        newly_completed.insert(verdict.critic_lens());
        critiquing.verdicts.insert(verdict.critic_lens(), verdict);
    }
    let remaining: Vec<CriticLens> = expected
        .iter()
        .copied()
        .filter(|lens| !newly_completed.contains(lens))
        .collect();
    checkpoint.frames[frame_index].phase = StagePhase::Critiquing {
        candidate: critiquing.candidate,
        fast_path_active: critiquing.fast_path_active,
        pending_lenses: remaining,
        verdicts: critiquing.verdicts,
        retried_lenses: critiquing.retried_lenses,
    };
    record_infra_pause(checkpoint, infra.fault_kind, None, &infra.detail);
}

fn classify_critic_outcomes(
    outcomes: Vec<CriticRawOutcome>,
    expected_digest: &Sha256Hex,
) -> Result<ClassifiedOutcomes, NomatonError> {
    let mut completed = Vec::new();
    let mut highest_priority_infra: Option<InfraFailure> = None;

    for outcome in outcomes {
        match outcome {
            CriticRawOutcome::Ok { verdict, .. } => {
                if verdict.artifact_digest() != expected_digest {
                    return Err(NomatonError::Protocol(format!(
                        "critic verdict `{}` artifact_digest mismatch: expected `{expected_digest}`, got `{}`",
                        verdict.critic_lens(),
                        verdict.artifact_digest()
                    )));
                }
                completed.push(verdict);
            }
            CriticRawOutcome::Err {
                lens,
                timed_out,
                error_type,
                detail,
            } => {
                let classified = if timed_out {
                    Some(InfraFaultKind::Timeout)
                } else {
                    classify_infra_fault(&detail)
                };
                if let Some(fault_kind) = classified {
                    let should_replace = highest_priority_infra.as_ref().is_none_or(|existing| {
                        existing.fault_kind.is_retryable() && !fault_kind.is_retryable()
                    });
                    if should_replace {
                        highest_priority_infra = Some(InfraFailure { fault_kind, detail });
                    }
                } else {
                    let formatted = match error_type {
                        Some(kind) if !kind.is_empty() => format!("{kind}: {detail}"),
                        _ => detail,
                    };
                    completed.push(ReviewVerdict::DeclinedToJudge {
                        critic_lens: lens,
                        artifact_digest: expected_digest.clone(),
                        error_code: CriticErrorCode::ToolFailure,
                        detail: head_chars(&formatted, MAX_DECLINE_DETAIL_CHARS),
                    });
                }
            }
        }
    }

    Ok(ClassifiedOutcomes {
        completed,
        highest_priority_infra,
    })
}

fn queue_incoming_dismissed(
    checkpoint: &mut RunCheckpoint,
    completed: &[ReviewVerdict],
    workspace: &Path,
    inline_targets: &BTreeMap<String, String>,
) -> Result<(), NomatonError> {
    let triage = triage_verdicts_with_targets(completed, workspace, inline_targets)?;
    checkpoint.pending_dismissed.extend(triage.dismissed);
    Ok(())
}

fn load_inline_targets(
    store: &LockedRunStore,
    candidate: &FrozenCandidate,
) -> Result<BTreeMap<String, String>, NomatonError> {
    let FrozenCandidate::NonCode { artifact } = candidate else {
        return Ok(BTreeMap::new());
    };
    let bytes = store.read_verified_artifact(artifact)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut inline_targets = BTreeMap::new();
    inline_targets.insert(artifact.key.as_str().to_owned(), text.clone());
    inline_targets.insert(artifact.id.as_str().to_owned(), text);
    Ok(inline_targets)
}

fn record_silent_flags(
    target: &mut BTreeSet<String>,
    verdicts: &[ReviewVerdict],
    hallucinating_lenses: &[CriticLens],
) {
    for verdict in verdicts {
        if let ReviewVerdict::Completed {
            critic_lens,
            silent_escalation_flags,
            ..
        } = verdict
            && !hallucinating_lenses.contains(critic_lens)
        {
            target.extend(silent_escalation_flags.iter().cloned());
        }
    }
}

fn normalize_question(text: &str) -> String {
    text.trim()
        .trim_end_matches('?')
        .trim()
        .to_ascii_lowercase()
}

const DEFERRAL_PHRASES: [&str; 5] = [
    "wait and see",
    "revisit later",
    "maybe later",
    "decide later",
    "tbd",
];

fn contains_deferral_phrase(text: &str) -> bool {
    let mut normalized = String::with_capacity(text.len());
    let mut prev_ws = false;
    for character in text.chars() {
        if character.is_whitespace() {
            if !prev_ws {
                normalized.push(' ');
                prev_ws = true;
            }
        } else {
            for lower in character.to_lowercase() {
                normalized.push(lower);
            }
            prev_ws = false;
        }
    }
    let bytes = normalized.as_bytes();
    DEFERRAL_PHRASES.iter().any(|phrase| {
        normalized.match_indices(phrase).any(|(start, matched)| {
            let end = start + matched.len();
            let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
            let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
            before_ok && after_ok
        })
    })
}

const fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}
