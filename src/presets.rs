//! Declarative [`StateGraphSpec`] presets indexed by a single [`PresetKind`] enum.
//!
//! Depends strictly on Layer 0 (`crate::model`) and performs no filesystem or
//! subprocess I/O.

omnicoach_arch::architecture_component!(Presets);

use std::collections::{BTreeMap, BTreeSet};

use clap::ValueEnum;
use strum::{AsRefStr, Display, EnumString};

use crate::model::{
    ArtifactKey, CriticLens, DocCheck, GraphId, NomatonError, NonCodeProducer, NonEmptyText,
    NonEmptyVec, OracleCommand, ScopePosture, StageConfig, StateGraphSpec, StateId, TransitionEdge,
    TransitionGuard,
};

const ENGINEERING_DIFF_BUDGET: usize = 400;
const BUGFIX_DIFF_BUDGET: usize = 200;

/// Canonical state-graph presets accepted by `nomaton init --graph` and `PushSubflow`.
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
    ValueEnum,
    Display,
    EnumString,
    AsRefStr,
)]
#[strum(serialize_all = "kebab-case")]
pub enum PresetKind {
    /// Three-stage `research -> design -> execute` engineering workflow.
    #[default]
    Engineering,
    /// Two-stage `research -> design` architecture workflow.
    Design,
    /// Single-stage primary-source `research` workflow.
    Research,
    /// Two-stage `investigate -> fix` bugfix workflow.
    Bugfix,
    /// Two-stage `research -> draft` RFC workflow with required headings.
    Rfc,
    /// Two-stage `scope -> audit` investigation workflow.
    Audit,
    /// Lightweight single-stage `spike` subflow preset.
    Spike,
}

impl PresetKind {
    /// Every canonical preset kind in stable order.
    #[cfg(test)]
    pub const ALL: &'static [Self] = &[
        Self::Engineering,
        Self::Design,
        Self::Research,
        Self::Bugfix,
        Self::Rfc,
        Self::Audit,
        Self::Spike,
    ];

    /// Returns `true` when this preset includes a workspace-mutating `Code` stage.
    #[must_use]
    pub const fn requires_code_oracles(self) -> bool {
        match self {
            Self::Engineering | Self::Bugfix => true,
            Self::Design | Self::Research | Self::Rfc | Self::Audit | Self::Spike => false,
        }
    }
}

/// Builds one of the canonical [`StateGraphSpec`] presets.
///
/// # Errors
/// Returns [`NomatonError::Protocol`] if `code_oracles` is missing for a code
/// preset or supplied for a doc-only preset.
pub fn resolve_preset(
    kind: PresetKind,
    code_oracles: Option<NonEmptyVec<OracleCommand>>,
) -> Result<StateGraphSpec, NomatonError> {
    let stages = match kind {
        PresetKind::Engineering => engineering_stages(require_oracles(kind, code_oracles)?)?,
        PresetKind::Bugfix => bugfix_stages(require_oracles(kind, code_oracles)?)?,
        PresetKind::Design => {
            forbid_oracles(kind, code_oracles.as_ref())?;
            vec![("research", research_stage()?), ("design", design_stage()?)]
        }
        PresetKind::Research => {
            forbid_oracles(kind, code_oracles.as_ref())?;
            vec![("research", research_stage()?)]
        }
        PresetKind::Rfc => {
            forbid_oracles(kind, code_oracles.as_ref())?;
            vec![
                ("research", research_stage()?),
                ("draft", rfc_draft_stage()?),
            ]
        }
        PresetKind::Audit => {
            forbid_oracles(kind, code_oracles.as_ref())?;
            audit_stages()?
        }
        PresetKind::Spike => {
            forbid_oracles(kind, code_oracles.as_ref())?;
            vec![("spike", spike_stage()?)]
        }
    };
    linear_preset(kind.as_ref(), stages)
}

fn require_oracles(
    kind: PresetKind,
    code_oracles: Option<NonEmptyVec<OracleCommand>>,
) -> Result<NonEmptyVec<OracleCommand>, NomatonError> {
    code_oracles.ok_or_else(|| {
        NomatonError::Protocol(format!(
            "preset `{kind}` includes a code stage and requires code_oracles"
        ))
    })
}

fn forbid_oracles(
    kind: PresetKind,
    code_oracles: Option<&NonEmptyVec<OracleCommand>>,
) -> Result<(), NomatonError> {
    if code_oracles.is_some() {
        return Err(NomatonError::Protocol(format!(
            "doc-only preset `{kind}` does not accept code_oracles"
        )));
    }
    Ok(())
}

fn engineering_stages(
    oracles: NonEmptyVec<OracleCommand>,
) -> Result<Vec<(&'static str, StageConfig)>, NomatonError> {
    Ok(vec![
        ("research", research_stage()?),
        ("design", design_stage()?),
        (
            "execute",
            code_stage(
                oracles,
                NonEmptyVec::from_first(
                    CriticLens::PerCoreIdea,
                    vec![CriticLens::Holistic, CriticLens::FirstCitizen],
                ),
                ENGINEERING_DIFF_BUDGET,
                ScopePosture::Surgical,
            ),
        ),
    ])
}

fn bugfix_stages(
    oracles: NonEmptyVec<OracleCommand>,
) -> Result<Vec<(&'static str, StageConfig)>, NomatonError> {
    Ok(vec![
        (
            "investigate",
            non_code_stage(
                NonCodeProducer::NomatonResearcher,
                "root-cause",
                [DocCheck::Links],
                NonEmptyVec::from_first(
                    CriticLens::ResearchGrounding,
                    vec![CriticLens::PerCoreIdea],
                ),
                ScopePosture::Exploratory,
            )?,
        ),
        (
            "fix",
            code_stage(
                oracles,
                NonEmptyVec::from_first(CriticLens::PerCoreIdea, vec![CriticLens::Holistic]),
                BUGFIX_DIFF_BUDGET,
                ScopePosture::Surgical,
            ),
        ),
    ])
}

fn rfc_draft_stage() -> Result<StageConfig, NomatonError> {
    non_code_stage(
        NonCodeProducer::NomatonArchitect,
        "rfc",
        [
            DocCheck::Links,
            DocCheck::Mermaid,
            DocCheck::RequiredHeadings {
                headings: NonEmptyVec::from_first(
                    NonEmptyText::try_new("## Context")?,
                    vec![
                        NonEmptyText::try_new("## Proposal")?,
                        NonEmptyText::try_new("## Trade-offs")?,
                    ],
                ),
            },
        ],
        NonEmptyVec::from_first(
            CriticLens::PerCoreIdea,
            vec![CriticLens::Holistic, CriticLens::FirstCitizen],
        ),
        ScopePosture::Surgical,
    )
}

fn audit_stages() -> Result<Vec<(&'static str, StageConfig)>, NomatonError> {
    Ok(vec![
        (
            "scope",
            non_code_stage(
                NonCodeProducer::NomatonResearcher,
                "audit-scope",
                [DocCheck::Links],
                NonEmptyVec::singleton(CriticLens::Holistic),
                ScopePosture::Exploratory,
            )?,
        ),
        (
            "audit",
            non_code_stage(
                NonCodeProducer::NomatonResearcher,
                "audit-report",
                [DocCheck::Links, DocCheck::Mermaid],
                NonEmptyVec::from_first(
                    CriticLens::PerCoreIdea,
                    vec![CriticLens::Holistic, CriticLens::ResearchGrounding],
                ),
                ScopePosture::Exploratory,
            )?,
        ),
    ])
}

fn spike_stage() -> Result<StageConfig, NomatonError> {
    non_code_stage(
        NonCodeProducer::NomatonResearcher,
        "spike",
        [DocCheck::Links],
        NonEmptyVec::singleton(CriticLens::ResearchGrounding),
        ScopePosture::Exploratory,
    )
}

fn linear_preset(
    id: &str,
    stages: Vec<(&str, StageConfig)>,
) -> Result<StateGraphSpec, NomatonError> {
    let mut nodes = BTreeMap::new();
    let mut ordered_ids = Vec::with_capacity(stages.len());
    for (name, config) in stages {
        let state_id = StateId::try_new(name)?;
        nodes.insert(state_id.clone(), config);
        ordered_ids.push(state_id);
    }
    let entry_state = ordered_ids.first().cloned().ok_or_else(|| {
        NomatonError::Graph(format!("preset `{id}` must declare at least one stage"))
    })?;
    let mut transitions = BTreeMap::new();
    for pair in ordered_ids.windows(2) {
        if let [source, target] = pair {
            transitions.insert(
                source.clone(),
                vec![TransitionEdge {
                    target: target.clone(),
                    guard: TransitionGuard::StageConverged,
                    max_iterations: None,
                }],
            );
        }
    }
    Ok(StateGraphSpec {
        id: GraphId::try_new(id)?,
        entry_state,
        states: nodes,
        transitions,
    })
}

fn research_stage() -> Result<StageConfig, NomatonError> {
    non_code_stage(
        NonCodeProducer::NomatonResearcher,
        "research",
        [DocCheck::Links, DocCheck::Mermaid],
        NonEmptyVec::singleton(CriticLens::ResearchGrounding),
        ScopePosture::Exploratory,
    )
}

fn design_stage() -> Result<StageConfig, NomatonError> {
    non_code_stage(
        NonCodeProducer::NomatonArchitect,
        "design",
        [DocCheck::Links, DocCheck::Mermaid],
        NonEmptyVec::from_first(CriticLens::Holistic, vec![CriticLens::FirstCitizen]),
        ScopePosture::Surgical,
    )
}

const fn code_stage(
    oracles: NonEmptyVec<OracleCommand>,
    critic_lenses: NonEmptyVec<CriticLens>,
    diff_line_budget: usize,
    scope_posture: ScopePosture,
) -> StageConfig {
    StageConfig::Code {
        oracles,
        critic_lenses,
        diff_line_budget,
        scope_posture,
    }
}

fn non_code_stage<const N: usize>(
    producer: NonCodeProducer,
    key: &str,
    checks: [DocCheck; N],
    critic_lenses: NonEmptyVec<CriticLens>,
    scope_posture: ScopePosture,
) -> Result<StageConfig, NomatonError> {
    Ok(StageConfig::NonCode {
        doc_checks: BTreeSet::from(checks),
        producer,
        critic_lenses,
        output_artifact_key: ArtifactKey::try_new(key)?,
        scope_posture,
    })
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;
    use crate::graph::BoundedFlowGraph;
    use crate::model::OracleKind;

    fn sample_oracles() -> NonEmptyVec<OracleCommand> {
        NonEmptyVec::singleton(OracleCommand {
            name: String::from("cargo-test"),
            program: String::from("cargo"),
            args: vec![String::from("test")],
            kind: OracleKind::RustTest,
        })
    }

    #[test]
    fn every_canonical_preset_validates_and_matches_oracle_contract() {
        let checked: Vec<bool> = PresetKind::ALL
            .iter()
            .map(|&kind| {
                let oracles = kind.requires_code_oracles().then(sample_oracles);
                let spec = resolve_preset(kind, oracles).unwrap();
                let _flow = BoundedFlowGraph::try_new(&spec).unwrap();
                spec.id.as_str() == kind.as_ref()
            })
            .collect();
        assert_eq!(checked.len(), PresetKind::ALL.len());
        assert!(checked.iter().all(|&valid| valid));
    }

    #[test]
    fn resolve_preset_rejects_mismatched_code_oracles() {
        let oracles = sample_oracles();
        assert!(resolve_preset(PresetKind::Engineering, None).is_err());
        assert!(resolve_preset(PresetKind::Research, Some(oracles)).is_err());
    }

    #[test]
    fn all_presets_assign_expected_scope_posture() {
        let actual: Vec<(String, String, ScopePosture)> = PresetKind::ALL
            .iter()
            .flat_map(|&kind| {
                let oracles = kind.requires_code_oracles().then(sample_oracles);
                let spec = resolve_preset(kind, oracles).unwrap();
                spec.states
                    .into_iter()
                    .map(move |(state_id, stage)| {
                        (
                            kind.to_string(),
                            state_id.as_str().to_owned(),
                            stage.scope_posture(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let expected: Vec<(String, String, ScopePosture)> = [
            ("engineering", "design", ScopePosture::Surgical),
            ("engineering", "execute", ScopePosture::Surgical),
            ("engineering", "research", ScopePosture::Exploratory),
            ("design", "design", ScopePosture::Surgical),
            ("design", "research", ScopePosture::Exploratory),
            ("research", "research", ScopePosture::Exploratory),
            ("bugfix", "fix", ScopePosture::Surgical),
            ("bugfix", "investigate", ScopePosture::Exploratory),
            ("rfc", "draft", ScopePosture::Surgical),
            ("rfc", "research", ScopePosture::Exploratory),
            ("audit", "audit", ScopePosture::Exploratory),
            ("audit", "scope", ScopePosture::Exploratory),
            ("spike", "spike", ScopePosture::Exploratory),
        ]
        .into_iter()
        .map(|(preset, stage, posture)| (String::from(preset), String::from(stage), posture))
        .collect();
        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case::default_non_code(
        serde_json::json!({
            "stage_kind": "non_code",
            "critic_lenses": ["holistic"],
            "output_artifact_key": "note"
        }),
        ScopePosture::Surgical,
    )]
    #[case::default_code(
        serde_json::json!({
            "stage_kind": "code",
            "oracles": [{ "name": "t", "program": "true", "args": [], "kind": "exit_code" }],
            "critic_lenses": ["holistic"],
            "diff_line_budget": 100
        }),
        ScopePosture::Surgical,
    )]
    #[case::explicit_code(
        serde_json::json!({
            "stage_kind": "code",
            "oracles": [{ "name": "t", "program": "true", "args": [], "kind": "exit_code" }],
            "critic_lenses": ["holistic"],
            "diff_line_budget": 100,
            "scope_posture": "refactor_permitted"
        }),
        ScopePosture::RefactorPermitted,
    )]
    fn stage_config_parses_default_and_explicit_scope_posture(
        #[case] payload: serde_json::Value,
        #[case] expected_posture: ScopePosture,
    ) {
        let parsed: StageConfig = serde_json::from_value(payload).unwrap();
        assert_eq!(parsed.scope_posture(), expected_posture);
    }

    #[rstest]
    #[case::validation_cadence("validation_cadence", "per_unit")]
    #[case::revision_granularity("revision_granularity", "incremental_delta")]
    fn stage_config_rejects_unknown_policy_fields(#[case] key: &str, #[case] value: &str) {
        let unknown_field = serde_json::json!({
            "stage_kind": "non_code",
            "critic_lenses": ["holistic"],
            "output_artifact_key": "note",
            key: value
        });
        assert!(serde_json::from_value::<StageConfig>(unknown_field).is_err());
    }
}
