//! Layer 2 CLI IPC wire protocol exchanged between `nomaton` and the thin host runner.
//!
//! Separated from Layer 0 domain value types so raw `serde_json::Value` envelopes
//! and verified [`FinishSchema`] payloads stay strictly above the schema boundary.

omnicoach_arch::architecture_component!(Ipc);

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{
    AgentType, ArtifactKey, ArtifactRef, BudgetSpec, CriticAgent, CriticLens, EscalationId,
    EscalationRequest, InfraFaultKind, ModelTier, NonEmptyVec, NonZeroSeconds, OracleCommand,
    OracleKind, ReviewVerdict, Seconds, TurnId,
};
use crate::schema::FinishSchema;

/// Structured OS-level failure encountered when launching an oracle subprocess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OracleSpawnError {
    /// Executable was not found (`ENOENT`).
    NotFound,
    /// Executable could not be run due to permissions (`EACCES`).
    PermissionDenied,
}

/// Process termination state of one executed [`OracleCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OracleExitStatus {
    /// Subprocess exited normally with `code`.
    Exited {
        /// Process exit code (`0` indicates success).
        code: i32,
    },
    /// Subprocess was terminated by a Unix signal.
    Signaled {
        /// Positive signal number when available from the OS.
        #[serde(default)]
        signal: Option<NonZeroU32>,
    },
    /// Subprocess exceeded its configured timeout and was terminated.
    TimedOut,
    /// Subprocess failed to spawn before executing.
    SpawnFailed {
        /// Spawn error diagnostic.
        message: String,
        /// Structured OS spawn error when recognized (`not_found` or `permission_denied`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spawn_error: Option<OracleSpawnError>,
    },
}

impl OracleExitStatus {
    /// Returns `true` when the command exited cleanly with status `0`.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Exited { code: 0 })
    }

    /// Returns a concise human-readable status label for prompts and notes.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Exited { code } => format!("exit {code}"),
            Self::Signaled {
                signal: Some(signal),
            } => format!("signal {signal}"),
            Self::Signaled { signal: None } => String::from("signaled"),
            Self::TimedOut => String::from("timed out"),
            Self::SpawnFailed { message, .. } => format!("spawn failed: {message}"),
        }
    }
}

/// Raw outcome of executing one [`OracleCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleResult {
    /// Check name matching [`OracleCommand::name`].
    pub command_name: String,
    /// Typed termination outcome.
    pub status: OracleExitStatus,
    /// Captured standard output (tail-capped when `truncated` is `true`).
    pub stdout: String,
    /// Captured standard error (tail-capped when `truncated` is `true`).
    pub stderr: String,
    /// Whether either captured stream exceeded the rolling tail cap.
    #[serde(default)]
    pub truncated: bool,
    /// Verification contract and output parser matching [`OracleCommand::kind`].
    pub kind: OracleKind,
}

/// Single critic dispatch payload inside [`Effect::RunCriticsParallel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CriticDispatch {
    /// Review lens identifier.
    pub lens: CriticLens,
    /// Read-only Tier-0 YAML critic agent profile name.
    pub agent_type: CriticAgent,
    /// Model tier for the critic run.
    pub model_tier: ModelTier,
    /// Cache-ordered prompt text.
    pub prompt: String,
    /// Verified ref-free strict JSON Schema for [`ReviewVerdict`].
    pub finish_schema: FinishSchema,
}

/// Raw per-critic outcome returned by the host runner to `nomaton apply`.
///
/// The runner forwards exceptions verbatim instead of classifying infra faults
/// or hand-crafting `DeclinedToJudge` verdicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CriticRawOutcome {
    /// Critic completed and returned a structured [`ReviewVerdict`].
    Ok {
        /// Dispatched lens (must match `verdict.critic_lens()`).
        lens: CriticLens,
        /// Parsed verdict returned via `finish`.
        verdict: ReviewVerdict,
    },
    /// Critic invocation raised an exception or hit its per-critic timeout.
    Err {
        /// Dispatched lens that failed.
        lens: CriticLens,
        /// Whether the host runner caught a `BudgetExceeded` or `TimeoutError`.
        timed_out: bool,
        /// Optional exception class name for diagnostics.
        #[serde(default)]
        error_type: Option<String>,
        /// Raw exception message (classified and truncated inside Rust).
        detail: String,
    },
}

/// Action selected by the human operator when resuming from `PausedForHuman`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum HumanAction {
    /// Return to `Producing` with human guidance and grant extra refinement rounds.
    Guide {
        /// Additional rounds granted beyond the stage budget (defaults to `1`).
        #[serde(default)]
        extra_rounds: Option<NonZeroU32>,
    },
    /// Accept the current stage state and advance or complete the frame.
    AcceptCurrent,
    /// Terminate the run immediately in an aborted state.
    Abort,
    /// Cancel the active nested subflow frame and resume its paused parent.
    CancelNestedFrame,
    /// Reset exhausted back-edge counters on the active frame and re-evaluate transitions.
    ResetBackEdges,
}

/// Typed stdin payload passed to `nomaton resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "resume_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResumeInput {
    /// Clear an `InfraPaused` state and retry the active turn without recording human feedback.
    RetryInfra,
    /// Resolve an active `PausedForHuman` escalation with a typed operator action.
    HumanDecision {
        /// Must match the active `PausedForHuman.escalation_id`.
        escalation_id: EscalationId,
        /// Verbatim human guidance or rationale.
        answer: String,
        /// Explicit state transition to perform.
        action: HumanAction,
    },
}

/// Effect yielded by `nomaton advance` to the thin async host runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "effect", deny_unknown_fields)]
pub enum Effect {
    /// Dispatch a single producer turn with a stage-typed `finish` schema.
    RunProducer {
        /// Expected identifier echoed back to `nomaton apply`.
        turn_id: TurnId,
        /// Tier-0 agent profile name.
        agent_type: AgentType,
        /// Requested model tier.
        model_tier: ModelTier,
        /// Cache-ordered prompt string.
        prompt: String,
        /// Verified ref-free strict JSON Schema for `finish`.
        finish_schema: FinishSchema,
        /// Active stage budget.
        budget: BudgetSpec,
    },
    /// Execute deterministic oracles asynchronously outside `advance`.
    RunOracle {
        /// Expected identifier echoed back to `nomaton apply`.
        turn_id: TurnId,
        /// Non-empty command list executed via `nomaton oracle`.
        commands: NonEmptyVec<OracleCommand>,
        /// Target repository directory.
        workspace_dir: PathBuf,
        /// Per-command whole-second timeout (serialized as `timeout_secs`).
        #[serde(rename = "timeout_secs")]
        timeout: NonZeroSeconds,
    },
    /// Dispatch independent fresh-context critics in parallel.
    RunCriticsParallel {
        /// Expected identifier echoed back to `nomaton apply`.
        turn_id: TurnId,
        /// Non-empty list of critics to dispatch.
        critics: NonEmptyVec<CriticDispatch>,
        /// Active stage budget (owns `max_concurrency` and optional `max_seconds`).
        budget: BudgetSpec,
    },
    /// Pause at a step boundary awaiting human input via `nomaton resume`.
    PausedForHuman {
        /// Unique identifier echoed back in [`ResumeInput::HumanDecision`].
        escalation_id: EscalationId,
        /// Structured escalation payload.
        escalation: EscalationRequest,
        /// Raw unlaundered critic verdicts (Ironclad Goldfish).
        raw_verdicts: Vec<ReviewVerdict>,
        /// Path to the JSONL log of Inquisitor-dismissed findings.
        dismissed_audit_log: PathBuf,
    },
    /// Workflow paused due to an infrastructure or auth fault.
    InfraPaused {
        /// Fault classification.
        fault_kind: InfraFaultKind,
        /// Optional retry backoff delay (serialized as `retry_after_secs`).
        #[serde(default, rename = "retry_after_secs")]
        retry_after: Option<Seconds>,
        /// Diagnostic detail.
        detail: String,
    },
    /// Workflow finished cleanly with converged artifacts.
    Completed {
        /// Final converged artifacts keyed by plain [`ArtifactKey`].
        final_artifacts: BTreeMap<ArtifactKey, ArtifactRef>,
        /// Deduplicated silent escalation flags surfaced by critics (Ironclad Goldfish).
        #[serde(default)]
        silent_escalation_flags: Vec<String>,
        /// Concise run summary.
        summary: String,
    },
    /// Workflow terminated explicitly by operator abort.
    Aborted {
        /// Operator-supplied abort reason.
        reason: String,
        /// Artifacts converged prior to abort.
        final_artifacts: BTreeMap<ArtifactKey, ArtifactRef>,
        /// Deduplicated silent escalation flags surfaced prior to abort.
        #[serde(default)]
        silent_escalation_flags: Vec<String>,
    },
}

/// Effect result payload returned by the host runner to `nomaton apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EffectResult {
    /// Result of a producer turn (parsed strictly as code or non-code by the kernel).
    Producer {
        /// Matching effect turn identifier.
        turn_id: TurnId,
        /// Raw JSON `finish` outcome decoded strictly against the active stage's type.
        outcome: Value,
    },
    /// Result of executing [`Effect::RunOracle`].
    Oracle {
        /// Matching effect turn identifier.
        turn_id: TurnId,
        /// Command outcomes (validated against the exact configured stage oracle set).
        results: Vec<OracleResult>,
    },
    /// Result of executing [`Effect::RunCriticsParallel`].
    Critics {
        /// Matching effect turn identifier.
        turn_id: TurnId,
        /// Raw per-critic `ok`/`err` outcomes.
        outcomes: Vec<CriticRawOutcome>,
    },
    /// Producer turn raised an exception or timed out before returning an outcome.
    TurnFailed {
        /// Matching effect turn identifier.
        turn_id: TurnId,
        /// Whether the host runner caught a `BudgetExceeded` or `TimeoutError`.
        timed_out: bool,
        /// Optional exception class name.
        #[serde(default)]
        error_type: Option<String>,
        /// Raw exception message (classified by Rust's infra-fault classifier).
        detail: String,
    },
}

impl EffectResult {
    /// Returns the turn identifier carried by any effect result variant.
    #[must_use]
    pub const fn turn_id(&self) -> &TurnId {
        match self {
            Self::Producer { turn_id, .. }
            | Self::Oracle { turn_id, .. }
            | Self::Critics { turn_id, .. }
            | Self::TurnFailed { turn_id, .. } => turn_id,
        }
    }
}
