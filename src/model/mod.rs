//! Layer 0 domain types, validated newtypes, wire outcomes, and crate error enum.
//!
//! Domain value modules (`ids`, `graph`, `wire`) stay free of `serde_json::Value`,
//! filesystem, subprocess, YAML, and graph-library dependencies; `error::NomatonError`
//! carries `serde_json::Error` and `std::io::Error` so internal modules share one
//! `?`-ergonomic error type. Every transitive `finish` wire struct and enum enforces
//! `#[serde(deny_unknown_fields)]` so `schema` emits strict schemas.

omnicoach_arch::architecture_component!(Model);

mod error;
mod graph;
mod ids;
mod wire;

pub use error::NomatonError;
pub use graph::{
    AgentType, BackEdgeKey, BudgetSpec, CriticAgent, CriticLens, DocCheck, ModelTier,
    NonCodeProducer, OracleCommand, OracleEcosystem, OracleKind, ScopePosture, StageConfig,
    StateGraphSpec, TransitionEdge, TransitionGuard,
};
#[cfg(test)]
pub use ids::ConceptualFix;
pub use ids::{
    ArtifactKey, ArtifactVersionId, CommitId, EscalationId, FrameId, GraphId, NonEmptyText,
    NonEmptyVec, NonZeroSeconds, Seconds, Sha256Hex, StateId, TurnId, WorkspaceRelPath,
};
pub use wire::{
    ArtifactRef, AtomicFinding, CodeStepOutcome, CriticErrorCode, EscalationRequest,
    FindingCategory, FindingSeverity, FindingSignature, InfraFaultKind, NonCodeStepOutcome,
    PushSubflowRequest, ReviewVerdict,
};
#[cfg(test)]
pub use wire::{AtomicFindingFields, RepairOrder};
