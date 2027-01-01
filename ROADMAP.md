# Nomaton Roadmap

Single source of truth for deferred verification, parsing, configuration, and architecture items in `nomaton`. Items here carry an explicit promotion trigger rather than fixed implementation mandates; promote an item only when its trigger fires.

## Verification & Oracle Pipeline

- **Structured streaming Nix log parsing (`--log-format internal-json`):**
  - *Current:* `NixFlakeCheck` invokes `nix flake check` with default plain-text logging and counts unique `^checking derivation checks\.` lines on `stderr` in [parsers.rs](src/verify/parsers.rs), bounded by the 1 MiB rolling-tail pipe cap (`MAX_ORACLE_OUTPUT_BYTES` in [runner.rs](src/verify/runner.rs)). Plain text stays directly readable in producer feedback and avoids emitting voluminous `@nix` event lines into the tail buffer.
  - *Target:* Stream-parse `--log-format internal-json` (`@nix` JSON lines) directly inside the pipe reader so early derivation counts survive arbitrarily large logs, while rendering concise human-readable diagnostics for failing producer feedback.
  - *Promotion trigger:* A real flake's `stderr` exceeds 1 MiB and drops `checking derivation` lines, or Nix plain-text progress output drifts across a supported Nix release.

- **Nix `--keep-going` partial-pass tracking:**
  - *Current:* `OracleCounts::FlakeCheck::passed_count` returns `0` whenever `nix flake check` exits non-zero or times out, matching `cargo test` compile failures so aborted mid-evaluation runs cannot inflate `passing_checks` or suppress rollback.
  - *Target:* Pass `--keep-going` and count only derivations that actually succeeded (paired with structured log parsing) so failed Nix rounds support granular partial-pass regression comparison against `best_passing_checks`.
  - *Promotion trigger:* Failed Nix rounds routinely need partial-pass regression comparison instead of `0`-on-failure rollback.

- **`EvalOnly` variant for `nix flake check --no-build`:**
  - *Current:* `OracleKind` provides `RustTest`, `Pytest`, `NixFlakeCheck`, and `ExitCode` ([graph.rs](src/model/graph.rs)). Callers passing `nix flake check --no-build` via `--oracle-file` tag it `exit_code`, which enforces exit status `0` while keeping `verifies_tests` `false` (Tier-3 off).
  - *Target:* Add a dedicated `EvalOnly` variant tracking evaluated derivations without marking them as executed behavioral tests.
  - *Promotion trigger:* A workflow requires `ZeroTestsRan` or evaluated-check-count regression checks specifically for `--no-build` runs.

- **Latching `min_executed_tests` across passing rounds:**
  - *Current:* `check_anti_cheat` enforces `executed_count() >= 1` uniformly across `TestSuite` and `FlakeCheck` ([anticheat.rs](src/verify/anticheat.rs)), and `evaluate_oracle_round` bypasses regression checks when all oracles pass ([converge.rs](src/engine/converge.rs)). Dropping most existing checks while leaving at least one passing check is not yet rejected automatically.
  - *Target:* Latch the initial passing `executed_count()` per oracle command in `RunCheckpoint` with an explicit authorization path for legitimate test consolidation.
  - *Promotion trigger:* A run converges by deleting existing tests or flake checks, or before scaling unattended autonomous execution.

- **Multi-ecosystem workspace detection:**
  - *Current:* `detect_workspace_ecosystem` in [parsers.rs](src/verify/parsers.rs) uses first-match-wins precedence (`Cargo.toml` > Python markers > `flake.nix`). Hybrid repositories run only the highest-precedence default unless overridden via `--oracle-file`.
  - *Target:* Return the ordered set of matching ecosystems (or compose their default oracles deterministically) when multiple markers are present.
  - *Promotion trigger:* First hybrid repository (for example, `Cargo.toml` + `flake.nix` or `pyproject.toml` + `flake.nix`) where first-match-wins selects the wrong default suite.

- **`Sandboxed` vs. `Host` oracle profiles and repository-level oracle config:**
  - *Current:* `default_oracles_for_ecosystem` returns a single fail-closed behavioral default per ecosystem; callers override it per run with `--oracle-file` (or `oracle_file` in [workflow.json](plugin/workflows/nomaton/workflow.json)) when adding linters (`clippy`, `ruff`, `ty`, `rumdl`) or running inside daemon-less sandboxes.
  - *Target:* Support explicit, opt-in repository-level oracle configuration and named execution profiles (for example, `sandboxed` vs. `host`) without implicit ambient-socket probing.
  - *Promotion trigger:* Two or more ecosystems require split sandbox/host defaults or per-repository linter suites across repeated runs.

- **Shell-free recursive `.nix` syntax runner:**
  - *Current:* `run_oracle_command` executes `{program, args}` directly without shell expansion ([runner.rs](src/verify/runner.rs)). Daemon-less offline runs that want syntax checks across all modules in a flake supply an `exit_code` command via `--oracle-file` (such as a repo check script, `nixfmt --check`, or a `sh -c` invocation over `nix-instantiate --parse`).
  - *Target:* Provide a dedicated, shell-free recursive `.nix` parser runner honoring VCS ignore rules, skipping symlinks/build outputs, and keeping `ExitCode` verification semantics (Tier-3 off).
  - *Promotion trigger:* Routine daemon-less Nix runs experience recurring `--oracle-file` boilerplate friction or miss unparsed non-root modules.

## To Investigate & Validate

- **Scope of `InfraFaultKind::OracleUnavailable` for offline cache and config failures:**
  - *Current:* `oracle_unavailable_detail` ([fault.rs](src/verify/fault.rs)) intentionally covers only structured OS spawn errors (`OracleSpawnError::{NotFound, PermissionDenied}` inside `OracleExitStatus::SpawnFailed`) and the Nix daemon-socket connection error on `stderr`, avoiding a broad cross-tool stderr regex catalog. Cold offline-cache errors (such as missing cached Rust crates or uncached Nix flake inputs in `--offline` mode) and custom `--oracle-file` commands that omit `--extra-experimental-features` still surface as normal oracle failures.
  - *Investigate:* Whether empirical runs show recurring wasted rounds on cold offline caches or disabled Nix experimental features in custom overrides, and whether those can be classified narrowly (or via structured exit diagnostics) without misclassifying genuine workspace build failures.
  - *Promotion trigger:* Repeated non-actionable producer retries caused by cold offline caches or custom-override environment errors.

- **Mid-run oracle override on `resume`:**
  - *Current:* `nomaton resume` supports a dedicated `ResumeInput::RetryInfra` variant ([ipc.rs](src/ipc.rs)) that clears `InfraPaused` without recording a synthetic human decision. There is still no mid-run `--oracle-file` swap on `resume`; after an `OracleUnavailable` pause, callers either restore the daemon/binary and resume with `retry_infra`, or start a fresh `run_dir` with `--oracle-file`.
  - *Investigate:* Whether a documented host-side oracle handoff or mid-run override is warranted without weakening the immutable run-time oracle contract.
  - *Promotion trigger:* Recurring need to switch oracle configurations mid-run rather than restarting with `--oracle-file`.

- **Conditional state-graph routing guard (`OnRoute`) and environment overlays:**
  - *Current:* `TransitionGuard` supports `Always` and `StageConverged` only; `plugin/agents/` ships only generic profiles.
  - *Target:* Add an explicit conditional routing guard (`OnRoute`) and `plugin/profiles/<env>/` overlays (plus signed release artifacts via `_pkg.nix`) once real runs justify them.
  - *Promotion trigger:* Dogfood runs demonstrate concrete multi-branch routing needs or environment-specific tool overlay requirements.

- **Typed stage execution policies — `RevisionGranularity` and `ValidationCadence`:**
  - *Current:* `StageConfig` binds each `Code`/`NonCode` stage to the fixed 5 Tier-0 `AgentType` profiles and exposes typed `ScopePosture` (`surgical`, `refactor_permitted`, `exploratory`) ([graph.rs](src/model/graph.rs), [presets.rs](src/presets.rs)), while every critique round reviews the full cumulative diff or deliverable and converges at stage boundaries.
  - *Investigate:* Two orthogonal policy axes remain deferred: (1) `RevisionGranularity` (`IncrementalDelta` vs. cumulative review)—in a paired 32-trial live benchmark over stateless clean-room critics, presenting only incremental deltas dropped Round-1 deleted-API recall from `6/6` to `0/6` lenses and increased wall-clock latency `1.61×` (`4/4` pairs) because stateless critics spent extra tool calls reconstructing prior-round context; incremental deltas make sense only when paired with stateful/warm round-1 reviewers that retain round-1 context; and (2) `ValidationCadence` (per-unit human/critic checkpoints vs. stage-level convergence).
  - *Promotion trigger:* Stateful or warm multi-round critic sessions justify incremental delta handoff without losing cumulative deletion recall, or multi-unit workflows demonstrate concrete value from mid-stage per-unit checkpoints beyond `PushSubflow`.

- **Empirical validation of Layer 2 semantic scope on larger multi-file repositories:**
  - *Current:* Pure Layer 3 worktree grounding, `DismissalReason::SymlinkTarget`, `ScopePosture`, pre-critique `check_anti_cheat`, and explicit tracking of unrelated pre-existing defects and wrong abstractions in `silent_escalation_flags` are live. In a preregistered double-blind paired live benchmark across `32` opaque trials (`96` critic invocations), clean-diff false-positive rate was `0/8` (`0%`) under both Radius-0 and pure Layer 3 grounding, audited tracking of unlabeled pre-existing defects in `silent_escalation_flags` rose from `1/8` (`1/24` lenses) to `8/8` (`24/24` lenses; paired McNemar `p = 0.0156`), and `18/18` grounded out-of-hunk `S1Critical` findings survived instead of being dismissed as `out_of_diff_radius`.
  - *Investigate:* Measure false-positive rate and `S1Critical`-only out-of-hunk recall on larger sprawling repositories with high pre-existing defect density, and evaluate whether unrelated follow-up findings need structured records beyond free-form `silent_escalation_flags` strings.
  - *Promotion trigger:* Real sprawling multi-file runs show recurring false-positive blocking verdicts on pre-existing code, or consumers need machine-parsed follow-up records (file, symbol, and category) rather than plain `silent_escalation_flags`.

- **`DocCheck` producer rubric hints, Mermaid operator parsing, and researcher length guidance:**
  - *Current:* `build_producer_rubric` ([prompts.rs](src/engine/prompts.rs)) surfaces only `DocCheck::RequiredHeadings` (omitting `DocCheck::Links` workspace-relative requirements and `DocCheck::Mermaid` label constraints), `check_mermaid_blocks` ([markdown.rs](src/verify/markdown.rs)) flags comparison/arrow operators (`>=`, `>`, `->`) inside quoted Mermaid labels as raw HTML, syntactic `DocCheck` retries consume semantic `max_rounds`, and `ARCHITECT_CONCISENESS_NOTE` applies only to `NomatonArchitect` rather than `NomatonResearcher` (which can exceed `MAX_PROMPT_EXCERPT_CHARS` = 48,000 chars and trigger `head_chars` truncation).
  - *Target:* Emit concise `DocCheck::Links` and `DocCheck::Mermaid` rubric constraints, narrow Mermaid HTML detection so quoted comparison/arrow prose is accepted, add a researcher length target below `MAX_PROMPT_EXCERPT_CHARS`, and evaluate a bounded syntactic-retry budget separate from semantic critic rounds.
  - *Promotion trigger:* Non-code stages repeatedly spend `max_rounds` on mechanical link/Mermaid formatting or produce research artifacts truncated past `MAX_PROMPT_EXCERPT_CHARS`.

- **Stage-scoped `silent_escalation_flags` pruning and `settled_questions` hygiene:**
  - *Current:* `checkpoint.silent_escalation_flags` ([state.rs](src/engine/state.rs)) is an append-only `BTreeSet` across all rounds and stages, retaining flags from superseded drafts in `Completed` output even after later rounds resolve them; `apply_human_decision` ([transitions.rs](src/engine/transitions.rs)) also appends generic breaker strings (such as `"blocking findings remain at max_rounds (3)"`) into `settled_questions`.
  - *Target:* Scope `Completed.silent_escalation_flags` to converged stage rounds and record only producer-authored escalation questions in `settled_questions`.
  - *Promotion trigger:* Multi-round runs surface resolved-draft flags as active warnings in `Completed` output or collide unrelated breaker pauses in `settled_questions`.

- **Design-to-execute workflow composition and explicit `checkpoint.workspace` in prompts:**
  - *Current:* No built-in `execute`-only preset accepts `--oracle-file` after an independently reviewed `design` run (`nomaton init` forbids combining `--graph-file` with `--oracle-file`), and `build_producer_prompt` / `build_critic_dispatches` ([prompts.rs](src/engine/prompts.rs)) omit `checkpoint.workspace`, causing isolated agents to inspect the parent host directory when `workspace` points elsewhere.
  - *Target:* Add a built-in `execute` preset (or compose `--oracle-file` cleanly with single-stage code execution) and include `checkpoint.workspace` in the shared prompt prefix.
  - *Promotion trigger:* Workflows routinely split human design review from code execution or target workspaces outside the host conversation's active directory.

- **Deferred v1 architecture items (from [01_scope_and_requirements.md](docs/01_scope_and_requirements.md) and [03_architecture_and_plan.md](docs/03_architecture_and_plan.md)):**
  - *Current:* Three non-oracle v1 boundaries remain deferred outside the core loop: an LLM-backed semantic Inquisitor (beyond deterministic worktree grounding in [inquisitor.rs](src/verify/inquisitor.rs)), an in-workflow `master_proxy` (beyond upfront `human_decisions` context and step-boundary exit), and stronger untrusted-input prompt-injection defenses (beyond ambient-authority and prompt-rule-decay confinement). Likewise, [anticheat.rs](src/verify/anticheat.rs) performs single-line diff-hunk tamper checks (rejecting deleted test definitions, added non-`#[cfg(test)]` `cfg`/`cfg_attr` attributes, skip annotations, and negative non-trivial assertion deltas) rather than running a full multi-language AST parser, leaving multi-line/semantic test weakening to Layer 2 clean-room critics; [parsers.rs](src/verify/parsers.rs) parses `cargo test` and strict `cargo-nextest` summaries under a single `OracleKind::RustTest` variant; and [vcs.rs](src/verify/vcs.rs) fails closed when a top-level mode-`160000` gitlink's `HEAD`, inner worktree, or populated state diverges instead of forcing nested submodule checkouts or recursing into sub-submodules.
  - *Investigate:* Validate each against controlled benchmark and real-run telemetry before introducing new runtime components.
  - *Promotion trigger:* Benchmark/dogfooding evidence of subtle defensive slop escaping deterministic Inquisitor + critics, frequent routine interruptions that upfront `human_decisions` briefing fails to prevent, or onboarding untrusted external-input workflows.

## Parallel Research Track: Traceable Reasoning & Argumentation Graphs

Dedicated research and parallel prototyping track for making engineering choices, assumptions, and reasoning steps first-class citizens without rushing brittle bookkeeping into v1:

- **Unified epistemic DAG, typed inference chains & assumption closure:**
  - *Current:* Producers emit free-form Markdown deliverables or workspace file diffs ([wire.rs](src/model/wire.rs)); external sources, empirical observations, hypotheses, axioms, derived properties, and engineering decisions live only in prose, and `checkpoint.json` carries no justification graph, PROV-DM lineage, or Salsa-style backdating.
  - *Working idea (unresearched):* Unify references/sources and reasoning steps into a single **epistemic DAG** whose nodes are typed claims with explicit justifications: undischarged leaves (observations, external sources, axioms, hypotheses, preference constraints), internal derived claims (lemmas/properties linked by strict deductive or defeasible inductive/heuristic inference edges), and terminal decision nodes. Treating reasoning as a compiled artifact could enable deterministic structural checks, `#print axioms`-style transitive leaf closure per decision, targeted downstream invalidation when a leaf changes, and detection of the **shared-source (diamond) illusion** where seemingly independent arguments trace back to one common source or hypothesis.
  - *Candidate distinctions to test inside that abstraction:*
    - **Source artifact vs. extracted claim:** Separating an immutable `SourceArtifact` (venue, authority, recency, locator) from the `ExtractedClaim` attributed to it would let critics or deterministic checks challenge extraction fidelity without impugning the source itself (aligning with primary-source staging).
    - **Axiom vs. hypothesis lifecycle policy:** Both are structurally undischarged leaves, potentially separated only by policy—axioms/postulates as intentionally undischarged commitments (mathematical laws, hard platform constraints, settled user decisions), versus hypotheses as tracked epistemic debt meant to be tested, discharged, or surfaced in review.
    - **Factual vs. normative leaves:** Since decisions cannot be deduced from factual claims alone, making preference/objective axioms explicit leaves in the same DAG (for example, prioritizing cold-start latency over binary size) could expose hidden value judgments alongside factual assumptions.
  - *Candidate literature leads (not yet surveyed from primary sources):*
    - **Proof assistants & LCF kernel architecture (`Lean 4`, `Rocq`, `Isabelle`):** Untrusted search (LLM producers) proposing checkable reasoning structures verified by a small trusted kernel, plus transitive axiom closure (`#print axioms`-style reporting of every unverified assumption a choice depends on).
    - **Structured defeasible argumentation (`ASPIC+`, Dung frameworks, Toulmin):** Distinguishing strict (deductive) from defeasible (inductive/heuristic) inference rules and typing critic challenges into *undermining* a premise, *undercutting* an inference step, or *rebutting* a conclusion.
    - **Safety assurance cases (`GSN` / `CAE`):** Goal → Strategy → Assumptions/Context → Evidence graphs built for independent reviewers to audit the reasoning chain itself rather than only final deliverables.
    - **Design rationale & truth maintenance (`IBIS` / `QOC`, Doyle JTMS, de Kleer ATMS, W3C PROV-DM, Salsa backdating):** Capturing non-deductive product/architecture trade-offs alongside dependency-directed invalidation and early-cutoff upstream re-entry when an assumption flips.
  - *Promotion trigger:* Parallel prototype demonstrates higher critic recall on hidden assumptions and invalid deductions/inductions (or frequent costly upstream invalidations in multi-stage dogfood runs) with acceptable schema and token overhead.

- **Credibility propagation & epistemic scoring:**
  - *Current:* Neither `checkpoint.json` nor critic findings attach epistemic status, source-authority tiers, or propagated credibility to claims or decisions.
  - *Working idea (unresearched):* Associate credibility metadata with leaves and inference steps and propagate it through the epistemic DAG. Any eventual formalism must avoid two failure modes of naive scalar multiplication: double-counting shared upstream ancestors in diamond graphs, and collapsing "zero evidence / untested hypothesis" into the same scalar (`0.5`) as "balanced conflicting evidence".
  - *Candidate formalisms to survey (not yet read from primary sources):*
    - **Provenance semirings (`Green, Karvounarakis, Tannen — PODS 2007`):** Parameterizing propagation over a commutative semiring `(K, ⊕, ⊗, 0, 1)` (`⊗` for conjunctive premises, `⊕` for alternative derivations) could decouple the DAG compiler from the scoring algebra—supporting Boolean validity, idempotent weakest-link ordinal lattices (no shared-ancestor double-counting), multiplicative chain decay, or symbolic `PosBool` provenance over the same graph.
    - **Subjective Logic (`Jøsang, 2016`):** Opinion tuples `(b, d, u, a)` with `b + d + u = 1` (belief, disbelief, uncertainty/ignorance, base rate) explicitly separate untested hypotheses (`u ≈ 1`) from contested claims (`b ≈ d`), with trust-discounting, deduction, and fusion operators (still needing lineage tracking so dependent sources are not fused as independent).
    - **Gradual bipolar argumentation (`DF-QuAD — Rago, Toni, Aurisicchio, Baroni, KR 2016`):** Propagating base scores across both support and attack edges could let producer justifications and critic challenges (`undermining`, `undercutting`, `rebutting`) compose in one graph.
    - **ATMS environments + Weighted Model Counting (`de Kleer, 1986`; `Pearl, 1988`):** Propagating symbolic minimal supporting leaf sets (DNF environments) and evaluating marginal probabilities only at query time could handle correlated diamond graphs exactly rather than double-counting shared ancestors.
  - *Open question:* Evaluate whether symbolic provenance (transitive leaf closure + strict vs. defeasible edge types) paired with an ordinal weakest-link semiring (`Verified > PrimarySource > SecondarySource > Hypothesis`) is safer than LLM-assigned continuous floats (which risk uncalibrated "math-washing"), while leaving the evaluator algebra pluggable if Subjective Logic or gradual argumentation later proves worthwhile.
  - *Promotion trigger:* Unified epistemic DAG prototypes show recurring need to rank or gate decisions by upstream evidence strength, flag fragile defeasible chains, or aggregate competing critic attacks and supporting sources.

- **Deduction-justified human questions (missing premise & decision flip):**
  - *Current:* `EscalationRequest` carries only `question`, optional free-form `context`, and `options` ([wire.rs](src/model/wire.rs)), `handle_producer_escalation` checks settled-question deduplication and deferral phrasing ([transitions.rs](src/engine/transitions.rs)), and [SKILL.md](plugin/skills/nomaton/SKILL.md) requires forwarding raw verdicts without requiring a structured justification of *what* information is missing to decide.
  - *Target:* Require every agent-to-user escalation (both `EscalationRequest` in workers and Master-Agent prompts in [SKILL.md](plugin/skills/nomaton/SKILL.md)) to state three concise fields: (1) **deduced / ruled out** — verified facts and what they eliminate; (2) **missing information** — the exact unobservable external fact, constraint, or objective weight that cannot be derived locally; and (3) **decision flip** — how each candidate answer changes the downstream choice (`if A → path 1; if B → path 2`). This acts as an active value-of-information filter before interrupting the user and exposes faulty upstream premises for direct correction (`undermining`) rather than forcing a choice among flawed options.
  - *Promotion trigger:* Dogfood or interactive runs exhibit low-signal clarifications, questions answerable from the workspace, or user answers that had to overturn an unstated premise behind the offered options.
