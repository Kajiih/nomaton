# 02. Phase 2 Research & Reference Survey: `nomaton` Harness

**Scope:** Primary-source survey across 21 external SOTA papers, specifications, workflow engines, and Rust agent ecosystems, plus empirical code-review and agent-friction audits grounding Phase 3 architecture decisions.  
**Terms:** *RICR* = Robust, Idiomatic, Coherent, Readable. *CUJ* = Critical User Journey.

---

## Executive Summary

Primary-source verification across formal workflow specifications, production durable-execution engines, self-critique literature, and Rust agent ecosystems establishes four concrete constraints for Phase 3 design:

1. **Concrete mechanism first; formalisms as design inspiration, not runtime bloat.** The harness requirements (explicit states, guarded artifact-driven transitions, parallel regions, nested sub-workflows, durable memory, and a single human I/O boundary) map cleanly to a **snapshot-checkpointed typed state machine** with bounded subroutine calls and a **tagged-union step return protocol** (`Artifact | Ask | Escalate | PushSubflow`). W3C SCXML, Temporal, Plotkin & Pretnar's effect handlers, and CaMeL supply sharp invariants to borrow (pure guards, exit-cancellation of child subflows, strict kernel-vs-activity separation, untrusted error redaction) without requiring full SCXML microstep interpreters, deterministic replay engines, or delimited continuations in v1.
2. **Real capability confinement requires platform-enforced boundaries, never prompts or fail-open hooks alone.** Effective per-state isolation pairs an explicit `tools` allowlist (omitting write/edit tools on read-only stages) with OS-level read-only command sandboxing (`read_only_sandbox: true`, `disable_sandbox_bypass: true`), clean-room customization isolation (all `inherit_user: false` so user rules/skills/plugins cannot bleed into critics), and fail-closed `PreToolUse` policy hooks.
3. **A compiled Rust effect-yielding binary + thin async shim decouples core determinism from host runtimes.** Moving 100% of state management, JSON Schema generation, durable storage, verification, anti-cheat, VCS rollback, and `PreToolUse` hooks into a single compiled Rust binary (`nomaton`) keeps the host workflow runner (`workflow.py`) to ~100 lines of pure async IPC glue—unlocking standard Rust crates (`serde`, `serde_json`, `schemars`, `serde-saphyr`, `petgraph`, `thiserror`, `clap`, `strum`, `sha2`, `regex`, `tempfile`, `fs2`, `tracing`, `tracing-subscriber`), sub-millisecond hook latency, and portability across host runtimes.
4. **Verified convergence requires four stacked layers plus strict KV-cache and anti-cheat hygiene.** Across self-critique literature and production harness designs, reliable convergence combines: (1) fast 0-LLM computational sensors & oracles with short-circuiting and strict infra-vs-logic fault separation, (2) platform-locked clean-room parallel critics with strictly append-only prompt prefix ordering for KV-cache reuse, (3) a deterministic **Inquisitor** (worktree grounding, symlink confinement) + `P0–P3 × S0–S3` repair ordering before feeding the producer (while keeping raw critic verdicts unlaundered for humans via *Ironclad Goldfish*), and (4) out-of-band anti-cheat checks (`ZERO_TESTS_RAN`, skip/ignore deltas, SHA-256 freshness, baseline test-tamper checks).

---

## 1. Conceptual Architecture & Per-Stage Convergence Loop

### Figure 1: Isolated workers emit typed step outcomes while the Master Agent mediates all human I/O

```mermaid
flowchart TD
    Human["Human Operator"]

    subgraph MasterBoundary["Master Agent: Sole Human I/O Boundary"]
        Master["Orchestrator / User Proxy: resolves Ask from Memory + First Principles"]
        EscGate{"Escalation Trigger? Product | Major Tech/Org | RICR Complexity | Non-Convergence"}
    end

    subgraph Kernel["Deterministic State Machine Kernel"]
        Engine["Transition Engine: pure guards over typed artifacts"]
        Stack["Subflow Call Stack: nested frames + auto-cancel on exit"]
        Memory["Durable Memory Ledger: decisions, constraints, user answers"]
        Artifacts["Versioned Artifact Store: typed JSON/Markdown by reference"]
    end

    subgraph WorkerEnvelope["Per-State Capability Envelope: Role, Tool Allowlist, Sandbox"]
        direction LR
        Producer["Producer Worker: scoped tools + workspace"]
        Oracle["Stage Verification: behavioral oracle for code; syntactic + tool checks for docs"]
        Critics["Parallel Independent Critics: fresh context, read-only, Atomic Findings"]
    end

    Human <-->|"Checkpointed Wait State"| Master
    Master --> EscGate
    EscGate -- "Yes: Pause and Persist" --> Human
    EscGate -- "No: Resolve Locally" --> Memory
    Master <-->|"Step-Boundary Resume (Proxy Deferred in v1)"| Engine
    Engine <--> Stack
    Engine <--> Memory
    Engine <--> Artifacts
    Engine -- "Invoke State with Input Refs + Capability Envelope" --> Producer
    Producer -- "Escalate or PushSubflow" --> Engine
    Producer -- "Candidate Artifact v_k" --> Oracle
    Oracle -- "Verification Evidence" --> Critics
    Critics -- "Raw Typed ReviewVerdicts" --> Engine
```

### Figure 2: Code and non-code stages converge through the 4-layer stack (0-LLM pre-checks, pre-critique anti-cheat, clean-room critics, and deterministic Inquisitor sorting)

```mermaid
flowchart LR
    In["Input Refs + Memory Ledger"] --> Prod["Produce or Refine Candidate v_k"]
    Prod -->|"Transient Infra / Auth Fault"| Infra["Backoff / Auto-Pause (Keep Logic Budget)"]
    Prod --> Mech{"1. 0-LLM Pre-Checks & Oracles (Short-Circuit)"}
    Mech -->|"Regressed Best Passing"| Roll["Commit-Scoped Restore"]
    Roll --> Cap{"Lexicographic Progress, No Cycle & Below Cap?"}
    Mech -->|"Non-Regressing Logic Fail"| Cap
    Mech -->|"Pass"| Gate["4. Pre-Critique Anti-Cheat Gate (Tests, Freshness, Tamper)"]
    Gate -->|"Cheat / Drift"| Cap
    Gate -->|"Clean"| ParCrit["2. Clean-Room Parallel Critics (Tier-0 Read-Only)"]
    ParCrit -->|"Transient Infra / Auth Fault"| Infra
    ParCrit --> Inq["3. Inquisitor Grounding & P0-P3 x S0-S3 Sort"]
    Inq --> Verdict{"Zero Blocking Findings & Zero Escalations?"}
    Verdict -->|"Escalation Raised"| Escalate["PausedForHuman (Raw Verdicts)"]
    Verdict -->|"Blocking Findings"| Cap
    Verdict -->|"Zero Blocking"| Done["Commit Artifact & Evaluate Guards"]
    Cap -->|"Yes"| Prod
    Cap -->|"No: Cap, Cycle or 2x Identical Fail"| Escalate
```

### Code vs. Non-Code Verification Semantics

Because deterministic behavioral oracles exist only for executable code, convergence and non-regression work differently by stage type:

| Stage Class | Deterministic Checks | Epistemic / Grounded Verification | Non-Regression & Convergence Criterion |
| :--- | :--- | :--- | :--- |
| **Code stages (`Execute`, `Cleanup`)** | Compilers, unit/E2E test suites, linters, type checkers, diff-stat checks | Fresh-context critics verify invariants, abstractions, and edge cases using factual CI tool-gate context only | Objective monotonic non-regression (reject revisions that break a previously passing test/gate; retain best passing version) + zero `BLOCKING` findings + adaptive break within cap |
| **Non-code stages (`Scope`, `Research`, `Design`)** | JSON Schema validity, link/file existence, Mermaid syntax, formatting | Fresh-context critics verify source claims directly via read-only tools, check requirements traceability, and audit for silent policy/complexity assumptions | No objective scalar `argmax` exists for prose; convergence requires zero `BLOCKING` falsifiable defects (wrong citations, contradictions, missing requirements, silent escalations) within cap, with prior versions preserved on disk for diffing and rollback |

---

## 2. Host Runtime Requirements & Substrate Trade-Offs

Designing a host-portable deterministic harness requires accommodating real constraints shared by modern agent workflow runtimes:

1. **Restricted workflow script sandboxes:** Workflow runner environments commonly execute host scripts in isolated Python mode (`python3 -I`) without compiled third-party wheels (blocking `pydantic` or native extensions) and drive RPC replies and budget timers on a single-threaded `asyncio` event loop. Compiling the core engine into a standalone Rust binary called via `asyncio.create_subprocess_exec` avoids handrolled stdlib Python codecs and schema generators while keeping the shim non-blocking.
2. **Wrapped `finish` JSON Schema strictness:** Host runners frequently wrap caller-provided output schemas inside an envelope object (such as `{"type":"object","properties":{"result": <schema>},"required":["result"]}`) and enforce strict object closure across tool schemas. If a schema generator emits root-level `"$defs"` with `"$ref": "#/$defs/..."`, wrapping breaks root JSON Pointer resolution, and many LLM structured-output compilers reject `$ref`, `allOf`, `$dynamicRef`, or open objects. Using **`schemars 1.0`** (`SchemaSettings::draft2020_12()` + `inline_subschemas = true`), stripping root `$schema`/`$defs`, and applying `#[serde(deny_unknown_fields)]` recursively on every transitive wire struct and enum guarantees a self-contained, fail-closed schema tree.
3. **Fail-open default hooks vs. fail-closed `PreToolUse`:** Generic user hook configurations often fail open on crash, timeout, or non-zero exit. Authoritative write-boundary enforcement therefore pairs agent-local fail-closed `PreToolUse` hooks (always exiting `0` with explicit `{"decision":"allow"}` or `{"decision":"deny","reason":"..."}`) with OS-level read-only sandboxing and explicit tool allowlists.
4. **Non-interactive child agents and isolated `run_dir`:** Sub-agents spawned inside automated workflows run non-interactively and should never share write access to harness state. Passing `run_dir` explicitly **outside** `workspace` isolates checkpoints at the OS sandbox layer, while embedding bounded artifact/diff excerpts directly into dispatch prompts avoids granting child agents read access into `run_dir`.

### Table 1: Candidate Runtime & Implementation Substrates

| Dimension | Rust Effect-Yielding Binary + Thin Async Shim + Tier-0 YAML *(Selected)* | Pure-Stdlib Python Workflow Plugin *(Rejected)* | Host-Coupled Python SDK / Sidecar Engine *(Rejected)* |
| :--- | :--- | :--- | :--- |
| **Core engineering maintainability** | Standard Rust Edition 2024 crates (`serde`, `serde_json`, `schemars`, `serde-saphyr`, `petgraph`, `thiserror`, `clap`, `strum`, `sha2`, `regex`, `tempfile`, `fs2`, `tracing`, `tracing-subscriber`), algebraic enums, strict clippy lints; zero handrolled codecs | Handrolled stdlib dataclasses, JSON Schema emitters, and boundary parsers under restricted `python3 -I` environments | Full Python ecosystem, but tightly coupled to one vendor runtime's internal RPC surface |
| **Per-state tool & OS confinement** | Tier-0 Declarative YAML (omitted write tools, `read_only_sandbox`, `disable_sandbox_bypass`, all `inherit_user: false`, `no_tool_summary: true`) + sub-millisecond compiled Rust `PreToolUse` hooks + OS-isolated `run_dir` | Same YAML + Python `PreToolUse` hooks (~50 ms startup) + OS-isolated `run_dir` | Programmatic SDK configs + in-process hooks |
| **Dynamic pushdown & pause/resume** | Full resumable `CallStack` (`max_depth = 3`) + atomic step-boundary `checkpoint.json` | Same | Varies; often in-memory or non-resumable mid-stage |
| **Cross-host portability** | **Full:** standalone Rust binary packaged via Cargo + Nix on Linux & macOS; swap only the ~100-line effect shim to target any new host runtime (ACP/MCP/CLI) | Tied to one host's workflow script conventions | Locked to one host runtime |

---

## 3. Core Engineering Constraints & Graph Foundations

1. **Tier-0 clean-room config & KV prefix caching:** Disabling only MCP inheritance still leaks user rules, skills, plugins, workflows, agents, hooks, conversation transcripts, and tool-summary narration into critics. Real clean-room isolation disables all user customization inheritance categories (`inherit_user: false`), strips user prompt sections, enables `no_tool_summary: true`, and emits prompts in strictly append-only `shared → static rubric → sorted immutable refs → dynamic per-round delta` prefix order so parallel critics maximize KV-cache hits.
2. **4-layer verification & anti-cheat stack:** Piping raw parallel critic output directly to a fixer causes defensive-slop churn and style-before-architecture waste. Production convergence stacks: (1) fast deterministic pre-checks & multi-ecosystem oracles with short-circuiting, (2) isolated 1-lens-per-context clean-room critics, (3) a deterministic **Inquisitor** triage pass (live worktree grounding, symlink confinement, `P0–P3` repair order before `S0–S3` severity), and (4) out-of-band pre-critique anti-cheat checks (`ZERO_TESTS_RAN`, skip/ignore deltas, SHA-256 `STALE_DELIVERABLE_FORGERY`, and baseline test-tamper detection).
3. **Infra-vs-logic separation & safe commit-scoped rollback:** Transient infrastructure faults (`429`/`502`/`503`/`504`, `DEADLINE_EXCEEDED`, empty HTTP 200) and authentication/environment errors (`OracleUnavailable`, `AuthRequired`) must never consume finite logic retry budgets. For workspace rollback, repo-wide `jj op restore` rewinds sibling workspaces and `jj restore --from <change_id>` is a no-op on mutable `@`; rollback must snapshot and restore by **immutable commit ID** (`jj restore --from <commit_id>`), or for `git` snapshot tracked + untracked-non-ignored files via a temporary `GIT_INDEX_FILE` + file manifest so newly added round files are cleanly removed without touching the user's real index.
4. **Right-sizing, human attention & scaffolding perishability:** Heavy multi-agent loops burn an order of magnitude more tokens than single-pass execution, and scaffolding that compensates for current model weaknesses can become obsolete as models improve. The harness therefore pairs a deterministic Tier-3 fast-path (`<40` changed lines / `<300` words + existing green tests, protected by a one-way high-water lock), diff-size guardrails (`<400` LOC), 4-check Necessity Gates, **Ironclad Goldfish** unlaundered critic verdicts for human review, and explicit model-upgrade ablation triggers.
5. **VCS CLI & multi-ecosystem oracles:** Shelling out to host `jj`/`git` binaries via `std::process::Command` avoids `jj-lib`'s unstable API / heavy dependency tree and `git2`'s C cross-compilation friction on Nix/macOS. Supporting Rust (`cargo test` / `cargo-nextest`), Nix (`nix flake check`), and Python (`pytest` / `unittest`) with explicit `--oracle-file` overrides covers multi-ecosystem repositories without ambient socket probing.
6. **Formalized graph & provenance semantics:**
   - **Nested cycles in `StateGraph` (reducible flow graphs + WTO):** A flat `tarjan_scc` merges nested cycles into one SCC, breaking per-loop iteration caps. Following Hecht & Ullman (1974), Bourdoncle (Weak Topological Ordering—bounding at each single-entry loop header), and a structural sequential analog of van der Aalst's (1997) WF-net soundness, `BoundedFlowGraph` verifies reachability from `entry_state`, computes dominators via `petgraph::algo::dominators::simple_fast` (Cooper et al., $O(|V|^2)$), identifies back-edges $n \to d$ where $d$ dominates $n$, rejects **irreducible** multi-entry cycles (checking `!is_cyclic_directed` via `petgraph::visit::EdgeFiltered` excluding back-edges), requires every back-edge to declare `max_iterations: NonZeroU32` (resetting inner back-edges only under **strict** domination `d != d'`), and verifies a non-empty terminal set (`out_degree == 0`) reachable from every state.
   - **Canonical graph persistence (`petgraph 0.8.3` vs. `daggy 0.9.0` vs. `salsa`):** Because `petgraph::DiGraph::remove_node` and `remove_edge` use swap-remove (invalidating unrelated `NodeIndex`/`EdgeIndex` handles), canonical disk state is persisted strictly as flat `BTreeMap<StringNewtypeId, Node>` JSON (never raw `petgraph` index arrays), and ephemeral `DiGraph` indices are rehydrated on load with zero mutation exposure. `daggy` is redundant once `petgraph` is already required for dominators; `salsa` is rejected as a runtime dependency because it assumes purely deterministic functions, whereas LLM stages are non-deterministic and persisted across CLI exits.
   - **Roadmap epistemic/provenance foundations:** Future assumption-invalidation and traceable-reasoning work draws on Doyle's (1979) single-context JTMS justifications, Salsa's red-green **backdating** (early cutoff), and W3C PROV-DM (2013 Recommendation: `wasGeneratedBy`, `used`, `wasInvalidatedBy`, `wasDerivedFrom`), tracked in [ROADMAP.md](../ROADMAP.md).

### Table 2: Modern SOTA Crates & Reference Implementations Audit

| Category | Tool / Crate / System | Verified Capability | Disposition for `nomaton` |
| :--- | :--- | :--- | :--- |
| **Core Rust Serialization & Schemas** | `serde` + `serde_json` + `schemars 1.0` + `serde-saphyr` | Single-source algebraic Rust types → JSON wire parsing + ref-free Draft 2020-12 `finish` schemas (`inline_subschemas = true`); pure-Rust panic-free YAML parsing (avoids deprecated `serde_yml` `RUSTSEC-2025-0068`). | **Adopt v1** |
| **Graph & Control-Flow Validation** | `petgraph 0.8.3` | Dominator-based reducibility (`dominators::simple_fast`), `EdgeFiltered`, and cycle/reachability verification for `BoundedFlowGraph` (rehydrated from flat domain-ID JSON). | **Adopt v1** |
| **Errors, CLI, Persistence & Logging** | `thiserror 2.0`, `clap 4.5`, `strum 0.28`, `sha2`, `regex`, `tempfile`, `fs2`, `tracing` + `tracing-subscriber` | Typed structured errors (`InfraFault` vs. logic), derive CLI, SHA-256 artifact/freshness digests, atomic checkpoint persist, exclusive `run_dir` file locking, stderr-only structured tracing. | **Adopt v1** |
| **Testing & Structured Rust Oracles** | `cargo-nextest`, `proptest`, `insta`, `rstest`, `assert_cmd`, `pretty_assertions` | Strict test-count parsing for anti-cheat (`ZERO_TESTS_RAN`, skip-delta); `proptest` fuzzes state-machine invariants; `insta` locks schema snapshots; `rstest`/`assert_cmd`/`pretty_assertions` cover parameterized black-box CLI tests. | **Adopt v1** |
| **Rich CLI Diagnostics** | `miette` (v7.x) | Source-span rendered CLI diagnostics with remediation hints. | **Defer** (stdout is machine JSON; promote if interactive human CLI diagnostics grow) |
| **Structural AST Analysis & Shell Parsing** | `ast-grep-core` (`tree-sitter`) & `brush-parser` | Tree-sitter structural code queries (hazard detection, test-assertion tamper AST diffing) and real Bash AST parsing. | **Defer** (promote if diff-hunk anti-cheat misses subtle multi-line test weakening or shell write evasion) |
| **Agent Protocols (Multi-Host)** | `rmcp` (Rust MCP SDK) & `agent-client-protocol` (ACP) | Official Rust MCP server/client SDK and standardized editor↔agent JSON-RPC protocol (Zed, Goose, ACP Conductor). | **Defer / Reference** (swap ~100-line `workflow.py` shim for an ACP/MCP driver when targeting additional host runtimes) |
| **Compile-Time HSM & Extra Graph Crates** | `statig`, `daggy 0.9.0`, `salsa` | `statig`: `#![no_std]` compile-time HSMs. `daggy`: `Dag`/`StableDag` wrapper over `petgraph 0.8`. `salsa`: in-memory red-green incremental query DB (assumes purely deterministic functions). | **Reference / Rejected for v1** (data-driven `StateGraph` + `petgraph` covers dominators/reducibility; borrow Salsa's *backdating* concept for future disk-backed reasoning graphs) |
| **Rust VCS Libraries** | `jj-lib` & `gix` (gitoxide) | In-process Rust Jujutsu / Git implementations. | **Reference / Rejected for v1** (`jj-lib` has unstable APIs & heavy transitive trees; shelling out to host `jj`/`git` keeps builds lean and version-matched) |
| **Rust Production Harness References** | OpenAI `codex-rs` & Block `goose` | Edition 2024 Rust agent architectures decoupling core state machines from host frontends (`AbsolutePathBuf`, `schemars` inlining, OS sandbox wrappers). | **Reference** |

---

## 4. Synthesis of External SOTA References & Empirical Priors

### Table 3: Authoritative Priors — Mechanisms to Borrow vs. Pitfalls to Avoid

| Source / System | Verified Primary Mechanism | Borrow (Concept or Mechanism) | Avoid / Pitfall |
| :--- | :--- | :--- | :--- |
| **W3C SCXML 1.0** (Barnett et al., 2015; formalizing Harel 1987) | Legal configurations; RTC microstep/macrostep execution; pure `cond` guards; `<invoke>`/`<finalize>` zero-shared-state sub-machines with automatic exit-cancellation; deep `<history>`. | Pure side-effect-free transition guards over typed artifacts; zero-shared-state sub-calls with automatic cancellation when a parent state exits; modeling runtime errors as typed transition inputs. | Implementing full SCXML microstep/macrostep interpreters, untyped global `datamodel`, or silent document-order conflict preemption for coarse LLM workflows. |
| **Temporal** (2026) | Event-sourced deterministic workflow replay vs. memoized non-deterministic Activities (explicitly including LLMs & I/O); `@validator`-gated Updates; Parent Close Policies. | Strict separation between deterministic control-flow code and non-deterministic LLM/tool Activities; validating external human inputs before committing to state; explicit parent-close policies. | Implementing a full deterministic event-replay engine when atomic disk state snapshots suffice for v1; mixing LLM calls into transition guard logic. |
| **LangGraph** (2026) & **Restate** (2026) | Pregel/BSP super-steps; per-channel typed reducers + `Overwrite` resets; `Send` fan-out; Restate Signal / Awakeable / Promise triad. | Typed reducers for merging parallel region outputs (explicitly resetting retry buffers between iterations); distinguishing one-shot approval tokens (Awakeables) from steering messages (Signals). | Exception-based mid-node `interrupt()` replay (swallowed by `except Exception`, duplicates pre-interrupt side effects, index-corrupts conditional/looped interrupts). |
| **Pydantic Graph** (2026) | `BaseNode[StateT, DepsT, RunEndT]` with return-type unions statically declaring legal edges; separates serializable `state` from injected `deps`. | Static return-type checking of legal outgoing transitions; strict separation between serializable checkpoint state and non-serializable runtime capabilities. | Over-graphing simple linear workflows (*"don't use a nail gun unless you need one"*). |
| **Plotkin & Pretnar** (LMCS 2013) | Algebraic effects and parameter-passing handlers (I/O mediation, budget/timeout threading, transactional rollback). | Conceptual separation where workers emit pure typed step outcomes (`Escalate`, `PushSubflow`, `Artifact`) and a single outer runtime/Master interprets them alongside budget and rollback policies. | Treating step-boundary tagged-union returns as true delimited-continuation handlers, or allowing untrusted agents to define control handlers. |
| **Miller** (2006) & **CaMeL** (Debenedetti et al., 2025) | Object-capability attenuation & Caretaker auto-revocation; Dual-LLM + DFG provenance/value-capability policies (`300 → 0` attacks on Gemini 2.5 Pro, `77%` vs. `84%` utility). | Least-privilege per-state tool allowlists revoked on state exit; redacting untrusted tool/web errors to typed error codes before returning to the Master Agent; explicit `Result` types. | Relying on prompts alone for tool confinement; claiming CaMeL-grade prompt-injection security from lightweight tags without a dual-LLM DFG interpreter; coarse approval gates causing user fatigue. |
| **Huang et al.** (ICLR 2024), **Madaan** (NeurIPS 2023), **Shinn** (NeurIPS 2023), **Liang** (EMNLP 2024), **Du** (ICML 2024) | Intrinsic self-critique degrades every tested LLM; Rust accuracy drops `60% → 52%` without tests; `16.3%` weak-test FP trap; `94%` math rubber-stamping; `20%` refiner regressions; multi-aspect oscillation; >2 debaters hurt (`84.4 → 82.9`); adaptive break beats fixed rounds. | Grounded verification before/alongside fresh-context critique; falsifiable defect citations; preserving prior versions with monotonic non-regression on code checks; bounded reflection memory (`Ω ≤ 3`); adaptive early break capped at `2–3` rounds. | Ungrounded self-review loops; blindly keeping the last revision; >2 free-form debaters passing full transcripts; forced-disagreement prompts; self-authored sole tests without independent verification. |
| **Anthropic** (2024–2025), **SWE-agent** (NeurIPS 2024), **OpenHands** (ICLR 2025) | Code-orchestrated workflows vs. open agents; immutable JSON acceptance specs + E2E verification; artifact-reference passing; `15×` multi-agent token cost (`90%` parallel speedup); inline edit linting (`+3.0pp`, preventing `23.4%` cascading edit failures); windowed observations (`+3.0pp`). | Artifact-reference passing on disk (no raw transcript forwarding); immutable JSON acceptance checklists; selective parallelism only for high-value decomposable steps; inline syntax/lint guards; early stall detection. | Parallelizing cheap sequential steps (`15×` cost); forwarding full transcripts across hops; letting workers mutate acceptance criteria. |
| **Empirical Review & Friction Audits** | 32-trial double-blind code-review benchmark: Atomic Findings + factual CI tool gates (without author non-goals) cut prod ΔLOC `-63%` (`+58.4 → +21.4`) with `16/16` recall, whereas author non-goals caused anchoring bias (`3/4` leaky recall). 1,380-conversation friction audit: `3,826` shell-read and `1,688` inline-Python prompt-rule decay events. | Require Atomic Findings (no drop-in rewrite diffs) + factual CI gates only + zero author non-goals in every review state; keep per-state toolsets small (`< 15` tools); enforce zero-exception invariants in hooks and schemas rather than prose. | Drop-in rewrite diffs from reviewers; author-framed non-goal steering; bloating always-loaded agent instructions. |

---

## 5. Consolidated Failure-Mode & Prevention Matrix

| Failure Mode | Primary Evidence | Harness Prevention Mechanism |
| :--- | :--- | :--- |
| **Intrinsic self-critique degradation** | Huang '24 (`Correct → Incorrect` > fixes); Shinn '23 (Rust `60% → 52%` without tests) | Gate code stages on deterministic behavioral oracles; gate non-code stages on tool-grounded fresh-context verification; never run ungrounded self-review |
| **Weak-oracle premature victory** | Shinn '23 (`16.3%` MBPP FP); Anthropic '25 (unit tests miss E2E) | Enforce `ZERO_TESTS_RAN`, masked-failure, and skip-delta anti-cheat checks outside producer trust boundaries; require behavioral verification before `Execute` converges |
| **Multi-aspect oscillation & regressions** | Madaan '23 (`11 → 17 → 12 → 17`; `20%` new bugs introduced) | Versioned immutable artifacts on disk; monotonic non-regression guard on code checks (commit-scoped rollback on regression); cycle/oscillation detection and `LockedInvariant` checks |
| **Reviewer bloat vs. anchoring blindness** | 32-trial double-blind review benchmark (`+58.4` ΔLOC on rewrite diffs; `3/4` leaky recall with author non-goals) | Atomic Findings contract (no rewrite diffs), factual CI tool-gate context only, zero author-framed non-goal steering |
| **Critique laundering & rubber-stamping** | Madaan '23 (`94%` math rubber-stamp); Ironclad Goldfish principle | Kernel/Master exposes raw typed `ReviewVerdict` JSON verbatim to humans; require falsifiable evidence (`file:line` or violated invariant) and `DeclinedToJudge` abstention option |
| **Mid-node interrupt replay corruption** | LangGraph & Temporal docs | No mid-activity interrupts; human pauses happen exclusively as explicit `PausedForHuman` wait states at checkpointed step boundaries |
| **Fail-open hook & capability bypass** | Miller '06; CaMeL '25 | Pair read-only `tools` allowlists with OS `read_only_sandbox: true` + `disable_sandbox_bypass: true` + fail-closed `PreToolUse` hooks; redact untrusted errors to typed codes |
| **Orphaned subflows & sibling cancellation** | SCXML §6.4 | Cancel child subflows on parent state exit; isolate parallel critic shards (`return_exceptions=True`) so one failing lens does not kill healthy siblings |
| **Context rot & "game of telephone"** | Anthropic '25; SWE-agent '24 (`+3.0pp` windowed obs) | Pass bounded versioned artifacts (never raw producer transcripts); bound reflection history (`Ω ≤ 3`); cap per-state toolsets (`< 15` tools) |
| **Runaway loops & token burn** | Anthropic '25 (`15×` multi-agent cost); SWE-agent '24 (median `12` vs. `21` steps) | Bounded per-stage iteration cap (default `3`), adaptive early break on zero blocking findings, Tier-3 fast-path, and explicit wall-clock budget caps |

---

## 6. Settled Architectural Decisions Carried Into Phase 3

1. **Runtime substrate & language:** Compiled **Rust (Edition 2024)** effect-yielding binary (`nomaton`) using standard crates (`serde`, `serde_json`, `schemars`, `serde-saphyr`, `petgraph`, `thiserror`, `clap`, `strum`, `sha2`, `regex`, `tempfile`, `fs2`, `tracing`, `tracing-subscriber`; dev-deps: `proptest`, `insta`, `rstest`, `assert_cmd`, `pretty_assertions`; plus `cargo-nextest` oracle support), paired with a thin async Python host shim and Tier-0 Declarative YAML agent profiles.
2. **Portability & packaging:** Works across standalone Linux and macOS workstation repositories; packaged via Cargo + Nix, with environment-specific agent overlays cleanly isolated from generic profiles.
3. **Complexity budget & Master I/O:** Snapshot-checkpointed typed state machine with bounded pushdown sub-calls (`max_depth = 3`); defer an in-workflow `master_proxy` in v1 (start with upfront `human_decisions` briefing + step-boundary exit).
4. **Threat-model scope:** v1 targets ambient authority and prompt-rule decay (Tier-0 platform stripping + OS `read_only_sandbox` + compiled fail-closed `PreToolUse` hooks + OS-isolated external `run_dir`), deferring CaMeL-grade untrusted-input prompt-injection defenses.
5. **Initial slice & budgets:** 3-stage vertical slice (`Research → Design → Execute` + pushdown `Spike` / targeted sub-workflows), Tier-3 fast-path (`<40` LOC / `<300` words + green tests), `max_rounds = 3`, `max_concurrency = 3`, `Ω ≤ 3`, `< 15` tools/state, wall-clock budget caps, validated against controlled Baseline 1 and compute-matched Baseline 2 benchmarks.

---

## References

1. [Harel — *Statecharts: A Visual Formalism for Complex Systems* (Science of Computer Programming, 1987)](https://doi.org/10.1016/0167-6423%2887%2990035-9) — Foundational formalism for hierarchical and orthogonal state machines (`METADATA_ONLY`; execution semantics verified normatively via W3C SCXML below).
2. [Barnett et al. — *State Chart XML (SCXML): State Machine Notation for Control Abstraction* (W3C Recommendation, 2015)](https://www.w3.org/TR/scxml/) — Normative semantics for legal state configurations, RTC microsteps/macrosteps, pure side-effect-free guards, deep history, and zero-shared-state `<invoke>`/`<finalize>` sub-machines with automatic exit-cancellation.
3. [Temporal — *Workflows, Activities, Child Workflows, and Python SDK Message Passing* (2026)](https://docs.temporal.io/workflows) — Durable execution separating deterministic event-sourced replay from memoized non-deterministic Activities (including LLM calls), `@validator`-gated Updates, and Parent Close Policies.
4. [LangGraph — *Graph API, Interrupts, and Subgraphs* (2026)](https://docs.langchain.com/oss/python/langgraph/graph-api) — Pregel/BSP super-steps, typed channel reducers (`Overwrite`), dynamic `Send` fan-out, subgraph memory scopes, and documented pitfalls of exception-based mid-node `interrupt()` replay.
5. [Restate — *Actions & Durable Building Blocks* (2026)](https://docs.restate.dev/foundations/actions) — Journaled durable steps, zero-compute timers, and the clean triad separating reusable Signals, one-shot Awakeables, and resolve-once Promises.
6. [Pydantic — *Pydantic Graph Documentation* (2026)](https://pydantic.dev/docs/ai/graph/graph/) — Statically type-checked transition graphs via return-type unions (`BaseNode[StateT, DepsT, RunEndT]`) and separation of serializable state from runtime dependencies.
7. [Plotkin & Pretnar — *Handling Algebraic Effects* (LMCS 2013, arXiv:1312.1399)](https://arxiv.org/abs/1312.1399) — Formal semantics of effect operations and parameter-passing handlers unifying I/O mediation, budget/timeout tracking, and transactional rollback.
8. [Miller — *Robust Composition: Towards a Unified Approach to Access Control and Concurrency Control* (Johns Hopkins PhD Thesis, 2006)](http://www.erights.org/talks/thesis/markm-thesis.pdf) — Object-capability (ocap) security model, authority attenuation via facets/Caretaker auto-revocation, and turn-based vat isolation.
9. [Debenedetti et al. — *Defeating Prompt Injections by Design (CaMeL)* (arXiv:2503.18813, 2025)](https://arxiv.org/abs/2503.18813) — Control/data-flow separation and value-level capability policies (`300 → 0` attacks on Gemini 2.5 Pro), plus systematic analysis of data-to-control hijacks and untrusted error-channel redaction.
10. [Huang et al. — *Large Language Models Cannot Self-Correct Reasoning Yet* (ICLR 2024, arXiv:2310.01798)](https://arxiv.org/abs/2310.01798) — Proves intrinsic self-correction consistently degrades reasoning without external grounded feedback and exposes oracle/prompt/compute confounds in prior literature.
11. [Madaan et al. — *Self-Refine: Iterative Refinement with Self-Feedback* (NeurIPS 2023, arXiv:2303.17651)](https://arxiv.org/abs/2303.17651) — Actionable critique outperforms generic feedback, while quantifying `94%` math rubber-stamping, multi-aspect oscillation (`argmax` mitigation), and `20%` regression introduction.
12. [Shinn et al. — *Reflexion: Language Agents with Verbal Reinforcement Learning* (NeurIPS 2023, arXiv:2303.11366)](https://arxiv.org/abs/2303.11366) — Verbal reflection improves coding only with test execution (`68%` vs. `52%` without tests), and quantifies the `16.3%` weak-oracle false-positive trap plus bounded episodic memory (`Ω = 1–3`).
13. [Liang et al. — *Encouraging Divergent Thinking in Large Language Models through Multi-Agent Debate* (EMNLP 2024, arXiv:2305.19118)](https://arxiv.org/abs/2305.19118) — Defines Degeneration-of-Thought and quantifies judge self-preference bias, >2 debater degradation, forced-disagreement polarization, and superiority of adaptive early break over fixed rounds.
14. [Du et al. — *Improving Factuality and Reasoning in Language Models through Multiagent Debate* (ICML 2024, arXiv:2305.14325)](https://arxiv.org/abs/2305.14325) — Summarized peer critiques outperform raw transcript concatenation, while warning of convergence onto confident wrong consensus.
15. [Anthropic Engineering — *Building Effective Agents* (Dec 2024)](https://www.anthropic.com/research/building-effective-agents) — Distinction between code-orchestrated workflows and autonomous agents, programmatic gates, and poka-yoke ACI design.
16. [Anthropic Engineering — *Effective Harnesses for Long-Running Agents* (Nov 2025)](https://www.anthropic.com/research/effective-harnesses-for-long-running-agents) — Initializer + incremental worker harness with immutable JSON feature checklists, progress logs, and mandatory E2E verification.
17. [Anthropic Engineering — *How We Built Our Multi-Agent Research System* (Jun 2025)](https://www.anthropic.com/research/multi-agent-research-system) — Multi-agent scaling economics (`15×` token cost, `90.2%` gain, `90%` parallel speedup), artifact-reference passing, and explicit delegation contracts.
18. [Yang et al. — *SWE-agent: Agent-Computer Interfaces Enable Automated Software Engineering* (NeurIPS 2024, arXiv:2405.15793)](https://arxiv.org/abs/2405.15793) — Ablation-verified ACI guardrails: inline edit linting (`+3.0pp`, preventing `23.4%` cascading failures), observation windowing (`+3.0pp`), capped summarized search (`+6.0pp`), and early-stall step distributions.
19. [Wang et al. — *OpenHands: An Open Platform for AI Software Developers as Generalist Agents* (ICLR 2025, arXiv:2407.16741)](https://arxiv.org/abs/2407.16741) — Clean three-layer separation of Agent, append-only Event Stream, and sandboxed Action Runtime with first-class `AgentDelegateAction`.
20. **Graph, Truth Maintenance & Provenance Foundations:**
    - [W3C — *PROV-DM: The PROV Data Model* (W3C Recommendation, 2013)](https://www.w3.org/TR/prov-dm/) — Entity/activity/generation/usage/invalidation/derivation relations (`wasGeneratedBy`, `used`, `wasInvalidatedBy`, `wasDerivedFrom`, `prov:Revision`, §5.1.3–5.1.4, §5.1.8, §5.2.1–5.2.2).
    - Salsa Book — [*Overview*](https://salsa-rs.github.io/salsa/overview.html) & [*The "Red-Green" Algorithm*](https://salsa-rs.github.io/salsa/reference/algorithm.html) — Deterministic-query requirement and revision *backdating* (early cutoff) algorithm.
    - [Doyle — *A Truth Maintenance System* (Artificial Intelligence, 1979)](https://doi.org/10.1016/0004-3702%2879%2990008-0) & [de Kleer — *An Assumption-based TMS* (Artificial Intelligence, 1986)](https://doi.org/10.1016/0004-3702%2886%2990080-9) — Single-context JTMS justifications (`IN`-list conjunctions) vs. multi-world ATMS assumption environments.
    - [Mokhov, Mitchell & Peyton Jones — *Build Systems à la Carte* (Proceedings of the ACM on Programming Languages, 2018)](https://doi.org/10.1145/3236774) — Systematic framework for developing and comparing build systems.
    - [Hecht & Ullman — *Characterizations of Reducible Flow Graphs* (JACM, 1974)](https://doi.org/10.1145/321832.321835), [Bourdoncle — *Efficient Chaotic Iteration Strategies with Widenings* (LNCS, DOI metadata 2006)](https://doi.org/10.1007/BFb0039704), [van der Aalst — *Verification of Workflow Nets* (LNCS, 1997)](https://doi.org/10.1007/3-540-63139-9_48), & Cooper et al. — dominance algorithm cited by [`petgraph::algo::dominators::simple_fast`](https://docs.rs/petgraph/0.8.3/petgraph/algo/dominators/fn.simple_fast.html) — Reducible single-entry natural loops (unique back-edges where target dominates source), hierarchical WTO loop-header bounding, and workflow-net soundness.
21. **Modern Rust Agent & Tooling Ecosystem:** [`cargo-nextest`](https://nexte.st/), [`agent-client-protocol` (ACP)](https://agentclientprotocol.com/), [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk), [`ast-grep`](https://ast-grep.github.io/), [`petgraph 0.8.3`](https://docs.rs/petgraph/0.8.3/petgraph/), [`daggy 0.9.0`](https://docs.rs/daggy/0.9.0/daggy/), [`proptest`](https://docs.rs/proptest/), [`serde-saphyr`](https://crates.io/crates/serde-saphyr), [`schemars 1.0`](https://docs.rs/schemars/1.0/), and [Block `goose`](https://github.com/aaif-goose/goose).
