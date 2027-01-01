//! Layer 2 plugin capability-envelope policy, strict YAML/manifest parsing, and validation.
//!
//! Cohesively owns the canonical Tier-0 [`CapabilityEnvelope`] matrix (via an
//! exhaustive `match` over [`AgentType::ALL`]), strict `serde-saphyr` parsing of
//! `config.yaml`, `agent.json` identity checks, `hooks.json` matcher verification,
//! and directory-level plugin bundle validation for `nomaton validate`.

omnicoach_arch::architecture_component!(Policy);

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::num::NonZeroU32;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::hooks::WriteTool;
use crate::model::{AgentType, NomatonError};

/// Maximum distinct tools permitted per Tier-0 agent (strictly `< 15`).
const MAX_TOOLS_PER_STATE: usize = 14;
const DENY_WRITE_FILE: &str = "write_file(*)";
const DENY_MCP: &str = "mcp(*)";
const AGENT_CONFIG_FILE: &str = "config.yaml";
const AGENT_MANIFEST_FILE: &str = "agent.json";
const HOOKS_MANIFEST_FILE: &str = "hooks.json";
const REQUIRED_DISCOVERY_CATEGORIES: &[&str] = &[
    "skills",
    "workflows",
    "rules",
    "plugins",
    "agents",
    "hooks",
    "mcp",
];
const FORBIDDEN_PROMPT_SECTIONS: &[&str] = &["user_rules", "conversation_transcript"];
const PORTABLE_HOOK_COMMAND: &str = "PATH=\"${PATH:+$PATH:}$HOME/.nix-profile/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin\" nomaton hook write-boundary";
const ALLOWED_PRE_INVOCATION_HOOKS: &[&str] = &["message_delivery", "context_summary"];
const ALLOWED_POST_INVOCATION_HOOKS: &[&str] = &[
    "message_continue_check",
    "terminal_step_check",
    "max_generator_invocations_check",
    "empty_output_continuation_check",
    "force_invocation",
    "no_tool_call_check",
];

/// Authoritative Rust capability envelope checked against a plugin agent's `config.yaml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityEnvelope {
    /// Agent profile name.
    pub agent_type: AgentType,
    /// Exact builtin tools allowed in `mixin_config.tools`.
    pub allowed_tools: Vec<&'static str>,
    /// Required `run_command.read_only_sandbox` setting.
    pub read_only_sandbox: bool,
    /// Required `run_command.disable_sandbox_bypass` setting.
    pub disable_sandbox_bypass: bool,
    /// Whether `hooks.fail_closed_plugin_paths` must mount strictly `.` and ship `hooks.json`.
    pub requires_write_boundary_hook: bool,
    /// Grant entries that must appear under `effective_grants.deny`.
    pub denied_grants: Vec<&'static str>,
}

/// Parsed subset of a plugin agent's `config.yaml` validated against [`CapabilityEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors six independent boolean flags parsed from agent config.yaml"
)]
pub struct AgentYamlSpec {
    /// Builtin tool names declared in `mixin_config.tools`.
    pub tools: Vec<String>,
    /// Tool names in `mixin_config.tools` missing `builtin: true`.
    pub non_builtin_tools: Vec<String>,
    /// Parsed `permission_config.permissions_v2` flag.
    pub permissions_v2: bool,
    /// Parsed `run_command.enable_terminal_sandbox` flag.
    pub enable_terminal_sandbox: bool,
    /// Parsed `run_command.read_only_sandbox` flag.
    pub read_only_sandbox: bool,
    /// Parsed `run_command.disable_sandbox_bypass` flag.
    pub disable_sandbox_bypass: bool,
    /// Parsed `planner_config.no_tool_summary` flag.
    pub no_tool_summary: bool,
    /// Builtin `prompt_sections` names referenced by the agent.
    pub prompt_sections: Vec<String>,
    /// Grant strings listed in `effective_grants.allow` (must stay empty).
    pub allowed_grants: Vec<String>,
    /// Grant strings listed in `effective_grants.deny`.
    pub denied_grants: Vec<String>,
    /// `inherit_user` booleans keyed by `customization_discovery` category name.
    pub inherit_user_flags: BTreeMap<String, Option<bool>>,
    /// `mixin_config.pre_invocation_hooks` entries `(name, builtin)`.
    pub pre_invocation_hooks: Vec<(String, bool)>,
    /// `mixin_config.post_invocation_hooks` entries `(name, builtin)`.
    pub post_invocation_hooks: Vec<(String, bool)>,
    /// Non-empty normalized `hooks.fail_closed_plugin_paths` entries (`agent_relative`).
    pub fail_closed_hook_paths: Vec<String>,
    /// Unexpected non-fail-closed `hooks.plugin_paths` entries (must stay empty).
    pub non_fail_closed_hook_paths: usize,
    /// Non-`hooks` `customization_discovery` categories declaring any `plugin_paths` or `fail_closed_plugin_paths`.
    pub unexpected_discovery_path_categories: Vec<String>,
}

/// Single discrepancy reported when checking an agent profile or bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParityViolation {
    /// Agent profile with the mismatch.
    pub agent_type: AgentType,
    /// Human-readable description of the violated invariant.
    pub message: String,
}

/// Structured report emitted by `nomaton validate --plugin-dir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationReport {
    /// `true` iff every canonical agent passed with zero missing/unknown entries or violations.
    pub valid: bool,
    /// Number of canonical agent profiles whose `config.yaml` was inspected.
    pub checked_agents: usize,
    /// Total number of canonical agent profiles required.
    pub expected_agents: usize,
    /// Canonical agent names missing `config.yaml`.
    pub missing_agents: Vec<String>,
    /// Unexpected subdirectories inside `agents/`.
    pub unknown_agents: Vec<String>,
    /// Unexpected non-directory files directly inside `agents/`.
    pub unexpected_files: Vec<String>,
    /// All collected parity, manifest, YAML, and hook violations.
    pub violations: Vec<ParityViolation>,
}

/// Returns the authoritative [`CapabilityEnvelope`] for every canonical [`AgentType`].
#[must_use]
pub fn canonical_envelopes() -> Vec<CapabilityEnvelope> {
    AgentType::ALL.iter().copied().map(envelope_for).collect()
}

/// Validates an entire plugin bundle directory containing `agents/*/{agent.json,config.yaml}`.
///
/// When `expected_hook_binary` is supplied, materialized absolute paths in `hooks.json`
/// must canonicalize to that binary; otherwise only the portable `PATH=...` command,
/// bare `nomaton`, or the currently running `nomaton` executable is accepted.
/// YAML, JSON, and hook errors are recorded inside [`ValidationReport::violations`]
/// so `nomaton validate` always emits a complete structured JSON report.
///
/// # Errors
/// Returns [`NomatonError::Protocol`] or [`NomatonError::Io`] only when `agents/`
/// itself does not exist or cannot be read.
pub fn validate_plugin_dir(
    plugin_dir: &Path,
    expected_hook_binary: Option<&Path>,
) -> Result<ValidationReport, NomatonError> {
    let agents_dir = plugin_dir.join("agents");
    let agents_meta = fs::symlink_metadata(&agents_dir).map_err(|_| {
        NomatonError::Protocol(format!(
            "plugin agents directory `{}` does not exist",
            agents_dir.display()
        ))
    })?;
    if !agents_meta.file_type().is_dir() {
        return Err(NomatonError::Protocol(format!(
            "plugin agents path `{}` must be a real directory (not a symlink)",
            agents_dir.display()
        )));
    }

    let envelopes = canonical_envelopes();
    let expected_names: BTreeSet<&str> = envelopes
        .iter()
        .map(|envelope| envelope.agent_type.as_ref())
        .collect();
    let mut unknown_agents = Vec::new();
    let mut unexpected_files = Vec::new();
    for entry in fs::read_dir(&agents_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            if !expected_names.contains(name.as_str()) {
                unknown_agents.push(name);
            }
        } else {
            unexpected_files.push(name);
        }
    }
    unknown_agents.sort();
    unexpected_files.sort();

    let mut violations = Vec::new();
    let mut missing_agents = Vec::new();
    let mut checked = 0usize;
    for envelope in &envelopes {
        let agent_name = envelope.agent_type.as_ref();
        let profile_dir = agents_dir.join(agent_name);
        if fs::symlink_metadata(&profile_dir).is_ok_and(|meta| meta.file_type().is_dir()) {
            validate_profile_directory_entries(
                envelope.agent_type,
                &profile_dir,
                envelope.requires_write_boundary_hook,
                &mut violations,
            );
        }
        validate_agent_manifest(
            envelope.agent_type,
            &profile_dir.join(AGENT_MANIFEST_FILE),
            &mut violations,
        );
        if envelope.requires_write_boundary_hook {
            validate_hooks_manifest(
                envelope.agent_type,
                &profile_dir.join(HOOKS_MANIFEST_FILE),
                expected_hook_binary,
                &mut violations,
            );
        }
        let config_path = profile_dir.join(AGENT_CONFIG_FILE);
        if !config_path.is_file() {
            missing_agents.push(agent_name.to_owned());
            violations.push(ParityViolation {
                agent_type: envelope.agent_type,
                message: format!("missing required agent config `{}`", config_path.display()),
            });
            continue;
        }
        checked += 1;
        match load_agent_yaml(&config_path) {
            Ok(spec) => violations.extend(validate_yaml_parity(envelope, &spec)),
            Err(error) => violations.push(ParityViolation {
                agent_type: envelope.agent_type,
                message: format!("failed to parse `{}`: {error}", config_path.display()),
            }),
        }
    }

    let valid = checked == envelopes.len()
        && violations.is_empty()
        && missing_agents.is_empty()
        && unknown_agents.is_empty()
        && unexpected_files.is_empty();
    Ok(ValidationReport {
        valid,
        checked_agents: checked,
        expected_agents: envelopes.len(),
        missing_agents,
        unknown_agents,
        unexpected_files,
        violations,
    })
}

/// Parses raw declarative agent YAML text via `serde-saphyr` into [`AgentYamlSpec`].
///
/// # Errors
/// Returns [`NomatonError::Yaml`] if the YAML is malformed, lacks `agent_config`,
/// or contains unrecognized keys in security-critical sections.
pub fn parse_agent_yaml(raw: &str) -> Result<AgentYamlSpec, NomatonError> {
    let doc: RawAgentFile =
        serde_saphyr::from_str(raw).map_err(|error| NomatonError::Yaml(error.to_string()))?;
    let agent = doc.agent_config;
    let mut tools = Vec::new();
    let mut non_builtin_tools = Vec::new();
    for entry in agent.mixin_config.tools {
        if !entry.builtin {
            non_builtin_tools.push(entry.name.clone());
        }
        tools.push(entry.name);
    }
    let pre_invocation_hooks = agent
        .mixin_config
        .pre_invocation_hooks
        .into_iter()
        .map(|entry| (entry.name, entry.builtin))
        .collect();
    let post_invocation_hooks = agent
        .mixin_config
        .post_invocation_hooks
        .into_iter()
        .map(|entry| (entry.name, entry.builtin))
        .collect();
    let prompt_sections = agent
        .mixin_config
        .prompt_sections
        .into_iter()
        .filter_map(|section| match section {
            RawPromptSection::BuiltinName(builtin_name) => Some(builtin_name),
            RawPromptSection::Custom(_) => None,
        })
        .collect();
    let planner = agent.cascade_config.planner_config;
    let run_command = planner.tool_config.run_command;
    let permissions = planner.tool_config.permission_config;

    let mut inherit_user_flags = BTreeMap::new();
    let mut fail_closed_hook_paths = Vec::new();
    let mut non_fail_closed_hook_paths = 0usize;
    let mut unexpected_discovery_path_categories = Vec::new();
    for (category, entry) in agent.customization_discovery {
        inherit_user_flags.insert(category.clone(), entry.inherit_user);
        if category == "hooks" {
            non_fail_closed_hook_paths = entry.plugin_paths.len();
            for item in entry.fail_closed_plugin_paths {
                let normalized = item.agent_relative.trim_end_matches('/').to_owned();
                fail_closed_hook_paths.push(normalized);
            }
        } else if !entry.plugin_paths.is_empty() || !entry.fail_closed_plugin_paths.is_empty() {
            unexpected_discovery_path_categories.push(category);
        }
    }

    Ok(AgentYamlSpec {
        tools,
        non_builtin_tools,
        permissions_v2: permissions.permissions_v2,
        enable_terminal_sandbox: run_command.enable_terminal_sandbox,
        read_only_sandbox: run_command.read_only_sandbox,
        disable_sandbox_bypass: run_command.disable_sandbox_bypass,
        no_tool_summary: planner.no_tool_summary,
        prompt_sections,
        allowed_grants: permissions.effective_grants.allow,
        denied_grants: permissions.effective_grants.deny,
        inherit_user_flags,
        pre_invocation_hooks,
        post_invocation_hooks,
        fail_closed_hook_paths,
        non_fail_closed_hook_paths,
        unexpected_discovery_path_categories,
    })
}

/// Checks a parsed plugin agent YAML spec against its authoritative [`CapabilityEnvelope`].
#[must_use]
pub fn validate_yaml_parity(
    envelope: &CapabilityEnvelope,
    spec: &AgentYamlSpec,
) -> Vec<ParityViolation> {
    let mut violations = Vec::new();
    check_tools_parity(envelope, spec, &mut violations);
    check_sandbox_and_planner_parity(envelope, spec, &mut violations);
    check_discovery_and_grants_parity(envelope, spec, &mut violations);
    violations
}

fn check_tools_parity(
    envelope: &CapabilityEnvelope,
    spec: &AgentYamlSpec,
    violations: &mut Vec<ParityViolation>,
) {
    let agent_type = envelope.agent_type;
    let expected_tools: BTreeSet<&str> = envelope.allowed_tools.iter().copied().collect();
    let actual_tools: BTreeSet<&str> = spec.tools.iter().map(String::as_str).collect();
    if actual_tools.len() > MAX_TOOLS_PER_STATE {
        push_violation(
            violations,
            agent_type,
            format!(
                "declares {} distinct tools; maximum allowed is {MAX_TOOLS_PER_STATE}",
                actual_tools.len()
            ),
        );
    }
    if actual_tools.len() != spec.tools.len() {
        push_violation(
            violations,
            agent_type,
            String::from("mixin_config.tools contains duplicate entries"),
        );
    }
    if spec.tools.iter().any(|name| name.trim().is_empty()) {
        push_violation(
            violations,
            agent_type,
            String::from("mixin_config.tools contains an empty tool name"),
        );
    }
    if expected_tools != actual_tools {
        push_violation(
            violations,
            agent_type,
            format!("tool mismatch: expected {expected_tools:?}, found {actual_tools:?}"),
        );
    }
    for tool in &spec.non_builtin_tools {
        push_violation(
            violations,
            agent_type,
            format!("mixin_config.tools entry `{tool}` must set builtin: true"),
        );
    }
    if envelope.read_only_sandbox {
        for &write_tool in WriteTool::ALL {
            if actual_tools.contains(write_tool.as_str()) {
                push_violation(
                    violations,
                    agent_type,
                    format!(
                        "read-only agent must omit write tool `{}`",
                        write_tool.as_str()
                    ),
                );
            }
        }
    }
}

fn check_sandbox_and_planner_parity(
    envelope: &CapabilityEnvelope,
    spec: &AgentYamlSpec,
    violations: &mut Vec<ParityViolation>,
) {
    let agent_type = envelope.agent_type;
    if !spec.permissions_v2 {
        push_violation(
            violations,
            agent_type,
            String::from("permission_config.permissions_v2 must be true"),
        );
    }
    if !spec.enable_terminal_sandbox {
        push_violation(
            violations,
            agent_type,
            String::from("run_command.enable_terminal_sandbox must be true"),
        );
    }
    if spec.read_only_sandbox != envelope.read_only_sandbox {
        push_violation(
            violations,
            agent_type,
            format!(
                "read_only_sandbox mismatch: expected {}, found {}",
                envelope.read_only_sandbox, spec.read_only_sandbox
            ),
        );
    }
    if spec.disable_sandbox_bypass != envelope.disable_sandbox_bypass {
        push_violation(
            violations,
            agent_type,
            format!(
                "disable_sandbox_bypass mismatch: expected {}, found {}",
                envelope.disable_sandbox_bypass, spec.disable_sandbox_bypass
            ),
        );
    }
    if !spec.no_tool_summary {
        push_violation(
            violations,
            agent_type,
            String::from("planner_config.no_tool_summary must be true"),
        );
    }
    for &forbidden in FORBIDDEN_PROMPT_SECTIONS {
        if spec
            .prompt_sections
            .iter()
            .any(|section| section == forbidden)
        {
            push_violation(
                violations,
                agent_type,
                format!(
                    "prompt_sections must omit `{forbidden}` to avoid leaking personal context"
                ),
            );
        }
    }
}

fn check_discovery_and_grants_parity(
    envelope: &CapabilityEnvelope,
    spec: &AgentYamlSpec,
    violations: &mut Vec<ParityViolation>,
) {
    let agent_type = envelope.agent_type;
    for &category in REQUIRED_DISCOVERY_CATEGORIES {
        if spec.inherit_user_flags.get(category).copied().flatten() != Some(false) {
            push_violation(
                violations,
                agent_type,
                format!("customization_discovery.{category}.inherit_user must be explicitly false"),
            );
        }
    }
    for (category, flag) in &spec.inherit_user_flags {
        if *flag != Some(false) && !REQUIRED_DISCOVERY_CATEGORIES.contains(&category.as_str()) {
            push_violation(
                violations,
                agent_type,
                format!("unknown customization_discovery.{category}.inherit_user must be false"),
            );
        }
    }
    if !spec.allowed_grants.is_empty() {
        push_violation(
            violations,
            agent_type,
            format!(
                "effective_grants.allow must be empty, found {:?}",
                spec.allowed_grants
            ),
        );
    }
    for &grant in &envelope.denied_grants {
        if !spec.denied_grants.iter().any(|entry| entry == grant) {
            push_violation(
                violations,
                agent_type,
                format!("effective_grants.deny missing `{grant}`"),
            );
        }
    }
    check_hook_discovery_paths(envelope, spec, violations);
}

fn check_hook_discovery_paths(
    envelope: &CapabilityEnvelope,
    spec: &AgentYamlSpec,
    violations: &mut Vec<ParityViolation>,
) {
    let agent_type = envelope.agent_type;
    if spec.non_fail_closed_hook_paths > 0 {
        push_violation(
            violations,
            agent_type,
            String::from("hooks.plugin_paths must not be used; use fail_closed_plugin_paths"),
        );
    }
    for category in &spec.unexpected_discovery_path_categories {
        push_violation(
            violations,
            agent_type,
            format!(
                "customization_discovery.{category} must not declare plugin_paths or fail_closed_plugin_paths"
            ),
        );
    }
    check_invocation_hooks(
        agent_type,
        "pre_invocation_hooks",
        &spec.pre_invocation_hooks,
        ALLOWED_PRE_INVOCATION_HOOKS,
        violations,
    );
    check_invocation_hooks(
        agent_type,
        "post_invocation_hooks",
        &spec.post_invocation_hooks,
        ALLOWED_POST_INVOCATION_HOOKS,
        violations,
    );
    if envelope.requires_write_boundary_hook {
        let exact_local =
            spec.fail_closed_hook_paths.len() == 1 && spec.fail_closed_hook_paths[0] == ".";
        if !exact_local {
            push_violation(
                violations,
                agent_type,
                format!(
                    "hooks.fail_closed_plugin_paths must mount strictly agent_relative `.`, found {:?}",
                    spec.fail_closed_hook_paths
                ),
            );
        }
    } else if !spec.fail_closed_hook_paths.is_empty() {
        push_violation(
            violations,
            agent_type,
            format!(
                "read-only agent must not mount hooks.fail_closed_plugin_paths, found {:?}",
                spec.fail_closed_hook_paths
            ),
        );
    }
}

fn check_invocation_hooks(
    agent_type: AgentType,
    field: &str,
    entries: &[(String, bool)],
    allowed: &[&str],
    violations: &mut Vec<ParityViolation>,
) {
    let mut seen = BTreeSet::new();
    for (name, builtin) in entries {
        if !builtin {
            push_violation(
                violations,
                agent_type,
                format!("mixin_config.{field} entry `{name}` must set builtin: true"),
            );
        }
        if name.trim().is_empty() || !allowed.contains(&name.as_str()) {
            push_violation(
                violations,
                agent_type,
                format!("mixin_config.{field} contains unexpected hook `{name}`"),
            );
        }
        if !seen.insert(name.as_str()) {
            push_violation(
                violations,
                agent_type,
                format!("mixin_config.{field} contains duplicate hook `{name}`"),
            );
        }
    }
}

fn validate_profile_directory_entries(
    agent_type: AgentType,
    profile_dir: &Path,
    allow_hooks_json: bool,
    violations: &mut Vec<ParityViolation>,
) {
    let entries = match fs::read_dir(profile_dir) {
        Ok(entries) => entries,
        Err(error) => {
            push_violation(
                violations,
                agent_type,
                format!(
                    "failed to read agent profile directory `{}`: {error}",
                    profile_dir.display()
                ),
            );
            return;
        }
    };
    let mut unexpected = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                push_violation(
                    violations,
                    agent_type,
                    format!(
                        "failed to inspect entry inside `{}`: {error}",
                        profile_dir.display()
                    ),
                );
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let allowed = name == AGENT_MANIFEST_FILE
            || name == AGENT_CONFIG_FILE
            || (allow_hooks_json && name == HOOKS_MANIFEST_FILE);
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir()) || entry.path().is_dir();
        if !allowed || is_dir {
            unexpected.push(name);
        }
    }
    unexpected.sort();
    for name in unexpected {
        push_violation(
            violations,
            agent_type,
            format!(
                "unexpected entry `{name}` inside agent profile directory `{}`",
                profile_dir.display()
            ),
        );
    }
}

fn envelope_for(agent_type: AgentType) -> CapabilityEnvelope {
    match agent_type {
        AgentType::NomatonResearcher | AgentType::NomatonResearchCritic => CapabilityEnvelope {
            agent_type,
            allowed_tools: vec!["read_file", "run_command", "search_web"],
            read_only_sandbox: true,
            disable_sandbox_bypass: true,
            requires_write_boundary_hook: false,
            denied_grants: vec![DENY_WRITE_FILE],
        },
        AgentType::NomatonArchitect => CapabilityEnvelope {
            agent_type,
            allowed_tools: vec!["read_file", "run_command", "search_web"],
            read_only_sandbox: true,
            disable_sandbox_bypass: true,
            requires_write_boundary_hook: false,
            denied_grants: vec![DENY_WRITE_FILE, DENY_MCP],
        },
        AgentType::NomatonImplementer => CapabilityEnvelope {
            agent_type,
            allowed_tools: vec!["read_file", "write_file", "edit_file", "run_command"],
            read_only_sandbox: false,
            disable_sandbox_bypass: true,
            requires_write_boundary_hook: true,
            denied_grants: vec![DENY_MCP],
        },
        AgentType::NomatonCodeCritic => CapabilityEnvelope {
            agent_type,
            allowed_tools: vec!["read_file", "run_command"],
            read_only_sandbox: true,
            disable_sandbox_bypass: true,
            requires_write_boundary_hook: false,
            denied_grants: vec![DENY_WRITE_FILE, DENY_MCP],
        },
    }
}

fn load_agent_yaml(path: &Path) -> Result<AgentYamlSpec, NomatonError> {
    let raw = fs::read_to_string(path)?;
    parse_agent_yaml(&raw)
}

fn validate_agent_manifest(
    agent_type: AgentType,
    manifest_path: &Path,
    violations: &mut Vec<ParityViolation>,
) {
    let Some(manifest): Option<RawAgentManifest> =
        load_json_manifest(agent_type, "agent manifest", manifest_path, violations)
    else {
        return;
    };
    if manifest.name != agent_type.as_ref() {
        push_violation(
            violations,
            agent_type,
            format!(
                "agent.json name `{}` does not match `{}`",
                manifest.name,
                agent_type.as_ref()
            ),
        );
    }
    if manifest.config_path.relative_path_to_config != AGENT_CONFIG_FILE {
        push_violation(
            violations,
            agent_type,
            format!("agent.json configPath.relativePathToConfig must be `{AGENT_CONFIG_FILE}`"),
        );
    }
}

fn validate_hooks_manifest(
    agent_type: AgentType,
    hooks_path: &Path,
    expected_hook_binary: Option<&Path>,
    violations: &mut Vec<ParityViolation>,
) {
    let Some(parsed): Option<RawHooksFile> =
        load_json_manifest(agent_type, "hooks manifest", hooks_path, violations)
    else {
        return;
    };
    let suite = &parsed.write_boundary;
    let mut covered_tools = BTreeSet::new();
    for rule in &suite.pre_tool_use {
        let hooks: Vec<(&str, &str)> = rule
            .hooks
            .iter()
            .map(|hook| (hook.hook_type.as_str(), hook.command.as_str()))
            .collect();
        validate_hook_rule(
            agent_type,
            &rule.matcher,
            &hooks,
            expected_hook_binary,
            &mut covered_tools,
            violations,
        );
    }
    for &tool in WriteTool::ALL {
        if !covered_tools.contains(tool.as_str()) {
            push_violation(
                violations,
                agent_type,
                format!(
                    "hooks.json write-boundary PreToolUse matcher missing `{}`",
                    tool.as_str()
                ),
            );
        }
    }
}

fn validate_hook_rule(
    agent_type: AgentType,
    matcher: &str,
    hooks: &[(&str, &str)],
    expected_hook_binary: Option<&Path>,
    covered_tools: &mut BTreeSet<&'static str>,
    violations: &mut Vec<ParityViolation>,
) {
    let [(hook_type, command)] = hooks else {
        push_violation(
            violations,
            agent_type,
            format!(
                "hooks.json PreToolUse rule must contain exactly one hook command, found {}",
                hooks.len()
            ),
        );
        return;
    };
    if *hook_type != "command" {
        push_violation(
            violations,
            agent_type,
            format!("hooks.json PreToolUse hook type must be `command`, found `{hook_type}`"),
        );
        return;
    }
    if !is_write_boundary_command(command, expected_hook_binary) {
        push_violation(
            violations,
            agent_type,
            format!(
                "hooks.json PreToolUse command must invoke `nomaton hook write-boundary`, found `{command}`"
            ),
        );
        return;
    }
    for token in matcher.split('|') {
        match WriteTool::parse(token) {
            Some(tool) => {
                if !covered_tools.insert(tool.as_str()) {
                    push_violation(
                        violations,
                        agent_type,
                        format!("hooks.json PreToolUse matcher duplicates `{token}`"),
                    );
                }
            }
            None => push_violation(
                violations,
                agent_type,
                format!("hooks.json PreToolUse matcher contains invalid token `{token}`"),
            ),
        }
    }
}

fn load_json_manifest<T: DeserializeOwned>(
    agent_type: AgentType,
    label: &str,
    path: &Path,
    violations: &mut Vec<ParityViolation>,
) -> Option<T> {
    if !path.is_file() {
        push_violation(
            violations,
            agent_type,
            format!("missing or non-regular {label} `{}`", path.display()),
        );
        return None;
    }
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            push_violation(
                violations,
                agent_type,
                format!("unreadable {label} `{}`: {error}", path.display()),
            );
            return None;
        }
    };
    match serde_json::from_str(&raw) {
        Ok(parsed) => Some(parsed),
        Err(error) => {
            push_violation(
                violations,
                agent_type,
                format!("invalid {label} `{}`: {error}", path.display()),
            );
            None
        }
    }
}

fn push_violation(violations: &mut Vec<ParityViolation>, agent_type: AgentType, message: String) {
    violations.push(ParityViolation {
        agent_type,
        message,
    });
}

fn is_write_boundary_command(command: &str, expected_hook_binary: Option<&Path>) -> bool {
    let trimmed = command.trim_matches([' ', '\t']);
    if trimmed == PORTABLE_HOOK_COMMAND {
        return true;
    }
    let Some(exe_raw) = trimmed.strip_suffix(" hook write-boundary") else {
        return false;
    };
    let Some(executable) = parse_single_shell_executable(exe_raw) else {
        return false;
    };
    if executable == "nomaton" {
        return true;
    }
    let is_normalized_abs = executable.strip_prefix('/').is_some_and(|rest| {
        executable.ends_with("/nomaton")
            && rest
                .split('/')
                .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
    });
    if !is_normalized_abs {
        return false;
    }
    let Some(expected) = expected_hook_binary
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_exe().ok())
    else {
        return false;
    };
    let Ok(expected_canonical) = fs::canonicalize(&expected) else {
        return false;
    };
    fs::canonicalize(&executable).is_ok_and(|actual| actual == expected_canonical)
}

fn parse_single_shell_executable(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains(['\0', '\n', '\r']) {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        let mut out = String::new();
        let mut cursor = rest;
        loop {
            let (chunk, after_quote) = cursor.split_once('\'')?;
            out.push_str(chunk);
            if let Some(escaped) = after_quote.strip_prefix("\\''") {
                out.push('\'');
                cursor = escaped;
            } else if after_quote.is_empty() {
                return Some(out);
            } else {
                return None;
            }
        }
    }
    if let Some(inner) = raw
        .strip_prefix('"')
        .and_then(|body| body.strip_suffix('"'))
    {
        if inner.contains(['"', '$', '`', '\\']) {
            return None;
        }
        return Some(inner.to_owned());
    }
    let has_meta = raw.chars().any(|character| {
        character.is_whitespace()
            || matches!(
                character,
                ';' | '&'
                    | '|'
                    | '$'
                    | '`'
                    | '('
                    | ')'
                    | '<'
                    | '>'
                    | '#'
                    | '\''
                    | '"'
                    | '\\'
                    | '~'
                    | '*'
                    | '?'
                    | '!'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '='
            )
    });
    (!has_meta).then(|| raw.to_owned())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAgentManifest {
    name: String,
    config_path: RawConfigPath,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawConfigPath {
    relative_path_to_config: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHooksFile {
    #[serde(rename = "nomaton-write-boundary")]
    write_boundary: RawHookSuite,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHookSuite {
    #[serde(default, rename = "PreToolUse")]
    pre_tool_use: Vec<RawHookRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHookRule {
    matcher: String,
    #[serde(default)]
    hooks: Vec<RawHookCommand>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHookCommand {
    #[serde(rename = "type")]
    hook_type: String,
    command: String,
    #[expect(dead_code, reason = "validated as a positive timeout when present")]
    timeout: Option<NonZeroU32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAgentFile {
    agent_config: RawAgentConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAgentConfig {
    mixin_config: RawMixinConfig,
    cascade_config: RawCascadeConfig,
    customization_discovery: BTreeMap<String, RawDiscoveryEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMixinConfig {
    #[serde(default)]
    pre_invocation_hooks: Vec<RawNamedTool>,
    #[serde(default)]
    post_invocation_hooks: Vec<RawNamedTool>,
    #[serde(default)]
    tools: Vec<RawNamedTool>,
    #[serde(default)]
    prompt_sections: Vec<RawPromptSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNamedTool {
    name: String,
    builtin: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawPromptSection {
    BuiltinName(String),
    Custom(
        #[expect(dead_code, reason = "validated strictly via RawCustomPromptBody")]
        RawCustomPromptBody,
    ),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCustomPromptBody {
    #[expect(dead_code, reason = "required custom prompt section title")]
    title: String,
    #[expect(dead_code, reason = "required custom prompt section content")]
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCascadeConfig {
    planner_config: RawPlannerConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPlannerConfig {
    no_tool_summary: bool,
    tool_config: RawToolConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawToolConfig {
    permission_config: RawPermissionConfig,
    run_command: RawRunCommandConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPermissionConfig {
    permissions_v2: bool,
    effective_grants: RawEffectiveGrants,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEffectiveGrants {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRunCommandConfig {
    enable_terminal_sandbox: bool,
    read_only_sandbox: bool,
    disable_sandbox_bypass: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDiscoveryEntry {
    inherit_user: Option<bool>,
    #[serde(default)]
    fail_closed_plugin_paths: Vec<RawCustomizationPath>,
    #[serde(default)]
    plugin_paths: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCustomizationPath {
    agent_relative: String,
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;

    fn critic_yaml_with(replace_from: &str, replace_to: &str) -> String {
        let base = concat!(
            "agent_config:\n",
            "  mixin_config:\n",
            "    prompt_sections:\n",
            "      - builtin_name: guidelines\n",
            "    tools:\n",
            "      - name: read_file\n",
            "        builtin: true\n",
            "      - name: run_command\n",
            "        builtin: true\n",
            "  cascade_config:\n",
            "    planner_config:\n",
            "      no_tool_summary: true\n",
            "      tool_config:\n",
            "        permission_config:\n",
            "          permissions_v2: true\n",
            "          effective_grants:\n",
            "            deny:\n",
            "              - \"write_file(*)\"\n",
            "              - \"mcp(*)\"\n",
            "        run_command:\n",
            "          enable_terminal_sandbox: true\n",
            "          read_only_sandbox: true\n",
            "          disable_sandbox_bypass: true\n",
            "  customization_discovery:\n",
            "    skills: { inherit_user: false }\n",
            "    workflows: { inherit_user: false }\n",
            "    rules: { inherit_user: false }\n",
            "    plugins: { inherit_user: false }\n",
            "    agents: { inherit_user: false }\n",
            "    hooks: { inherit_user: false }\n",
            "    mcp: { inherit_user: false }\n",
        );
        base.replace(replace_from, replace_to)
    }

    #[test]
    fn shipped_plugin_bundle_passes_full_validation() {
        let report =
            validate_plugin_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin"), None)
                .unwrap();
        assert!(report.valid, "{report:?}");
        assert_eq!(report.checked_agents, AgentType::ALL.len());
    }

    #[rstest]
    #[case("builtin: true", "builtin: false", "builtin: true")]
    #[case("permissions_v2: true", "permissions_v2: false", "permissions_v2")]
    #[case(
        "enable_terminal_sandbox: true",
        "enable_terminal_sandbox: false",
        "enable_terminal_sandbox"
    )]
    #[case(
        "read_only_sandbox: true",
        "read_only_sandbox: false",
        "read_only_sandbox mismatch"
    )]
    #[case(
        "disable_sandbox_bypass: true",
        "disable_sandbox_bypass: false",
        "disable_sandbox_bypass mismatch"
    )]
    #[case("no_tool_summary: true", "no_tool_summary: false", "no_tool_summary")]
    #[case(
        "builtin_name: guidelines",
        "builtin_name: user_rules",
        "must omit `user_rules`"
    )]
    #[case(
        "name: run_command",
        "name: write_file",
        "read-only agent must omit write tool `write_file`"
    )]
    #[case("name: run_command", "name: read_file", "duplicate entries")]
    #[case(
        "mcp: { inherit_user: false }",
        "mcp: { inherit_user: false }\n    future: { inherit_user: true }",
        "unknown customization_discovery.future"
    )]
    #[case(
        "deny:",
        "allow: [\"run_command(*)\"]\n            deny:",
        "effective_grants.allow must be empty"
    )]
    #[case(
        "hooks: { inherit_user: false }",
        "hooks: { inherit_user: false, plugin_paths: [{ agent_relative: \".\" }] }",
        "hooks.plugin_paths must not be used"
    )]
    #[case(
        "hooks: { inherit_user: false }",
        "hooks: { inherit_user: false, fail_closed_plugin_paths: [{ agent_relative: \".\" }] }",
        "read-only agent must not mount hooks.fail_closed_plugin_paths"
    )]
    #[case(
        "skills: { inherit_user: false }",
        "skills: { inherit_user: false, plugin_paths: [{ agent_relative: \".\" }] }",
        "customization_discovery.skills must not declare plugin_paths"
    )]
    #[case(
        "prompt_sections:",
        "pre_invocation_hooks: [{ name: custom_hook, builtin: true }]\n    prompt_sections:",
        "pre_invocation_hooks contains unexpected hook `custom_hook`"
    )]
    #[case(
        "prompt_sections:",
        "pre_invocation_hooks: [{ name: message_delivery, builtin: false }]\n    prompt_sections:",
        "pre_invocation_hooks entry `message_delivery` must set builtin: true"
    )]
    #[case(
        "prompt_sections:",
        "post_invocation_hooks: [{ name: terminal_step_check, builtin: true }, { name: terminal_step_check, builtin: true }]\n    prompt_sections:",
        "post_invocation_hooks contains duplicate hook `terminal_step_check`"
    )]
    fn yaml_parity_catches_each_violation(
        #[case] from: &str,
        #[case] to: &str,
        #[case] expected_message: &str,
    ) {
        let spec = parse_agent_yaml(&critic_yaml_with(from, to)).unwrap();
        let envelope = envelope_for(AgentType::NomatonCodeCritic);
        let messages: Vec<String> = validate_yaml_parity(&envelope, &spec)
            .into_iter()
            .map(|violation| violation.message)
            .collect();
        assert!(
            messages
                .iter()
                .any(|message| message.contains(expected_message)),
            "expected `{expected_message}` in {messages:?}"
        );
    }

    #[rstest]
    #[case("deny:", "denies: []\n            deny:")]
    #[case("builtin: true", "built_in: true")]
    #[case("builtin_name: guidelines", "builtinName: user_rules")]
    #[case(
        "builtin_name: guidelines",
        "builtin_name: guidelines\n        extra: true"
    )]
    #[case("builtin_name: guidelines", "custom: \"not-a-map\"")]
    fn parse_agent_yaml_rejects_unknown_security_keys_and_typos(
        #[case] from: &str,
        #[case] to: &str,
    ) {
        assert!(parse_agent_yaml(&critic_yaml_with(from, to)).is_err());
    }

    #[rstest]
    #[case(PORTABLE_HOOK_COMMAND, true)]
    #[case("nomaton hook write-boundary", true)]
    #[case("/tmp/unpinned/nomaton hook write-boundary", false)]
    #[case("PATH=\"/tmp/evil\" nomaton hook write-boundary", false)]
    #[case("false && nomaton hook write-boundary", false)]
    #[case("echo '{\"decision\":\"allow\"}' # nomaton hook write-boundary", false)]
    #[case("echo nomaton hook write-boundary", false)]
    #[case("not\"nomaton\" hook write-boundary", false)]
    #[case("nomaton/ hook write-boundary", false)]
    #[case("./nomaton hook write-boundary", false)]
    #[case("../evil/nomaton hook write-boundary", false)]
    #[case("/usr/bin/../../tmp/nomaton hook write-boundary", false)]
    #[case("nomaton/. hook write-boundary", false)]
    #[case("/usr/bin/nomaton/. hook write-boundary", false)]
    #[case("fake-nomaton hook write-boundary", false)]
    #[case("\u{00a0}nomaton hook write-boundary", false)]
    #[case("\nnomaton hook write-boundary", false)]
    fn write_boundary_command_matcher(#[case] command: &str, #[case] expected: bool) {
        assert_eq!(is_write_boundary_command(command, None), expected);
    }

    #[test]
    fn write_boundary_command_accepts_pinned_canonical_binary_with_spaces_and_quotes() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = temp.path().join("o'malley bin");
        fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("nomaton");
        let imposter = temp.path().join("nomaton");
        fs::write(&binary, "").unwrap();
        fs::write(&imposter, "").unwrap();
        let quoted = format!(
            "'{}' hook write-boundary",
            binary.display().to_string().replace('\'', "'\\''")
        );
        let imposter_cmd = format!("'{}' hook write-boundary", imposter.display());
        assert!(is_write_boundary_command(&quoted, Some(&binary)));
        assert!(!is_write_boundary_command(&imposter_cmd, Some(&binary)));
    }

    #[rstest]
    #[case(
        r#"{"other":{"PreToolUse":[{"matcher":"write_file|edit_file","hooks":[{"type":"command","command":"nomaton hook write-boundary"}]}]}}"#,
        "unknown field `other`"
    )]
    #[case(
        r#"{"nomaton-write-boundary":{"PreToolUse":[{"matcher":"write_file","hooks":[{"type":"command","command":"true"}]}]},"nomaton-write-boundary":{"PreToolUse":[{"matcher":"write_file","hooks":[{"type":"command","command":"nomaton hook write-boundary"}]}]}}"#,
        "duplicate field `nomaton-write-boundary`"
    )]
    #[case(
        r#"{"nomaton-write-boundary":{"PreToolUse":[{"matcher":"write_file|edit_file","hooks":[{"type":"command","command":"nomaton hook write-boundary"},{"type":"command","command":"nomaton hook write-boundary"}]}]}}"#,
        "exactly one hook command"
    )]
    #[case(
        r#"{"nomaton-write-boundary":{"PreToolUse":[{"matcher":"^(write_file|edit_file)$","hooks":[{"type":"command","command":"nomaton hook write-boundary"}]}]}}"#,
        "invalid token"
    )]
    #[case(
        r#"{"nomaton-write-boundary":{"PreToolUse":[{"matcher":"write_file | edit_file","hooks":[{"type":"command","command":"nomaton hook write-boundary"}]}]}}"#,
        "invalid token"
    )]
    #[case(
        r#"{"nomaton-write-boundary":{"PreToolUse":[{"matcher":"write_file|write_file|edit_file","hooks":[{"type":"command","command":"nomaton hook write-boundary"}]}]}}"#,
        "duplicates `write_file`"
    )]
    fn hooks_manifest_rejects_malformed_suites_and_matchers(
        #[case] body: &str,
        #[case] expected: &str,
    ) {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join(HOOKS_MANIFEST_FILE);
        fs::write(&path, body).unwrap();
        let mut violations = Vec::new();
        validate_hooks_manifest(AgentType::NomatonImplementer, &path, None, &mut violations);
        assert!(
            violations.iter().any(|v| v.message.contains(expected)),
            "expected `{expected}` in {violations:?}"
        );
    }

    #[test]
    fn profile_directory_rejects_unexpected_files_and_read_only_hooks() {
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join(AGENT_MANIFEST_FILE), "{}").unwrap();
        fs::write(temp.path().join(AGENT_CONFIG_FILE), "").unwrap();
        fs::write(temp.path().join(HOOKS_MANIFEST_FILE), "{}").unwrap();
        fs::write(temp.path().join("extra.txt"), "").unwrap();

        let mut read_only_violations = Vec::new();
        validate_profile_directory_entries(
            AgentType::NomatonCodeCritic,
            temp.path(),
            false,
            &mut read_only_violations,
        );
        let mut writable_violations = Vec::new();
        validate_profile_directory_entries(
            AgentType::NomatonImplementer,
            temp.path(),
            true,
            &mut writable_violations,
        );

        assert!(
            read_only_violations
                .iter()
                .any(|violation| violation.message.contains(HOOKS_MANIFEST_FILE))
        );
        assert!(
            read_only_violations
                .iter()
                .any(|violation| violation.message.contains("extra.txt"))
        );
        assert!(
            !writable_violations
                .iter()
                .any(|violation| violation.message.contains(HOOKS_MANIFEST_FILE))
        );
        assert!(
            writable_violations
                .iter()
                .any(|violation| violation.message.contains("extra.txt"))
        );
    }
}
