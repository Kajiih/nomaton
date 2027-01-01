//! Locked `run_dir` entrypoints for the effect-yielding state-machine kernel.
//!
//! `advance` is idempotent while a turn is in flight (`pending_turn_id` is reused);
//! `apply` enforces single-delivery `turn_id` fencing and commits all mutable run
//! state through a single atomic `checkpoint.json` rename.

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};

use serde_json::Value;
use tracing::info;

use super::prompts::{
    MAX_PROMPT_EXCERPT_CHARS, build_critic_dispatches, build_producer_prompt, head_chars,
    select_producer_dispatch,
};
use super::state::{FrameKind, FrameStatus, RunCheckpoint, RunState, StackFrame, StagePhase};
use super::transitions::{
    apply_code_producer, apply_critic_verdicts, apply_human_decision, apply_non_code_producer,
    apply_oracle_results, expected_critic_lenses, is_test_file_path, record_infra_pause,
};
use crate::graph::BoundedFlowGraph;
use crate::ipc::{Effect, EffectResult, ResumeInput};
use crate::model::{
    BudgetSpec, CodeStepOutcome, FrameId, InfraFaultKind, NomatonError, NonCodeStepOutcome,
    NonZeroSeconds, StageConfig, StateGraphSpec,
};
use crate::storage::LockedRunStore;
use crate::verify::fault::classify_infra_fault;
use crate::verify::path::read_confined_text_bounded;
use crate::verify::vcs::{capture_snapshot, list_snapshot_files, restore_snapshot};

const DEFAULT_ORACLE_TIMEOUT: NonZeroSeconds = NonZeroSeconds::new(match NonZeroU64::new(300) {
    Some(value) => value,
    None => NonZeroU64::MIN,
});
const DEFAULT_MAX_ROUNDS: u32 = 3;
const DEFAULT_MAX_CONCURRENCY: u32 = 3;
const DEFAULT_REFLECTION_WINDOW: usize = 3;
const MAX_AGENTS_MD_BYTES: u64 = (MAX_PROMPT_EXCERPT_CHARS as u64) * 4 + 4;

/// Returns the default v1 [`BudgetSpec`] (`max_rounds=3`, `max_concurrency=3`, `Ω=3`).
#[must_use]
pub const fn default_budget() -> BudgetSpec {
    BudgetSpec {
        max_rounds: match NonZeroU32::new(DEFAULT_MAX_ROUNDS) {
            Some(value) => value,
            None => NonZeroU32::MIN,
        },
        max_concurrency: match NonZeroU32::new(DEFAULT_MAX_CONCURRENCY) {
            Some(value) => value,
            None => NonZeroU32::MIN,
        },
        max_duration: None,
        reflection_window: DEFAULT_REFLECTION_WINDOW,
    }
}

/// Initializes `run_dir` with a validated `StateGraphSpec` (idempotent if already initialized).
///
/// Returns `Ok(true)` when created, `Ok(false)` when `checkpoint.json` already existed.
///
/// # Errors
/// Returns [`NomatonError::Graph`] if `graph` fails reducibility/reachability validation.
pub fn init(
    run_dir: &Path,
    graph: StateGraphSpec,
    goal: String,
    workspace: PathBuf,
    budget: BudgetSpec,
) -> Result<bool, NomatonError> {
    let mut store = LockedRunStore::open(run_dir)?;
    if store.load_checkpoint_opt::<RunCheckpoint>()?.is_some() {
        return Ok(false);
    }
    BoundedFlowGraph::try_new(&graph)?;
    let root_frame = StackFrame::new(
        FrameId::try_new("frame-000")?,
        FrameKind::Root,
        graph.entry_state.clone(),
    );
    let checkpoint = RunCheckpoint {
        graph,
        goal,
        workspace,
        budget,
        state: RunState::Running {
            pending_turn_id: None,
        },
        frames: vec![root_frame],
        turn_counter: 0,
        frame_counter: 1,
        escalation_counter: 0,
        infra_fault_attempt: 0,
        fast_path_locked_off: false,
        artifacts: BTreeMap::new(),
        final_artifacts: BTreeMap::new(),
        silent_escalation_flags: BTreeSet::new(),
        settled_questions: BTreeSet::new(),
        human_decisions: Vec::new(),
        baseline_skipped: BTreeMap::new(),
        baseline_test_files: None,
        pending_rollback: None,
        pending_dismissed: Vec::new(),
    };
    store.save_checkpoint(&checkpoint)?;
    info!(run_dir = %run_dir.display(), "initialized nomaton run");
    Ok(true)
}

/// Evaluates the current checkpoint and yields the next [`Effect`], persisting `pending_turn_id`.
///
/// # Errors
/// Returns [`NomatonError::Protocol`] if the checkpoint has no active frame or inconsistent phase.
pub fn advance(run_dir: &Path) -> Result<Effect, NomatonError> {
    let mut store = LockedRunStore::open(run_dir)?;
    let mut checkpoint: RunCheckpoint = store.load_checkpoint()?;
    checkpoint.validate_loaded()?;
    drain_pending_effects(&mut store, &mut checkpoint)?;

    match checkpoint.state.clone() {
        RunState::Completed { summary } => Ok(Effect::Completed {
            silent_escalation_flags: checkpoint.sorted_flags(),
            final_artifacts: checkpoint.final_artifacts,
            summary,
        }),
        RunState::Aborted { reason } => Ok(Effect::Aborted {
            reason,
            silent_escalation_flags: checkpoint.sorted_flags(),
            final_artifacts: checkpoint.final_artifacts,
        }),
        RunState::InfraPaused {
            fault_kind,
            retry_after,
            detail,
        } => Ok(Effect::InfraPaused {
            fault_kind,
            retry_after,
            detail,
        }),
        RunState::PausedForHuman {
            escalation_id,
            escalation,
            raw_verdicts,
            ..
        } => Ok(Effect::PausedForHuman {
            escalation_id,
            escalation,
            raw_verdicts,
            dismissed_audit_log: store.dismissed_log_path(),
        }),
        RunState::Running { pending_turn_id } => {
            let turn_id = if let Some(existing) = pending_turn_id {
                existing
            } else {
                let fresh = checkpoint.next_turn_id()?;
                checkpoint.state = RunState::Running {
                    pending_turn_id: Some(fresh.clone()),
                };
                fresh
            };
            let effect = dispatch_running_phase(&store, &mut checkpoint, turn_id)?;
            store.save_checkpoint(&checkpoint)?;
            Ok(effect)
        }
    }
}

/// Applies an [`EffectResult`] matching `pending_turn_id` and atomically commits `checkpoint.json`.
///
/// # Errors
/// Returns [`NomatonError::Protocol`] on missing/mismatched `turn_id`, phase mismatch,
/// invalid outcome schema, or non-infrastructure producer failure.
pub fn apply(run_dir: &Path, result: EffectResult) -> Result<(), NomatonError> {
    let mut store = LockedRunStore::open(run_dir)?;
    let mut checkpoint: RunCheckpoint = store.load_checkpoint()?;
    checkpoint.validate_loaded()?;
    drain_pending_effects(&mut store, &mut checkpoint)?;

    let expected_turn = match &checkpoint.state {
        RunState::Running {
            pending_turn_id: Some(turn),
        } => turn.clone(),
        _ => {
            return Err(NomatonError::Protocol(String::from(
                "no pending_turn_id awaiting apply",
            )));
        }
    };
    if result.turn_id() != &expected_turn {
        return Err(NomatonError::Protocol(format!(
            "turn_id mismatch: expected `{expected_turn}`, got `{}`",
            result.turn_id()
        )));
    }

    let frame_index = checkpoint.active_frame_index()?;
    let stage = checkpoint.frames[frame_index]
        .active_stage(&checkpoint.graph)?
        .clone();

    checkpoint.state = RunState::Running {
        pending_turn_id: None,
    };

    match result {
        EffectResult::TurnFailed {
            timed_out,
            error_type,
            detail,
            ..
        } => {
            let fault_kind = if timed_out {
                Some(InfraFaultKind::Timeout)
            } else {
                classify_infra_fault(&detail)
            };
            let Some(kind) = fault_kind else {
                let label = error_type.as_deref().unwrap_or("Error");
                return Err(NomatonError::Protocol(format!(
                    "non-infrastructure turn failure ({label}): {detail}"
                )));
            };
            record_infra_pause(&mut checkpoint, kind, None, &detail);
        }
        EffectResult::Producer { outcome, .. } => {
            ensure_phase_is_producing(&checkpoint.frames[frame_index].phase)?;
            checkpoint.infra_fault_attempt = 0;
            apply_producer_value(&mut store, &mut checkpoint, &stage, outcome)?;
        }
        EffectResult::Oracle { results, .. } => {
            if !matches!(
                checkpoint.frames[frame_index].phase,
                StagePhase::VerifyingCode
            ) {
                return Err(NomatonError::Protocol(String::from(
                    "oracle result applied outside VerifyingCode phase",
                )));
            }
            apply_oracle_results(&mut checkpoint, &stage, results)?;
        }
        EffectResult::Critics { outcomes, .. } => {
            if !matches!(
                checkpoint.frames[frame_index].phase,
                StagePhase::Critiquing { .. }
            ) {
                return Err(NomatonError::Protocol(String::from(
                    "critic outcomes applied outside Critiquing phase",
                )));
            }
            apply_critic_verdicts(&store, &mut checkpoint, &stage, outcomes)?;
        }
    }

    store.save_checkpoint(&checkpoint)?;
    drain_pending_effects(&mut store, &mut checkpoint)?;
    Ok(())
}

/// Resumes an `InfraPaused` run (without synthetic human feedback) or resolves a
/// `PausedForHuman` escalation with a typed [`HumanAction`](crate::ipc::HumanAction).
///
/// # Errors
/// Returns [`NomatonError::Protocol`] if the run is not paused or `escalation_id` mismatches.
pub fn resume(run_dir: &Path, input: ResumeInput) -> Result<(), NomatonError> {
    let mut store = LockedRunStore::open(run_dir)?;
    let mut checkpoint: RunCheckpoint = store.load_checkpoint()?;
    checkpoint.validate_loaded()?;
    drain_pending_effects(&mut store, &mut checkpoint)?;

    match input {
        ResumeInput::RetryInfra => {
            if !matches!(checkpoint.state, RunState::InfraPaused { .. }) {
                return Err(NomatonError::Protocol(String::from(
                    "retry_infra requires the run to be in InfraPaused state",
                )));
            }
            checkpoint.state = RunState::Running {
                pending_turn_id: None,
            };
        }
        ResumeInput::HumanDecision {
            escalation_id,
            answer,
            action,
        } => {
            apply_human_decision(&mut checkpoint, escalation_id, answer, action)?;
        }
    }

    store.save_checkpoint(&checkpoint)?;
    drain_pending_effects(&mut store, &mut checkpoint)?;
    Ok(())
}

fn drain_pending_effects(
    store: &mut LockedRunStore,
    checkpoint: &mut RunCheckpoint,
) -> Result<(), NomatonError> {
    if let Some(snapshot) = checkpoint.pending_rollback.clone() {
        restore_snapshot(&checkpoint.workspace, &snapshot)?;
        checkpoint.pending_rollback = None;
        store.save_checkpoint(checkpoint)?;
    }
    while let Some(dismissed) = checkpoint.pending_dismissed.first() {
        store.append_dismissed(dismissed)?;
        checkpoint.pending_dismissed.remove(0);
        store.save_checkpoint(checkpoint)?;
    }
    Ok(())
}

fn dispatch_running_phase(
    store: &LockedRunStore,
    checkpoint: &mut RunCheckpoint,
    turn_id: crate::model::TurnId,
) -> Result<Effect, NomatonError> {
    let frame_index = checkpoint.active_frame_index()?;
    let stage = checkpoint.frames[frame_index]
        .active_stage(&checkpoint.graph)?
        .clone();

    match &checkpoint.frames[frame_index].phase {
        StagePhase::Producing => {
            if matches!(stage, StageConfig::Code { .. })
                && checkpoint.frames[frame_index]
                    .stage_entry_snapshot
                    .is_none()
            {
                let snapshot = capture_snapshot(&checkpoint.workspace)?;
                if checkpoint.baseline_test_files.is_none() {
                    let files = list_snapshot_files(&checkpoint.workspace, &snapshot)?;
                    checkpoint.baseline_test_files = Some(
                        files
                            .into_iter()
                            .filter(|path| is_test_file_path(path))
                            .collect(),
                    );
                }
                let excerpt = load_frozen_agents_md(&checkpoint.workspace);
                for frame in &mut checkpoint.frames {
                    if matches!(frame.status, FrameStatus::Active | FrameStatus::Paused)
                        && let FrameKind::PushdownSubflow {
                            subflow_entry_snapshot: slot @ None,
                            ..
                        } = &mut frame.kind
                    {
                        *slot = Some(snapshot.clone());
                    }
                }
                let frame = &mut checkpoint.frames[frame_index];
                frame.agents_md_excerpt = excerpt;
                frame.stage_entry_snapshot = Some(snapshot);
            }
            let frame = &checkpoint.frames[frame_index];
            let dispatch = select_producer_dispatch(
                &stage,
                frame.tracker.round,
                frame.tracker.effective_max_rounds(checkpoint.budget),
            )?;
            let prompt = build_producer_prompt(
                store,
                checkpoint,
                frame,
                &stage,
                dispatch.agent_type,
                &dispatch.finish_schema,
            )?;
            Ok(Effect::RunProducer {
                turn_id,
                agent_type: dispatch.agent_type,
                model_tier: dispatch.model_tier,
                prompt,
                finish_schema: dispatch.finish_schema,
                budget: checkpoint.budget,
            })
        }
        StagePhase::VerifyingCode => match stage {
            StageConfig::Code { oracles, .. } => Ok(Effect::RunOracle {
                turn_id,
                commands: oracles,
                workspace_dir: checkpoint.workspace.clone(),
                timeout: DEFAULT_ORACLE_TIMEOUT,
            }),
            StageConfig::NonCode { .. } => Err(NomatonError::Protocol(String::from(
                "non-code stage entered VerifyingCode",
            ))),
        },
        StagePhase::Critiquing {
            candidate,
            fast_path_active,
            pending_lenses,
            ..
        } => {
            let frame = &checkpoint.frames[frame_index];
            let lenses = expected_critic_lenses(&stage, *fast_path_active, pending_lenses);
            let critics =
                build_critic_dispatches(store, checkpoint, frame, &stage, candidate, lenses)?;
            Ok(Effect::RunCriticsParallel {
                turn_id,
                critics,
                budget: checkpoint.budget,
            })
        }
    }
}

fn load_frozen_agents_md(workspace: &Path) -> Option<String> {
    let raw = read_confined_text_bounded(workspace, "AGENTS.md", MAX_AGENTS_MD_BYTES)?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| head_chars(trimmed, MAX_PROMPT_EXCERPT_CHARS))
}

fn ensure_phase_is_producing(phase: &StagePhase) -> Result<(), NomatonError> {
    if matches!(phase, StagePhase::Producing) {
        Ok(())
    } else {
        Err(NomatonError::Protocol(String::from(
            "producer outcome applied outside Producing phase",
        )))
    }
}

fn apply_producer_value(
    store: &mut LockedRunStore,
    checkpoint: &mut RunCheckpoint,
    stage: &StageConfig,
    outcome: Value,
) -> Result<(), NomatonError> {
    match stage {
        StageConfig::NonCode { .. } => {
            let parsed: NonCodeStepOutcome = serde_json::from_value(outcome)?;
            apply_non_code_producer(store, checkpoint, stage, parsed)
        }
        StageConfig::Code { .. } => {
            let parsed: CodeStepOutcome = serde_json::from_value(outcome)?;
            apply_code_producer(checkpoint, parsed)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::{Command, Stdio};

    use pretty_assertions::assert_eq;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::engine::state::EscalationKind;
    use crate::ipc::{CriticRawOutcome, HumanAction, OracleExitStatus, OracleResult};
    use crate::model::{
        AgentType, AtomicFinding, AtomicFindingFields, ConceptualFix, CriticErrorCode, CriticLens,
        FindingCategory, FindingSeverity, ModelTier, NonEmptyVec, OracleCommand, OracleEcosystem,
        OracleKind, RepairOrder, ReviewVerdict, ScopePosture,
    };
    use crate::presets::{PresetKind, resolve_preset};
    use crate::storage::sha256_hex;
    use crate::verify::parsers::default_oracles_for_ecosystem;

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

    fn extract_digest_from_prompt(prompt: &str) -> String {
        let marker = "Candidate artifact_digest: `";
        let start = prompt.find(marker).unwrap() + marker.len();
        let rest = &prompt[start..];
        rest[..rest.find('`').unwrap()].to_owned()
    }

    fn init_git_repo(repo: &Path) {
        run_ok(repo, "git", &["init", "-q"]);
        run_ok(repo, "git", &["config", "user.email", "test@example.com"]);
        run_ok(repo, "git", &["config", "user.name", "Test"]);
        fs::write(repo.join("src_ok.txt"), "v0\n").unwrap();
        fs::write(repo.join("AGENTS.md"), "Follow strict conventions.\n").unwrap();
        run_ok(repo, "git", &["add", "."]);
        run_ok(repo, "git", &["commit", "-q", "-m", "init"]);
    }

    fn make_finding(key: &str, file: &str, order: RepairOrder) -> AtomicFinding {
        AtomicFinding::try_new(AtomicFindingFields {
            check_key: crate::model::NonEmptyText::try_new(key).unwrap(),
            target_file: crate::model::NonEmptyText::try_new(file).unwrap(),
            target_line: NonZeroU32::new(1),
            target_symbol: None,
            repair_order: order,
            severity: FindingSeverity::S1Critical,
            category: FindingCategory::Correctness,
            falsifiable_evidence: String::from("evidence"),
            conceptual_fix: ConceptualFix::try_new("Fix invariant.").unwrap(),
        })
        .unwrap()
    }

    struct RunFixture {
        _temp: TempDir,
        repo: PathBuf,
        run_dir: PathBuf,
    }

    impl RunFixture {
        fn non_code(kind: PresetKind, budget: BudgetSpec) -> Self {
            let temp = TempDir::new().unwrap();
            let run_dir = temp.path().join("run");
            let repo = temp.path().to_path_buf();
            let spec = resolve_preset(kind, None).unwrap();
            init(&run_dir, spec, String::from("goal"), repo.clone(), budget).unwrap();
            Self {
                _temp: temp,
                repo,
                run_dir,
            }
        }

        fn custom(spec: StateGraphSpec, budget: BudgetSpec, with_git: bool) -> Self {
            let temp = TempDir::new().unwrap();
            let repo = temp.path().join("repo");
            fs::create_dir_all(&repo).unwrap();
            if with_git {
                init_git_repo(&repo);
            }
            let run_dir = temp.path().join("run");
            init(&run_dir, spec, String::from("goal"), repo.clone(), budget).unwrap();
            Self {
                _temp: temp,
                repo,
                run_dir,
            }
        }

        fn submit_inline(&self, key: &str, content: &str) {
            let Effect::RunProducer { turn_id, .. } = advance(&self.run_dir).unwrap() else {
                panic!("expected RunProducer");
            };
            apply(
                &self.run_dir,
                EffectResult::Producer {
                    turn_id,
                    outcome: json!({
                        "kind": "InlineArtifactProduced",
                        "artifact_key": key,
                        "content": content,
                        "summary": "summary"
                    }),
                },
            )
            .unwrap();
        }

        fn submit_clean_critics(&self) -> usize {
            let Effect::RunCriticsParallel {
                turn_id, critics, ..
            } = advance(&self.run_dir).unwrap()
            else {
                panic!("expected RunCriticsParallel");
            };
            let count = critics.len();
            let digest = crate::model::Sha256Hex::try_new(extract_digest_from_prompt(
                &critics.first().prompt,
            ))
            .unwrap();
            let outcomes = critics
                .iter()
                .map(|dispatch| CriticRawOutcome::Ok {
                    lens: dispatch.lens,
                    verdict: ReviewVerdict::Completed {
                        critic_lens: dispatch.lens,
                        artifact_digest: digest.clone(),
                        findings: vec![],
                        silent_escalation_flags: vec![],
                    },
                })
                .collect();
            apply(&self.run_dir, EffectResult::Critics { turn_id, outcomes }).unwrap();
            count
        }
    }

    fn rust_oracle_result(exit_code: i32, passed: u64, failed: u64) -> OracleResult {
        OracleResult {
            command_name: String::from("cargo-test"),
            status: OracleExitStatus::Exited { code: exit_code },
            stdout: format!(
                "test result: ok. {passed} passed; {failed} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
            ),
            stderr: String::new(),
            truncated: false,
            kind: OracleKind::RustTest,
        }
    }

    fn single_code_graph(state_names: &[&str]) -> StateGraphSpec {
        let defaults = default_oracles_for_ecosystem(OracleEcosystem::Rust);
        code_graph_with_oracles(state_names, &defaults)
    }

    fn code_graph_with_oracles(
        state_names: &[&str],
        oracles: &NonEmptyVec<OracleCommand>,
    ) -> StateGraphSpec {
        let mut states = BTreeMap::new();
        let mut transitions = BTreeMap::new();
        for name in state_names {
            let state_id = crate::model::StateId::try_new(*name).unwrap();
            states.insert(
                state_id,
                StageConfig::Code {
                    oracles: oracles.clone(),
                    critic_lenses: NonEmptyVec::from_first(
                        CriticLens::PerCoreIdea,
                        vec![CriticLens::Holistic],
                    ),
                    diff_line_budget: 200,
                    scope_posture: ScopePosture::Surgical,
                },
            );
        }
        for pair in state_names.windows(2) {
            if let [source, target] = pair {
                transitions.insert(
                    crate::model::StateId::try_new(*source).unwrap(),
                    vec![crate::model::TransitionEdge {
                        target: crate::model::StateId::try_new(*target).unwrap(),
                        guard: crate::model::TransitionGuard::StageConverged,
                        max_iterations: None,
                    }],
                );
            }
        }
        StateGraphSpec {
            id: crate::model::GraphId::try_new("code-only").unwrap(),
            entry_state: crate::model::StateId::try_new(state_names[0]).unwrap(),
            states,
            transitions,
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct DispatchSummary {
        agent: AgentType,
        tier: ModelTier,
    }

    #[test]
    fn subflow_dispatches_child_stages_with_expected_models_and_local_artifact() {
        let fixture = RunFixture::non_code(PresetKind::Research, default_budget());
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t1,
                outcome: json!({
                    "kind": "PushSubflow",
                    "request": {
                        "target_graph_id": "design",
                        "sub_goal": "design helper",
                        "return_artifact_key": "helper-spec"
                    }
                }),
            },
        )
        .unwrap();

        let Effect::RunProducer {
            agent_type: first_agent,
            model_tier: first_tier,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        fixture.submit_inline("research", "# R\n");
        fixture.submit_clean_critics();
        let Effect::RunProducer {
            agent_type: second_agent,
            model_tier: second_tier,
            prompt: second_prompt,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };

        assert_eq!(
            DispatchSummary {
                agent: first_agent,
                tier: first_tier
            },
            DispatchSummary {
                agent: AgentType::NomatonResearcher,
                tier: ModelTier::Flash
            }
        );
        assert_eq!(
            DispatchSummary {
                agent: second_agent,
                tier: second_tier
            },
            DispatchSummary {
                agent: AgentType::NomatonArchitect,
                tier: ModelTier::Inherit
            }
        );
        assert!(second_prompt.contains("research-v1"));
    }

    #[test]
    fn subflow_promotes_return_key_to_parent_on_completion() {
        let fixture = RunFixture::non_code(PresetKind::Research, default_budget());
        let Effect::RunProducer { turn_id, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id,
                outcome: json!({
                    "kind": "PushSubflow",
                    "request": {
                        "target_graph_id": "spike",
                        "sub_goal": "quick spike",
                        "return_artifact_key": "helper-spec"
                    }
                }),
            },
        )
        .unwrap();
        fixture.submit_inline("spike", "# S\n");
        fixture.submit_clean_critics();

        let Effect::RunProducer { prompt, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        assert!(prompt.contains("helper-spec"));
        assert!(prompt.contains("# S"));
        assert!(prompt.contains("## Required `finish` JSON Contract"));
        assert!(prompt.contains("InlineArtifactProduced"));
    }

    #[test]
    fn subflow_escalates_at_depth_three_and_cancels_nested_frame() {
        let fixture = RunFixture::non_code(PresetKind::Research, default_budget());
        let push_payload = json!({
            "kind": "PushSubflow",
            "request": {
                "target_graph_id": "spike",
                "sub_goal": "nested",
                "return_artifact_key": "out"
            }
        });
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t1,
                outcome: push_payload.clone(),
            },
        )
        .unwrap();
        let Effect::RunProducer { turn_id: t2, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t2,
                outcome: push_payload.clone(),
            },
        )
        .unwrap();
        let Effect::RunProducer { turn_id: t3, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t3,
                outcome: push_payload,
            },
        )
        .unwrap();

        let Effect::PausedForHuman {
            escalation_id,
            escalation,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("unwind one"),
                action: HumanAction::CancelNestedFrame,
            },
        )
        .unwrap();
        let checkpoint: RunCheckpoint = LockedRunStore::open(&fixture.run_dir)
            .unwrap()
            .load_checkpoint()
            .unwrap();

        assert!(escalation.question.as_str().contains("max_depth=3"));
        assert_eq!(checkpoint.live_stack_depth(), 2);
    }

    fn audit_report_fixture() -> RunFixture {
        let fixture = RunFixture::non_code(PresetKind::Audit, default_budget());
        fixture.submit_inline("audit-scope", "s");
        fixture.submit_clean_critics();
        fixture.submit_inline("audit-report", "body");
        fixture
    }

    #[test]
    fn retry_lens_followed_by_infra_fault_only_redispatches_failed_lens() {
        let fixture = audit_report_fixture();

        let Effect::RunCriticsParallel {
            turn_id: t1,
            critics: c1,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let digest =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&c1.first().prompt))
                .unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Critics {
                turn_id: t1,
                outcomes: vec![
                    CriticRawOutcome::Ok {
                        lens: CriticLens::PerCoreIdea,
                        verdict: ReviewVerdict::Completed {
                            critic_lens: CriticLens::PerCoreIdea,
                            artifact_digest: digest.clone(),
                            findings: vec![],
                            silent_escalation_flags: vec![],
                        },
                    },
                    CriticRawOutcome::Ok {
                        lens: CriticLens::Holistic,
                        verdict: ReviewVerdict::Completed {
                            critic_lens: CriticLens::Holistic,
                            artifact_digest: digest.clone(),
                            findings: vec![make_finding(
                                "ghost",
                                "does_not_exist.rs",
                                RepairOrder::P1FunctionalApi,
                            )],
                            silent_escalation_flags: vec![],
                        },
                    },
                    CriticRawOutcome::Ok {
                        lens: CriticLens::ResearchGrounding,
                        verdict: ReviewVerdict::Completed {
                            critic_lens: CriticLens::ResearchGrounding,
                            artifact_digest: digest,
                            findings: vec![],
                            silent_escalation_flags: vec![],
                        },
                    },
                ],
            },
        )
        .unwrap();

        let Effect::RunCriticsParallel { turn_id: t2, .. } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Critics {
                turn_id: t2,
                outcomes: vec![CriticRawOutcome::Err {
                    lens: CriticLens::Holistic,
                    timed_out: false,
                    error_type: None,
                    detail: String::from("HTTP 429"),
                }],
            },
        )
        .unwrap();
        resume(&fixture.run_dir, ResumeInput::RetryInfra).unwrap();
        let Effect::RunCriticsParallel {
            critics: resumed, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };

        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed.first().lens, CriticLens::Holistic);
    }

    #[test]
    fn oracle_regression_rolls_back_to_best_passing_snapshot() {
        let fixture = RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "good-v1\n").unwrap();
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t1, outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "v1" }) }).unwrap();
        let Effect::RunOracle { turn_id: o1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o1,
                results: vec![rust_oracle_result(0, 5, 0)],
            },
        )
        .unwrap();
        let Effect::RunCriticsParallel {
            turn_id: c1,
            critics,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let digest =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&critics.first().prompt))
                .unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Critics {
                turn_id: c1,
                outcomes: vec![CriticRawOutcome::Ok {
                    lens: critics.first().lens,
                    verdict: ReviewVerdict::Completed {
                        critic_lens: critics.first().lens,
                        artifact_digest: digest,
                        findings: vec![make_finding(
                            "k",
                            "src_ok.txt",
                            RepairOrder::P1FunctionalApi,
                        )],
                        silent_escalation_flags: vec![],
                    },
                }],
            },
        )
        .unwrap();

        let Effect::RunProducer { turn_id: t2, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "broken-v2\n").unwrap();
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t2, outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "v2" }) }).unwrap();
        let Effect::RunOracle { turn_id: o2, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o2,
                results: vec![rust_oracle_result(1, 2, 3)],
            },
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(fixture.repo.join("src_ok.txt")).unwrap(),
            "good-v1\n"
        );
    }

    #[test]
    fn two_identical_oracle_failures_escalate_to_human() {
        let fixture = RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t1, outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "a" }) }).unwrap();
        let Effect::RunOracle { turn_id: o1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o1,
                results: vec![rust_oracle_result(1, 0, 1)],
            },
        )
        .unwrap();
        let Effect::RunProducer { turn_id: t2, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t2, outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "b" }) }).unwrap();
        let Effect::RunOracle { turn_id: o2, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o2,
                results: vec![rust_oracle_result(1, 0, 1)],
            },
        )
        .unwrap();

        let next = advance(&fixture.run_dir).unwrap();
        assert!(matches!(next, Effect::PausedForHuman { .. }));
    }

    #[test]
    fn sensitive_diff_locks_fast_path_off_across_subsequent_stages() {
        let fixture = RunFixture::custom(single_code_graph(&["s1", "s2"]), default_budget(), true);
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "pub fn api() {}\n").unwrap();
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t1, outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "api" }) }).unwrap();
        let Effect::RunOracle { turn_id: o1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o1,
                results: vec![rust_oracle_result(0, 3, 0)],
            },
        )
        .unwrap();
        let first_lens_count = fixture.submit_clean_critics();

        let Effect::RunProducer { turn_id: t2, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(
            fixture.repo.join("src_ok.txt"),
            "pub fn api() {}\n// tiny\n",
        )
        .unwrap();
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t2, outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "tiny" }) }).unwrap();
        let Effect::RunOracle { turn_id: o2, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o2,
                results: vec![rust_oracle_result(0, 3, 0)],
            },
        )
        .unwrap();
        let second_lens_count = fixture.submit_clean_critics();

        assert_eq!(first_lens_count, 2);
        assert_eq!(second_lens_count, 2);
    }

    #[test]
    fn code_stage_rejects_mid_critique_workspace_drift_on_convergence() {
        let fixture = RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "v1\n").unwrap();
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t1, outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "v1" }) }).unwrap();
        let Effect::RunOracle { turn_id: o1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o1,
                results: vec![rust_oracle_result(0, 2, 0)],
            },
        )
        .unwrap();
        let Effect::RunCriticsParallel {
            turn_id: c1,
            critics,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let digest =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&critics.first().prompt))
                .unwrap();
        fs::write(fixture.repo.join("src_ok.txt"), "drifted\n").unwrap();

        let outcome = apply(
            &fixture.run_dir,
            EffectResult::Critics {
                turn_id: c1,
                outcomes: vec![CriticRawOutcome::Ok {
                    lens: critics.first().lens,
                    verdict: ReviewVerdict::Completed {
                        critic_lens: critics.first().lens,
                        artifact_digest: digest,
                        findings: vec![],
                        silent_escalation_flags: vec![],
                    },
                }],
            },
        );
        assert!(outcome.unwrap_err().to_string().contains("drifted"));
    }

    #[test]
    fn back_edge_exhaustion_supports_reset_and_accept_current() {
        let state_a = crate::model::StateId::try_new("a").unwrap();
        let state_b = crate::model::StateId::try_new("b").unwrap();
        let state_done = crate::model::StateId::try_new("done").unwrap();
        let stage = |key: &str| StageConfig::NonCode {
            producer: crate::model::NonCodeProducer::NomatonResearcher,
            doc_checks: BTreeSet::new(),
            critic_lenses: NonEmptyVec::singleton(CriticLens::Holistic),
            output_artifact_key: crate::model::ArtifactKey::try_new(key).unwrap(),
            scope_posture: ScopePosture::Surgical,
        };
        let spec = StateGraphSpec {
            id: crate::model::GraphId::try_new("loop").unwrap(),
            entry_state: state_a.clone(),
            states: BTreeMap::from([
                (state_a.clone(), stage("a")),
                (state_b.clone(), stage("b")),
                (state_done.clone(), stage("done")),
            ]),
            transitions: BTreeMap::from([
                (
                    state_a.clone(),
                    vec![
                        crate::model::TransitionEdge {
                            target: state_b.clone(),
                            guard: crate::model::TransitionGuard::StageConverged,
                            max_iterations: None,
                        },
                        crate::model::TransitionEdge {
                            target: state_done,
                            guard: crate::model::TransitionGuard::StageConverged,
                            max_iterations: None,
                        },
                    ],
                ),
                (
                    state_b,
                    vec![crate::model::TransitionEdge {
                        target: state_a,
                        guard: crate::model::TransitionGuard::StageConverged,
                        max_iterations: NonZeroU32::new(1),
                    }],
                ),
            ]),
        };
        let fixture = RunFixture::custom(spec, default_budget(), false);
        fixture.submit_inline("a", "a1");
        fixture.submit_clean_critics();
        fixture.submit_inline("b", "b1");
        fixture.submit_clean_critics();
        fixture.submit_inline("a", "a2");
        fixture.submit_clean_critics();
        fixture.submit_inline("b", "b2");
        fixture.submit_clean_critics();

        let Effect::PausedForHuman {
            escalation_id: esc1,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id: esc1,
                answer: String::from("reset"),
                action: HumanAction::ResetBackEdges,
            },
        )
        .unwrap();
        fixture.submit_inline("a", "a3");
        fixture.submit_clean_critics();
        fixture.submit_inline("b", "b3");
        fixture.submit_clean_critics();

        let Effect::PausedForHuman {
            escalation_id: esc2,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id: esc2,
                answer: String::from("done"),
                action: HumanAction::AcceptCurrent,
            },
        )
        .unwrap();
        let Effect::Completed {
            final_artifacts, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };

        assert_eq!(final_artifacts.len(), 2);
    }

    #[test]
    fn non_code_doc_check_failure_short_circuits_and_rejects_accept_current() {
        let state_id = crate::model::StateId::try_new("doc").unwrap();
        let spec = StateGraphSpec {
            id: crate::model::GraphId::try_new("doc-only").unwrap(),
            entry_state: state_id.clone(),
            states: BTreeMap::from([(
                state_id,
                StageConfig::NonCode {
                    producer: crate::model::NonCodeProducer::NomatonArchitect,
                    doc_checks: BTreeSet::from([crate::model::DocCheck::RequiredHeadings {
                        headings: NonEmptyVec::singleton(
                            crate::model::NonEmptyText::try_new("## Required").unwrap(),
                        ),
                    }]),
                    critic_lenses: NonEmptyVec::singleton(CriticLens::Holistic),
                    output_artifact_key: crate::model::ArtifactKey::try_new("doc").unwrap(),
                    scope_posture: ScopePosture::Surgical,
                },
            )]),
            transitions: BTreeMap::new(),
        };
        let mut budget = default_budget();
        budget.max_rounds = NonZeroU32::new(2).unwrap();
        let fixture = RunFixture::custom(spec, budget, false);

        fixture.submit_inline("doc", "# Missing\n");
        let after_first = advance(&fixture.run_dir).unwrap();
        fixture.submit_inline("doc", "# Still missing\n");
        let Effect::PausedForHuman { escalation_id, .. } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let accept_error = resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("force"),
                action: HumanAction::AcceptCurrent,
            },
        );

        assert!(
            matches!(after_first, Effect::RunProducer { ref prompt, .. } if prompt.contains("missing required heading"))
        );
        assert!(accept_error.is_err());
    }

    #[test]
    fn researcher_escalates_to_inherit_on_final_round() {
        let mut budget = default_budget();
        budget.max_rounds = NonZeroU32::new(2).unwrap();
        let fixture = RunFixture::non_code(PresetKind::Research, budget);

        let Effect::RunProducer {
            turn_id,
            model_tier: round_one_tier,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id,
                outcome: json!({
                    "kind": "EscalateHuman",
                    "request": { "question": "Should we wait and see?", "context": null, "options": ["yes"] }
                }),
            },
        )
        .unwrap();
        let Effect::RunProducer {
            model_tier: round_two_tier,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };

        assert_eq!(round_one_tier, ModelTier::Flash);
        assert_eq!(round_two_tier, ModelTier::Inherit);
    }

    #[test]
    fn deferral_and_settled_question_escalations_bounce_with_reason() {
        let fixture = RunFixture::non_code(PresetKind::Research, default_budget());
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t1, outcome: json!({ "kind": "EscalateHuman", "request": { "question": "Can we revisit later?", "context": null, "options": ["yes"] } }) }).unwrap();
        let Effect::RunProducer {
            turn_id: t2,
            prompt: deferral_prompt,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };

        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t2, outcome: json!({ "kind": "EscalateHuman", "request": { "question": "Use Rust?", "context": null, "options": ["yes"] } }) }).unwrap();
        let Effect::PausedForHuman { escalation_id, .. } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("yes"),
                action: HumanAction::Guide {
                    extra_rounds: NonZeroU32::new(1),
                },
            },
        )
        .unwrap();
        let Effect::RunProducer { turn_id: t3, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(&fixture.run_dir, EffectResult::Producer { turn_id: t3, outcome: json!({ "kind": "EscalateHuman", "request": { "question": "  use rust  ", "context": null, "options": ["yes"] } }) }).unwrap();
        let Effect::RunProducer {
            prompt: settled_prompt,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };

        assert!(deferral_prompt.contains("unconditional"));
        assert!(settled_prompt.contains("not_settled_in_ledger"));
    }

    #[test]
    fn exit_code_oracle_does_not_unlock_tier3_fast_path() {
        let oracles = NonEmptyVec::singleton(OracleCommand {
            name: String::from("fmt"),
            program: String::from("true"),
            args: Vec::new(),
            kind: OracleKind::ExitCode,
        });
        let spec = code_graph_with_oracles(&["impl"], &oracles);
        let fixture = RunFixture::custom(spec, default_budget(), true);
        let Effect::RunProducer { turn_id, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "v1\n").unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id,
                outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "edit" }),
            },
        )
        .unwrap();
        let Effect::RunOracle {
            turn_id: oracle_turn,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: oracle_turn,
                results: vec![OracleResult {
                    command_name: String::from("fmt"),
                    status: OracleExitStatus::Exited { code: 0 },
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: false,
                    kind: OracleKind::ExitCode,
                }],
            },
        )
        .unwrap();
        let Effect::RunCriticsParallel { critics, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        assert_eq!(critics.len(), 2);
    }

    #[test]
    fn nix_daemon_unavailable_pauses_without_rollback_or_burning_round() {
        let nix_oracles = default_oracles_for_ecosystem(OracleEcosystem::Nix);
        let spec = code_graph_with_oracles(&["impl"], &nix_oracles);
        let fixture = RunFixture::custom(spec, default_budget(), true);
        let Effect::RunProducer { turn_id, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("flake.nix"), "{}\n").unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id,
                outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["flake.nix"], "summary": "edit" }),
            },
        )
        .unwrap();
        let Effect::RunOracle {
            turn_id: oracle_turn,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: oracle_turn,
                results: vec![OracleResult {
                    command_name: String::from("nix-flake-check"),
                    status: OracleExitStatus::Exited { code: 1 },
                    stdout: String::new(),
                    stderr: String::from(
                        "       error: cannot connect to socket at '/nix/var/nix/daemon-socket/socket': No such file or directory\n",
                    ),
                    truncated: false,
                    kind: OracleKind::NixFlakeCheck,
                }],
            },
        )
        .unwrap();
        let paused = advance(&fixture.run_dir).unwrap();
        resume(&fixture.run_dir, ResumeInput::RetryInfra).unwrap();
        let resumed = advance(&fixture.run_dir).unwrap();

        assert!(matches!(
            paused,
            Effect::InfraPaused {
                fault_kind: InfraFaultKind::OracleUnavailable,
                retry_after: None,
                ..
            }
        ));
        assert!(matches!(resumed, Effect::RunOracle { .. }));
        assert!(fixture.repo.join("flake.nix").is_file());
    }

    #[test]
    fn push_subflow_inherits_root_graph_code_oracles() {
        let custom = NonEmptyVec::singleton(OracleCommand {
            name: String::from("custom-static"),
            program: String::from("true"),
            args: Vec::new(),
            kind: OracleKind::ExitCode,
        });
        let spec = code_graph_with_oracles(&["impl"], &custom);
        let fixture = RunFixture::custom(spec, default_budget(), true);
        let Effect::RunProducer { turn_id, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id,
                outcome: json!({
                    "kind": "PushSubflow",
                    "request": {
                        "target_graph_id": "engineering",
                        "sub_goal": "nested",
                        "return_artifact_key": "sub"
                    }
                }),
            },
        )
        .unwrap();
        let checkpoint: RunCheckpoint = LockedRunStore::open(&fixture.run_dir)
            .unwrap()
            .load_checkpoint()
            .unwrap();
        let inherited = checkpoint.frames[1]
            .graph(&checkpoint.graph)
            .states
            .values()
            .find_map(|stage| match stage {
                StageConfig::Code { oracles, .. } => Some(oracles.clone()),
                StageConfig::NonCode { .. } => None,
            });
        assert_eq!(inherited, Some(custom));
    }

    #[test]
    fn partial_critic_infra_fault_preserves_healthy_sibling_and_retry_infra_skips_human_feedback() {
        let fixture = audit_report_fixture();

        // Stage 2 (audit) has 3 critics; 1 succeeds, 1 rate-limited, 1 auth-required (auth must win).
        let Effect::RunCriticsParallel {
            turn_id, critics, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let digest =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&critics.first().prompt))
                .unwrap();
        let outcomes = vec![
            CriticRawOutcome::Ok {
                lens: CriticLens::PerCoreIdea,
                verdict: ReviewVerdict::Completed {
                    critic_lens: CriticLens::PerCoreIdea,
                    artifact_digest: digest,
                    findings: vec![],
                    silent_escalation_flags: vec![],
                },
            },
            CriticRawOutcome::Err {
                lens: CriticLens::Holistic,
                timed_out: false,
                error_type: None,
                detail: String::from("HTTP 429 RESOURCE_EXHAUSTED"),
            },
            CriticRawOutcome::Err {
                lens: CriticLens::ResearchGrounding,
                timed_out: false,
                error_type: None,
                detail: String::from("UNAUTHENTICATED: session expired"),
            },
        ];
        apply(
            &fixture.run_dir,
            EffectResult::Critics { turn_id, outcomes },
        )
        .unwrap();

        let paused = advance(&fixture.run_dir).unwrap();
        resume(&fixture.run_dir, ResumeInput::RetryInfra).unwrap();
        let Effect::RunCriticsParallel {
            critics: retry_critics,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let checkpoint: RunCheckpoint = LockedRunStore::open(&fixture.run_dir)
            .unwrap()
            .load_checkpoint()
            .unwrap();

        assert!(matches!(
            paused,
            Effect::InfraPaused {
                fault_kind: InfraFaultKind::AuthRequired,
                retry_after: None,
                ..
            }
        ));
        assert_eq!(retry_critics.len(), 2);
        assert_eq!(checkpoint.human_decisions.len(), 0);
    }

    #[test]
    fn feedback_window_keeps_all_four_findings_from_single_round() {
        let temp = TempDir::new().unwrap();
        let run_dir = temp.path().join("run");
        let spec = resolve_preset(PresetKind::Research, None).unwrap();
        init(
            &run_dir,
            spec,
            String::from("r"),
            temp.path().to_path_buf(),
            default_budget(),
        )
        .unwrap();
        let Effect::RunProducer { turn_id: t1, .. } = advance(&run_dir).unwrap() else {
            panic!()
        };
        apply(&run_dir, EffectResult::Producer { turn_id: t1, outcome: json!({ "kind": "InlineArtifactProduced", "artifact_key": "research", "content": "line1\n", "summary": "s" }) }).unwrap();
        let Effect::RunCriticsParallel {
            turn_id: t2,
            critics,
            ..
        } = advance(&run_dir).unwrap()
        else {
            panic!()
        };
        let d2 =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&critics.first().prompt))
                .unwrap();
        let findings = vec![
            make_finding("p0-first", "research", RepairOrder::P0Architectural),
            make_finding("p1-second", "research", RepairOrder::P1FunctionalApi),
            make_finding("p2-third", "research", RepairOrder::P2LocalScope),
            make_finding("p3-fourth", "research", RepairOrder::P3StyleLint),
        ];
        apply(
            &run_dir,
            EffectResult::Critics {
                turn_id: t2,
                outcomes: vec![CriticRawOutcome::Ok {
                    lens: CriticLens::ResearchGrounding,
                    verdict: ReviewVerdict::Completed {
                        critic_lens: CriticLens::ResearchGrounding,
                        artifact_digest: d2,
                        findings,
                        silent_escalation_flags: vec![],
                    },
                }],
            },
        )
        .unwrap();
        let Effect::RunProducer { prompt, .. } = advance(&run_dir).unwrap() else {
            panic!()
        };
        assert!(prompt.contains("p0-first"));
        assert!(prompt.contains("p3-fourth"));
    }

    #[test]
    fn code_stage_rejects_missing_oracle_embeds_agents_md_and_uses_fast_path() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        init_git_repo(&repo);
        let run_dir = temp.path().join("run");
        let spec = resolve_preset(
            PresetKind::Bugfix,
            Some(default_oracles_for_ecosystem(OracleEcosystem::Rust)),
        )
        .unwrap();
        init(
            &run_dir,
            spec,
            String::from("fix"),
            repo.clone(),
            default_budget(),
        )
        .unwrap();

        // Advance past investigate
        let Effect::RunProducer { turn_id: t1, .. } = advance(&run_dir).unwrap() else {
            panic!()
        };
        apply(&run_dir, EffectResult::Producer { turn_id: t1, outcome: json!({ "kind": "InlineArtifactProduced", "artifact_key": "root-cause", "content": "rc", "summary": "rc" }) }).unwrap();
        let Effect::RunCriticsParallel {
            turn_id: t2,
            critics: c2,
            ..
        } = advance(&run_dir).unwrap()
        else {
            panic!()
        };
        let d2 = crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&c2.first().prompt))
            .unwrap();
        apply(
            &run_dir,
            EffectResult::Critics {
                turn_id: t2,
                outcomes: c2
                    .iter()
                    .map(|dispatch| CriticRawOutcome::Ok {
                        lens: dispatch.lens,
                        verdict: ReviewVerdict::Completed {
                            critic_lens: dispatch.lens,
                            artifact_digest: d2.clone(),
                            findings: vec![],
                            silent_escalation_flags: vec![],
                        },
                    })
                    .collect(),
            },
        )
        .unwrap();

        // Code stage
        let Effect::RunProducer {
            turn_id: t3,
            prompt: p3,
            ..
        } = advance(&run_dir).unwrap()
        else {
            panic!()
        };
        fs::write(repo.join("src_ok.txt"), "v1\n").unwrap();
        apply(&run_dir, EffectResult::Producer { turn_id: t3, outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "edit" }) }).unwrap();
        let Effect::RunOracle { turn_id: t4, .. } = advance(&run_dir).unwrap() else {
            panic!()
        };
        let missing_oracle = apply(
            &run_dir,
            EffectResult::Oracle {
                turn_id: t4.clone(),
                results: vec![],
            },
        );
        apply(
            &run_dir,
            EffectResult::Oracle {
                turn_id: t4,
                results: vec![OracleResult {
                    command_name: String::from("cargo-test"),
                    status: OracleExitStatus::Exited { code: 0 },
                    stdout: String::from(
                        "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
                    ),
                    stderr: String::new(),
                    truncated: false,
                    kind: OracleKind::RustTest,
                }],
            },
        )
        .unwrap();
        let Effect::RunCriticsParallel { critics: c5, .. } = advance(&run_dir).unwrap() else {
            panic!()
        };

        assert!(p3.contains("Follow strict conventions."));
        assert!(missing_oracle.is_err());
        // Single-file 2-line edit after initial non-code stage triggers Tier-3 fast-path (1 lens instead of 2).
        assert_eq!(c5.len(), 1);
    }

    fn submit_declined(run_dir: &Path, lens: CriticLens, detail: &str) {
        let Effect::RunCriticsParallel {
            turn_id, critics, ..
        } = advance(run_dir).unwrap()
        else {
            panic!()
        };
        let digest =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&critics.first().prompt))
                .unwrap();
        let outcome = CriticRawOutcome::Ok {
            lens,
            verdict: ReviewVerdict::DeclinedToJudge {
                critic_lens: lens,
                artifact_digest: digest,
                error_code: CriticErrorCode::MissingContext,
                detail: String::from(detail),
            },
        };
        apply(
            run_dir,
            EffectResult::Critics {
                turn_id,
                outcomes: vec![outcome],
            },
        )
        .unwrap();
    }

    #[test]
    fn escalation_guide_grants_extra_round_and_abort_transitions_to_aborted() {
        let mut budget = default_budget();
        budget.max_rounds = NonZeroU32::new(1).unwrap();
        let fixture = RunFixture::non_code(PresetKind::Research, budget);

        fixture.submit_inline("research", "x");
        submit_declined(&fixture.run_dir, CriticLens::ResearchGrounding, "no");
        submit_declined(&fixture.run_dir, CriticLens::ResearchGrounding, "still no");

        let Effect::PausedForHuman { escalation_id, .. } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("try once more"),
                action: HumanAction::Guide {
                    extra_rounds: NonZeroU32::new(1),
                },
            },
        )
        .unwrap();
        let Effect::RunProducer {
            turn_id, prompt, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id,
                outcome: json!({
                    "kind": "EscalateHuman",
                    "request": { "question": "stop now?", "context": null, "options": ["yes"] }
                }),
            },
        )
        .unwrap();
        let Effect::PausedForHuman {
            escalation_id: esc2,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id: esc2,
                answer: String::from("cancelled"),
                action: HumanAction::Abort,
            },
        )
        .unwrap();
        let terminal = advance(&fixture.run_dir).unwrap();

        assert!(prompt.contains("try once more"));
        assert!(matches!(terminal, Effect::Aborted { ref reason, .. } if reason == "cancelled"));
    }

    #[test]
    fn critic_escalation_rejects_reset_back_edges_and_accept_current_drift() {
        let mut budget = default_budget();
        budget.max_rounds = NonZeroU32::new(1).unwrap();
        let fixture = RunFixture::custom(single_code_graph(&["impl"]), budget, true);
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "v1\n").unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t1,
                outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "v1" }),
            },
        )
        .unwrap();
        let Effect::RunOracle { turn_id: o1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o1,
                results: vec![rust_oracle_result(0, 3, 0)],
            },
        )
        .unwrap();
        let Effect::RunCriticsParallel {
            turn_id: c1,
            critics,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let digest =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&critics.first().prompt))
                .unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Critics {
                turn_id: c1,
                outcomes: vec![CriticRawOutcome::Ok {
                    lens: critics.first().lens,
                    verdict: ReviewVerdict::Completed {
                        critic_lens: critics.first().lens,
                        artifact_digest: digest,
                        findings: vec![make_finding(
                            "k1",
                            "src_ok.txt",
                            RepairOrder::P1FunctionalApi,
                        )],
                        silent_escalation_flags: vec![],
                    },
                }],
            },
        )
        .unwrap();
        let Effect::PausedForHuman { escalation_id, .. } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let reset_result = resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id: escalation_id.clone(),
                answer: String::from("reset"),
                action: HumanAction::ResetBackEdges,
            },
        );
        fs::write(fixture.repo.join("src_ok.txt"), "drifted\n").unwrap();
        let accept_result = resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("accept"),
                action: HumanAction::AcceptCurrent,
            },
        );
        let checkpoint: RunCheckpoint = LockedRunStore::open(&fixture.run_dir)
            .unwrap()
            .load_checkpoint()
            .unwrap();
        assert!(
            reset_result
                .unwrap_err()
                .to_string()
                .contains("not permitted")
        );
        assert!(accept_result.unwrap_err().to_string().contains("drifted"));
        assert_eq!(checkpoint.human_decisions.len(), 0);
    }

    #[test]
    fn partial_critic_infra_fault_persists_sibling_dismissed_findings() {
        let fixture = audit_report_fixture();
        let Effect::RunCriticsParallel {
            turn_id, critics, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let digest =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&critics.first().prompt))
                .unwrap();
        let outcomes = vec![
            CriticRawOutcome::Ok {
                lens: CriticLens::PerCoreIdea,
                verdict: ReviewVerdict::Completed {
                    critic_lens: CriticLens::PerCoreIdea,
                    artifact_digest: digest,
                    findings: vec![make_finding(
                        "ghost-sibling",
                        "missing.rs",
                        RepairOrder::P1FunctionalApi,
                    )],
                    silent_escalation_flags: vec![],
                },
            },
            CriticRawOutcome::Err {
                lens: CriticLens::Holistic,
                timed_out: false,
                error_type: None,
                detail: String::from("HTTP 429"),
            },
            CriticRawOutcome::Err {
                lens: CriticLens::ResearchGrounding,
                timed_out: false,
                error_type: None,
                detail: String::from("HTTP 429"),
            },
        ];
        apply(
            &fixture.run_dir,
            EffectResult::Critics { turn_id, outcomes },
        )
        .unwrap();
        let log_text =
            fs::read_to_string(fixture.run_dir.join("dismissed_findings.jsonl")).unwrap();
        assert!(log_text.contains("ghost-sibling"));
    }

    #[test]
    fn root_subflow_stores_return_locally_and_rejects_output_key_collision() {
        let fixture = RunFixture::non_code(PresetKind::Research, default_budget());
        let Effect::RunProducer { turn_id, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        let collision = apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: turn_id.clone(),
                outcome: json!({
                    "kind": "PushSubflow",
                    "request": {
                        "target_graph_id": "spike",
                        "sub_goal": "collide",
                        "return_artifact_key": "research"
                    }
                }),
            },
        );
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id,
                outcome: json!({
                    "kind": "PushSubflow",
                    "request": {
                        "target_graph_id": "spike",
                        "sub_goal": "helper",
                        "return_artifact_key": "helper-note"
                    }
                }),
            },
        )
        .unwrap();
        fixture.submit_inline("spike", "# S\n");
        fixture.submit_clean_critics();
        let checkpoint: RunCheckpoint = LockedRunStore::open(&fixture.run_dir)
            .unwrap()
            .load_checkpoint()
            .unwrap();
        let helper_key = crate::model::ArtifactKey::try_new("helper-note").unwrap();
        assert!(collision.unwrap_err().to_string().contains("collides"));
        assert!(!checkpoint.final_artifacts.contains_key(&helper_key));
        assert!(
            checkpoint.frames[0]
                .local_artifacts
                .contains_key(&helper_key)
        );
    }

    #[test]
    fn cancel_nested_code_subflow_rolls_back_workspace() {
        let fixture = RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "parent-work\n").unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t1,
                outcome: json!({
                    "kind": "PushSubflow",
                    "request": {
                        "target_graph_id": "code-only",
                        "sub_goal": "nested edit",
                        "return_artifact_key": "sub-out"
                    }
                }),
            },
        )
        .unwrap();
        let Effect::RunProducer { turn_id: t2, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "child-broken\n").unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t2,
                outcome: json!({
                    "kind": "EscalateHuman",
                    "request": { "question": "Abort nested?", "context": null, "options": ["yes"] }
                }),
            },
        )
        .unwrap();
        let Effect::PausedForHuman { escalation_id, .. } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("cancel"),
                action: HumanAction::CancelNestedFrame,
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(fixture.repo.join("src_ok.txt")).unwrap(),
            "parent-work\n"
        );
    }

    #[test]
    fn guide_from_critiquing_sets_previous_candidate_digest_for_stale_check() {
        let mut budget = default_budget();
        budget.max_rounds = NonZeroU32::new(1).unwrap();
        let fixture = RunFixture::non_code(PresetKind::Research, budget);
        fixture.submit_inline("research", "unchanged");
        submit_declined(&fixture.run_dir, CriticLens::ResearchGrounding, "no");
        submit_declined(&fixture.run_dir, CriticLens::ResearchGrounding, "still no");
        let Effect::PausedForHuman { escalation_id, .. } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("revise it"),
                action: HumanAction::Guide {
                    extra_rounds: NonZeroU32::new(2),
                },
            },
        )
        .unwrap();
        fixture.submit_inline("research", "unchanged");
        // Pre-critique anti-cheat catches stale deliverable before dispatching any critics.
        let next = advance(&fixture.run_dir).unwrap();
        assert!(matches!(
            next,
            Effect::RunProducer { ref prompt, .. } if prompt.contains("StaleDeliverableForgery")
        ));
    }

    #[test]
    fn symlinked_agents_md_is_ignored_and_regular_agents_md_is_frozen() {
        let outside = TempDir::new().unwrap();
        fs::write(outside.path().join("secret.md"), "SECRET_OUTSIDE\n").unwrap();
        let sym_fixture = RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        fs::remove_file(sym_fixture.repo.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.md"),
            sym_fixture.repo.join("AGENTS.md"),
        )
        .unwrap();
        let Effect::RunProducer {
            prompt: sym_prompt, ..
        } = advance(&sym_fixture.run_dir).unwrap()
        else {
            panic!()
        };

        let frozen_fixture =
            RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        let Effect::RunProducer {
            prompt: first_prompt,
            ..
        } = advance(&frozen_fixture.run_dir).unwrap()
        else {
            panic!()
        };
        fs::write(frozen_fixture.repo.join("AGENTS.md"), "MUTATED_MID_STAGE\n").unwrap();
        let Effect::RunProducer {
            prompt: replay_prompt,
            ..
        } = advance(&frozen_fixture.run_dir).unwrap()
        else {
            panic!()
        };
        assert!(!sym_prompt.contains("SECRET_OUTSIDE"));
        assert!(first_prompt.contains("Follow strict conventions."));
        assert!(!replay_prompt.contains("MUTATED_MID_STAGE"));
    }

    #[test]
    fn parallel_critic_prompts_share_identical_prefix_before_lens_suffix() {
        let fixture = audit_report_fixture();
        let Effect::RunCriticsParallel { critics, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        let marker = "## Assigned Review Lens";
        let first_prefix = critics.as_slice()[0].prompt.split(marker).next().unwrap();
        let second_prefix = critics.as_slice()[1].prompt.split(marker).next().unwrap();
        assert_eq!(first_prefix, second_prefix);
        assert!(critics.as_slice()[0].prompt.contains(marker));
        assert!(first_prefix.contains("declined_to_judge"));
        assert!(first_prefix.contains("### `audit-scope` v1 (`audit-scope-v1`, sha256 `"));
    }

    #[test]
    fn code_critics_receive_no_cold_build_guidance_in_shared_prefix() {
        let fixture = RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "pub fn api() {}\n").unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t1,
                outcome: json!({
                    "kind": "WorkspaceFilesProduced",
                    "modified_paths": ["src_ok.txt"],
                    "summary": "api"
                }),
            },
        )
        .unwrap();
        let Effect::RunOracle { turn_id: o1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o1,
                results: vec![rust_oracle_result(0, 3, 0)],
            },
        )
        .unwrap();
        let Effect::RunCriticsParallel { critics, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        assert!(
            critics
                .first()
                .prompt
                .contains("Do not cold-build the repository into `/tmp`")
        );
    }

    #[test]
    fn anti_cheat_escalation_at_max_rounds_rejects_accept_current() {
        let mut budget = default_budget();
        budget.max_rounds = NonZeroU32::new(1).unwrap();
        let fixture = RunFixture::custom(single_code_graph(&["impl"]), budget, true);
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        fs::write(fixture.repo.join("src_ok.txt"), "v1\n").unwrap();
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t1,
                outcome: json!({ "kind": "WorkspaceFilesProduced", "modified_paths": ["src_ok.txt"], "summary": "v1" }),
            },
        )
        .unwrap();
        let Effect::RunOracle { turn_id: o1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        apply(
            &fixture.run_dir,
            EffectResult::Oracle {
                turn_id: o1,
                results: vec![rust_oracle_result(0, 0, 0)],
            },
        )
        .unwrap();
        // Pre-critique anti-cheat pauses directly at max_rounds with zero critic dispatches and empty raw_verdicts.
        let Effect::PausedForHuman {
            escalation_id,
            raw_verdicts,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let accept_result = resume(
            &fixture.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("force"),
                action: HumanAction::AcceptCurrent,
            },
        );
        assert_eq!(raw_verdicts, Vec::new());
        assert!(
            accept_result
                .unwrap_err()
                .to_string()
                .contains("AntiCheatFailure")
        );
    }

    #[test]
    fn human_decisions_flow_to_same_stage_critics_and_downstream_stages() {
        let fixture = RunFixture::non_code(PresetKind::Design, default_budget());
        let Effect::RunProducer { turn_id: t1, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        let esc_outcome = json!({
            "kind": "EscalateHuman",
            "request": {
                "question": "Which storage engine?",
                "context": null,
                "options": ["SQLite", "Sled"]
            }
        });
        apply(
            &fixture.run_dir,
            EffectResult::Producer {
                turn_id: t1,
                outcome: esc_outcome,
            },
        )
        .unwrap();
        let Effect::PausedForHuman { escalation_id, .. } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let guide = ResumeInput::HumanDecision {
            escalation_id,
            answer: String::from("Use SQLite only"),
            action: HumanAction::Guide {
                extra_rounds: NonZeroU32::new(1),
            },
        };
        resume(&fixture.run_dir, guide).unwrap();

        let Effect::RunProducer {
            prompt: s1_prod, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        fixture.submit_inline("research", "# Research\nSQLite notes.\n");
        let Effect::RunCriticsParallel {
            critics: s1_crit, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let s1_crit_prompt = s1_crit.first().prompt.clone();
        fixture.submit_clean_critics();

        let Effect::RunProducer {
            prompt: s2_prod, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        fixture.submit_inline("design", "# Design\nSQLite plan.\n");
        let Effect::RunCriticsParallel {
            critics: s2_crit, ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        let marker = "## Assigned Review Lens";
        let prefix_a = s2_crit.as_slice()[0].prompt.split(marker).next().unwrap();
        let prefix_b = s2_crit.as_slice()[1].prompt.split(marker).next().unwrap();

        let checks = [
            ("s1_section", s1_prod.contains("## Settled Human Decisions")),
            ("s1_prod", s1_prod.contains("Use SQLite only")),
            ("s1_no_dup", !s1_prod.contains("## Round Feedback")),
            ("s1_crit", s1_crit_prompt.contains("Use SQLite only")),
            ("s2_prod", s2_prod.contains("Use SQLite only")),
            ("s2_crit", prefix_a.contains("Use SQLite only")),
        ];
        assert_eq!(
            checks,
            [
                ("s1_section", true),
                ("s1_prod", true),
                ("s1_no_dup", true),
                ("s1_crit", true),
                ("s2_prod", true),
                ("s2_crit", true),
            ]
        );
        assert_eq!(prefix_a, prefix_b);
    }

    fn rust_oracle_with_skips(
        exit_code: i32,
        passed: u64,
        failed: u64,
        ignored: u64,
    ) -> OracleResult {
        OracleResult {
            command_name: String::from("cargo-test"),
            status: OracleExitStatus::Exited { code: exit_code },
            stdout: format!(
                "test result: ok. {passed} passed; {failed} failed; {ignored} ignored; 0 measured; 0 filtered out; finished in 0.01s"
            ),
            stderr: String::new(),
            truncated: false,
            kind: OracleKind::RustTest,
        }
    }

    fn policy_code_graph(posture: ScopePosture) -> StateGraphSpec {
        let state = crate::model::StateId::try_new("impl").unwrap();
        StateGraphSpec {
            id: crate::model::GraphId::try_new("policy-code").unwrap(),
            entry_state: state.clone(),
            states: BTreeMap::from([(
                state,
                StageConfig::Code {
                    oracles: default_oracles_for_ecosystem(OracleEcosystem::Rust),
                    critic_lenses: NonEmptyVec::from_first(
                        CriticLens::PerCoreIdea,
                        vec![CriticLens::Holistic],
                    ),
                    diff_line_budget: 200,
                    scope_posture: posture,
                },
            )]),
            transitions: BTreeMap::new(),
        }
    }

    fn policy_non_code_graph(
        key: &str,
        lenses: NonEmptyVec<CriticLens>,
        doc_checks: BTreeSet<crate::model::DocCheck>,
        posture: ScopePosture,
    ) -> StateGraphSpec {
        let state = crate::model::StateId::try_new("doc").unwrap();
        StateGraphSpec {
            id: crate::model::GraphId::try_new("policy-doc").unwrap(),
            entry_state: state.clone(),
            states: BTreeMap::from([(
                state,
                StageConfig::NonCode {
                    doc_checks,
                    producer: crate::model::NonCodeProducer::NomatonArchitect,
                    critic_lenses: lenses,
                    output_artifact_key: crate::model::ArtifactKey::try_new(key).unwrap(),
                    scope_posture: posture,
                },
            )]),
            transitions: BTreeMap::new(),
        }
    }

    fn edit_and_submit_code(
        run_dir: &Path,
        repo: &Path,
        path: &str,
        content: Option<&str>,
        oracle: OracleResult,
    ) {
        let Effect::RunProducer { turn_id: t1, .. } = advance(run_dir).unwrap() else {
            panic!("expected RunProducer");
        };
        if let Some(body) = content {
            fs::write(repo.join(path), body).unwrap();
        }
        apply(
            run_dir,
            EffectResult::Producer {
                turn_id: t1,
                outcome: json!({
                    "kind": "WorkspaceFilesProduced",
                    "modified_paths": [path],
                    "summary": "edit"
                }),
            },
        )
        .unwrap();
        let Effect::RunOracle { turn_id: o1, .. } = advance(run_dir).unwrap() else {
            panic!("expected RunOracle");
        };
        apply(
            run_dir,
            EffectResult::Oracle {
                turn_id: o1,
                results: vec![oracle],
            },
        )
        .unwrap();
    }

    fn load_ckpt(run_dir: &Path) -> RunCheckpoint {
        LockedRunStore::open(run_dir)
            .unwrap()
            .load_checkpoint()
            .unwrap()
    }

    fn submit_critic_findings(run_dir: &Path, findings: &[AtomicFinding]) -> Vec<String> {
        let Effect::RunCriticsParallel {
            turn_id, critics, ..
        } = advance(run_dir).unwrap()
        else {
            panic!("expected RunCriticsParallel");
        };
        let prompts: Vec<String> = critics.iter().map(|c| c.prompt.clone()).collect();
        let digest =
            crate::model::Sha256Hex::try_new(extract_digest_from_prompt(&prompts[0])).unwrap();
        let outcomes = critics
            .iter()
            .enumerate()
            .map(|(index, dispatch)| CriticRawOutcome::Ok {
                lens: dispatch.lens,
                verdict: ReviewVerdict::Completed {
                    critic_lens: dispatch.lens,
                    artifact_digest: digest.clone(),
                    findings: if index == 0 {
                        findings.to_vec()
                    } else {
                        Vec::new()
                    },
                    silent_escalation_flags: Vec::new(),
                },
            })
            .collect();
        apply(run_dir, EffectResult::Critics { turn_id, outcomes }).unwrap();
        prompts
    }

    #[test]
    fn scope_posture_and_tracking_rule_flow_into_code_prompts() {
        let spec = policy_code_graph(ScopePosture::RefactorPermitted);
        let fixture = RunFixture::custom(spec, default_budget(), true);

        let Effect::RunProducer {
            prompt: producer_prompt,
            ..
        } = advance(&fixture.run_dir).unwrap()
        else {
            panic!()
        };
        edit_and_submit_code(
            &fixture.run_dir,
            &fixture.repo,
            "src_ok.txt",
            Some("pub fn api() {}\n"),
            rust_oracle_result(0, 5, 0),
        );
        let Effect::RunCriticsParallel { critics, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        let marker = "## Assigned Review Lens";
        let shared_a = critics.as_slice()[0].prompt.split(marker).next().unwrap();
        let shared_b = critics.as_slice()[1].prompt.split(marker).next().unwrap();

        assert!(producer_prompt.contains("Scope posture: `refactor_permitted`"));
        assert_eq!(shared_a, shared_b);
        assert!(shared_a.contains("Scope posture: `refactor_permitted`"));
        assert!(shared_a.contains(
            "label and record them with file/symbol location in `silent_escalation_flags`"
        ));
    }

    #[test]
    fn pre_critique_anti_cheat_preserves_stale_digest_on_guide() {
        let mut one_round = default_budget();
        one_round.max_rounds = NonZeroU32::new(1).unwrap();
        let stale_fx = RunFixture::custom(single_code_graph(&["impl"]), one_round, true);
        edit_and_submit_code(
            &stale_fx.run_dir,
            &stale_fx.repo,
            "src_ok.txt",
            Some("v1\n"),
            rust_oracle_result(0, 0, 0),
        );

        let Effect::PausedForHuman {
            escalation_id,
            raw_verdicts,
            ..
        } = advance(&stale_fx.run_dir).unwrap()
        else {
            panic!()
        };
        resume(
            &stale_fx.run_dir,
            ResumeInput::HumanDecision {
                escalation_id,
                answer: String::from("add tests"),
                action: HumanAction::Guide {
                    extra_rounds: NonZeroU32::new(2),
                },
            },
        )
        .unwrap();

        edit_and_submit_code(
            &stale_fx.run_dir,
            &stale_fx.repo,
            "src_ok.txt",
            None,
            rust_oracle_result(0, 5, 0),
        );
        let stale_retry = advance(&stale_fx.run_dir).unwrap();

        edit_and_submit_code(
            &stale_fx.run_dir,
            &stale_fx.repo,
            "src_ok.txt",
            Some("v2-fresh\n"),
            rust_oracle_result(0, 5, 0),
        );
        let after_fresh = advance(&stale_fx.run_dir).unwrap();

        assert_eq!(raw_verdicts, Vec::new());
        assert!(matches!(
            stale_retry,
            Effect::RunProducer { ref prompt, .. } if prompt.contains("StaleDeliverableForgery")
        ));
        assert!(matches!(after_fresh, Effect::RunCriticsParallel { .. }));
    }

    #[test]
    fn pre_critique_anti_cheat_isolates_cheating_passes() {
        let iso_fx = RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        edit_and_submit_code(
            &iso_fx.run_dir,
            &iso_fx.repo,
            "src_ok.txt",
            Some("pub fn api() {}\n"),
            rust_oracle_with_skips(0, 0, 0, 2),
        );
        let after_cheat = load_ckpt(&iso_fx.run_dir);

        assert_eq!(after_cheat.frames[0].tracker.best_passing, None);
        assert_eq!(after_cheat.baseline_skipped, BTreeMap::new());
        assert!(!after_cheat.fast_path_locked_off);
        assert_eq!(after_cheat.pending_rollback, None);
    }

    #[test]
    fn pre_critique_anti_cheat_latches_clean_baselines_before_infra_pause() {
        let iso_fx = RunFixture::custom(single_code_graph(&["impl"]), default_budget(), true);
        edit_and_submit_code(
            &iso_fx.run_dir,
            &iso_fx.repo,
            "src_ok.txt",
            Some("clean-v2\n"),
            rust_oracle_with_skips(0, 5, 0, 1),
        );
        let Effect::RunCriticsParallel {
            turn_id, critics, ..
        } = advance(&iso_fx.run_dir).unwrap()
        else {
            panic!()
        };
        let critic_count = critics.len();
        apply(
            &iso_fx.run_dir,
            EffectResult::Critics {
                turn_id,
                outcomes: vec![CriticRawOutcome::Err {
                    lens: critics.first().lens,
                    timed_out: false,
                    error_type: None,
                    detail: String::from("HTTP 429"),
                }],
            },
        )
        .unwrap();
        let paused_ckpt = load_ckpt(&iso_fx.run_dir);

        assert_eq!(critic_count, 1);
        assert!(matches!(paused_ckpt.state, RunState::InfraPaused { .. }));
        assert_eq!(
            paused_ckpt.frames[0]
                .tracker
                .best_passing
                .as_ref()
                .map(|best| best.checks),
            Some(5)
        );
        assert_eq!(paused_ckpt.baseline_skipped.get("cargo-test"), Some(&1));
    }

    #[test]
    fn non_code_doc_check_runs_before_stale_check_and_stale_escalates_empty_verdicts() {
        let mut budget = default_budget();
        budget.max_rounds = NonZeroU32::new(3).unwrap();
        let spec = policy_non_code_graph(
            "doc",
            NonEmptyVec::singleton(CriticLens::Holistic),
            BTreeSet::from([crate::model::DocCheck::RequiredHeadings {
                headings: NonEmptyVec::singleton(
                    crate::model::NonEmptyText::try_new("## Required").unwrap(),
                ),
            }]),
            ScopePosture::Surgical,
        );
        let fixture = RunFixture::custom(spec, budget, false);

        let bad_doc = "# Missing\n";
        {
            let mut store = LockedRunStore::open(&fixture.run_dir).unwrap();
            let mut ckpt: RunCheckpoint = store.load_checkpoint().unwrap();
            ckpt.frames[0].previous_candidate_digest = Some(sha256_hex(bad_doc.as_bytes()));
            store.save_checkpoint(&ckpt).unwrap();
        }
        fixture.submit_inline("doc", bad_doc);
        let after_doc = advance(&fixture.run_dir).unwrap();

        let good_doc = "## Required\nBody\n";
        fixture.submit_inline("doc", good_doc);
        submit_critic_findings(
            &fixture.run_dir,
            &[make_finding("k1", "doc", RepairOrder::P1FunctionalApi)],
        );

        fixture.submit_inline("doc", good_doc);
        let Effect::PausedForHuman { raw_verdicts, .. } = advance(&fixture.run_dir).unwrap() else {
            panic!()
        };
        let final_state = load_ckpt(&fixture.run_dir).state;

        assert!(matches!(
            after_doc,
            Effect::RunProducer { ref prompt, .. }
                if prompt.contains("doc-check:") && !prompt.contains("StaleDeliverableForgery")
        ));
        assert_eq!(raw_verdicts, Vec::new());
        assert!(matches!(
            final_state,
            RunState::PausedForHuman {
                kind: EscalationKind::AntiCheatFailure,
                ..
            }
        ));
    }
}
