# 01. Scope & Requirements: Deterministic Bounded Automaton Harness (`nomaton`)

**Status:** Phase 1 requirements settled; Phase 2 primary-source research complete (see [02_research_and_references.md](02_research_and_references.md)); Phase 3 Rust architecture converged (see [03_architecture_and_plan.md](03_architecture_and_plan.md)).  
**Terms:** *RICR* = Robust, Idiomatic, Coherent, Readable. *CUJ* = Critical User Journey.

---

## 1. Problem Statement

Prompt-only engineering workflows rely on LLM discipline rather than an explicit runtime harness. In autonomous and asynchronous coding-agent execution, this creates four structural failure modes:

1. **Late defect discovery:** Independent review happens once near the end, after flawed requirements, research gaps, or architectural mistakes have already compounded into implementation code.
2. **Unnecessary human interruptions:** Fixed end-of-phase checkpoints pause execution even when choices follow directly from data and first principles.
3. **Ambient authority & prompt decay:** Every phase inherits the full ambient toolset and relies on prompt rules that decay across long sessions (`3,826` shell-read violations and `1,688` inline-Python violations observed across an empirical audit of `1,380` local coding-agent conversations).
4. **Soft, unverified contracts:** States, transitions, required inputs, produced artifacts, convergence criteria, and loop bounds exist only in prose rather than machine-checked schemas.

---

## 2. Core Primitives & Functional Requirements

`nomaton` models engineering work as a **general, explicit bounded automaton** built from six first-class primitives:

| Primitive | Requirement |
| :--- | :--- |
| **States** | Named workflow nodes declaring typed inputs, produced artifact contracts, stage verification checks, and a strict **capability envelope** (`role`, allowed `tools`, `permissions` / sandbox level). |
| **Transitions** | Guarded, artifact-driven edges evaluated over typed artifacts and reviewer verdicts (advance, refine, push sub-workflow, or escalate)—never opaque prose. |
| **Artifacts** | Versioned, schema-validated deliverables persisted on disk and passed by reference between states (eliminating transcript copy-paste degradation). |
| **Parallel / Async Regions** | Concurrent state execution (e.g., parallel research tracks, per-core-idea + holistic independent review lenses) whose artifacts join via typed reducers before the next transition. |
| **Pushdown Call Stack + Durable Memory** | Two distinct state stores: a **call stack** allowing any state to push a scoped nested sub-workflow and pop a typed artifact back to the caller, plus a **durable memory ledger** holding cross-frame facts, user-validated decisions, constraints, and deferred options so settled questions are never re-asked. |
| **Central Orchestrator / Master Agent** | The **sole human I/O boundary**. Isolated worker and reviewer states cannot contact the user directly; they raise structured questions or escalations upward. The Master Agent answers everything derivable from data, memory, and first principles locally, and persists any human answers back into memory. |

### Per-Stage Fixed-Point Convergence Loop

Every stage runs an embedded convergence loop (`produce/refine → stage checks → independent fresh-context review → converge or escalate`), eliminating the need for a monolithic late review phase:

- **Stage-appropriate grounded verification:**
  - **Code stages (`Execute`, `Cleanup`):** Deterministic behavioral oracles (compilers, unit/E2E tests, linters, type checkers) run before or alongside independent LLM critique, enabling objective monotonic non-regression.
  - **Non-code stages (`Scope`, `Research`, `Design`):** Syntactic checks (schema, links, Mermaid syntax) paired with tool-grounded verification by fresh-context critics (verifying code claims, citations, requirements traceability, and silent assumptions).
- **Independent review lenses & anti-theater filtering:** Design review checks architecture from first principles (Occam's Razor, RICR, pit of success, *"first-citizen integration vs. patching"*); implementation review splits into independent **per-core-idea**, **holistic**, and **first-citizen** reviewers emitting **Atomic Findings** (no drop-in rewrite diffs) briefed with factual CI tool gates only (zero author-framed non-goals). Parallel findings pass through a deterministic Inquisitor filter (worktree grounding, symlink confinement) and `P0–P3` repair-order sorting before feeding the producer, while raw critic verdicts (including abstentions and silent escalation flags) remain preserved verbatim for human inspection (*Ironclad Goldfish*).
- **Out-of-band anti-cheat & anti-churn termination:** Deterministic anti-cheat checks verify non-zero test execution, unauthorized skip/ignore deltas, artifact SHA-256 freshness, and baseline test immutability outside the producer's trust boundary. Termination enforces explicit severity tiers (`BLOCKING` vs. `NON-BLOCKING`), lexicographic progress, locked invariants, commit-scoped rollback on code regressions, oscillation/cycle detection, infra-vs-logic fault separation, and a hard per-stage iteration cap.
- **Assumption-Justification DAG & targeted upstream re-entry (roadmap track):** Making choices, assumptions, and inference chains first-class directed acyclic structures (with W3C PROV-DM lineage and Salsa-style early-cutoff backdating) lets upstream assumption changes invalidate only the minimal affected `Suspect` frontier rather than patching blindly or redoing unaffected stages (tracked in [ROADMAP.md](../ROADMAP.md)).

### Exception-Only Human Escalation Rubric

The Master Agent leads autonomously from data and first principles (recording decisions in memory for traceability) and pauses for human alignment **only** when one of four conditions fires:

1. **Product decision:** A user-facing behavior, policy, or priority call not derivable from first principles.
2. **Major technical or organizational decision:** High-impact trade-off with no clear RICR answer from first principles.
3. **Adding complexity:** Any change that materially adds architectural complexity, new abstractions, or surface area—must first document *why* the added complexity is RICR and validate with the user.
4. **Non-convergence / broken invariant:** Stage hits its iteration cap, oscillates, or invalidates an earlier user-validated decision.

### Terminal Learnings Discipline

Post-run learnings must be **generalizable**, placed at the **right scope** (narrowest deterministic or on-demand surface), and **discoverable** without bloating always-loaded agent context—independently reviewed before persisting.

---

## 3. Explicit Non-Goals (v1)

- **Not a general-purpose distributed workflow engine** replacing Temporal or cluster schedulers: v1 targets single-user local and asynchronous workstation engineering tasks with durable state on disk.
- **Not a prompt-only skill wrapper:** Prompt conventions without machine-checked schemas, deterministic transitions, and real per-state tool/sandbox boundaries do not meet the bar.
- **Not an autonomous external-side-effect bot:** Production pull-request submission, external issue-tracker mutations, and external notifications remain gated behind the Master Agent human I/O boundary.

---

## 4. Settled Architectural Boundaries

- **Portability:** Standalone Rust/Nix repository that works across local workstation repositories (Rust, Nix, and Python projects), with environment-specific agent overlays cleanly separated from generic portable profiles.
- **Implementation stack:** Idiomatic Rust (Edition 2024) using standard ecosystem crates (`serde`, `serde_json`, `schemars`, `serde-saphyr`, `petgraph`, `thiserror`, `clap`, `strum`, `sha2`, `regex`, `tempfile`, `fs2`, `tracing`, `tracing-subscriber`; dev-deps: `proptest`, `insta`, `rstest`, `assert_cmd`, `pretty_assertions`; plus `cargo-nextest` oracle support) packaged via Cargo and Nix, paired with a minimal async Python host effect-runner shim and Tier-0 Declarative YAML agent profiles.
- **Exploration-first cadence:** Complete requirements, primary-source research, CUJs/design, and a live walking skeleton before building out the full engine.
- **Reviewer output contract:** Independent reviewers emit structured Atomic Findings (no drop-in rewrite diffs) with factual CI tool-gate context only and zero author-framed non-goal steering, grounded in a 32-trial double-blind code-review benchmark.
- **v1 scope boundaries:** Confinement targets ambient authority and prompt-rule decay (deferring CaMeL-grade untrusted-input prompt-injection defenses); v1 starts with a 3-stage vertical slice (`Research → Design → Execute`, plus pushdown `Spike` / targeted sub-workflows) and defers an in-workflow `master_proxy` until telemetry proves upfront `human_decisions` briefing + step-boundary exit causes frequent routine interruptions.
