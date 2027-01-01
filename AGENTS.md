# Agent Guidelines

## Verification Gate

Run after every commit:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
python3 -m unittest discover -s tests -p test_*.py
```

## Architecture & Module Layering

Keep `src/lib.rs` exporting only `pub fn run() -> ExitCode` (all internal modules stay crate-private so `dead_code = "deny"` catches unused production code), and keep the crate dependency graph strictly downward (see [03_architecture_and_plan.md](docs/03_architecture_and_plan.md)):

- **Layer 0 (`model/`, `hooks.rs`):** Pure domain types, validated newtypes, `finish` wire contracts, and `thiserror` errors (`model/{error,ids,graph,wire}.rs`, no `serde_json` / `petgraph` / `serde-saphyr` / filesystem I/O), plus the standalone sub-ms `PreToolUse` write-boundary hook (`hooks.rs`).
- **Layer 1 (`graph.rs`, `schema.rs`, `storage.rs`, `presets.rs`, `policy.rs`):**
  - `graph.rs`: immutable `petgraph 0.8` `BoundedFlowGraph` (dominator-checked reducibility) and `LoopCounters`.
  - `schema.rs`: `schemars 1.0` draft 2020-12 emitter (`inline_subschemas = true`, zero `$ref`/`$defs`/`allOf`, recursive fail-closed `additionalProperties: false`) producing verified `FinishSchema` values.
  - `storage.rs`: unified exclusively locked store (`LockedRunStore` binding `fs2` `<run_dir>/run.lock` to `run_dir` with `&mut self` writes), single atomically renamed `checkpoint.json`, immutable SHA-256-verified artifact payloads, and torn-line-safe `dismissed_findings.jsonl` append log.
  - `presets.rs`: pure declarative `StateGraphSpec` presets (`PresetKind`) with no filesystem or subprocess I/O.
  - `policy.rs`: authoritative `CapabilityEnvelope` matrix, strict `serde-saphyr` YAML parsing, manifest/hook validation, and `nomaton validate`.
- **Layer 2 (`ipc.rs`):** CLI JSON effect/result/resume/oracle wire envelopes separating `serde_json::Value` and `FinishSchema` from Layer 0.
- **Layer 3 (`verify/`):** Multi-ecosystem oracle defaults/parsers (`parsers.rs`), subprocess execution (`runner.rs`), unified-diff walker (`diff.rs`), anti-cheat (`anticheat.rs`), infra/oracle fault classification (`fault.rs`), Markdown syntactic checks (`markdown.rs`), deterministic Inquisitor grounding (`inquisitor.rs`), workspace path confinement (`path.rs`), and VCS rollback (`vcs.rs`: `jj` immutable `CommitId` / `git` temp index).
- **Layer 4 (`engine/`):** Algebraic run/stage state (`state.rs`), convergence loop and breakers (`converge.rs`), cache-ordered prompt assembly (`prompts.rs`), pure-ish transition handlers (`transitions.rs`), and locked effect-yielding kernel (`kernel.rs`).
- **Layer 5 (`cli.rs`):** Thin `clap` CLI separating `hook write-boundary` before tracing initialization.

White-box unit, property, and snapshot tests live in `#[cfg(test)]` submodules; `tests/cli_integration.rs` tests the compiled binary black-box via `assert_cmd`, and `tests/test_workflow_shim.py` exercises `plugin/workflows/nomaton/workflow.py` against a real executable fake CLI.

## Runtime & Lint Conventions

- **Zero-panic production code:** `[lints.clippy]` denies `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`, `pedantic`, `nursery`, and `cargo`; `[lints.rust]` denies `unsafe_code`, `missing_docs`, `dead_code`, and `unused_qualifications`. Prefer `#[expect(..., reason = "...")]` over `#[allow(...)]`.
- **Clean IPC streams:** `stdout` emits canonical JSON only; write diagnostics and tracing logs exclusively to `stderr`.
- **Wire safety:** Every transitive `finish` wire struct and enum requires `#[serde(deny_unknown_fields)]`. Persisted JSON map keys must be plain string newtypes, never internally tagged enums.
- **Portability:** Keep `plugin/` free of environment-specific tools and host-specific Nix store paths; isolate host and deployment bindings in overlays.
- **No premature backward compatibility:** `nomaton` is in early design and dogfooding with no external production checkpoints or callers; do not retain deprecated enum variants, unused checkpoint fields, or checkpoint migration shims until an explicit stability policy is adopted.
- **Build directories:** Use the default `target/` directory. If a separate directory is needed for concurrent builds, reuse a single `/tmp/nomaton_target` path rather than creating per-task directories in tmpfs.
