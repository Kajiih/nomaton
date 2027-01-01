---
name: nomaton
description: >-
  Runs bounded, verified multi-stage engineering, design, research, bugfix, RFC,
  audit, or spike workflows through the compiled `nomaton` harness and resumes
  paused runs. Use when delegating non-trivial work that benefits from isolated
  clean-room critics, behavioral oracles, and automatic rollback, or when resolving
  a `PausedForHuman`, `InfraPaused`, or `RunnerTimeout` outcome. Don't use for
  small, crisply specified single-repo edits where direct execution already
  succeeds reliably, trivial single-file edits, pure Q&A, or open-ended
  interactive exploration.
---

# Nomaton

Runs the compiled `nomaton` harness through the plugin's `workflows/nomaton/workflow.py` runner and drives pause/resume decisions from the outer Master Agent.

## 1. Pick a Preset & Oracle Policy

Run `nomaton init --help` for the full stage list per preset. The key split:

- **Right-sizing (avoid overkill on crisp specs):** Reserve full 3-stage `engineering` (`research → design → execute`) for cross-module, underspecified, architectural, or safety-critical work. For small, self-contained tasks with an explicit specification, prefer direct single-pass execution or `bugfix` (skipping separate research/design stages and unlocking the Tier-3 fast-path on small green-test diffs).
- **Code presets (`engineering`, `bugfix`):** Mutate `workspace`, capture VCS snapshots (`jj` preferred over `git`), and run behavioral oracles. Omit `oracle_file` to auto-detect (`Cargo.toml` → `cargo test --offline --no-fail-fast`, Python markers → `pytest`, `flake.nix` → `nix flake check --offline`).
- **Doc-only presets (`design`, `research`, `rfc`, `audit`, `spike`):** Produce inline Markdown artifacts checked by deterministic doc gates; `nomaton init` rejects `oracle_file` on these presets.

To override default code oracles (for example, adding linters or running daemon-less Nix syntax checks inside an offline sandbox), pass `oracle_file` pointing to a non-empty JSON array of commands (`args` run directly without a shell):

```json
[
  {"name": "nix-fmt", "program": "nixfmt", "args": ["--check", "flake.nix"], "kind": "exit_code"}
]
```

Valid `kind` values: `rust_test` (`cargo test` or `cargo-nextest`), `pytest`, `nix_flake_check`, and `exit_code` (enforces exit `0` while keeping the Tier-3 fast-path off).

## 2. Launch via `run_workflow`

Invoke `run_workflow` with `ScriptPath` set to the installed plugin's `workflows/nomaton/workflow.py` (for example `<plugin_dir>/workflows/nomaton/workflow.py`) and `Args` matching its sibling `workflows/nomaton/workflow.json`:

- **Place `run_dir` outside `workspace`** (for example, under the conversation artifact or scratch directory) so `nomaton-implementer`'s `PreToolUse` write-boundary hook and OS sandbox cannot modify harness checkpoints.
- **Avoid conflicting flags:** pass at most one of `graph` or `graph_file`; never combine `oracle_file` with `graph_file` or a doc-only preset.
- **Size `max_seconds` for multi-turn critique:** use `≥ 600` for single-stage `spike`/`research` runs and `≥ 1800` for multi-stage code runs so clean-room critics finish without triggering `RunnerTimeout`.

## 3. Handle Workflow Outcomes

`workflows/nomaton/workflow.py` prints one final JSON object on `stdout`:

| `effect` | Action |
| :--- | :--- |
| `Completed` | Read converged deliverables from `final_artifacts` (`<run_dir>/artifacts/<key>/v<N>.bin`); surface any non-empty `silent_escalation_flags` verbatim to the user. |
| `PausedForHuman` | Present `escalation` **and** any non-empty raw `raw_verdicts` (every finding, `DeclinedToJudge` abstention, and `silent_escalation_flags`) verbatim before asking the user to decide — never summarize away raw critic verdicts (`raw_verdicts` is empty `[]` on non-critic pauses such as producer escalations, oracle/doc-check failures, pre-critique anti-cheat halts, and back-edge/subflow limits). After the user answers, run `nomaton resume --run-dir <run_dir>` with a `human_decision` payload (below), then re-launch `workflow.py` with the same `run_dir`. |
| `InfraPaused` | Fix the auth, daemon, or rate-limit fault (waiting `retry_after_secs` if set), run `nomaton resume --run-dir <run_dir>` with `{"resume_kind":"retry_infra"}`, then re-launch `workflow.py`. Never fabricate a human decision to clear an infra pause. |
| `RunnerTimeout` | `<run_dir>/checkpoint.json` is intact; re-launch `workflow.py` with the same `run_dir` and a higher `max_seconds` (no `resume` call needed; `init` is idempotent). |
| `Aborted` | Report `reason`, any converged `final_artifacts`, and `silent_escalation_flags`. |

### `nomaton resume` Stdin Payloads

```json
{"resume_kind":"retry_infra"}
```

```json
{"resume_kind":"human_decision","escalation_id":"<id>","answer":"<user guidance>","action":{"action":"guide","extra_rounds":1}}
```

Other `action` variants: `{"action":"accept_current"}` (rejected on anti-cheat failure, doc-check failure, or workspace drift), `{"action":"abort"}`, `{"action":"cancel_nested_frame"}` (active subflows only), and `{"action":"reset_back_edges"}` (exhausted back-edges only).

## 4. Validate Plugin Changes

After editing any agent manifest, `config.yaml`, or `hooks.json`:

```bash
nomaton validate --plugin-dir <plugin_dir>
```

Add `--expected-hook-binary <path>` when validating an overlay whose `hooks.json` pins an absolute binary path.
