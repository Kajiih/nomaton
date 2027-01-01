//! KV-cache-ordered producer and critic prompt assembly plus model-tier dispatch.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::converge::{PromptArtifact, render_append_only_prefix_prompt};
use super::state::{FrozenCandidate, HumanDecisionRecord, RunCheckpoint, StackFrame};
use crate::ipc::{CriticDispatch, HumanAction};
use crate::model::{
    AgentType, ArtifactKey, ArtifactRef, CodeStepOutcome, CriticAgent, CriticLens, DocCheck,
    ModelTier, NomatonError, NonCodeProducer, NonCodeStepOutcome, NonEmptyText, NonEmptyVec,
    ReviewVerdict, ScopePosture, StageConfig, StateId,
};
use crate::schema::{FinishSchema, emit_finish_schema};
use crate::storage::LockedRunStore;

/// Maximum Unicode scalar values included verbatim in prompt excerpts (including `AGENTS.md`).
pub const MAX_PROMPT_EXCERPT_CHARS: usize = 48_000;
const MAX_DECISION_FIELD_CHARS: usize = 2_000;
const CODE_CRITIC_SCOPE_NOTE: &str = "Scope rule: keep in-scope defects blocking (`s0_blocker`/`s1_critical`) even outside changed hunks—including required omissions in touched or untouched files, unmodified function/type header anchors for defective changed bodies, and untouched callers or contracts broken by the diff. Never silently drop genuine pre-existing bugs, issues, or wrong abstractions discovered in untouched code unrelated to the goal and not caused or worsened by the diff: label and record them with file/symbol location in `silent_escalation_flags` for follow-up tracking rather than making them blocking verdicts.";
const CODE_CRITIC_ORACLE_NOTE: &str = "Layer 1 deterministic oracles already ran against this exact candidate snapshot (see Factual Oracle Results below). Do not cold-build the repository into `/tmp` under the read-only sandbox; rely on the provided oracle results, diff/code inspection, and fast read-only checks.";
const CRITIC_PROPORTIONALITY_NOTE: &str = "Reserve `s0_blocker` and `s1_critical` strictly for defects that violate an explicit goal/specification requirement, break correctness/API contracts, or breach workspace security boundaries. Never request speculative edge-case handling, unrequested configurability, or defensive bloat beyond the stated contract; classify optional hardening as `s2_improvement` or `silent_escalation_flags`, and flag speculative over-engineering as an architecture finding.";
const NON_CODE_CRITIC_SCOPE_NOTE: &str = "Prefer minimal, maintainable designs proportional to the repository's size and goal; do not demand bespoke parsers or speculative machinery outside the specification.";
const ARCHITECT_CONCISENESS_NOTE: &str = "Keep the design concise and proportional to the stated goal and repository size (target under 12,000 chars); avoid speculative parsers, defensive bloat, or out-of-spec edge-case machinery.";

/// Selected agent type, model tier, and verified `finish` schema for a producer turn.
pub struct ProducerDispatch {
    pub agent_type: AgentType,
    pub model_tier: ModelTier,
    pub finish_schema: FinishSchema,
}

/// Selects producer agent type, model tier, and stage-typed `finish` schema.
///
/// `NomatonResearcher` uses `Flash` on non-final rounds and escalates to
/// `Inherit` on the final round; all other producers run on `Inherit`.
pub fn select_producer_dispatch(
    stage: &StageConfig,
    completed_rounds: u32,
    effective_max_rounds: u32,
) -> Result<ProducerDispatch, NomatonError> {
    let (agent_type, finish_schema) = match stage {
        StageConfig::Code { .. } => (
            AgentType::NomatonImplementer,
            emit_finish_schema::<CodeStepOutcome>()?,
        ),
        StageConfig::NonCode { producer, .. } => (
            AgentType::from(*producer),
            emit_finish_schema::<NonCodeStepOutcome>()?,
        ),
    };
    let is_final_round = completed_rounds.saturating_add(1) >= effective_max_rounds;
    let model_tier = match agent_type {
        AgentType::NomatonResearcher if !is_final_round => ModelTier::Flash,
        _ => ModelTier::Inherit,
    };
    Ok(ProducerDispatch {
        agent_type,
        model_tier,
        finish_schema,
    })
}

/// Renders the producer prompt in strict KV-cache-preserving prefix order.
///
/// Embeds the canonical `finish` JSON Schema and bounded excerpts of verified
/// upstream input artifacts so isolated agents never need host `read_file`
/// grants into `run_dir` or schema-discovery guesswork.
pub fn build_producer_prompt(
    store: &LockedRunStore,
    checkpoint: &RunCheckpoint,
    frame: &StackFrame,
    stage: &StageConfig,
    agent_type: AgentType,
    finish_schema: &FinishSchema,
) -> Result<String, NomatonError> {
    let role = build_producer_role(
        &frame.state_id,
        agent_type,
        frame.agents_md_excerpt.as_deref(),
        finish_schema,
    )?;
    let rubric = build_producer_rubric(frame.goal(&checkpoint.goal), stage);
    let visible =
        load_visible_artifacts(store, &frame.visible_artifacts(&checkpoint.final_artifacts))?;
    let settled = format_settled_human_decisions(&checkpoint.human_decisions);
    let delta = build_producer_delta(frame);
    Ok(render_append_only_prefix_prompt(
        &role, &rubric, &visible, &settled, &delta,
    ))
}

/// Builds parallel [`CriticDispatch`] payloads for `lenses` over `candidate`.
///
/// Places the per-lens directive *after* the shared static instructions,
/// canonical `finish` JSON Schema, rubric, visible artifacts, and
/// `candidate_delta` so parallel critics share the KV-cache prefix.
pub fn build_critic_dispatches(
    store: &LockedRunStore,
    checkpoint: &RunCheckpoint,
    frame: &StackFrame,
    stage: &StageConfig,
    candidate: &FrozenCandidate,
    lenses: &[CriticLens],
) -> Result<NonEmptyVec<CriticDispatch>, NomatonError> {
    let finish_schema = emit_finish_schema::<ReviewVerdict>()?;
    let goal_text = frame.goal(&checkpoint.goal);
    let visible =
        load_visible_artifacts(store, &frame.visible_artifacts(&checkpoint.final_artifacts))?;
    let candidate_delta = build_critic_candidate_delta(store, candidate)?;
    let schema_section = format_finish_schema_section(&finish_schema)?;
    let mut role_lines = vec![
        "You are a stateless, read-only clean-room reviewer.",
        "Ground every claim directly in the candidate deliverable and workspace files.",
        "Return a ReviewVerdict via `finish` with exact `artifact_digest` matching the candidate.",
        CRITIC_PROPORTIONALITY_NOTE,
    ];
    match candidate {
        FrozenCandidate::Code { .. } => {
            role_lines.push(CODE_CRITIC_SCOPE_NOTE);
            role_lines.push(CODE_CRITIC_ORACLE_NOTE);
        }
        FrozenCandidate::NonCode { .. } => role_lines.push(NON_CODE_CRITIC_SCOPE_NOTE),
    }
    let mut shared_role = role_lines.join("\n");
    shared_role.push_str("\n\n");
    shared_role.push_str(&schema_section);
    let rubric = [
        format!("Stage: `{}`", frame.state_id),
        format!("Goal: {goal_text}"),
        format_scope_posture_line(stage),
    ]
    .join("\n");
    let settled = format_settled_human_decisions(&checkpoint.human_decisions);
    let shared_prefix = render_append_only_prefix_prompt(
        &shared_role,
        &rubric,
        &visible,
        &settled,
        &candidate_delta,
    );
    let dispatches: Vec<CriticDispatch> = lenses
        .iter()
        .map(|&lens| {
            let agent_type = match lens {
                CriticLens::ResearchGrounding => CriticAgent::NomatonResearchCritic,
                CriticLens::PerCoreIdea | CriticLens::Holistic | CriticLens::FirstCitizen => {
                    CriticAgent::NomatonCodeCritic
                }
            };
            let mut prompt = shared_prefix.clone();
            let _ = writeln!(prompt, "\n## Assigned Review Lens");
            let _ = writeln!(prompt, "Execute lens `{lens}`: {}", lens_focus(lens));
            CriticDispatch {
                lens,
                agent_type,
                model_tier: ModelTier::Inherit,
                prompt,
                finish_schema: finish_schema.clone(),
            }
        })
        .collect();
    NonEmptyVec::try_new(dispatches).map_err(NomatonError::from)
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending a sentinel
/// reporting the exact omitted count when trimmed.
#[must_use]
pub fn head_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let omitted = total - max_chars;
    let mut out: String = text.chars().take(max_chars).collect();
    let _ = write!(out, "\n...[TRUNCATED: {omitted} of {total} chars omitted]");
    out
}

fn build_producer_role(
    state_id: &StateId,
    agent_type: AgentType,
    agents_md_excerpt: Option<&str>,
    finish_schema: &FinishSchema,
) -> Result<String, NomatonError> {
    let schema_section = format_finish_schema_section(finish_schema)?;
    let mut role = format!("You are `{agent_type}` executing stage `{state_id}`.");
    role.push_str("\n\n");
    role.push_str(&schema_section);
    if agent_type == AgentType::NomatonImplementer
        && let Some(excerpt) = agents_md_excerpt
            .map(str::trim)
            .filter(|text| !text.is_empty())
    {
        role.push_str("\n\n## Repository Conventions (AGENTS.md)\n");
        role.push_str(excerpt);
    }
    Ok(role)
}

fn format_finish_schema_section(schema: &FinishSchema) -> Result<String, NomatonError> {
    let compact = serde_json::to_string(schema)?;
    let lines = [
        "## Required `finish` JSON Contract",
        "Pass a JSON object (never a JSON-encoded string) as `finish.result` conforming strictly to this JSON Schema; do not search the repository for schema definitions:",
        "```json",
        &compact,
        "```",
    ];
    Ok(lines.join("\n"))
}

fn load_visible_artifacts(
    store: &LockedRunStore,
    visible: &BTreeMap<ArtifactKey, ArtifactRef>,
) -> Result<BTreeMap<ArtifactKey, PromptArtifact>, NomatonError> {
    let mut loaded = BTreeMap::new();
    for (key, reference) in visible {
        let bytes = store.read_verified_artifact(reference)?;
        let text = String::from_utf8_lossy(&bytes);
        loaded.insert(
            key.clone(),
            PromptArtifact {
                reference: reference.clone(),
                excerpt: head_chars(&text, MAX_PROMPT_EXCERPT_CHARS),
            },
        );
    }
    Ok(loaded)
}

fn build_producer_rubric(goal_text: &str, stage: &StageConfig) -> String {
    let mut rubric = format!("Goal: {goal_text}\n{}", format_scope_posture_line(stage));
    match stage {
        StageConfig::NonCode {
            producer,
            output_artifact_key,
            doc_checks,
            ..
        } => {
            let _ = write!(
                rubric,
                "\nOutput Markdown artifact key: `{output_artifact_key}`."
            );
            if *producer == NonCodeProducer::NomatonArchitect {
                let _ = write!(rubric, "\n{ARCHITECT_CONCISENESS_NOTE}");
            }
            for check in doc_checks {
                if let DocCheck::RequiredHeadings { headings } = check {
                    let list: Vec<&str> = headings.iter().map(NonEmptyText::as_str).collect();
                    let _ = write!(rubric, "\nRequired headings: {}.", list.join(", "));
                }
            }
        }
        StageConfig::Code {
            oracles,
            diff_line_budget,
            ..
        } => {
            let names: Vec<&str> = oracles
                .iter()
                .map(|command| command.name.as_str())
                .collect();
            let _ = write!(
                rubric,
                "\nAdvisory diff budget: {diff_line_budget} changed lines.\nOracles: {}.",
                names.join(", ")
            );
        }
    }
    rubric
}

fn format_scope_posture_line(stage: &StageConfig) -> String {
    let posture = stage.scope_posture();
    format!(
        "Scope posture: `{posture}` — {}",
        scope_posture_guidance(posture),
    )
}

const fn scope_posture_guidance(posture: ScopePosture) -> &'static str {
    match posture {
        ScopePosture::Surgical => {
            "keep edits minimal and tightly scoped to the stated goal and specification."
        }
        ScopePosture::RefactorPermitted => {
            "goal-aligned local refactoring and cleanup are permitted alongside required changes."
        }
        ScopePosture::Exploratory => {
            "broad cross-file investigation, discovery, and risk surfacing are encouraged."
        }
    }
}

fn format_settled_human_decisions(decisions: &[HumanDecisionRecord]) -> String {
    let active: Vec<&HumanDecisionRecord> = decisions
        .iter()
        .filter(|record| !matches!(record.action, HumanAction::Abort))
        .collect();
    if active.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "Authoritative operator rulings settled earlier in this run (honor these constraints and do not re-litigate settled choices):\n",
    );
    for record in active {
        let label = human_action_label(record.action);
        let question = head_chars(record.question.trim(), MAX_DECISION_FIELD_CHARS);
        let answer = head_chars(record.answer.trim(), MAX_DECISION_FIELD_CHARS);
        let _ = writeln!(
            out,
            "- `[{} | {label}]` Question: {question} | Ruling: {answer}",
            record.escalation_id
        );
    }
    head_chars(out.trim_end(), MAX_PROMPT_EXCERPT_CHARS)
}

const fn human_action_label(action: HumanAction) -> &'static str {
    match action {
        HumanAction::Guide { .. } => "guide",
        HumanAction::AcceptCurrent => "accept_current",
        HumanAction::Abort => "abort",
        HumanAction::CancelNestedFrame => "cancel_nested_frame",
        HumanAction::ResetBackEdges => "reset_back_edges",
    }
}

fn build_producer_delta(frame: &StackFrame) -> String {
    let mut sections = Vec::new();
    for round_notes in &frame.recent_feedback {
        sections.push(round_notes.join("\n"));
    }
    if !frame.tracker.locked_invariants.is_empty() {
        let mut block = String::from("### Locked Invariants (do not regress)\n");
        for signature in &frame.tracker.locked_invariants {
            let _ = writeln!(
                block,
                "- `{}` on `{}`",
                signature.check_key, signature.target_file
            );
        }
        sections.push(block);
    }
    sections.join("\n\n")
}

fn build_critic_candidate_delta(
    store: &LockedRunStore,
    candidate: &FrozenCandidate,
) -> Result<String, NomatonError> {
    let mut delta = format!("Candidate artifact_digest: `{}`\n", candidate.digest());
    match candidate {
        FrozenCandidate::NonCode { artifact } => {
            let bytes = store.read_verified_artifact(artifact)?;
            let body = String::from_utf8_lossy(&bytes);
            let excerpt = head_chars(&body, MAX_PROMPT_EXCERPT_CHARS);
            let _ = write!(
                delta,
                "\n### Candidate Artifact `{}` (v{})\n{excerpt}\n",
                artifact.key, artifact.version
            );
        }
        FrozenCandidate::Code {
            raw_diff,
            oracle_results,
            ..
        } => {
            if !raw_diff.is_empty() {
                let excerpt = head_chars(raw_diff, MAX_PROMPT_EXCERPT_CHARS);
                let _ = write!(delta, "\n### Candidate Unified Diff\n{excerpt}\n");
            }
            if !oracle_results.is_empty() {
                delta.push_str("\n### Factual Oracle Results\n");
                for result in oracle_results {
                    let _ = writeln!(
                        delta,
                        "- `{}`: {}",
                        result.command_name,
                        result.status.label()
                    );
                }
            }
        }
    }
    Ok(delta)
}

const fn lens_focus(lens: CriticLens) -> &'static str {
    match lens {
        CriticLens::PerCoreIdea => {
            "verify each core requirement and changed behavior directly against the specification and tests."
        }
        CriticLens::Holistic => {
            "verify end-to-end invariants, module boundaries, and real contract defects without inventing out-of-spec requirements."
        }
        CriticLens::FirstCitizen => {
            "audit simplicity, idiomaticity, and proportionality; flag speculative complexity, over-engineering, and defensive bloat rather than requesting extra edge-case machinery."
        }
        CriticLens::ResearchGrounding => {
            "verify every factual claim, file path, symbol, and citation against primary workspace files or external sources."
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;

    #[test]
    fn head_chars_preserves_short_text_and_reports_exact_omitted_scalar_count() {
        assert_eq!(head_chars("αβγ", 3), "αβγ");
        assert_eq!(
            head_chars("αβγδε", 3),
            "αβγ\n...[TRUNCATED: 2 of 5 chars omitted]"
        );
        assert_eq!(
            head_chars("abc", 0),
            "\n...[TRUNCATED: 3 of 3 chars omitted]"
        );
    }

    #[rstest]
    #[case::architect(
        NonCodeProducer::NomatonArchitect,
        "design",
        ScopePosture::Surgical,
        true,
        "Scope posture: `surgical`"
    )]
    #[case::researcher(
        NonCodeProducer::NomatonResearcher,
        "research",
        ScopePosture::Exploratory,
        false,
        "Scope posture: `exploratory`"
    )]
    fn non_code_producer_rubric_renders_conciseness_and_scope_posture(
        #[case] producer: NonCodeProducer,
        #[case] key: &str,
        #[case] scope_posture: ScopePosture,
        #[case] expect_conciseness: bool,
        #[case] expected_posture: &str,
    ) {
        let stage = StageConfig::NonCode {
            producer,
            doc_checks: BTreeSet::new(),
            critic_lenses: NonEmptyVec::singleton(CriticLens::Holistic),
            output_artifact_key: ArtifactKey::try_new(key).unwrap(),
            scope_posture,
        };
        let rubric = build_producer_rubric("fix redactor", &stage);

        assert_eq!(rubric.contains("12,000 chars"), expect_conciseness);
        assert!(rubric.contains(expected_posture));
    }

    #[test]
    fn settled_human_decisions_omits_empty_and_abort_while_formatting_active_rulings() {
        let mk = |id: &str, question: &str, answer: &str, action| HumanDecisionRecord {
            escalation_id: crate::model::EscalationId::try_new(id).unwrap(),
            question: String::from(question),
            answer: String::from(answer),
            action,
        };
        let empty = format_settled_human_decisions(&[]);
        let abort_only = format_settled_human_decisions(&[mk(
            "esc-001",
            "stop?",
            "cancelled",
            HumanAction::Abort,
        )]);
        let rendered = format_settled_human_decisions(&[
            mk(
                "esc-001",
                "Storage backend?",
                "Use SQLite only",
                HumanAction::Guide { extra_rounds: None },
            ),
            mk(
                "esc-002",
                "Keep legacy API?",
                "Accepted as-is",
                HumanAction::AcceptCurrent,
            ),
            mk("esc-003", "Stop?", "no", HumanAction::Abort),
        ]);

        let expected = [
            "Authoritative operator rulings settled earlier in this run (honor these constraints and do not re-litigate settled choices):",
            "- `[esc-001 | guide]` Question: Storage backend? | Ruling: Use SQLite only",
            "- `[esc-002 | accept_current]` Question: Keep legacy API? | Ruling: Accepted as-is",
        ]
        .join("\n");

        assert_eq!(empty, "");
        assert_eq!(abort_only, "");
        assert_eq!(rendered, expected);
    }
}
