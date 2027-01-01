//! Algebraic checkpoint, frame, and phase state persisted atomically in `checkpoint.json`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::converge::StageTracker;
use crate::graph::{BoundedFlowGraph, LoopCounters};
use crate::ipc::{HumanAction, OracleResult};
use crate::model::{
    ArtifactKey, ArtifactRef, ArtifactVersionId, BudgetSpec, CriticLens, EscalationId,
    EscalationRequest, FrameId, InfraFaultKind, NomatonError, ReviewVerdict, Seconds, Sha256Hex,
    StageConfig, StateGraphSpec, StateId, TurnId,
};
use crate::storage::sha256_hex;
use crate::verify::inquisitor::DismissedFinding;
use crate::verify::vcs::VcsSnapshot;

/// Semantic category of a [`RunState::PausedForHuman`] pause governing legal [`HumanAction`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationKind {
    /// Producer explicitly invoked `EscalateHuman`.
    ProducerRequest,
    /// Layer 1 oracle failed consecutively or at `max_rounds`.
    OracleFailure,
    /// Non-code deterministic Markdown checks failed at `max_rounds`.
    DocCheckFailure,
    /// Layer 4 anti-cheat checks failed at `max_rounds` (cannot be force-accepted).
    AntiCheatFailure,
    /// Layer 2 critic round escalated.
    CriticEscalation,
    /// All outgoing back-edges from a converged stage exhausted `max_iterations`.
    BackEdgesExhausted,
    /// Pushdown subflow depth or per-frame launch ceiling was reached.
    SubflowLimit,
}

impl EscalationKind {
    /// Returns `true` when `action` is semantically legal for this escalation category.
    #[must_use]
    pub const fn permits(self, action: HumanAction, is_subflow: bool) -> bool {
        match action {
            HumanAction::Abort => true,
            HumanAction::CancelNestedFrame => is_subflow,
            HumanAction::ResetBackEdges => matches!(self, Self::BackEdgesExhausted),
            HumanAction::AcceptCurrent => {
                matches!(self, Self::CriticEscalation | Self::BackEdgesExhausted)
            }
            HumanAction::Guide { .. } => !matches!(self, Self::BackEdgesExhausted),
        }
    }
}

/// Top-level run lifecycle encoded as a single mutually exclusive sum type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "run_state", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunState {
    /// Actively executing with at most one in-flight effect `TurnId`.
    Running {
        /// Expected `turn_id` for the in-flight effect (cleared once `apply` commits).
        pending_turn_id: Option<TurnId>,
    },
    /// Paused at a step boundary awaiting `nomaton resume` with a matching `escalation_id`.
    PausedForHuman {
        /// Unique identifier linking this pause to its [`ResumeInput::HumanDecision`](crate::ipc::ResumeInput::HumanDecision).
        escalation_id: EscalationId,
        /// Semantic category governing which [`HumanAction`] variants may resolve this pause.
        kind: EscalationKind,
        /// Structured escalation payload.
        escalation: EscalationRequest,
        /// Raw unlaundered critic verdicts preserved verbatim (Ironclad Goldfish).
        raw_verdicts: Vec<ReviewVerdict>,
    },
    /// Paused due to an infrastructure or auth fault until `ResumeInput::RetryInfra`.
    InfraPaused {
        /// Fault classification determining retryability.
        fault_kind: InfraFaultKind,
        /// Optional bounded backoff delay (`None` for immediate auth halts).
        #[serde(default)]
        retry_after: Option<Seconds>,
        /// Diagnostic detail reported by the runner.
        detail: String,
    },
    /// Root frame reached a terminal stage and converged cleanly.
    Completed {
        /// Concise run summary.
        summary: String,
    },
    /// Run terminated explicitly by operator abort.
    Aborted {
        /// Operator-supplied abort reason.
        reason: String,
    },
}

/// Role and scoped metadata of a frame in the bounded pushdown call stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "frame_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FrameKind {
    /// Top-level workflow frame owning `RunCheckpoint::final_artifacts`.
    Root,
    /// Nested pushdown sub-workflow returning its terminal artifact under `return_artifact_key`.
    PushdownSubflow {
        /// Scoped objective overriding the root goal.
        sub_goal: String,
        /// Validated graph specification executed by this subflow.
        subflow_graph: Box<StateGraphSpec>,
        /// Logical key under which the terminal converged artifact is promoted to the caller.
        return_artifact_key: ArtifactKey,
        /// Workspace snapshot captured on first code stage inside this subflow for cancellation rollback.
        #[serde(default)]
        subflow_entry_snapshot: Option<VcsSnapshot>,
    },
}

/// Lifecycle status of a call-stack frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameStatus {
    /// Currently executing frame (at most one at any time).
    Active,
    /// Suspended awaiting a child frame.
    Paused,
    /// Finished successfully.
    Completed,
    /// Cancelled deterministically on parent exit or operator action.
    Cancelled,
}

/// Immutable candidate snapshot frozen when entering [`StagePhase::Critiquing`].
///
/// Freezing the candidate removes verify-to-critique TOCTOU races and prevents
/// `RetryLenses` or partial `InfraPaused` resumes from wedging on a drifting diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "candidate_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FrozenCandidate {
    /// Stored non-code artifact awaiting critic review before promotion.
    NonCode {
        /// Reference to the persisted artifact bytes.
        artifact: ArtifactRef,
    },
    /// Oracle-verified workspace diff snapshot awaiting critic review.
    Code {
        /// SHA-256 digest of cumulative `raw_diff`.
        digest: Sha256Hex,
        /// Cumulative unified diff since `stage_entry_snapshot` captured when leaving `VerifyingCode`.
        raw_diff: String,
        /// Verified oracle outputs from `VerifyingCode`.
        oracle_results: Vec<OracleResult>,
    },
}

impl FrozenCandidate {
    /// Returns the SHA-256 digest of this frozen candidate.
    #[must_use]
    pub const fn digest(&self) -> &Sha256Hex {
        match self {
            Self::NonCode { artifact } => &artifact.content_sha256,
            Self::Code { digest, .. } => digest,
        }
    }
}

/// Phase within a single stage's embedded convergence loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum StagePhase {
    /// Waiting for producer output.
    Producing,
    /// Waiting for Layer 1 deterministic oracle results (code stages only).
    VerifyingCode,
    /// Waiting for Layer 2 parallel critic verdicts over a frozen candidate.
    Critiquing {
        /// Frozen candidate verified prior to critique.
        candidate: Box<FrozenCandidate>,
        /// Whether Tier-3 fast-path (single critic lens) applies to this round.
        fast_path_active: bool,
        /// Lenses still awaiting verdicts in this round (empty on initial dispatch).
        pending_lenses: Vec<CriticLens>,
        /// Verdicts already collected in this round (survive retries and partial infra pauses).
        verdicts: BTreeMap<CriticLens, ReviewVerdict>,
        /// Critic lenses already retried once in this round.
        #[serde(default)]
        retried_lenses: BTreeSet<CriticLens>,
    },
}

/// Append-only record of a resolved operator escalation decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanDecisionRecord {
    /// Escalation identifier resolved by this decision.
    pub escalation_id: EscalationId,
    /// Question presented to the operator.
    pub question: String,
    /// Verbatim operator answer or rationale.
    pub answer: String,
    /// Typed action executed on resume.
    pub action: HumanAction,
}

/// Single frame in the kernel's bounded pushdown call stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackFrame {
    /// Unique frame identifier.
    pub frame_id: FrameId,
    /// Frame role and subflow-scoped metadata.
    pub kind: FrameKind,
    /// Lifecycle status.
    pub status: FrameStatus,
    /// Current state inside the frame's active graph.
    pub state_id: StateId,
    /// Snapshot captured once when first entering a code stage (used for diff baseline).
    pub stage_entry_snapshot: Option<VcsSnapshot>,
    /// Digest of the prior rejected round (detects `StaleDeliverableForgery`).
    pub previous_candidate_digest: Option<Sha256Hex>,
    /// Current phase inside the stage's convergence loop.
    pub phase: StagePhase,
    /// Convergence counters and anti-oscillation state.
    pub tracker: StageTracker,
    /// Per-frame back-edge iteration counters (isolated from sibling and parent frames).
    #[serde(default)]
    pub loop_counters: LoopCounters,
    /// Total sequential subflows launched by this frame (bounded against infinite loops).
    #[serde(default)]
    pub subflows_launched: u32,
    /// Prior round feedback batches, bounded by `BudgetSpec::reflection_window` *rounds*.
    #[serde(default)]
    pub recent_feedback: VecDeque<Vec<String>>,
    /// Frame-local converged artifacts (including returned subflow outputs) not promoted to `final_artifacts`.
    #[serde(default)]
    pub local_artifacts: BTreeMap<ArtifactKey, ArtifactRef>,
    /// Frozen, confined `AGENTS.md` excerpt captured once on first entry to a code stage.
    #[serde(default)]
    pub agents_md_excerpt: Option<String>,
}

impl StackFrame {
    /// Constructs a new active frame positioned at `state_id` in [`StagePhase::Producing`].
    #[must_use]
    pub fn new(frame_id: FrameId, kind: FrameKind, state_id: StateId) -> Self {
        Self {
            frame_id,
            kind,
            status: FrameStatus::Active,
            state_id,
            stage_entry_snapshot: None,
            previous_candidate_digest: None,
            phase: StagePhase::Producing,
            tracker: StageTracker::default(),
            loop_counters: LoopCounters::default(),
            subflows_launched: 0,
            recent_feedback: VecDeque::new(),
            local_artifacts: BTreeMap::new(),
            agents_md_excerpt: None,
        }
    }

    /// Resets every per-stage field when transitioning to `target` within the same frame.
    pub fn reset_for_next_stage(&mut self, target: StateId) {
        self.state_id = target;
        self.stage_entry_snapshot = None;
        self.previous_candidate_digest = None;
        self.phase = StagePhase::Producing;
        self.tracker = StageTracker::default();
        self.recent_feedback.clear();
        self.agents_md_excerpt = None;
    }

    /// Appends one complete round of feedback notes, keeping at most `window` recent rounds.
    pub fn push_feedback_round(&mut self, notes: Vec<String>, window: usize) {
        if window == 0 {
            self.recent_feedback.clear();
            return;
        }
        if notes.is_empty() {
            return;
        }
        self.recent_feedback.push_back(notes);
        while self.recent_feedback.len() > window {
            let _ = self.recent_feedback.pop_front();
        }
    }

    /// Returns the active goal for this frame (`sub_goal` for subflows, else `root_goal`).
    #[must_use]
    pub const fn goal<'a>(&'a self, root_goal: &'a str) -> &'a str {
        match &self.kind {
            FrameKind::Root => root_goal,
            FrameKind::PushdownSubflow { sub_goal, .. } => sub_goal.as_str(),
        }
    }

    /// Returns the graph specification executed by this frame.
    #[must_use]
    pub fn graph<'a>(&'a self, root_graph: &'a StateGraphSpec) -> &'a StateGraphSpec {
        match &self.kind {
            FrameKind::Root => root_graph,
            FrameKind::PushdownSubflow { subflow_graph, .. } => subflow_graph,
        }
    }

    /// Returns the [`StageConfig`] for this frame's current `state_id`.
    ///
    /// # Errors
    /// Returns [`NomatonError::Protocol`] if `state_id` is absent from the frame's graph.
    pub fn active_stage<'a>(
        &'a self,
        root_graph: &'a StateGraphSpec,
    ) -> Result<&'a StageConfig, NomatonError> {
        self.graph(root_graph)
            .states
            .get(&self.state_id)
            .ok_or_else(|| NomatonError::Protocol(String::from("active state missing from graph")))
    }

    /// Returns converged artifacts visible to prompts in this frame (root overlaid with local).
    #[must_use]
    pub fn visible_artifacts(
        &self,
        final_artifacts: &BTreeMap<ArtifactKey, ArtifactRef>,
    ) -> BTreeMap<ArtifactKey, ArtifactRef> {
        let mut visible = final_artifacts.clone();
        for (key, reference) in &self.local_artifacts {
            visible.insert(key.clone(), reference.clone());
        }
        visible
    }
}

/// Complete mutable run state stored atomically inside `<run_dir>/checkpoint.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunCheckpoint {
    /// Canonical validated root state-graph specification.
    pub graph: StateGraphSpec,
    /// Top-level goal statement.
    pub goal: String,
    /// Target workspace directory.
    pub workspace: std::path::PathBuf,
    /// Active iteration and concurrency budgets.
    pub budget: BudgetSpec,
    /// Single mutually exclusive lifecycle state.
    pub state: RunState,
    /// Ordered call stack (index 0 is `Root`; completed/cancelled frames remain for audit).
    pub frames: Vec<StackFrame>,
    /// Monotonic counter generating `turn-NNN` IDs.
    pub turn_counter: u64,
    /// Monotonic counter generating `frame-NNN` IDs.
    pub frame_counter: u64,
    /// Monotonic counter generating `esc-NNN` IDs.
    pub escalation_counter: u64,
    /// Monotonic counter tracking consecutive transient infra faults.
    pub infra_fault_attempt: u32,
    /// One-way run-wide high-water lock disabling the Tier-3 fast-path once exceeded.
    pub fast_path_locked_off: bool,
    /// Index of every persisted versioned artifact keyed by plain [`ArtifactVersionId`].
    pub artifacts: BTreeMap<ArtifactVersionId, ArtifactRef>,
    /// Final converged root artifacts keyed by plain [`ArtifactKey`].
    pub final_artifacts: BTreeMap<ArtifactKey, ArtifactRef>,
    /// Deduplicated silent escalation flags surfaced by valid critic verdicts.
    #[serde(default)]
    pub silent_escalation_flags: BTreeSet<String>,
    /// Normalized escalation questions already resolved via `nomaton resume`.
    #[serde(default)]
    pub settled_questions: BTreeSet<String>,
    /// Append-only log of resolved human decisions.
    #[serde(default)]
    pub human_decisions: Vec<HumanDecisionRecord>,
    /// Per-oracle-command baseline skipped test counts latched after an anti-cheat-clean pass.
    #[serde(default)]
    pub baseline_skipped: BTreeMap<String, u64>,
    /// Pre-existing test paths captured on first code stage entry (`None` before initialization).
    pub baseline_test_files: Option<BTreeSet<String>>,
    /// Idempotent VCS rollback queued atomically with this checkpoint and drained before proceeding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_rollback: Option<VcsSnapshot>,
    /// Dismissed critic findings queued atomically with this checkpoint and drained to the JSONL audit log.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_dismissed: Vec<DismissedFinding>,
}

impl RunCheckpoint {
    /// Verifies persisted structural invariants after deserializing `checkpoint.json`.
    ///
    /// # Errors
    /// Returns [`NomatonError::Graph`] or [`NomatonError::Protocol`] on corrupted state.
    pub fn validate_loaded(&self) -> Result<(), NomatonError> {
        let root_flow = BoundedFlowGraph::try_new(&self.graph)?;
        if let RunState::InfraPaused {
            fault_kind,
            retry_after: Some(_),
            ..
        } = &self.state
            && !fault_kind.is_retryable()
        {
            return Err(NomatonError::Protocol(String::from(
                "non-retryable InfraPaused checkpoint must not set retry_after",
            )));
        }
        for (key, reference) in &self.artifacts {
            if key != &reference.id {
                return Err(NomatonError::Protocol(format!(
                    "artifact index key `{key}` does not match record id `{}`",
                    reference.id
                )));
            }
            let expected_id = format!("{}-v{}", reference.key, reference.version);
            if reference.id.as_str() != expected_id {
                return Err(NomatonError::Protocol(format!(
                    "artifact record id `{}` does not match `{expected_id}`",
                    reference.id
                )));
            }
        }
        self.validate_artifact_map("final_artifacts", &self.final_artifacts)?;
        if self.frames.is_empty() {
            return Err(NomatonError::Protocol(String::from(
                "checkpoint frames must not be empty",
            )));
        }
        let mut seen_ids = BTreeSet::new();
        let mut live_frames = Vec::new();
        for (index, frame) in self.frames.iter().enumerate() {
            self.validate_frame(index, frame, &root_flow, &mut seen_ids, &mut live_frames)?;
        }
        self.validate_live_stack(&live_frames)?;
        self.validate_counters()
    }

    fn validate_frame<'a>(
        &self,
        index: usize,
        frame: &'a StackFrame,
        root_flow: &BoundedFlowGraph,
        seen_ids: &mut BTreeSet<&'a FrameId>,
        live_frames: &mut Vec<(usize, FrameStatus)>,
    ) -> Result<(), NomatonError> {
        if index == 0 && !matches!(frame.kind, FrameKind::Root) {
            return Err(NomatonError::Protocol(String::from(
                "checkpoint frame 0 must be Root",
            )));
        }
        if index > 0 && matches!(frame.kind, FrameKind::Root) {
            return Err(NomatonError::Protocol(String::from(
                "checkpoint may contain only one Root frame at index 0",
            )));
        }
        if !seen_ids.insert(&frame.frame_id) {
            return Err(NomatonError::Protocol(format!(
                "duplicate frame_id `{}` in checkpoint",
                frame.frame_id
            )));
        }
        if matches!(frame.status, FrameStatus::Active | FrameStatus::Paused) {
            live_frames.push((index, frame.status));
        }
        match &frame.kind {
            FrameKind::Root => frame.loop_counters.validate(root_flow)?,
            FrameKind::PushdownSubflow { subflow_graph, .. } => {
                let sub_flow = BoundedFlowGraph::try_new(subflow_graph)?;
                frame.loop_counters.validate(&sub_flow)?;
            }
        }
        let stage = frame.active_stage(&self.graph)?;
        self.validate_frame_phase(frame, stage)?;
        self.validate_artifact_map("local_artifacts", &frame.local_artifacts)
    }

    fn validate_frame_phase(
        &self,
        frame: &StackFrame,
        stage: &StageConfig,
    ) -> Result<(), NomatonError> {
        if matches!(
            frame.phase,
            StagePhase::VerifyingCode | StagePhase::Critiquing { .. }
        ) && frame.tracker.round == 0
        {
            return Err(NomatonError::Protocol(format!(
                "frame `{}` cannot be in VerifyingCode/Critiquing with tracker.round == 0",
                frame.frame_id
            )));
        }
        match (&frame.phase, stage) {
            (StagePhase::VerifyingCode, StageConfig::NonCode { .. }) => {
                return Err(NomatonError::Protocol(format!(
                    "frame `{}` non-code stage is in VerifyingCode phase",
                    frame.frame_id
                )));
            }
            (
                StagePhase::Critiquing {
                    candidate,
                    fast_path_active,
                    pending_lenses,
                    ..
                },
                stage_config,
            ) => {
                let unique_lenses: BTreeSet<CriticLens> = pending_lenses.iter().copied().collect();
                if unique_lenses.len() != pending_lenses.len() {
                    return Err(NomatonError::Protocol(format!(
                        "frame `{}` contains duplicate pending_lenses",
                        frame.frame_id
                    )));
                }
                if frame.status == FrameStatus::Active
                    && *fast_path_active
                    && self.fast_path_locked_off
                {
                    return Err(NomatonError::Protocol(format!(
                        "active frame `{}` enables fast_path_active while fast_path_locked_off is set",
                        frame.frame_id
                    )));
                }
                match (candidate.as_ref(), stage_config) {
                    (
                        FrozenCandidate::Code {
                            digest,
                            raw_diff,
                            oracle_results,
                        },
                        StageConfig::Code { .. },
                    ) => {
                        let actual = sha256_hex(raw_diff.as_bytes());
                        if digest != &actual {
                            return Err(NomatonError::Protocol(format!(
                                "frame `{}` code candidate digest `{digest}` does not match raw_diff `{actual}`",
                                frame.frame_id
                            )));
                        }
                        if oracle_results
                            .iter()
                            .any(|result| !result.status.is_success())
                        {
                            return Err(NomatonError::Protocol(format!(
                                "frame `{}` code candidate contains non-passing oracle_results",
                                frame.frame_id
                            )));
                        }
                    }
                    (FrozenCandidate::NonCode { artifact }, StageConfig::NonCode { .. }) => {
                        if self.artifacts.get(&artifact.id) != Some(artifact) {
                            return Err(NomatonError::Protocol(format!(
                                "frame `{}` critiquing artifact `{}` missing or mismatched in artifact index",
                                frame.frame_id, artifact.id
                            )));
                        }
                    }
                    (FrozenCandidate::Code { .. }, StageConfig::NonCode { .. }) => {
                        return Err(NomatonError::Protocol(format!(
                            "frame `{}` non-code stage holds code candidate",
                            frame.frame_id
                        )));
                    }
                    (FrozenCandidate::NonCode { .. }, StageConfig::Code { .. }) => {
                        return Err(NomatonError::Protocol(format!(
                            "frame `{}` code stage holds non-code candidate",
                            frame.frame_id
                        )));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn validate_live_stack(
        &self,
        live_frames: &[(usize, FrameStatus)],
    ) -> Result<(), NomatonError> {
        let active_count = live_frames
            .iter()
            .filter(|(_, status)| *status == FrameStatus::Active)
            .count();
        if active_count > 1 {
            return Err(NomatonError::Protocol(String::from(
                "checkpoint contains multiple Active call-stack frames",
            )));
        }
        match &self.state {
            RunState::Completed { .. } => {
                if !live_frames.is_empty() {
                    return Err(NomatonError::Protocol(String::from(
                        "completed checkpoint must not retain Active or Paused frames",
                    )));
                }
            }
            RunState::Running { .. }
            | RunState::PausedForHuman { .. }
            | RunState::InfraPaused { .. } => {
                if live_frames.is_empty() {
                    return Err(NomatonError::Protocol(String::from(
                        "non-terminal checkpoint must have an Active call-stack frame",
                    )));
                }
                if live_frames[0].0 != 0
                    || live_frames.last().map(|(_, status)| *status) != Some(FrameStatus::Active)
                    || live_frames[..live_frames.len() - 1]
                        .iter()
                        .any(|(_, status)| *status != FrameStatus::Paused)
                {
                    return Err(NomatonError::Protocol(String::from(
                        "live call-stack frames must start at Root with Paused ancestors and end with a single Active frame",
                    )));
                }
            }
            RunState::Aborted { .. } => {
                if !live_frames.is_empty()
                    && (live_frames[0].0 != 0
                        || live_frames.last().map(|(_, status)| *status)
                            != Some(FrameStatus::Active)
                        || live_frames[..live_frames.len() - 1]
                            .iter()
                            .any(|(_, status)| *status != FrameStatus::Paused))
                {
                    return Err(NomatonError::Protocol(String::from(
                        "aborted checkpoint retains malformed live call-stack ordering",
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate_counters(&self) -> Result<(), NomatonError> {
        for frame in &self.frames {
            if let Some(number) = frame
                .frame_id
                .as_str()
                .strip_prefix("frame-")
                .and_then(|suffix| suffix.parse::<u64>().ok())
                && self.frame_counter <= number
            {
                return Err(NomatonError::Protocol(format!(
                    "frame_counter ({}) must exceed persisted frame_id `{}`",
                    self.frame_counter, frame.frame_id
                )));
            }
        }
        let escalation_ids = self
            .human_decisions
            .iter()
            .map(|record| record.escalation_id.as_str())
            .chain(match &self.state {
                RunState::PausedForHuman { escalation_id, .. } => Some(escalation_id.as_str()),
                _ => None,
            });
        for raw_id in escalation_ids {
            if let Some(number) = raw_id
                .strip_prefix("esc-")
                .and_then(|suffix| suffix.parse::<u64>().ok())
                && self.escalation_counter < number
            {
                return Err(NomatonError::Protocol(format!(
                    "escalation_counter ({}) is below persisted escalation_id `{raw_id}`",
                    self.escalation_counter
                )));
            }
        }
        if let RunState::Running {
            pending_turn_id: Some(turn_id),
        } = &self.state
            && let Some(number) = turn_id
                .as_str()
                .strip_prefix("turn-")
                .and_then(|suffix| suffix.parse::<u64>().ok())
            && self.turn_counter < number
        {
            return Err(NomatonError::Protocol(format!(
                "turn_counter ({}) is below persisted pending_turn_id `{turn_id}`",
                self.turn_counter
            )));
        }
        Ok(())
    }

    fn validate_artifact_map(
        &self,
        label: &str,
        map: &BTreeMap<ArtifactKey, ArtifactRef>,
    ) -> Result<(), NomatonError> {
        for (key, reference) in map {
            if self.artifacts.get(&reference.id) != Some(reference) {
                return Err(NomatonError::Protocol(format!(
                    "{label} entry `{key}` (`{}`) missing or mismatched in artifact index",
                    reference.id
                )));
            }
        }
        Ok(())
    }

    /// Returns the index of the single currently active call-stack frame.
    ///
    /// # Errors
    /// Returns [`NomatonError::Protocol`] if zero or more than one frame is [`FrameStatus::Active`].
    pub fn active_frame_index(&self) -> Result<usize, NomatonError> {
        let mut active =
            self.frames.iter().enumerate().filter_map(|(index, frame)| {
                (frame.status == FrameStatus::Active).then_some(index)
            });
        let first = active
            .next()
            .ok_or_else(|| NomatonError::Protocol(String::from("no active call-stack frame")))?;
        if active.next().is_some() {
            return Err(NomatonError::Protocol(String::from(
                "multiple active call-stack frames",
            )));
        }
        Ok(first)
    }

    /// Returns the count of currently live (`Active` or `Paused`) frames.
    #[must_use]
    pub fn live_stack_depth(&self) -> usize {
        self.frames
            .iter()
            .filter(|frame| matches!(frame.status, FrameStatus::Active | FrameStatus::Paused))
            .count()
    }

    /// Allocates the next monotonic `frame-NNN` identifier.
    ///
    /// # Errors
    /// Returns [`NomatonError::Protocol`] on `u64` overflow or ID validation failure.
    pub fn next_frame_id(&mut self) -> Result<FrameId, NomatonError> {
        let current = self.frame_counter;
        self.frame_counter = self
            .frame_counter
            .checked_add(1)
            .ok_or_else(|| NomatonError::Protocol(String::from("frame_counter overflow")))?;
        Ok(FrameId::try_new(format!("frame-{current:03}"))?)
    }

    /// Allocates the next monotonic `esc-NNN` identifier.
    ///
    /// # Errors
    /// Returns [`NomatonError::Protocol`] on `u64` overflow or ID validation failure.
    pub fn next_escalation_id(&mut self) -> Result<EscalationId, NomatonError> {
        self.escalation_counter = self
            .escalation_counter
            .checked_add(1)
            .ok_or_else(|| NomatonError::Protocol(String::from("escalation_counter overflow")))?;
        Ok(EscalationId::try_new(format!(
            "esc-{:03}",
            self.escalation_counter
        ))?)
    }

    /// Allocates the next monotonic `turn-NNN` identifier.
    ///
    /// # Errors
    /// Returns [`NomatonError::Protocol`] on `u64` overflow or ID validation failure.
    pub fn next_turn_id(&mut self) -> Result<TurnId, NomatonError> {
        self.turn_counter = self
            .turn_counter
            .checked_add(1)
            .ok_or_else(|| NomatonError::Protocol(String::from("turn_counter overflow")))?;
        Ok(TurnId::try_new(format!("turn-{:03}", self.turn_counter))?)
    }

    /// Returns sorted silent escalation flags for wire output.
    #[must_use]
    pub fn sorted_flags(&self) -> Vec<String> {
        self.silent_escalation_flags.iter().cloned().collect()
    }
}
