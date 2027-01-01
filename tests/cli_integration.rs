//! Black-box CLI integration tests exercising the compiled `nomaton` binary.

use std::fs;
use std::path::Path;
use std::process::Output;

use assert_cmd::cargo::cargo_bin_cmd;
use pretty_assertions::assert_eq;
use rstest::rstest;
use serde_json::{Value, json};
use tempfile::TempDir;

fn run_cli(args: &[&str], stdin: Option<&str>) -> Output {
    let mut command = cargo_bin_cmd!("nomaton");
    command.args(args);
    if let Some(body) = stdin {
        command.write_stdin(body.to_owned());
    }
    command.output().unwrap()
}

fn run_cli_json(args: &[&str], stdin: Option<&str>) -> Value {
    let output = run_cli(args, stdin);
    output
        .status
        .success()
        .then_some(())
        .ok_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned())
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

fn extract_digest(prompt: &str) -> String {
    let marker = "Candidate artifact_digest: `";
    let start = prompt.find(marker).unwrap() + marker.len();
    let rest = &prompt[start..];
    rest[..rest.find('`').unwrap()].to_owned()
}

fn copy_agent_profiles(repo_plugin: &Path, dest_agents: &Path, names: &[&str]) {
    for &name in names {
        let dest = dest_agents.join(name);
        fs::create_dir_all(&dest).unwrap();
        for file in ["config.yaml", "agent.json", "hooks.json"] {
            let source = repo_plugin.join("agents").join(name).join(file);
            if source.is_file() {
                fs::copy(&source, dest.join(file)).unwrap();
            }
        }
    }
}

fn temp_run_paths() -> (TempDir, String, String) {
    let temp = TempDir::new().unwrap();
    let run_dir = temp.path().join("run").to_string_lossy().into_owned();
    let workspace = temp.path().to_string_lossy().into_owned();
    (temp, run_dir, workspace)
}

#[test]
fn cli_init_and_advance_are_idempotent() {
    let (_temp, run_dir, ws_arg) = temp_run_paths();
    let run_arg = run_dir.as_str();

    let first_init = run_cli_json(
        &[
            "init",
            "--run-dir",
            run_arg,
            "--graph",
            "research",
            "--goal=-hyphen-goal",
            "--workspace",
            &ws_arg,
        ],
        None,
    );
    let second_init = run_cli_json(
        &[
            "init",
            "--run-dir",
            run_arg,
            "--graph",
            "research",
            "--goal=-hyphen-goal",
            "--workspace",
            &ws_arg,
        ],
        None,
    );
    let prod_a = run_cli_json(&["advance", "--run-dir", run_arg], None);
    let prod_b = run_cli_json(&["advance", "--run-dir", run_arg], None);

    assert_eq!(first_init["created"], true);
    assert_eq!(second_init["created"], false);
    assert_eq!(prod_a["turn_id"], prod_b["turn_id"]);
}

#[test]
fn cli_full_non_code_run_converges_and_rejects_replayed_turn() {
    let (_temp, run_dir, ws_arg) = temp_run_paths();
    let run_arg = run_dir.as_str();

    run_cli_json(
        &[
            "init",
            "--run-dir",
            run_arg,
            "--graph",
            "research",
            "--goal=-hyphen-goal",
            "--workspace",
            &ws_arg,
        ],
        None,
    );
    let prod = run_cli_json(&["advance", "--run-dir", run_arg], None);
    let turn_id = prod["turn_id"].as_str().unwrap().to_owned();

    let apply_prod = json!({
        "result_kind": "producer",
        "turn_id": turn_id,
        "outcome": {
            "kind": "InlineArtifactProduced",
            "artifact_key": "research",
            "content": "# Findings\nVerified.\n",
            "summary": "done"
        }
    })
    .to_string();
    run_cli_json(&["apply", "--run-dir", run_arg], Some(&apply_prod));
    let replay = run_cli(&["apply", "--run-dir", run_arg], Some(&apply_prod));

    let critics = run_cli_json(&["advance", "--run-dir", run_arg], None);
    let digest = extract_digest(critics["critics"][0]["prompt"].as_str().unwrap());
    let apply_critics = json!({
        "result_kind": "critics",
        "turn_id": critics["turn_id"],
        "outcomes": [{
            "outcome_kind": "ok",
            "lens": "research-grounding",
            "verdict": {
                "status": "completed",
                "critic_lens": "research-grounding",
                "artifact_digest": digest,
                "findings": [],
                "silent_escalation_flags": []
            }
        }]
    })
    .to_string();
    run_cli_json(&["apply", "--run-dir", run_arg], Some(&apply_critics));
    let completed = run_cli_json(&["advance", "--run-dir", run_arg], None);

    assert_eq!(completed["effect"].as_str(), Some("Completed"));
    assert!(!replay.status.success());
}

#[test]
fn cli_init_rejects_conflicting_graph_flags_and_zero_oracle_timeout() {
    let temp = TempDir::new().unwrap();
    let graph_file = temp.path().join("g.json");
    fs::write(&graph_file, "{}").unwrap();
    let conflict = run_cli(
        &[
            "init",
            "--run-dir",
            temp.path().join("r").to_str().unwrap(),
            "--graph",
            "research",
            "--graph-file",
            graph_file.to_str().unwrap(),
            "--goal",
            "x",
            "--workspace",
            temp.path().to_str().unwrap(),
        ],
        None,
    );
    let zero_timeout = run_cli(
        &[
            "oracle",
            "--workspace",
            temp.path().to_str().unwrap(),
            "--timeout-secs",
            "0",
        ],
        Some("[]"),
    );
    assert!(!conflict.status.success());
    assert!(!zero_timeout.status.success());
}

#[test]
fn cli_init_accepts_graph_file_and_resume_executes_retry_infra() {
    let (temp, run_dir, _) = temp_run_paths();
    let run_arg = run_dir.as_str();
    let graph_file = temp.path().join("custom.json");
    let spec = json!({
        "id": "custom",
        "entry_state": "only",
        "states": {
            "only": {
                "stage_kind": "non_code",
                "doc_checks": [],
                "producer": "nomaton-researcher",
                "critic_lenses": ["holistic"],
                "output_artifact_key": "note"
            }
        },
        "transitions": {}
    });
    fs::write(&graph_file, spec.to_string()).unwrap();

    run_cli_json(
        &[
            "init",
            "--run-dir",
            run_arg,
            "--graph-file",
            graph_file.to_str().unwrap(),
            "--goal",
            "x",
            "--workspace",
            temp.path().to_str().unwrap(),
        ],
        None,
    );
    let turn = run_cli_json(&["advance", "--run-dir", run_arg], None);
    let fail = json!({
        "result_kind": "turn_failed",
        "turn_id": turn["turn_id"],
        "timed_out": true,
        "error_type": "BudgetExceeded",
        "detail": "budget hit"
    })
    .to_string();
    run_cli_json(&["apply", "--run-dir", run_arg], Some(&fail));
    let paused = run_cli_json(&["advance", "--run-dir", run_arg], None);
    run_cli_json(
        &["resume", "--run-dir", run_arg],
        Some(r#"{"resume_kind":"retry_infra"}"#),
    );
    let resumed = run_cli_json(&["advance", "--run-dir", run_arg], None);

    assert_eq!(paused["effect"], "InfraPaused");
    assert_eq!(paused["fault_kind"], "timeout");
    assert_eq!(resumed["effect"], "RunProducer");
}

#[rstest]
#[case("non-code-outcome")]
#[case("code-outcome")]
#[case("escalation")]
#[case("atomic-finding")]
#[case("review-verdict")]
fn cli_schema_emits_object_for_every_wire_kind(#[case] kind: &str) {
    let schema = run_cli_json(&["schema", kind], None);
    assert!(schema.is_object());
}

#[test]
fn cli_oracle_isolates_spawn_failure_with_typed_status() {
    let temp = TempDir::new().unwrap();
    let commands = json!([
        { "name": "missing", "program": "/nonexistent/nomaton-bin", "args": [], "kind": "exit_code" },
        { "name": "ok", "program": "/usr/bin/true", "args": [], "kind": "exit_code" }
    ])
    .to_string();
    let parsed = run_cli_json(
        &["oracle", "--workspace", temp.path().to_str().unwrap()],
        Some(&commands),
    );
    assert_eq!(parsed[0]["status"]["kind"], "spawn_failed");
    assert_eq!(parsed[0]["status"]["spawn_error"], "not_found");
    assert_eq!(parsed[1]["status"], json!({ "kind": "exited", "code": 0 }));
}

#[test]
fn cli_init_applies_oracle_file_and_rejects_empty_or_conflicting() {
    let temp = TempDir::new().unwrap();
    let run_dir = temp.path().join("run");
    let oracle_file = temp.path().join("oracles.json");
    let empty_file = temp.path().join("empty.json");
    fs::write(
        &oracle_file,
        json!([{ "name": "offline-nix", "program": "nixfmt", "args": ["--check", "."], "kind": "exit_code" }]).to_string(),
    )
    .unwrap();
    fs::write(&empty_file, "[]").unwrap();
    let ws = temp.path().to_str().unwrap();

    run_cli_json(
        &[
            "init",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--graph",
            "engineering",
            "--oracle-file",
            oracle_file.to_str().unwrap(),
            "--goal",
            "test",
            "--workspace",
            ws,
        ],
        None,
    );
    let checkpoint: Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("checkpoint.json")).unwrap())
            .unwrap();
    let empty_result = run_cli(
        &[
            "init",
            "--run-dir",
            temp.path().join("run-empty").to_str().unwrap(),
            "--oracle-file",
            empty_file.to_str().unwrap(),
            "--goal",
            "test",
            "--workspace",
            ws,
        ],
        None,
    );
    let conflict_result = run_cli(
        &[
            "init",
            "--run-dir",
            temp.path().join("run-conflict").to_str().unwrap(),
            "--graph-file",
            empty_file.to_str().unwrap(),
            "--oracle-file",
            oracle_file.to_str().unwrap(),
            "--goal",
            "test",
            "--workspace",
            ws,
        ],
        None,
    );
    let oracles = &checkpoint["graph"]["states"]["execute"]["oracles"];
    assert_eq!(oracles[0]["name"], "offline-nix");
    assert_eq!(oracles[0]["kind"], "exit_code");
    assert!(!empty_result.status.success());
    assert!(!conflict_result.status.success());
}

#[test]
fn cli_validate_reports_missing_unknown_files_and_bad_yaml_without_aborting_json() {
    let repo_plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin");
    let ok = run_cli_json(
        &["validate", "--plugin-dir", repo_plugin.to_str().unwrap()],
        None,
    );

    let temp = TempDir::new().unwrap();
    let agents = temp.path().join("agents");
    fs::create_dir_all(agents.join("rogue")).unwrap();
    fs::write(agents.join("stray.txt"), "x").unwrap();
    copy_agent_profiles(
        &repo_plugin,
        &agents,
        &[
            "nomaton-researcher",
            "nomaton-architect",
            "nomaton-implementer",
            "nomaton-code-critic",
        ],
    );
    fs::write(
        agents.join("nomaton-code-critic/config.yaml"),
        ":::bad_yaml",
    )
    .unwrap();
    let bad = run_cli(
        &["validate", "--plugin-dir", temp.path().to_str().unwrap()],
        None,
    );
    let bad_json: Value = serde_json::from_slice(&bad.stdout).unwrap();

    assert_eq!(ok["valid"], true);
    assert!(!bad.status.success());
    assert_eq!(
        bad_json["missing_agents"],
        json!(["nomaton-research-critic"])
    );
    assert_eq!(bad_json["unknown_agents"], json!(["rogue"]));
}

#[test]
fn cli_hook_emits_explicit_allow_and_denies_with_reason_and_env_brain_root() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    let app_data = temp.path().join("ws/appdata");
    let brain_file = app_data.join("brain/conv/x.txt");
    fs::create_dir_all(&workspace).unwrap();

    let allow_payload = json!({
        "workspacePaths": [workspace],
        "toolCall": { "name": "write_file", "args": { "Path": workspace.join("ok.rs") } }
    })
    .to_string();
    let brain_payload = json!({
        "workspacePaths": [workspace],
        "toolCall": { "name": "write_file", "args": { "Path": brain_file } }
    })
    .to_string();

    let allow = run_cli_json(&["hook", "write-boundary"], Some(&allow_payload));
    let brain_out = cargo_bin_cmd!("nomaton")
        .args(["hook", "write-boundary"])
        .env("NOMATON_APP_DATA_DIR", &app_data)
        .write_stdin(brain_payload)
        .output()
        .unwrap();
    let brain_json: Value = serde_json::from_slice(&brain_out.stdout).unwrap();
    let malformed = run_cli_json(&["hook", "write-boundary"], Some("{bad"));

    assert_eq!(allow, json!({ "decision": "allow" }));
    assert_eq!(brain_json["decision"], "deny");
    assert!(brain_json["reason"].as_str().unwrap().contains("brain"));
    assert!(
        malformed["reason"]
            .as_str()
            .unwrap()
            .contains("invalid PreToolUse JSON")
    );
}

#[rstest]
#[case::default_scope_posture(
    "default",
    json!({ "stage_kind": "non_code", "critic_lenses": ["holistic"], "output_artifact_key": "note" }),
    "surgical",
    "Scope posture: `surgical`",
)]
#[case::explicit_scope_posture(
    "explicit",
    json!({
        "stage_kind": "non_code",
        "critic_lenses": ["holistic"],
        "output_artifact_key": "note",
        "scope_posture": "refactor_permitted"
    }),
    "refactor_permitted",
    "Scope posture: `refactor_permitted`",
)]
fn cli_init_graph_file_stage_scope_posture_defaults_and_explicit(
    #[case] label: &str,
    #[case] stage: Value,
    #[case] expected_posture: &str,
    #[case] expected_prompt_fragment: &str,
) {
    let temp = TempDir::new().unwrap();
    let graph_path = temp.path().join(format!("{label}.json"));
    let run_dir = temp.path().join(format!("run-{label}"));
    let spec = json!({
        "id": label,
        "entry_state": "only",
        "states": { "only": stage },
        "transitions": {}
    });
    fs::write(&graph_path, spec.to_string()).unwrap();

    let init_output = run_cli(
        &[
            "init",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--graph-file",
            graph_path.to_str().unwrap(),
            "--goal",
            label,
            "--workspace",
            temp.path().to_str().unwrap(),
        ],
        None,
    );
    let ckpt: Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("checkpoint.json")).unwrap())
            .unwrap();
    let producer = run_cli_json(&["advance", "--run-dir", run_dir.to_str().unwrap()], None);
    let persisted_stage = &ckpt["graph"]["states"]["only"];

    assert!(init_output.status.success());
    assert_eq!(persisted_stage["scope_posture"], expected_posture);
    assert!(
        producer["prompt"]
            .as_str()
            .unwrap()
            .contains(expected_prompt_fragment)
    );
}

#[rstest]
#[case::validation_cadence("validation_cadence", "per_unit")]
#[case::revision_granularity("revision_granularity", "incremental_delta")]
fn cli_init_graph_file_rejects_unknown_policy_field(#[case] key: &str, #[case] value: &str) {
    let temp = TempDir::new().unwrap();
    let graph_path = temp.path().join("bad.json");
    let run_dir = temp.path().join("run-bad");
    let spec = json!({
        "id": "bad",
        "entry_state": "only",
        "states": {
            "only": {
                "stage_kind": "non_code",
                "critic_lenses": ["holistic"],
                "output_artifact_key": "note",
                key: value
            }
        },
        "transitions": {}
    });
    fs::write(&graph_path, spec.to_string()).unwrap();

    let output = run_cli(
        &[
            "init",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--graph-file",
            graph_path.to_str().unwrap(),
            "--goal",
            "bad",
            "--workspace",
            temp.path().to_str().unwrap(),
        ],
        None,
    );
    assert!(!output.status.success());
}
