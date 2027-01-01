use std::num::NonZeroU32;
use std::ops::Deref;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::error::ValidationError;
use super::graph::CriticLens;
use super::ids::{
    ArtifactKey, ArtifactVersionId, ConceptualFix, GraphId, NonEmptyText, NonEmptyVec, Sha256Hex,
    WorkspaceRelPath,
};

/// Reference to a persisted immutable versioned artifact payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    /// Logical artifact slug.
    pub key: ArtifactKey,
    /// Monotonically increasing 1-based version number for `key`.
    pub version: NonZeroU32,
    /// Unique version identifier (`{key}-v{version}`).
    pub id: ArtifactVersionId,
    /// SHA-256 digest of the persisted artifact bytes.
    pub content_sha256: Sha256Hex,
}

/// Structured exception-only escalation request emitted by a worker or the kernel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EscalationRequest {
    /// Concrete non-blank question requiring a human decision.
    pub question: NonEmptyText,
    /// Optional concise non-blank context gathered deterministically before pausing.
    pub context: Option<NonEmptyText>,
    /// Non-empty list of concrete options presented to the human reviewer.
    pub options: NonEmptyVec<NonEmptyText>,
}

/// Request payload for launching a bounded pushdown sub-workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PushSubflowRequest {
    /// Identifier of the target state-graph preset (or current run graph ID).
    pub target_graph_id: GraphId,
    /// Scoped objective for the nested sub-workflow.
    pub sub_goal: NonEmptyText,
    /// Artifact slug promoted back to the caller on completion.
    pub return_artifact_key: ArtifactKey,
}

/// Stage-typed worker outcome for read-only non-code stages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum NonCodeStepOutcome {
    /// Worker produced an inline Markdown artifact returned directly via `finish`.
    InlineArtifactProduced {
        /// Validated slug identifying the artifact.
        artifact_key: ArtifactKey,
        /// Full inline Markdown artifact body.
        content: String,
        /// Concise one-sentence summary of the produced artifact.
        summary: String,
    },
    /// Worker paused to request an exception-only human decision.
    EscalateHuman {
        /// Structured escalation payload.
        request: EscalationRequest,
    },
    /// Worker requested a bounded pushdown sub-workflow.
    PushSubflow {
        /// Structured sub-workflow launch payload.
        request: PushSubflowRequest,
    },
}

/// Stage-typed worker outcome for workspace-mutating code stages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum CodeStepOutcome {
    /// Worker modified files inside the workspace directory.
    WorkspaceFilesProduced {
        /// Normalized workspace-relative paths created or updated in this round.
        modified_paths: NonEmptyVec<WorkspaceRelPath>,
        /// Concise summary of the workspace changes.
        summary: String,
    },
    /// Worker paused to request an exception-only human decision.
    EscalateHuman {
        /// Structured escalation payload.
        request: EscalationRequest,
    },
    /// Worker requested a bounded pushdown sub-workflow.
    PushSubflow {
        /// Structured sub-workflow launch payload.
        request: PushSubflowRequest,
    },
}

/// Repair priority axis sorted ahead of [`FindingSeverity`] (`P0` before `P3`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RepairOrder {
    /// Architectural, layering, or invariant change.
    P0Architectural,
    /// Functional or public API contract defect.
    P1FunctionalApi,
    /// Localized implementation or scope fix.
    P2LocalScope,
    /// Style, naming, or lint polish.
    P3StyleLint,
}

/// Severity axis (`S0` and `S1` block convergence; `S2` and `S3` are non-blocking).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    /// Hard blocker preventing correctness or safety.
    S0Blocker,
    /// Critical defect that must be resolved before convergence.
    S1Critical,
    /// Worthwhile non-blocking improvement.
    S2Improvement,
    /// Minor non-blocking polish note.
    S3Nit,
}

impl FindingSeverity {
    /// Returns `true` when this severity blocks stage convergence.
    #[must_use]
    pub const fn is_blocking(self) -> bool {
        matches!(self, Self::S0Blocker | Self::S1Critical)
    }
}

/// Domain category of an [`AtomicFinding`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory {
    /// Algorithmic or runtime correctness bug.
    Correctness,
    /// Module boundary or abstraction layering issue.
    Architecture,
    /// Confinement, path-safety, or security defect.
    Security,
    /// Deviation from the stage specification or contract.
    SpecMismatch,
    /// Missing or inaccurate primary-source citation.
    Citation,
    /// Missing or inadequate test coverage.
    Testing,
    /// Naming, clarity, or formatting defect.
    Style,
}

/// Unvalidated field set used as the single-source wire representation for [`AtomicFinding`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AtomicFinding")]
pub struct AtomicFindingFields {
    /// Stable rule or defect key used for oscillation detection.
    pub check_key: NonEmptyText,
    /// Workspace-relative file path implicated by the finding (grounded by the Inquisitor).
    pub target_file: NonEmptyText,
    /// Optional 1-based line number within `target_file`.
    pub target_line: Option<NonZeroU32>,
    /// Optional symbol name cited in `target_file`.
    pub target_symbol: Option<String>,
    /// Repair ordering axis (`P0` before `P3`).
    pub repair_order: RepairOrder,
    /// Blocking vs. non-blocking severity.
    pub severity: FindingSeverity,
    /// Defect category.
    pub category: FindingCategory,
    /// Concrete, falsifiable evidence (required non-empty for `S0`/`S1`).
    pub falsifiable_evidence: String,
    /// Concise conceptual fix (`<= 400` Unicode scalar values, no code blocks or diff hunks).
    pub conceptual_fix: ConceptualFix,
}

/// Validated review finding guaranteeing blocking evidence and conceptual-fix bounds.
///
/// Fields are accessible read-only via [`Deref`] so callers cannot mutate a
/// constructed finding into an invalid state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "AtomicFindingFields", into = "AtomicFindingFields")]
pub struct AtomicFinding(AtomicFindingFields);

impl AtomicFinding {
    /// Validates and constructs an [`AtomicFinding`].
    ///
    /// # Errors
    /// Returns [`ValidationError`] if a blocking (`S0`/`S1`) finding has blank evidence.
    pub fn try_new(fields: AtomicFindingFields) -> Result<Self, ValidationError> {
        if fields.severity.is_blocking() && fields.falsifiable_evidence.trim().is_empty() {
            return Err(ValidationError::new(
                "AtomicFinding",
                fields.check_key.as_str(),
                "blocking (S0/S1) finding requires non-empty falsifiable_evidence",
            ));
        }
        Ok(Self(fields))
    }

    /// Returns the deduplication signature `(check_key, target_file, target_symbol)`.
    #[must_use]
    pub fn signature(&self) -> FindingSignature {
        FindingSignature {
            check_key: self.0.check_key.as_str().to_owned(),
            target_file: self.0.target_file.as_str().to_owned(),
            target_symbol: self.0.target_symbol.clone(),
        }
    }

    /// Returns a copy with `target_file` replaced by a normalized [`WorkspaceRelPath`].
    #[must_use]
    pub fn with_normalized_target(&self, normalized_target: &WorkspaceRelPath) -> Self {
        let mut fields = self.0.clone();
        if let Ok(text) = NonEmptyText::try_new(normalized_target.as_str()) {
            fields.target_file = text;
        }
        Self(fields)
    }
}

impl Deref for AtomicFinding {
    type Target = AtomicFindingFields;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<AtomicFindingFields> for AtomicFinding {
    type Error = ValidationError;

    fn try_from(fields: AtomicFindingFields) -> Result<Self, Self::Error> {
        Self::try_new(fields)
    }
}

impl From<AtomicFinding> for AtomicFindingFields {
    fn from(finding: AtomicFinding) -> Self {
        finding.0
    }
}

/// Stable signature identifying a repeated finding across refinement rounds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingSignature {
    /// Defect key.
    pub check_key: String,
    /// Implicated file path.
    pub target_file: String,
    /// Optional implicated symbol name.
    pub target_symbol: Option<String>,
}

/// Reason a critic explicitly abstained from issuing a judgment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CriticErrorCode {
    /// Required reference or baseline context was missing.
    MissingContext,
    /// A target file or source could not be read.
    UnreadableSource,
    /// The target fell outside the critic's rubric scope.
    OutOfScope,
    /// The rubric itself was contradictory or ambiguous.
    AmbiguousRubric,
    /// A verification tool failed unexpectedly during review.
    ToolFailure,
}

/// Raw critic output preserved verbatim for human escalations (Ironclad Goldfish).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewVerdict {
    /// Critic completed inspection and emitted zero or more findings.
    Completed {
        /// Lens executed by the critic.
        critic_lens: CriticLens,
        /// Digest of the candidate deliverable inspected.
        artifact_digest: Sha256Hex,
        /// Findings ordered by `RepairOrder` then `FindingSeverity` after triage.
        findings: Vec<AtomicFinding>,
        /// Flags indicating subtle concerns that should stay visible to humans.
        silent_escalation_flags: Vec<String>,
    },
    /// Critic declined to judge instead of rubber-stamping.
    DeclinedToJudge {
        /// Lens executed by the critic.
        critic_lens: CriticLens,
        /// Digest of the candidate deliverable inspected.
        artifact_digest: Sha256Hex,
        /// Structured abstention reason.
        error_code: CriticErrorCode,
        /// Concise diagnostic explanation.
        detail: String,
    },
}

impl ReviewVerdict {
    /// Returns the [`CriticLens`] that emitted this verdict.
    #[must_use]
    pub const fn critic_lens(&self) -> CriticLens {
        match self {
            Self::Completed { critic_lens, .. } | Self::DeclinedToJudge { critic_lens, .. } => {
                *critic_lens
            }
        }
    }

    /// Returns the SHA-256 candidate digest attested by this verdict.
    #[must_use]
    pub const fn artifact_digest(&self) -> &Sha256Hex {
        match self {
            Self::Completed {
                artifact_digest, ..
            }
            | Self::DeclinedToJudge {
                artifact_digest, ..
            } => artifact_digest,
        }
    }
}

/// Classification of infrastructure faults isolated from logic retry budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InfraFaultKind {
    /// HTTP 429 rate-limit response.
    RateLimited,
    /// HTTP 502/503 transient service unavailability.
    ServiceUnavailable,
    /// RPC, gateway (504), or subprocess deadline exceeded.
    Timeout,
    /// Empty HTTP 200 payload from the model backend.
    EmptyResponse,
    /// Authentication or credential expiration (halts immediately without default retry).
    AuthRequired,
    /// Required oracle binary or daemon is unavailable in the execution environment.
    OracleUnavailable,
}

impl InfraFaultKind {
    /// Returns `true` when bounded exponential backoff retries are permitted.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        !matches!(self, Self::AuthRequired | Self::OracleUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    fn finding_json(severity: &str, evidence: &str, fix: &str) -> serde_json::Value {
        json!({
            "check_key": "bug",
            "target_file": "src/lib.rs",
            "target_line": 10,
            "target_symbol": null,
            "repair_order": "p1_functional_api",
            "severity": severity,
            "category": "correctness",
            "falsifiable_evidence": evidence,
            "conceptual_fix": fix
        })
    }

    #[rstest]
    #[case("s0_blocker", "   ", "Check bounds.", false)]
    #[case("s1_critical", "", "Check bounds.", false)]
    #[case("s2_improvement", "", "Check bounds.", true)]
    #[case("s2_improvement", "", concat!("```rust\n", "let x = 1;\n", "```"), false)]
    #[case("s2_improvement", "", concat!("~~~\n", "let x = 1;\n", "~~~"), false)]
    #[case("s2_improvement", "", "--- a/foo.rs\n+++ b/foo.rs", false)]
    #[case("s2_improvement", "", "@@ -1,2 +1,2 @@\n-old", false)]
    #[case("s2_improvement", "", "Mention @@ inline in prose.", true)]
    fn atomic_finding_validation_cases(
        #[case] severity: &str,
        #[case] evidence: &str,
        #[case] fix: &str,
        #[case] expected_ok: bool,
    ) {
        let parsed = serde_json::from_value::<AtomicFinding>(finding_json(severity, evidence, fix));
        assert_eq!(parsed.is_ok(), expected_ok);
    }

    #[test]
    fn conceptual_fix_limit_counts_unicode_scalar_values() {
        assert!(ConceptualFix::try_new("é".repeat(400)).is_ok());
        assert!(ConceptualFix::try_new("é".repeat(401)).is_err());
    }

    #[test]
    fn atomic_finding_rejects_unknown_fields_and_line_zero() {
        let mut with_extra = finding_json("s2_improvement", "ok", "Fix it.");
        with_extra["extra"] = json!(true);
        let mut line_zero = finding_json("s2_improvement", "ok", "Fix it.");
        line_zero["target_line"] = json!(0);
        assert!(serde_json::from_value::<AtomicFinding>(with_extra).is_err());
        assert!(serde_json::from_value::<AtomicFinding>(line_zero).is_err());
    }

    #[test]
    fn non_code_outcome_and_escalation_reject_invalid_payloads() {
        let unknown_field = json!({
            "kind": "InlineArtifactProduced",
            "artifact_key": "design",
            "content": "# Title",
            "summary": "ok",
            "unexpected": 1
        });
        let blank_escalation = json!({
            "question": "   ",
            "context": null,
            "options": ["a"]
        });
        assert!(serde_json::from_value::<NonCodeStepOutcome>(unknown_field).is_err());
        assert!(serde_json::from_value::<EscalationRequest>(blank_escalation).is_err());
    }
}
