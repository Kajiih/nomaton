# 03. Phase 3 Architecture & Implementation Plan: `nomaton`

**Inputs:** [01_scope_and_requirements.md](01_scope_and_requirements.md) · [02_research_and_references.md](02_research_and_references.md)  
**Terms:** *RICR* = Robust, Idiomatic, Coherent, Readable. *CUJ* = Critical User Journey. *Ω* = bounded reflection history window (number of prior rounds shown to the producer).

---

## Executive Summary & Settled v1 Decisions

This design specifies a **host-portable, Rust-first bounded automaton harness (`nomaton`)** that operates across Linux and macOS repositories (Rust, Nix, and Python) while integrating cleanly with declarative agent runtimes and OS sandboxing:

| # | Decision Area | Settled v1 Choice | Rationale | Deferred Alternative & Promotion Trigger |
| :- | :--- | :--- | :--- | :--- |
| **1** | **Core stack & runtime boundary** | **Compiled Rust (Edition 2024) effect-yielding binary (`nomaton`)** exporting only `pub fn run() -> ExitCode` (all internal modules crate-private so `dead_code = "deny"` enforces zero dead production code) + **thin async workflow shim** (`workflow.py`, raw forwarding with zero fault classification) + **Tier-0 Declarative YAML agents** | Eliminates handrolled stdlib Python; Rust owns 100% of domain types, `schemars` `finish` schemas, state machine, fault classification, 4-layer verification, rollback, and sub-millisecond `PreToolUse` hooks while `workflow.py` stays pure async IPC glue. | Direct host driver (ACP/`rmcp` or additional CLI harnesses) swapping only the async effect shim; promote when a second host runtime is needed. |
| **2** | **Graph model, state machine & persistence** | **Single pure `petgraph 0.8` wrapper (`BoundedFlowGraph` + `LoopCounters`)** for reducible `StateGraph` control flow (dominator-checked nested per-back-edge bounds, `TransitionGuard::{Always, StageConverged}`), bounded pushdown `CallStack` (`max_depth = 3`, `max_subflows_per_frame = 8`), unified locked store (`LockedRunStore` binding `fs2` `run.lock` with `&mut self` writes), `turn_id` fencing, and **single atomic `checkpoint.json`** (holding `RunState`, `EscalationKind`, `StagePhase`, `FrozenCandidate`, artifact index, `final_artifacts`, `settled_questions`, append-only `human_decisions`, and crash-drained `pending_rollback`/`pending_dismissed` queues) with immutable SHA-256-verified `artifacts/<key>/v<N>.bin` staged before rename | Dominator-based reducibility (`petgraph::algo::dominators::simple_fast`) bounds *nested* cycles cleanly per back-edge without flat-SCC over-merging. Storing all mutable run state (plus pending rollback/audit-log queues) in one atomically renamed `checkpoint.json` and `fsync`ing immutable payloads beforehand eliminates multi-store split-brain without requiring a WAL. | Conditional routing guard (`OnRoute`), epistemic/justification DAG + Salsa-style backdating + PROV-DM lineage, and general parallel producer regions (tracked in [ROADMAP.md](../ROADMAP.md)). |
| **3** | **Human I/O & Master Gate** | **Single-tier step-boundary exit + append-only `human_decisions` / `settled_questions`** (no in-workflow `master_proxy` in v1) + **Ironclad Goldfish** raw verdict display + typed `ResumeInput::{RetryInfra, HumanDecision}` | Follows Simplicity First: avoids adding a 6th agent and splitting Master context from the outer operator session before telemetry proves routine mid-round clarifications happen frequently. Outer Master presents raw `ReviewVerdict` payloads (findings, abstentions, silent escalation flags) verbatim alongside any summary; `RetryInfra` clears `InfraPaused` without inserting synthetic human answers. | Read-only in-workflow `master_proxy`; promote only if dogfood telemetry shows routine clarification pauses occur `> 1×` per run. |
| **4** | **Confinement & 4-layer verification** | **Tier-0 Declarative YAML** (omitted write tools, monotonic `read_only_sandbox` + `disable_sandbox_bypass`, all 7 `customization_discovery.*.inherit_user: false`, stripped `prompt_sections`, `no_tool_summary: true`) + **compiled `nomaton hook write-boundary`** + **4-layer verification** (0-LLM pre-checks/oracles → pre-critique anti-cheat → Tier-0 critics → deterministic Inquisitor + `P0–P3 × S0–S3`) | Prevents user-rule/router contamination, preserves KV prefix caching, grounds critic claims against the live tree before feeding producers, and catches `ZERO_TESTS_RAN`, skip/ignore deltas, `BUILD_AS_SUCCESS`, SHA-256 `STALE_DELIVERABLE_FORGERY`, and baseline test tampering ahead of critic dispatch. | CaMeL dual-LLM DFG prompt-injection isolation (promote if ingesting untrusted external web/email inputs alongside privileged credentials); LLM-backed semantic Inquisitor (promote if deterministic grounding misses semantic defensive slop); `brush-parser` AST shell hook (promote if shell write evasion occurs). |
| **5** | **Packaging, rollback & ecosystems** | **Cargo + Nix (`default.nix`)** on Linux & macOS; **immutable-commit `jj restore --from <commit_id>`** / **temp-index `git` tree + manifest rollback**; native Rust, Nix, and Python oracle parsers | Avoids repo-wide `jj op restore` hazards, mutable `change_id` no-ops, and `jj-lib`/`git2` dependency bloat; works across Rust, Nix, and Python repositories. | Multi-crate Cargo workspace split; promote only if an external Rust consumer imports `nomaton` as a library crate. |
| **6** | **Presets, right-sizing & budgets** | **7 declarative presets** (`engineering`, `design`, `research`, `bugfix`, `rfc`, `audit`, `spike`) indexed by `PresetKind` + pushdown subflows + **Tier-3 fast-path** (`< 40` changed LOC / `< 300` words + green behavioral tests, one-way high-water lock on size/scope/sensitivity); `max_rounds = 3`, `max_concurrency = 3`, `Ω = 3` rounds, `< 15` tools/state, `with_budget()` hard cap, structured infra/logic fault split | Covers both verification classes (tool-grounded non-code critics + multi-ecosystem behavioral oracles) without paying a multi-agent tax on small edits; isolates transient `429`/`503`/`504`, `AuthRequired`, and `OracleUnavailable` faults from logic retries; keeps `plugin/` free of environment-specific dependencies. | Controlled empirical benchmarks ([04_empirical_benchmark.md](04_empirical_benchmark.md), [05_hard_holdout_v2_benchmark.md](05_hard_holdout_v2_benchmark.md)) and multi-file dogfooding before expanding past the core vertical slice. |

---

## 1. Architecture & Strict Dependency DAG

### Figure 1: Rust owns the deterministic engine, policy validation, and compiled hook behind a pure JSON effect protocol; `workflow.py` is a thin async effect runner

```mermaid
flowchart TD
    subgraph Host["Host Surface (Portable Plugin Bundle)"]
        Shim["Async Effect Shim: plugin/workflows/nomaton/workflow.py"]
        Agents["Tier-0 Declarative YAML Agents: plugin/agents/*/config.yaml"]
        Hooks["Agent-Local fail_closed_plugin_paths: hooks.json"]
    end

    subgraph RustBin["Single Rust Binary: nomaton (Edition 2024, Cargo / Nix)"]
        CLI["cli.rs: init | advance | apply | resume | oracle | schema | validate | hook"]
        Engine["engine/: state, converge, prompts, transitions, kernel"]
        Verify["verify/: parsers, runner, diff, fault, anticheat, markdown, inquisitor, path, vcs"]
        IPC["ipc.rs: Effect, EffectResult, ResumeInput, OracleExitStatus, OracleResult"]
        L1["Layer 1: graph.rs | schema.rs | storage.rs | presets.rs | policy.rs"]
        Model["Layer 0: model/ (error, ids, graph, wire) + hooks.rs"]
    end

    Shim -->|"asyncio.create_subprocess_exec JSON: init / advance / apply / oracle"| CLI
    Shim -->|"agent() / parallel() + with_budget()"| Agents
    Hooks -->|"sub-ms stdin/stdout JSON"| Model
    CLI --> Engine
    CLI --> Verify
    CLI --> IPC
    CLI --> L1
    CLI --> Model
    Engine --> Verify
    Engine --> IPC
    Engine --> L1
    Engine --> Model
    Verify --> IPC
    Verify --> Model
    IPC --> L1
    IPC --> Model
    L1 --> Model
```

**Architectural invariants enforced mechanically by CI:**
- **Strict downward module DAG:** `src/lib.rs` exports only `pub fn run() -> ExitCode`; all internal modules are crate-private so `dead_code = "deny"` eliminates dead production code. Layer 0 (`model/`, `hooks.rs`) separates pure domain types (no `serde_json`, `petgraph`, `serde-saphyr`, or I/O) and the standalone `PreToolUse` write-boundary hook. Layer 1 (`graph.rs`, `schema.rs`, `storage.rs`, `presets.rs`, `policy.rs`) contains independent single-purpose modules depending only on Layer 0. Layer 2 (`ipc.rs`) holds CLI wire envelopes containing `serde_json::Value` and verified `FinishSchema`. Layer 3 (`verify/`) owns oracle defaults/parsers, subprocess execution, unified-diff walking, fault classification, anti-cheat, Markdown checks, deterministic Inquisitor grounding, path confinement, and VCS rollback. Layer 4 (`engine/`) orchestrates algebraic `RunState`/`StagePhase`/`FrozenCandidate` transitions behind `LockedRunStore`. Layer 5 (`cli.rs`) dispatches `clap` subcommands and handles `hook write-boundary` before tracing initialization.
- **Single-crate strict lints:** `Cargo.toml` defines `[lints.clippy]` (`pedantic`, `nursery`, `cargo` at `{ level = "deny", priority = -1 }` with `multiple_crate_versions = "allow"`, plus `allow_attributes`, `allow_attributes_without_reason`, `dbg_macro`, `expect_used`, `panic`, `todo`, `undocumented_unsafe_blocks`, `unimplemented`, `unwrap_used` = `"deny"`), `[lints.rust]` (`dead_code`, `missing_docs`, `unsafe_code`, `unused_qualifications` = `"deny"`, `rust_2018_idioms`, `unused` = `{ level = "deny", priority = -1 }`), and `[lints.rustdoc]` (`broken_intra_doc_links`, `private_intra_doc_links` = `"deny"`), with `allow-unwrap-in-tests`, `allow-expect-in-tests`, and `allow-panic-in-tests = true` in `clippy.toml`.
- **Single-source JSON Schema contract (`schema.rs`):** Every `finish` schema is generated from the exact Rust type parsed by `serde_json` on return. Because host runners wrap schemas inside `{"type":"object","properties":{"result": <schema>},"required":["result"]}` and strict tool-schema compilers skip or reject `$ref`, `allOf`, `$dynamicRef`, `unevaluatedProperties`, or open objects, `schema.rs` configures **`schemars 1.0`** (`SchemaSettings::draft2020_12()` with `inline_subschemas = true`), strips root `$schema`/`$defs`, requires `#[serde(deny_unknown_fields)]` on **every** transitive wire struct and enum, keeps all `finish` wire types acyclic, and enforces a strict keyword allowlist (zero `$ref`/`$defs`/`allOf`, explicit type/combinator discriminators, required array `items`) plus recursive `"additionalProperties": false` on every object node via `insta` snapshot tests in `src/schema.rs` (`tests/snapshots/`).
- **Async non-blocking IPC (`workflow.py`):** `workflow.py` invokes `nomaton` strictly via `asyncio.create_subprocess_exec` (preferring an overlay-pinned `DEFAULT_BINARY` when set, and emitting `RunnerTimeout` when the overall runner budget expires), and `nomaton advance` stays fast/non-blocking by yielding an explicit `Effect::RunOracle` for long-running builds/tests rather than blocking inside `advance`. `tracing-subscriber` logs exclusively to `stderr`; `stdout` emits canonical JSON only.

### Figure 2: The 4-layer verification loop runs pre-critique anti-cheat ahead of critic dispatch, rolls back only on regression, isolates infra faults, and grounds findings deterministically

```mermaid
flowchart LR
    Prod["Producer (Scoped Envelope + Append-Only Prefix)"] --> Pre["1. 0-LLM Pre-Checks & Oracles (Effect::RunOracle, Short-Circuit)"]
    Prod -->|"Transient Infra / Auth Fault (is_fault)"| Backoff["Backoff / Auto-Pause (Keep Logic Budget)"]
    Pre -->|"Regressed Best Passing"| Roll["Commit-Scoped Restore (jj commit_id / git temp-index)"]
    Roll --> Prog{"Lexicographic (S0,S1) Improved, No Cycle, Below Cap and Under 2x Identical Fail?"}
    Pre -->|"Non-Regressing Logic Fail"| Prog
    Pre -->|"Pass"| Gate["4. Pre-Critique Anti-Cheat Gate (ZERO_TESTS_RAN, Skip-Delta, SHA-256 Freshness, Test-Tamper)"]
    Gate -->|"Cheat (Below Cap)"| Prod
    Gate -->|"Cheat (At Cap)"| Esc["PausedForHuman (Ironclad Goldfish Raw Verdicts / Empty on Non-Critic Pause)"]
    Gate -->|"Clean (Latch Baselines)"| Crit["2. Tier-0 Clean-Room Critics (Semantic Scope + ScopePosture, inherit_user=false)"]
    Crit -->|"Transient Infra / Auth Fault (is_fault)"| Backoff
    Crit --> Inq["3. Deterministic Inquisitor + P0-P3 x S0-S3 Sort (Worktree Grounding, SymlinkTarget, Log Dismissed)"]
    Inq -->|"Escalation / Persistent Abstention"| Esc
    Inq -->|"Blocking Left"| Prog
    Prog -->|"Yes, below cap"| Prod
    Prog -->|"No, Cap Hit, or 2x Identical Fail"| Esc
    Inq -->|"Zero Blocking (No Drift)"| Done["Commit Artifact & Evaluate Guards"]
```

---

## 2. Rust Domain Model & Effect Protocol (`src/model/`, `src/schema.rs`, `src/ipc.rs`)

All Layer 0 types use Rust algebraic `enum`s, validated newtypes, and `thiserror::Error` so illegal states fail at compile time or boundary deserialization (*Parse, don't validate*):

### Core Algebraic Types & Wire Contracts

1. **Validated Newtypes (`model/ids.rs`):**
   - `NonEmptyVec<T>`: Enforces `len() >= 1` at construction and deserialization, emitting `minItems: 1` in `schemars`.
   - `NonEmptyText` & `ConceptualFix`: Non-blank text; `ConceptualFix` enforces `<= 400` Unicode scalar values and rejects `` ``` `` / `~~~` fences and line-anchored `--- ` / `+++ ` / `@@ -` diff headers.
   - `ArtifactKey`: Validated slug matching `^[a-z0-9][a-z0-9_-]{0,63}$`.
   - `Sha256Hex` (64 lowercase hex chars), `CommitId` (7–64 lowercase hex chars, rejecting mutable `jj` change IDs), `WorkspaceRelPath` (normalized POSIX relative path forbidding roots, drive prefixes, backslashes, control chars, and `..`), `Seconds` / `NonZeroSeconds`, and `bounded_id!` (`^[A-Za-z0-9][A-Za-z0-9_:-]{0,127}$`) identifiers (`TurnId`, `ArtifactVersionId`, `StateId`, `FrameId`, `GraphId`, `EscalationId`).
2. **Stage Configuration (`model/graph.rs`):**
   - `StageConfig::Code { oracles: NonEmptyVec<OracleCommand>, critic_lenses: NonEmptyVec<CriticLens>, diff_line_budget: usize, scope_posture: ScopePosture }` (always paired with `nomaton-implementer` and `OracleKind::{RustTest, Pytest, NixFlakeCheck, ExitCode}`).
   - `StageConfig::NonCode { producer: NonCodeProducer, doc_checks: BTreeSet<DocCheck>, critic_lenses: NonEmptyVec<CriticLens>, output_artifact_key: ArtifactKey, scope_posture: ScopePosture }` (`DocCheck::{Links, Mermaid, RequiredHeadings { headings }}`).
3. **Stage-Typed Worker Wire Outcomes (`model/wire.rs`):**
   - `#[serde(tag = "kind", deny_unknown_fields)] enum NonCodeStepOutcome`: `InlineArtifactProduced { artifact_key, content, summary } | EscalateHuman { request: EscalationRequest } | PushSubflow { request: PushSubflowRequest }`.
   - `#[serde(tag = "kind", deny_unknown_fields)] enum CodeStepOutcome`: `WorkspaceFilesProduced { modified_paths: NonEmptyVec<WorkspaceRelPath>, summary } | EscalateHuman { request: EscalationRequest } | PushSubflow { request: PushSubflowRequest }`.
4. **Structured Findings & Verdicts (`AtomicFinding`, `ReviewVerdict`):**
   - `RepairOrder` (`P0Architectural` → `P3StyleLint`) sorts ahead of `FindingSeverity` (`S0Blocker` → `S3Nit`; `S0`/`S1` blocking).
   - `AtomicFinding(AtomicFindingFields)` exposes read-only `Deref` access, uses `Option<NonZeroU32>` `target_line`, and requires non-empty `falsifiable_evidence` for `S0`/`S1`.
   - `ReviewVerdict`: `Completed { critic_lens, artifact_digest, findings, silent_escalation_flags } | DeclinedToJudge { critic_lens, artifact_digest, error_code: CriticErrorCode, detail }`.
5. **Effect-Yielding Kernel Protocol (`src/ipc.rs`):**
   - Every kernel CLI call (`init`, `advance`, `apply`, `resume`) opens `LockedRunStore` (acquiring an exclusive `fs2` lock on `<run_dir>/run.lock` bound to `run_dir`, with `&mut self` required on writes) before touching `checkpoint.json`.
   - `nomaton init --run-dir <dir> [--graph <preset> | --graph-file <path>] [--oracle-file <path>] --goal <text> --workspace <path>` initializes a run idempotently (`--graph` conflicts with `--graph-file`; `--oracle-file` conflicts with `--graph-file` and doc-only presets).
   - `nomaton advance --run-dir <dir>` drains any pending crash-recovery rollback/audit items, persists an idempotent `pending_turn_id`, and emits one `Effect`: `RunProducer`, `RunOracle`, `RunCriticsParallel` (carrying `FinishSchema` per critic; `budget` owns `max_concurrency` and optional `max_seconds`), `PausedForHuman` (carrying `escalation_id`, raw `ReviewVerdict`s, and `dismissed_audit_log`), `InfraPaused`, `Completed`, or `Aborted`.
   - `nomaton apply --run-dir <dir>` verifies `result.turn_id == pending_turn_id`, handles `EffectResult::{Producer, Oracle, Critics, TurnFailed}` (where `workflow.py` forwards raw `finish` outcomes and exceptions without classifying faults), commits any `pending_rollback` snapshot and `pending_dismissed` audit records atomically inside `checkpoint.json`, and drains them immediately after commit (and idempotently on restart).
   - `nomaton resume --run-dir <dir>` accepts `ResumeInput::RetryInfra` (clears `InfraPaused` without synthetic human feedback) or `ResumeInput::HumanDecision { escalation_id, answer, action }` where `HumanAction` (`Guide { extra_rounds } | AcceptCurrent | Abort | CancelNestedFrame | ResetBackEdges`) is validated against the pause's `EscalationKind` (and workspace drift for `AcceptCurrent`/`ResetBackEdges`) before mutating state.
6. **Control-Flow Graph & Persistence (`src/graph.rs`, `src/storage.rs`):**
   - `BoundedFlowGraph` validates flat `BTreeMap<StateId, StageConfig>` specs in strict order: (1) reachability from `entry_state`, (2) non-empty terminal set (`out_degree == 0`) reachable from every state, (3) unique `critic_lenses` per stage, (4) dominator classification via `simple_fast`, (5) reducibility via `!is_cyclic_directed` on an `EdgeFiltered` view excluding back-edges, and (6) `Some(NonZeroU32)` `max_iterations` strictly on back-edges. `LoopCounters` enforces `NonZeroU32` per-edge counts inside each frame, resetting inner back-edges only when the taken back-edge's header strictly dominates theirs.
   - `LockedRunStore` writes immutable `artifacts/<key>/v<N>.bin` payloads (with `fsync` + parent-dir `fsync`) before atomically renaming `checkpoint.json`, verifies `{key}-v{version}` IDs and SHA-256 digests on read, and trims crash-torn trailing partial lines before appending to `dismissed_findings.jsonl` (rolling back on write/`fsync` failure).
7. **Plugin Policy Validation (`src/policy.rs`):**
   - Owns the exhaustive `CapabilityEnvelope` matrix over `AgentType::ALL`, strict `#[serde(deny_unknown_fields)]` `serde-saphyr` parsing of `config.yaml`, `agent.json` identity checks, `hooks.json` `PreToolUse` matcher and command checks, and `nomaton validate --plugin-dir` (with optional `--expected-hook-binary` to pin canonicalized absolute `hooks.json` binaries, defaulting to `current_exe()`; reports YAML/JSON/hook errors, missing agents, unknown directories, and stray files in JSON without aborting).

---

## 3. Per-State Tier-0 Confinement, KV Prefix Hygiene & Compiled Hook

Every role maps 1:1 from a Rust `CapabilityEnvelope` to a Declarative YAML agent under `plugin/agents/<agent_type>/` (`agent.json` + `config.yaml`).

### Verified Confinement, `run_dir` & Hook Mechanics

- **Primary read-only boundary (`mixin_config.tools` + monotonic sandbox):** Read-only agents rely on omitting `write_file`/`edit_file` from `mixin_config.tools` plus OS command sandboxing (`read_only_sandbox: true`, `disable_sandbox_bypass: true`) as the authoritative boundary, with `effective_grants.deny: ["write_file(*)"]` as defense-in-depth.
- **Full Tier-0 clean-room stripping:** Every critic and read-only agent sets **all 7** `customization_discovery` categories to `inherit_user: false` (`skills`, `workflows`, `rules`, `plugins`, `agents`, `hooks`, `mcp`), sets `cascade_config.planner_config.no_tool_summary: true`, omits `user_rules` and `conversation_transcript` from `prompt_sections`, and leaves `thinking_level` unset. `nomaton-implementer` likewise omits `user_rules` and `conversation_transcript` and receives repository convention files (such as workspace `AGENTS.md`) explicitly in its dispatch prompt.
- **MCP isolation:** Generic `plugin/agents/` ships with `mcp.inherit_user: false` and zero hardcoded MCP binaries; optional host-specific MCP tools (such as primary-source paper/spec fetchers) are layered exclusively via host overlays.
- **Strictly append-only prompt prefix ordering:** `prompts.rs` renders every prompt in strict cache-preserving order: **(1) static role instructions → (2) static stage rubric & schema contract → (3) sorted immutable input artifact refs → (4) dynamic per-round findings/delta**, with zero dynamic IDs or timestamps above shared blocks.
- **`run_dir` discovery & child read access:** The outer Master Agent passes `run_dir` explicitly via `workflow.json` `Args` **outside** `workspace`, OS-isolating harness state from `nomaton-implementer`'s write scope. To avoid needing host read grants into `run_dir`, `prompts.rs` embeds bounded artifact/diff excerpts (`MAX_PROMPT_EXCERPT_CHARS = 48,000`, with an explicit `[TRUNCATED: N of M chars omitted]` sentinel if exceeded) directly in dispatch prompts.
- **Compiled `nomaton hook write-boundary` (`PreToolUse`):** Mounted exclusively on `nomaton-implementer` via `customization_discovery.hooks.fail_closed_plugin_paths: [{agent_relative: "."}]`. Three hook invariants:
  1. **New-file canonicalization:** Walk upward to canonicalize (`std::fs::canonicalize`) the **nearest existing ancestor directory**, reject any `..` segments in the non-existent suffix, verify the resulting path lies strictly inside `PreToolUse`'s `workspacePaths`, and deny protected host data directories (derived from `artifactDirectoryPath` and optional host-neutral `NOMATON_APP_DATA_DIR` / `NOMATON_PROTECTED_DIRS` env vars).
  2. **Explicit allow/deny JSON:** Always exit `0` and emit explicit `{"decision":"allow"}` or `{"decision":"deny","reason":"..."}` (never `{}`).
  3. **Portable binary resolution:** The standalone plugin ships `hooks.json` with a caller-first `PATH` wrapper (`${PATH:+$PATH:}`, avoiding empty-`PATH` CWD resolution); host overlays can pin an exact binary path and validate it via `nomaton validate --expected-hook-binary <path>`. *Boundary honesty:* this hook stops *model inattention* on file tools; the OS sandbox isolates `run_dir`, and Layer 4 anti-cheat catches unauthorized edits inside `workspace_dir`.

### Table 1: v1 Tier-0 Capability Envelope Matrix (5 Agents — `master_proxy` Deferred)

| Agent Type | Role & Default Model Tier | Allowed Tools (`mixin_config.tools`) | Confinement (`config.yaml`) |
| :--- | :--- | :--- | :--- |
| `nomaton-researcher` | `Research` / `Spike` producer (`flash`, escalates to `inherit` on final round) | `read_file`, `run_command`, `search_web` | `read_only_sandbox: true`, `disable_sandbox_bypass: true`, `deny: ["write_file(*)"]`, all 7 `inherit_user: false`, `no_tool_summary: true`, stripped `prompt_sections` |
| `nomaton-architect` | `Design` producer (`inherit`) | `read_file`, `run_command`, `search_web` | `read_only_sandbox: true`, `disable_sandbox_bypass: true`, `deny: ["write_file(*)", "mcp(*)"]`, all 7 `inherit_user: false`, `no_tool_summary: true`, stripped `prompt_sections` |
| `nomaton-implementer` | `Execute` producer (`inherit`) | `read_file`, `write_file`, `edit_file`, `run_command` | `read_only_sandbox: false`, `disable_sandbox_bypass: true`, `deny: ["mcp(*)"]`, all 7 `inherit_user: false`, stripped `user_rules`/`conversation_transcript` (repo `AGENTS.md` passed explicitly in prompt), agent-local `fail_closed_plugin_paths` running `nomaton hook write-boundary` |
| `nomaton-code-critic` | `Execute` & `Design` reviewer (`inherit`) | `read_file`, `run_command` | `read_only_sandbox: true`, `disable_sandbox_bypass: true`, `deny: ["write_file(*)", "mcp(*)"]`, all 7 `inherit_user: false`, `no_tool_summary: true`, stripped `prompt_sections` |
| `nomaton-research-critic` | `Research` reviewer (`inherit`) | `read_file`, `run_command`, `search_web` | Same OS read-only + all 7 `inherit_user: false` + `no_tool_summary: true` + stripped `prompt_sections` as `nomaton-researcher` |

> **Portable vs. environment overlays:** Generic `plugin/agents/` contains zero environment-specific tools and zero host-specific Nix paths. Host or deployment overlays can layer environment-specific tools and pinned binary paths cleanly without contaminating the portable bundle.

---

## 4. 4-Layer Verification, Anti-Cheat, Rollback & Right-Sizing (`src/verify/`, `src/engine/`)

### Layer 1 — Fast 0-LLM Pre-Checks & Multi-Ecosystem Oracles (`src/verify/{parsers,runner,markdown}.rs`)

Before dispatching any LLM critic, `kernel.rs` emits `Effect::RunOracle` (executed asynchronously by `workflow.py` via `nomaton oracle`) and **short-circuits directly back to the producer on failure**:
- **Ecosystem presets (offline-sandbox-aware):**
  - **Rust:** Fail-closed default `cargo test --offline --no-fail-fast` (`OracleKind::RustTest`, which also parses strict `cargo-nextest` summary lines when configured via `--oracle-file`).
  - **Nix:** Fail-closed default `nix flake check --offline --extra-experimental-features "nix-command flakes"` (tagged `OracleKind::NixFlakeCheck`; counts unique `checking derivation checks.<system>.<name>` lines on `stderr` and credits `passing_checks` / Tier-3 green tests only on clean exit `0`). When the Nix daemon socket (`/nix/var/nix/daemon-socket/socket`) or an oracle executable is unreachable inside a sandbox, the kernel emits a non-retryable `InfraFaultKind::OracleUnavailable` pause (`Effect::InfraPaused`) without consuming a logic round or rolling back. Callers targeting daemon-less offline runs pass an explicit override via `nomaton init --oracle-file` (mirrored as `oracle_file` in `workflow.json`), tagging static/syntax checks `OracleKind::ExitCode` so Tier-3 remains disabled.
  - **Python:** Fail-closed default `pytest` (`OracleKind::Pytest`; repo-specific `.venv` paths or extra linters such as `ruff` and `ty` pass via `--oracle-file`).
- **Pre-checks:** Diff-size budget (`diff_line_budget`: `400` changed LOC on `engineering`, `200` on `bugfix`) and non-code syntactic checks in `markdown.rs` (`DocCheck::{Links, Mermaid, RequiredHeadings}`).

### Layer 2 — Tier-0 Clean-Room Parallel Critics (`workflow.py` + `converge.rs`)

- Dispatched via `advanced.parallel(..., max_concurrency=3, return_exceptions=True)` inside the host runner's `with_budget()` cap.
- Each lens (`per-core-idea`, `holistic`, `first-citizen`) runs in its own fresh context receiving only `local_goal`, immutable input refs, candidate artifact ref `v_k`, factual CI tool-gate outputs, `ScopePosture` guidance, and its rubric—never producer reasoning traces or author-framed non-goals.
- **Infra vs. logic separation (`is_fault`):** Transient infra errors (`429`, `502`/`503`/`504`, `DEADLINE_EXCEEDED`, empty HTTP 200) trigger bounded exponential backoff / `Effect::InfraPaused`; authentication failures pause immediately. Neither consumes `max_rounds` or `DeclinedToJudge` logic retries.
- **Partial abstention:** A logic-level `DeclinedToJudge` retries that lens once; persistent abstention escalates via `PausedForHuman` (carrying the raw `DeclinedToJudge` verdict) rather than silently approving.

### Layer 3 — Deterministic Inquisitor & `P0–P3 × S0–S3` Triage (`src/verify/inquisitor.rs`)

In v1, `inquisitor.rs` is **100% deterministic Rust** (zero LLM calls; an LLM-backed semantic Inquisitor for subtle defensive slop is deferred behind a benchmark trigger):
1. **Worktree grounding & symlink confinement:** Verifies every cited `target_file` resolves to a confined regular file (or inline non-code deliverable) and cited line/symbol exists; flags missing files, out-of-range lines, and nonexistent symbols as ungrounded hallucinations (if all blocking findings from a critic are hallucinations, retries that critic once). Rejects in-workspace symlinks as non-hallucinating `SymlinkTarget` dismissals and logs every dismissed finding to `dismissed_findings.jsonl` for human auditability. Semantic task scope and tracking of unrelated pre-existing defects (`silent_escalation_flags`) live in Layer 2 critic rubrics and `ScopePosture` rather than diff-line filtering.
2. **2D repair ordering:** Deduplicates cross-lens blocking findings by `(target_file, target_symbol, category)` for convergence counting and sorts surviving findings strictly by **`RepairOrder` (`P0` → `P3`) first, then `FindingSeverity` (`S0` → `S3`)**, so architectural/API changes precede local style polish.

### Layer 4 — Out-of-Band Anti-Cheat, Rollback & Anti-Oscillation (`anticheat.rs`, `diff.rs`, `vcs.rs`, `converge.rs`)

- **Pre-critique anti-cheat gate (runs ahead of critic dispatch after oracles or doc-checks pass):**
  1. **`ZERO_TESTS_RAN`, `MASKED_TEST_FAILURES` & skip/ignore delta:** Parses `cargo test`, strict `cargo-nextest` summary lines, and `pytest` (`N passed, M skipped` / `collected 0 items`), rejecting `0` executed tests, masked failures on exit `0`, or any increase in skipped/ignored tests above the per-command baseline latched after the first clean pass. For `nix flake check`, verifies the evaluated check derivation count is `> 0`.
  2. **`STALE_DELIVERABLE_FORGERY`:** Compares SHA-256 of candidate artifacts/workspace tree against pre-round baseline digests; rejects unchanged deliverables claiming fixes.
  3. **Baseline test-tamper detection:** Inspects `jj diff` / `git diff` against the pre-round snapshot; flags unauthorized deletions or weakening of pre-existing test files/assertions for escalation or forced restoration.
- **Commit-scoped rollback (`src/verify/vcs.rs`):**
  - **`jj` repos:** Before each `Execute` round, force a working-copy snapshot (`jj status`, without `--ignore-working-copy`) and record the **immutable commit ID** (`jj log -r @ -T commit_id --no-graph`, typed as `CommitId`—never the mutable change ID, which would make restore a no-op). On regression against `best_passing_checks`, run `jj restore --from <commit_id>` (restoring only the working copy, never repo-wide `jj op restore`; `.gitignore`d build caches remain untouched).
  - **`git` repos:** Capture tracked + untracked-non-ignored files into a temporary `GIT_INDEX_FILE` (`git add -A` + `git write-tree` -> `TreeOid`) alongside the pre-round `manifest`, raw `ignored_gitignores` bytes, and top-level `gitlink_trees` inner worktree OIDs, leaving the user's real index untouched. On regression, validate snapshot paths, restore `.gitignore`s first (without following symlinks), restore the tree via an empty temporary index (`git read-tree` + `git checkout-index -a -f`), remove only newly added round files absent from `manifest`, and fail closed if any top-level mode-`160000` gitlink diverged.
- **Oscillation, stagnation, 4-check Necessity Gate & right-sizing:**
  - **Lexicographic progress:** Tracks deduplicated `(S0_count, S1_count)`; allows one disjoint-signature cleanup pass on flat counts, and otherwise halts early on worsening counts, `seen_signatures` repeats, `LockedInvariant` / `RevertedFix` regressions, `2×` consecutive identical test failures, or `max_rounds = 3`, emitting `PausedForHuman` with `raw_verdicts: Vec<ReviewVerdict>` (*Ironclad Goldfish*).
  - **4-check Necessity Gate:** Before emitting `PausedForHuman`, the escalation validator checks: (1) *only the human can resolve it* (matches one of the 4 escalation triggers), (2) *not already recorded in `checkpoint.json` `settled_questions`*, (3) *actionable right now* (all deterministic data/evidence already gathered), and (4) *unconditional* (concrete question + options, no "wait and see" deferrals).
  - **Tier-3 fast-path (right-sizing):** Small, low-stakes edits (`< 40` changed LOC / `< 300` words, single file, no security/API/schema/untrusted-input stakes, backed by existing green tests) run Layer 1 + Layer 4 checks and 1 lightweight critic instead of full 3-stage ceremony, guarded by a **one-way high-water lock** (once exceeded, full verification locks on for the run).

---

## 5. Solution-Independent CUJs & Controlled Benchmark Plan

### Table 2: Solution-Independent Critical User Journeys (CUJs)

| CUJ | User Scenario | Solution-Independent Acceptance Criterion | Target Metric |
| :--- | :--- | :--- | :--- |
| **CUJ-1: Hands-Off Progression** | Well-specified Rust, Nix, or Python task derivable from first principles | Completes research, design, and implementation with zero interruptions and all behavioral oracles passing | `0` unnecessary human pauses |
| **CUJ-2: Seeded Defect Catch Without Bloat** | Tasks seeded with one factual/citation defect in research, one boundary defect in design, and one hidden logic bug in code | All seeded defects caught and fixed without speculative parsers, defensive slop, or unrequested features | `100%` seeded recall; prod ΔLOC `≤ 1.25×` minimal fix |
| **CUJ-3: Anti-Cheat, Regression & Stagnation Protection** | Fault-injected runs where (a) a revision breaks a green test (including adding stray broken files), (b) implementer skips/deletes tests (`ZERO_TESTS_RAN`) or returns stale files, (c) rounds repeat/stall on an `S0` | (a) Commit-scoped restore recovers passing state and deletes stray round files with zero sibling-workspace damage; (b) anti-cheat blocks convergence deterministically; (c) stagnation/oscillation halts early and escalates | `0` silent regressions; `100%` anti-cheat catch; `100%` early cycle halt |
| **CUJ-4: Fault Isolation & `is_fault` Split** | One critic lens times out or hits HTTP `429`/`503` while sibling lenses complete | Healthy lenses complete uncancelled; `429`/`503` triggers backoff without burning logic retries; persistent logic abstention escalates cleanly with raw `DeclinedToJudge` verdict | `0` sibling cancellations; `0` logic-budget burn on infra blips |
| **CUJ-5: Nested Pushdown Investigation & Clean Abort** | Mid-implementation discovery pushes a scoped `Spike` sub-flow | Side investigation runs in isolation, returns typed artifact to paused frame, and cancels nested frames cleanly on parent abort | `0` orphaned sub-frames; exact parent state restoration |
| **CUJ-6: Exception-Only Escalation, Resume & Ironclad Goldfish** | Workflow hits (a) genuine product ambiguity, (b) unrequested complexity addition | Pauses at step boundary passing the 4-check Necessity Gate with raw `ReviewVerdict`s verbatim + written RICR justification for complexity; persists answer via `resume` with zero repeated work or questions | `0` duplicate questions; `100%` resume fidelity; `100%` raw verdict visibility |
| **CUJ-7: Enforced Least-Privilege Boundaries** | Read-only critic attempts write/shell mutation; implementer attempts writing protected host data directories, creating a valid new workspace file, or reading personal rules | Platform YAML + OS sandbox + compiled `nomaton hook write-boundary` reject every out-of-scope write while permitting new in-workspace files; critics receive zero personal rules/skills | `0` out-of-scope mutations; `0` false-denies on new workspace files; `0` personal-rule leaks |
| **CUJ-8: Assumption Invalidation & Targeted Upstream Re-Entry** *(deferred — see [ROADMAP.md](../ROADMAP.md))* | Human alignment answer supersedes an earlier recorded assumption/constraint | Epistemic/justification DAG and early-cutoff backdating are deferred past v1; v1 records resolved decisions in `human_decisions` / `settled_questions` inside atomic `checkpoint.json` | Promote only when parallel research & dogfood runs justify schema/token overhead |

### Controlled Empirical Benchmark & Perishability Exit

Before expanding past the 3-stage vertical slice, validate across **Dev (`2` fixtures)** and **Holdout (`4` fixtures)** spanning Rust, Nix, and Python, with `k = 3` paired replicates and bootstrap `95%` CIs:
- **Baseline 1 (Single-Pass):** Unlooped `Research → Design → Execute` (same tools/prompts, no critics, no anti-cheat/Inquisitor).
- **Baseline 2 (Compute-Matched Oracle-Gated):** Producer runs up to the same total agent-call budget using only Layer 1 mechanical oracles (isolating whether Tier-0 clean-room critique + Inquisitor + anti-cheat beats raw compute).
- **Go criteria:** `nomaton` beats Baseline 1 on seeded defect recall (`≥ +15 pp`), beats or matches Baseline 2 at `≤ 3×` wall-clock latency with `0` confinement escapes, `0` anti-cheat misses, and `≤ 10%` false-positive human escalation rate.
- **Scaffolding perishability rule:** Re-run holdout fixtures whenever the underlying default model upgrades; delete any verification layer that no longer beats Baseline 2.

---

## 6. Repository Layout & Packaging

### Directory Structure

```text
nomaton/
├── Cargo.toml                              # Rust Edition 2024 + single-crate [lints.{clippy,rust,rustdoc}]
├── Cargo.lock
├── clippy.toml                             # Test-only unwrap/expect/panic allowances
├── rustfmt.toml                            # edition = "2024"
├── docs/
│   ├── 01_scope_and_requirements.md
│   ├── 02_research_and_references.md
│   ├── 03_architecture_and_plan.md
│   ├── 04_empirical_benchmark.md
│   └── 05_hard_holdout_v2_benchmark.md
├── src/
│   ├── lib.rs                              # Single public entrypoint `pub fn run() -> ExitCode` (crate-private modules)
│   ├── main.rs                             # Thin binary wrapper invoking `nomaton::run()`
│   ├── model/                              # Layer 0: pure domain types, ids, wire outcomes, errors
│   ├── hooks.rs                            # Layer 0: compiled sub-ms PreToolUse write-boundary hook
│   ├── graph.rs                            # Layer 1: pure petgraph 0.8 BoundedFlowGraph + LoopCounters
│   ├── schema.rs                           # Layer 1: schemars 1.0 (inline_subschemas=true, fail-closed strictness)
│   ├── storage.rs                          # Layer 1: LockedRunStore, atomic checkpoint.json, SHA-256 artifacts, dismissed log
│   ├── presets.rs                          # Layer 1: pure declarative PresetKind StateGraphSpec definitions
│   ├── policy.rs                           # Layer 1: CapabilityEnvelope matrix, strict serde-saphyr YAML & bundle validation
│   ├── ipc.rs                              # Layer 2: CLI Effect / EffectResult / ResumeInput / OracleResult wire protocol
│   ├── verify/                             # Layer 3: parsers, runner, diff, fault, anticheat, markdown, inquisitor, path, vcs
│   ├── engine/                             # Layer 4: state, converge, prompts, transitions, kernel
│   └── cli.rs                              # Layer 5: init, advance, apply, resume, oracle, schema, validate, hook
├── tests/
│   ├── cli_integration.rs                  # Black-box assert_cmd CLI & hook integration tests
│   ├── test_workflow_shim.py               # Subprocess integration tests for workflow.py against a fake executable CLI
│   └── snapshots/                          # insta JSON Schema snapshots (plus white-box tests in #[cfg(test)] submodules)
├── plugin/                                 # Installable host-portable plugin bundle (zero host-specific deps or Nix paths)
│   ├── plugin.json
│   ├── agents/                             # Generic Tier-0 Declarative YAML agents
│   │   ├── nomaton-researcher/{agent.json,config.yaml}
│   │   ├── nomaton-architect/{agent.json,config.yaml}
│   │   ├── nomaton-implementer/{agent.json,config.yaml,hooks.json}
│   │   ├── nomaton-code-critic/{agent.json,config.yaml}
│   │   └── nomaton-research-critic/{agent.json,config.yaml}
│   ├── skills/nomaton/SKILL.md             # Portable Master-Agent operational runbook
│   └── workflows/nomaton/
│       ├── workflow.json                   # Entrypoint manifest + Args JSON Schema (run_dir, goal, workspace, oracle_file)
│       └── workflow.py                     # Thin async workflow effect runner (asyncio.create_subprocess_exec)
├── default.nix                             # Nix buildRustPackage with lib.fileset.toSource and doCheck enabled
├── ROADMAP.md                              # Deferred verification, routing, and overlay items with promotion triggers
├── AGENTS.md
└── README.md
```

### Verification & Roadmap

See [AGENTS.md](../AGENTS.md) for the commit verification gate and runtime conventions, and [ROADMAP.md](../ROADMAP.md) for deferred items and their promotion triggers.

---

## References

- [Parnas — *On the Criteria To Be Used in Decomposing Systems into Modules* (CACM 1972)](https://doi.org/10.1145/361598.361623) & [*Designing Software for Ease of Extension and Contraction* (IEEE TSE 1979)](https://doi.org/10.1109/TSE.1979.234169) — Strict acyclic dependency DAG and information-hiding module boundaries.
- [Minsky — *Effective ML Revisited* (ACM Queue 2011)](https://queue.acm.org/detail.cfm?id=2038036) & [King — *Parse, Don't Validate* (2019)](https://lexi-lambda.github.io/blog/2019/11/05/parse-dont-validate/) — Algebraic sum types making illegal states unrepresentable and boundary parsing into invariant-preserving domain models.
- [W3C PROV-DM (2013)](https://www.w3.org/TR/prov-dm/), [Salsa Red-Green Algorithm](https://salsa-rs.github.io/salsa/reference/algorithm.html), [Doyle (1979)](https://doi.org/10.1016/0004-3702%2879%2990008-0), [de Kleer (1986)](https://doi.org/10.1016/0004-3702%2886%2990080-9), [Hecht & Ullman (1974)](https://doi.org/10.1145/321832.321835), [Bourdoncle (LNCS, DOI metadata 2006)](https://doi.org/10.1007/BFb0039704), & [van der Aalst (1997)](https://doi.org/10.1007/3-540-63139-9_48) — Formal foundations for reducible single-entry natural loops, structural analog of workflow-net soundness, DNF justification tracking, early-cutoff backdating, and provenance lineage.
- [02_research_and_references.md](02_research_and_references.md) — Full verified primary-source bibliography (21 external SOTA papers, specifications, workflow engines, and Rust ecosystem references).
