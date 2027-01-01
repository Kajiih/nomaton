//! Compiled fail-closed `PreToolUse` write-boundary hook.
//!
//! Always emits an explicit `{"decision":"allow"}` or
//! `{"decision":"deny","reason":"..."}` JSON object on stdout and exits `0` so
//! `fail_closed_plugin_paths` runners receive a clear decision rather than a
//! silent exit failure.

omnicoach_arch::architecture_component!(Hooks);

use std::fs;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Single source of truth for host file-mutation tools intercepted by this hook
/// and excluded from read-only Tier-0 agent profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteTool {
    /// `write_file` (`Path`).
    WriteFile,
    /// `edit_file` (`Path`).
    EditFile,
    /// `write_to_file` (`TargetFile`).
    WriteToFile,
    /// `replace_file_content` (`TargetFile`).
    ReplaceFileContent,
    /// `multi_replace_file_content` (`TargetFile`).
    MultiReplaceFileContent,
}

impl WriteTool {
    /// Every recognized file-mutation tool name.
    pub const ALL: &'static [Self] = &[
        Self::WriteFile,
        Self::EditFile,
        Self::WriteToFile,
        Self::ReplaceFileContent,
        Self::MultiReplaceFileContent,
    ];

    /// Parses a host tool name into a [`WriteTool`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "write_file" => Some(Self::WriteFile),
            "edit_file" => Some(Self::EditFile),
            "write_to_file" => Some(Self::WriteToFile),
            "replace_file_content" => Some(Self::ReplaceFileContent),
            "multi_replace_file_content" => Some(Self::MultiReplaceFileContent),
            _ => None,
        }
    }

    /// Returns the wire tool name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WriteFile => "write_file",
            Self::EditFile => "edit_file",
            Self::WriteToFile => "write_to_file",
            Self::ReplaceFileContent => "replace_file_content",
            Self::MultiReplaceFileContent => "multi_replace_file_content",
        }
    }

    /// Returns the JSON argument key carrying the destination file path.
    #[must_use]
    pub const fn arg_key(self) -> &'static str {
        match self {
            Self::WriteFile | Self::EditFile => "Path",
            Self::WriteToFile | Self::ReplaceFileContent | Self::MultiReplaceFileContent => {
                "TargetFile"
            }
        }
    }
}

/// Host `PreToolUse` hook payload received on stdin (camelCase protojson).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreToolUseInput {
    /// Active workspace roots configured for the agent conversation.
    #[serde(default)]
    pub workspace_paths: Vec<String>,
    /// Agent working directory used to resolve relative paths when supplied.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Conversation artifact directory (typically `<AppDataDir>/brain/<conv-id>`).
    #[serde(default)]
    pub artifact_directory_path: Option<String>,
    /// Tool invocation being evaluated.
    pub tool_call: ToolCall,
}

/// Tool call metadata nested inside [`PreToolUseInput`].
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    /// Tool name (for example, `write_file` or `edit_file`).
    pub name: String,
    /// Raw JSON arguments object passed to the tool.
    #[serde(default)]
    pub args: Value,
}

/// Explicit `PreToolUse` hook decision written to stdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum HookDecision {
    /// Permit the tool call to execute.
    Allow,
    /// Block the tool call with a human- and model-readable explanation.
    Deny {
        /// Explanation shown to the model when the call is blocked.
        reason: String,
    },
}

impl HookDecision {
    fn deny(reason: impl Into<String>) -> Self {
        Self::Deny {
            reason: reason.into(),
        }
    }
}

/// Host environment configuration for the write-boundary hook.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookConfig {
    /// Additional protected `<AppDataDir>/brain` roots denied even if nested under a workspace.
    pub brain_roots: Vec<PathBuf>,
}

impl HookConfig {
    /// Discovers additional protected directories from host-neutral environment variables.
    ///
    /// Reads `NOMATON_APP_DATA_DIR` (protecting `<dir>/brain`) and
    /// `NOMATON_PROTECTED_DIRS` (platform path-list via [`std::env::split_paths`]).
    /// Empty variables are skipped; non-empty relative values return `Err` so the
    /// hook fails closed instead of resolving against an ambient working directory.
    ///
    /// # Errors
    /// Returns a diagnostic string when a configured path is relative or contains NUL.
    pub fn from_env() -> Result<Self, String> {
        Self::from_env_values(
            std::env::var_os("NOMATON_APP_DATA_DIR"),
            std::env::var_os("NOMATON_PROTECTED_DIRS"),
        )
    }

    fn from_env_values(
        app_data_dir: Option<std::ffi::OsString>,
        protected_dirs: Option<std::ffi::OsString>,
    ) -> Result<Self, String> {
        let mut brain_roots = Vec::new();
        if let Some(dir) = parse_optional_abs_env("NOMATON_APP_DATA_DIR", app_data_dir)? {
            brain_roots.push(dir.join("brain"));
        }
        if let Some(raw_protected) = protected_dirs
            && !raw_protected.is_empty()
        {
            for entry in std::env::split_paths(&raw_protected) {
                if entry.as_os_str().is_empty() {
                    continue;
                }
                if entry.as_os_str().as_encoded_bytes().contains(&0) || !entry.is_absolute() {
                    return Err(String::from(
                        "environment variable `NOMATON_PROTECTED_DIRS` entries must be absolute paths without NUL bytes",
                    ));
                }
                brain_roots.push(entry);
            }
        }
        Ok(Self { brain_roots })
    }
}

/// Reads a `PreToolUse` payload from `stdin` and returns the explicit decision.
///
/// Any malformed input produces [`HookDecision::Deny`] rather than returning an
/// error, ensuring fail-closed behavior with an actionable reason.
#[must_use]
pub fn run_write_boundary_stdio(config: Result<&HookConfig, &str>) -> HookDecision {
    let config = match config {
        Ok(valid) => valid,
        Err(reason) => return HookDecision::deny(reason),
    };
    let mut raw = String::new();
    if let Err(error) = io::stdin().read_to_string(&mut raw) {
        return HookDecision::deny(format!("failed to read PreToolUse stdin: {error}"));
    }
    evaluate_write_boundary_json(&raw, &config.brain_roots)
}

/// Parses a JSON `PreToolUse` payload and evaluates the write boundary.
#[must_use]
pub fn evaluate_write_boundary_json(raw: &str, extra_brain_roots: &[PathBuf]) -> HookDecision {
    let input: PreToolUseInput = match serde_json::from_str(raw) {
        Ok(parsed) => parsed,
        Err(error) => return HookDecision::deny(format!("invalid PreToolUse JSON: {error}")),
    };
    evaluate_write_boundary(&input, extra_brain_roots)
}

/// Evaluates whether `input`'s target write path stays strictly inside
/// `workspace_paths` and outside every `<AppDataDir>/brain` root.
#[must_use]
pub fn evaluate_write_boundary(
    input: &PreToolUseInput,
    extra_brain_roots: &[PathBuf],
) -> HookDecision {
    let target_raw = match extract_write_target(&input.tool_call) {
        Ok(path) => path,
        Err(reason) => return HookDecision::deny(reason),
    };
    if target_raw.contains('\0') {
        return HookDecision::deny("write target contains NUL byte");
    }

    let candidate = match resolve_candidate_path(target_raw, input.cwd.as_deref()) {
        Ok(path) => path,
        Err(reason) => return HookDecision::deny(reason),
    };
    let resolved = match canonicalize_with_ancestor(&candidate) {
        Ok(path) => path,
        Err(reason) => return HookDecision::deny(reason),
    };

    let brain_roots =
        match collect_brain_roots(input.artifact_directory_path.as_deref(), extra_brain_roots) {
            Ok(roots) => roots,
            Err(reason) => return HookDecision::deny(reason),
        };
    for brain_root in brain_roots {
        if resolved.starts_with(&brain_root) {
            return HookDecision::deny(format!(
                "write target `{}` lies inside protected brain directory `{}`",
                resolved.display(),
                brain_root.display()
            ));
        }
    }

    let canonical_workspaces = match collect_canonical_workspaces(&input.workspace_paths) {
        Ok(workspaces) => workspaces,
        Err(reason) => return HookDecision::deny(reason),
    };
    if canonical_workspaces
        .iter()
        .any(|workspace| resolved.starts_with(workspace))
    {
        HookDecision::Allow
    } else {
        HookDecision::deny(format!(
            "write target `{}` escapes active workspacePaths",
            resolved.display()
        ))
    }
}

fn parse_optional_abs_env(
    variable: &str,
    raw: Option<std::ffi::OsString>,
) -> Result<Option<PathBuf>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(&raw);
    if path.to_string_lossy().contains('\0') || !path.is_absolute() {
        return Err(format!(
            "environment variable `{variable}` must be an absolute path without NUL bytes"
        ));
    }
    Ok(Some(path))
}

fn extract_write_target(call: &ToolCall) -> Result<&str, String> {
    let Some(tool) = WriteTool::parse(&call.name) else {
        return Err(format!(
            "unexpected tool `{}` routed to write-boundary hook",
            call.name
        ));
    };
    let key = tool.arg_key();
    call.args
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            format!(
                "tool `{}` missing non-empty string `{key}` argument",
                call.name
            )
        })
}

fn resolve_candidate_path(target_raw: &str, cwd: Option<&str>) -> Result<PathBuf, String> {
    let target = Path::new(target_raw);
    if target.is_absolute() {
        return Ok(target.to_path_buf());
    }
    let Some(cwd_raw) = cwd.filter(|value| !value.is_empty()) else {
        return Err(format!(
            "relative write target `{target_raw}` cannot be resolved without non-empty absolute cwd"
        ));
    };
    if cwd_raw.contains('\0') || !Path::new(cwd_raw).is_absolute() {
        return Err(format!("cwd `{cwd_raw}` must be an absolute path"));
    }
    Ok(Path::new(cwd_raw).join(target))
}

fn collect_canonical_workspaces(workspace_paths: &[String]) -> Result<Vec<PathBuf>, String> {
    if workspace_paths.is_empty() {
        return Err(String::from(
            "no workspacePaths configured; refusing file write",
        ));
    }
    let mut canonical = Vec::new();
    for raw in workspace_paths {
        if raw.is_empty() || raw.contains('\0') || !Path::new(raw).is_absolute() {
            continue;
        }
        if let Ok(resolved) = fs::canonicalize(raw)
            && resolved.is_dir()
        {
            canonical.push(resolved);
        }
    }
    if canonical.is_empty() {
        return Err(String::from(
            "no existing canonicalizable absolute workspacePaths directory; refusing file write",
        ));
    }
    Ok(canonical)
}

fn collect_brain_roots(
    artifact_directory_path: Option<&str>,
    extra_brain_roots: &[PathBuf],
) -> Result<Vec<PathBuf>, String> {
    let mut resolved_roots = Vec::new();
    for root in extra_brain_roots {
        if !root.is_absolute() {
            return Err(format!(
                "protected brain root `{}` must be absolute",
                root.display()
            ));
        }
        resolved_roots.push(canonicalize_with_ancestor(root)?);
    }
    if let Some(artifact_dir) = artifact_directory_path.filter(|value| !value.is_empty()) {
        if artifact_dir.contains('\0') || !Path::new(artifact_dir).is_absolute() {
            return Err(format!(
                "artifactDirectoryPath `{artifact_dir}` must be an absolute path"
            ));
        }
        let normalized: PathBuf = Path::new(artifact_dir).components().collect();
        if let Some(lexical_brain) = normalized
            .ancestors()
            .find(|ancestor| ancestor.file_name().and_then(|name| name.to_str()) == Some("brain"))
            .filter(|ancestor| ancestor.parent() != Some(Path::new("/home")))
        {
            resolved_roots.push(canonicalize_with_ancestor(lexical_brain)?);
        }
        resolved_roots.push(canonicalize_with_ancestor(Path::new(artifact_dir))?);
    }
    Ok(resolved_roots)
}

fn canonicalize_with_ancestor(target: &Path) -> Result<PathBuf, String> {
    if target.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(String::from("path contains NUL byte"));
    }
    // Rebuild from `components()` so trailing `/` and `/.` cannot make POSIX
    // `lstat` fail with `ENOTDIR` and skip inspecting a symlink leaf.
    let normalized: PathBuf = target.components().collect();
    let mut current = normalized.as_path();
    let mut suffix = Vec::new();

    loop {
        match fs::symlink_metadata(current) {
            Ok(_) => {
                let mut resolved = fs::canonicalize(current).map_err(|error| {
                    format!(
                        "dangling or unreadable path `{}`: {error}",
                        current.display()
                    )
                })?;
                for part in suffix.into_iter().rev() {
                    resolved.push(part);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect path `{}`: {error}",
                    current.display()
                ));
            }
        }

        let Some(component) = current.components().next_back() else {
            return Err(format!(
                "path `{}` has no existing ancestor",
                target.display()
            ));
        };
        match component {
            Component::Normal(segment) => suffix.push(segment.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "write target `{}` contains `..` in non-existent suffix",
                    target.display()
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "path `{}` root is not accessible",
                    target.display()
                ));
            }
        }
        let Some(parent) = current.parent() else {
            return Err(format!(
                "path `{}` has no existing ancestor",
                target.display()
            ));
        };
        current = parent;
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    fn temp_workspace() -> (TempDir, PathBuf) {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().join("ws");
        fs::create_dir_all(&workspace).unwrap();
        (temp, workspace)
    }

    fn payload(
        tool: WriteTool,
        path: &str,
        cwd: Option<&str>,
        workspaces: &[&Path],
        artifact_dir: Option<&Path>,
    ) -> String {
        let mut body = json!({
            "workspacePaths": workspaces.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "toolCall": {
                "name": tool.as_str(),
                "args": { tool.arg_key(): path }
            }
        });
        if let Some(dir) = cwd {
            body["cwd"] = Value::String(dir.to_owned());
        }
        if let Some(dir) = artifact_dir {
            body["artifactDirectoryPath"] = Value::String(dir.to_string_lossy().into_owned());
        }
        body.to_string()
    }

    #[rstest]
    #[case(WriteTool::WriteFile)]
    #[case(WriteTool::EditFile)]
    #[case(WriteTool::WriteToFile)]
    #[case(WriteTool::ReplaceFileContent)]
    #[case(WriteTool::MultiReplaceFileContent)]
    fn allows_every_recognized_write_tool_inside_workspace(#[case] tool: WriteTool) {
        let (_temp, workspace) = temp_workspace();
        let target = workspace.join("src/new.rs");
        let decision = evaluate_write_boundary_json(
            &payload(tool, target.to_str().unwrap(), None, &[&workspace], None),
            &[],
        );
        assert_eq!(decision, HookDecision::Allow);
    }

    #[rstest]
    #[case("/")]
    #[case("/.")]
    fn denies_trailing_slash_and_dot_on_escaping_file_symlink(#[case] suffix: &str) {
        let (temp, workspace) = temp_workspace();
        let outside = temp.path().join("secret.txt");
        fs::write(&outside, "secret").unwrap();
        let link = workspace.join("escape");
        symlink(&outside, &link).unwrap();
        let target = format!("{}{suffix}", link.display());
        let decision = evaluate_write_boundary_json(
            &payload(WriteTool::WriteFile, &target, None, &[&workspace], None),
            &[],
        );
        assert!(matches!(decision, HookDecision::Deny { .. }));
    }

    #[test]
    fn denies_relative_cwd_and_allows_absolute_cwd_and_in_workspace_symlink() {
        let (_temp, workspace) = temp_workspace();
        let real = workspace.join("real.txt");
        fs::write(&real, "ok").unwrap();
        let link = workspace.join("alias.txt");
        symlink(&real, &link).unwrap();
        let no_cwd = evaluate_write_boundary_json(
            &payload(WriteTool::WriteFile, "a.rs", None, &[&workspace], None),
            &[],
        );
        let rel_cwd = evaluate_write_boundary_json(
            &payload(
                WriteTool::WriteFile,
                "a.rs",
                Some("sub"),
                &[&workspace],
                None,
            ),
            &[],
        );
        let abs_cwd = evaluate_write_boundary_json(
            &payload(
                WriteTool::WriteFile,
                "a.rs",
                Some(workspace.to_str().unwrap()),
                &[&workspace],
                None,
            ),
            &[],
        );
        let inside_link = evaluate_write_boundary_json(
            &payload(
                WriteTool::WriteFile,
                link.to_str().unwrap(),
                None,
                &[&workspace],
                None,
            ),
            &[],
        );
        assert!(matches!(no_cwd, HookDecision::Deny { .. }));
        assert!(matches!(rel_cwd, HookDecision::Deny { .. }));
        assert_eq!(abs_cwd, HookDecision::Allow);
        assert_eq!(inside_link, HookDecision::Allow);
    }

    #[test]
    fn denies_relative_brain_root_and_nested_brain_artifact_dir() {
        let (temp, workspace) = temp_workspace();
        let nested_artifact = temp.path().join("app/brain/conv-1/sub");
        fs::create_dir_all(&nested_artifact).unwrap();
        let sibling_conv = temp.path().join("app/brain/conv-2/checkpoint.json");
        let relative_root = evaluate_write_boundary_json(
            &payload(
                WriteTool::WriteFile,
                workspace.join("ok.rs").to_str().unwrap(),
                None,
                &[&workspace],
                None,
            ),
            &[PathBuf::from("relative/brain")],
        );
        let nested_brain = evaluate_write_boundary_json(
            &payload(
                WriteTool::WriteFile,
                sibling_conv.to_str().unwrap(),
                None,
                &[temp.path()],
                Some(&nested_artifact),
            ),
            &[],
        );
        assert!(matches!(relative_root, HookDecision::Deny { .. }));
        assert!(matches!(nested_brain, HookDecision::Deny { .. }));
    }

    #[test]
    fn denies_file_as_workspace_and_dangling_symlink_and_parent_traversal() {
        let (temp, workspace) = temp_workspace();
        let file_workspace = temp.path().join("not_a_dir");
        fs::write(&file_workspace, "x").unwrap();
        let dangling = workspace.join("dangling.rs");
        symlink(temp.path().join("missing.rs"), &dangling).unwrap();
        let traversal = format!("{}/missing/../../outside.rs", workspace.display());
        let file_ws = evaluate_write_boundary_json(
            &payload(
                WriteTool::WriteFile,
                file_workspace.to_str().unwrap(),
                None,
                &[&file_workspace],
                None,
            ),
            &[],
        );
        let dangling_decision = evaluate_write_boundary_json(
            &payload(
                WriteTool::WriteFile,
                dangling.to_str().unwrap(),
                None,
                &[&workspace],
                None,
            ),
            &[],
        );
        let traversal_decision = evaluate_write_boundary_json(
            &payload(WriteTool::WriteFile, &traversal, None, &[&workspace], None),
            &[],
        );
        assert!(matches!(file_ws, HookDecision::Deny { .. }));
        assert!(matches!(dangling_decision, HookDecision::Deny { .. }));
        assert!(matches!(traversal_decision, HookDecision::Deny { .. }));
    }

    #[test]
    fn parses_host_neutral_protected_dir_env_and_rejects_relative_entries() {
        let (temp, _workspace) = temp_workspace();
        let app_dir = temp.path().join("host-app");
        let extra_a = temp.path().join("protected-a");
        let extra_b = temp.path().join("protected-b");
        let joined = std::env::join_paths([&extra_a, &extra_b]).unwrap();

        let valid =
            HookConfig::from_env_values(Some(app_dir.as_os_str().to_os_string()), Some(joined))
                .unwrap();
        let bad_app = HookConfig::from_env_values(Some("relative/app".into()), None);
        let bad_protected = HookConfig::from_env_values(None, Some("relative/dir".into()));

        assert_eq!(
            valid.brain_roots,
            vec![app_dir.join("brain"), extra_a, extra_b]
        );
        assert!(bad_app.is_err());
        assert!(bad_protected.is_err());
    }
}
