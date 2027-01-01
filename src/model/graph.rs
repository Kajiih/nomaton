use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{AsRefStr, Display, EnumString};

use super::ids::{ArtifactKey, GraphId, NonEmptyText, NonEmptyVec, NonZeroSeconds, StateId};

/// Target ecosystem detected from workspace marker files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum OracleEcosystem {
    /// Rust repository (`Cargo.toml`).
    Rust,
    /// Nix flake repository (`flake.nix`).
    Nix,
    /// Python repository (`pyproject.toml`, `pytest.ini`, or `setup.cfg`).
    Python,
}

/// Verification contract and output parser selected for an [`OracleCommand`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum OracleKind {
    /// Rust test runner (`cargo test` or `cargo nextest`).
    RustTest,
    /// Python `pytest` test suite.
    Pytest,
    /// Nix `nix flake check` behavioral derivation verification.
    NixFlakeCheck,
    /// Exit-code-only static or custom check (never unlocks Tier-3 green tests).
    ExitCode,
}

/// Deterministic command executed as a Layer 1 behavioral or static oracle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCommand {
    /// Human-readable check name.
    pub name: String,
    /// Executable program path or basename.
    pub program: String,
    /// Literal arguments passed without shell expansion.
    pub args: Vec<String>,
    /// Verification contract and output parser applied to this command.
    pub kind: OracleKind,
}

/// Syntactic check run on non-code Markdown deliverables before dispatching critics.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "check", rename_all = "snake_case", deny_unknown_fields)]
pub enum DocCheck {
    /// Verify referenced workspace file paths exist inside the workspace root.
    Links,
    /// Reject raw angle brackets or HTML tags inside Mermaid labels.
    Mermaid,
    /// Ensure every required Markdown heading is present.
    RequiredHeadings {
        /// Non-empty list of exact Markdown heading lines to require.
        headings: NonEmptyVec<NonEmptyText>,
    },
}

/// Independent review lens executed by a fresh-context Tier-0 critic.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    Display,
    EnumString,
    AsRefStr,
)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum CriticLens {
    /// Focused review of one core idea or contract boundary.
    PerCoreIdea,
    /// Whole-change coherence, layering, and interaction review.
    Holistic,
    /// First-principles integration vs. downstream patching review.
    FirstCitizen,
    /// Primary-source citation and factual grounding review.
    ResearchGrounding,
}

/// Built-in Tier-0 Declarative YAML agent profiles shipped in the plugin bundle.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    AsRefStr,
)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
#[expect(
    clippy::enum_variant_names,
    reason = "variant names mirror canonical kebab-case plugin agent identifiers"
)]
pub enum AgentType {
    /// Research and spike producer (read-only).
    NomatonResearcher,
    /// Design producer (read-only).
    NomatonArchitect,
    /// Workspace-scoped implementation producer (hook-confined).
    NomatonImplementer,
    /// Clean-room code and design critic (read-only).
    NomatonCodeCritic,
    /// Clean-room research critic (read-only).
    NomatonResearchCritic,
}

impl AgentType {
    /// Every canonical Tier-0 agent profile required in the plugin bundle.
    pub const ALL: &'static [Self] = &[
        Self::NomatonResearcher,
        Self::NomatonArchitect,
        Self::NomatonImplementer,
        Self::NomatonCodeCritic,
        Self::NomatonResearchCritic,
    ];
}

/// Read-only Tier-0 producer allowed on [`StageConfig::NonCode`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NonCodeProducer {
    /// Research and spike producer (`nomaton-researcher`).
    #[default]
    NomatonResearcher,
    /// Design and RFC producer (`nomaton-architect`).
    NomatonArchitect,
}

impl From<NonCodeProducer> for AgentType {
    fn from(producer: NonCodeProducer) -> Self {
        match producer {
            NonCodeProducer::NomatonResearcher => Self::NomatonResearcher,
            NonCodeProducer::NomatonArchitect => Self::NomatonArchitect,
        }
    }
}

/// Read-only Tier-0 critic allowed in critic dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CriticAgent {
    /// Clean-room code and design critic (`nomaton-code-critic`).
    NomatonCodeCritic,
    /// Clean-room research critic (`nomaton-research-critic`).
    NomatonResearchCritic,
}

impl From<CriticAgent> for AgentType {
    fn from(critic: CriticAgent) -> Self {
        match critic {
            CriticAgent::NomatonCodeCritic => Self::NomatonCodeCritic,
            CriticAgent::NomatonResearchCritic => Self::NomatonResearchCritic,
        }
    }
}

/// Model tier requested when dispatching a workflow agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ModelTier {
    /// Inherit the parent conversation's model.
    Inherit,
    /// Fast lightweight tier for initial research passes.
    Flash,
}

/// Semantic scope posture applied to Layer 2 producer and critic stage rubrics.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    AsRefStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ScopePosture {
    /// Keep changes strictly minimal and proportional to the stated specification.
    #[default]
    Surgical,
    /// Permit structured local refactoring aligned with the stated goal.
    RefactorPermitted,
    /// Broad investigation, discovery, or cross-file auditing across relevant surfaces.
    Exploratory,
}

/// Stage configuration statically binding stage modality to allowed producer and verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StageConfig {
    /// Workspace-mutating code stage requiring at least one oracle (behavioral or exit-code).
    Code {
        /// Deterministic checks executed before LLM critics.
        oracles: NonEmptyVec<OracleCommand>,
        /// Independent critic lenses run after oracles pass.
        critic_lenses: NonEmptyVec<CriticLens>,
        /// Advisory changed-line threshold reported in the stage rubric.
        diff_line_budget: usize,
        /// Semantic scope posture applied to producer and critic rubrics.
        #[serde(default)]
        scope_posture: ScopePosture,
    },
    /// Read-only research or design stage returning an inline Markdown artifact.
    NonCode {
        /// Deduplicated fast syntactic checks run before critics.
        #[serde(default)]
        doc_checks: BTreeSet<DocCheck>,
        /// Read-only Tier-0 producer agent for this stage.
        #[serde(default)]
        producer: NonCodeProducer,
        /// Independent critic lenses run in parallel.
        critic_lenses: NonEmptyVec<CriticLens>,
        /// Target slug under which the converged artifact is stored.
        output_artifact_key: ArtifactKey,
        /// Semantic scope posture applied to producer and critic rubrics.
        #[serde(default)]
        scope_posture: ScopePosture,
    },
}

impl StageConfig {
    /// Returns the stage's semantic [`ScopePosture`].
    #[must_use]
    pub const fn scope_posture(&self) -> ScopePosture {
        match self {
            Self::Code { scope_posture, .. } | Self::NonCode { scope_posture, .. } => {
                *scope_posture
            }
        }
    }
}

/// Pure, side-effect-free predicate gating a [`TransitionEdge`].
///
/// Conditional routing guards (such as label-based branching) are deferred until
/// dogfood runs show which runtime routing triggers are needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "guard_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TransitionGuard {
    /// Unconditional transition.
    Always,
    /// Fires when the current stage reaches zero blocking findings and passes anti-cheat.
    StageConverged,
}

/// Directed control-flow edge in a [`StateGraphSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransitionEdge {
    /// Destination state identifier.
    pub target: StateId,
    /// Pure guard governing when this transition fires.
    pub guard: TransitionGuard,
    /// Required on dominator back-edges; forbidden (`None`) on non-back edges.
    pub max_iterations: Option<NonZeroU32>,
}

/// Canonical flat serialization form of a state graph preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateGraphSpec {
    /// Preset identifier.
    pub id: GraphId,
    /// Entry stage where execution begins (may receive incoming back-edges).
    pub entry_state: StateId,
    /// Stage nodes keyed by plain [`StateId`].
    pub states: BTreeMap<StateId, StageConfig>,
    /// Outgoing transitions keyed by source [`StateId`] in canonical order.
    pub transitions: BTreeMap<StateId, Vec<TransitionEdge>>,
}

/// Unique key identifying a back-edge even when multiple edges share `(from, to)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackEdgeKey {
    /// Source state of the back-edge.
    pub from: StateId,
    /// Dominator header state targeted by the back-edge.
    pub to: StateId,
    /// Zero-based index among outgoing transitions from `from`.
    pub edge_index: usize,
}

/// Hard resource and iteration budgets enforced by the convergence loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetSpec {
    /// Maximum refinement rounds per stage (`3` by default).
    pub max_rounds: NonZeroU32,
    /// Maximum concurrent critic dispatches (`3` by default).
    pub max_concurrency: NonZeroU32,
    /// Optional wall-clock limit per agent dispatch (serialized as `max_seconds`).
    #[serde(default, rename = "max_seconds")]
    pub max_duration: Option<NonZeroSeconds>,
    /// Number of prior rounds included in producer reflection context (`Ω`).
    pub reflection_window: usize,
}
