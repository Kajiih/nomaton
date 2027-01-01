# nomaton

Host-portable, deterministic bounded automaton harness written in Rust (Edition 2024).

`nomaton` puts deterministic state management, strict `schemars` wire contracts, multi-ecosystem verification, out-of-band anti-cheat, VCS rollback, and a compiled `PreToolUse` write-boundary hook inside a single Rust binary, leaving host-specific agent dispatch to a thin async Python runner ([workflow.py](plugin/workflows/nomaton/workflow.py)) and five clean-room Tier-0 YAML agents ([plugin/agents/](plugin/agents/)).

### Rust owns state, verification, and rollback behind JSON IPC; `workflow.py` only dispatches agents

```mermaid
flowchart LR
    Master["Master Agent (launch, resume)"] -->|"Args + run_dir"| Shim["workflow.py (async IPC shim)"]
    Shim -->|"JSON effect IPC"| CLI["nomaton binary (state, verify, rollback)"]
    Shim -->|"parallel agent() calls"| Agents["Tier-0 YAML Agents (producers, critics)"]
    Agents -.->|"PreToolUse write-boundary"| CLI
```

## Install & Validate

Build and install locally (or build the package and `passthru.plugin` with Nix via [default.nix](default.nix)):

```bash
cargo build --release --offline
install -m 0755 target/release/nomaton ~/.local/bin/nomaton
nomaton validate --plugin-dir plugin
```

Pass `--expected-hook-binary <path>` to `nomaton validate` when verifying an overlay that pins an absolute binary path in `hooks.json`.

## Running a Workflow

1. Check available subcommands, flags, and presets directly from the binary:
   `nomaton --help` and `nomaton init --help`.
2. Launch [plugin/workflows/nomaton/workflow.py](plugin/workflows/nomaton/workflow.py) through your host workflow runner using arguments matching [workflow.json](plugin/workflows/nomaton/workflow.json), placing `run_dir` **outside** `workspace` so `nomaton-implementer`'s write-boundary hook isolates harness checkpoints from workspace edits.
3. For preset selection, custom `--oracle-file` overrides, and resuming `PausedForHuman` / `InfraPaused` / `RunnerTimeout` outcomes via `nomaton resume`, see the operator runbook in [plugin/skills/nomaton/SKILL.md](plugin/skills/nomaton/SKILL.md) (authoritative wire types live in [src/ipc.rs](src/ipc.rs)).

## Documentation Map

- [plugin/skills/nomaton/SKILL.md](plugin/skills/nomaton/SKILL.md) — Operational runbook for launching workflows, choosing presets, overriding oracles, and handling pause/resume outcomes.
- [AGENTS.md](AGENTS.md) — Contributor verification gate, crate layering (`L0`–`L5`), and lint/wire conventions.
- [ROADMAP.md](ROADMAP.md) — Deferred features and explicit promotion triggers.
- [docs/01_scope_and_requirements.md](docs/01_scope_and_requirements.md), [docs/02_research_and_references.md](docs/02_research_and_references.md), [docs/03_architecture_and_plan.md](docs/03_architecture_and_plan.md), [docs/04_empirical_benchmark.md](docs/04_empirical_benchmark.md), [docs/05_hard_holdout_v2_benchmark.md](docs/05_hard_holdout_v2_benchmark.md) — Scope, primary-source survey, architecture specification, v1 controlled benchmark, and v1.1 out-of-sample validation.
