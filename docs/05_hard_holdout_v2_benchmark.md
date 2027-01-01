# 05. Out-of-Sample Validation Report: `nomaton` v1.1 (Hard Holdout v2)

**Builds:** `nomaton` v1.0 vs. `nomaton` v1.1 → `nomaton` v1.2 · **Predecessor:** [04_empirical_benchmark.md](04_empirical_benchmark.md)  
**Scope:** `6` quarantined Baseline 1 pilot runs (discarded from scoring) + `42` paired `v1.0` vs. `v1.1` frozen-diff critic rounds (`21` candidates × `2` real binaries = `126` critic calls) + `6` out-of-sample end-to-end `v1.1` runs (`61` child calls) = **`205/205` child transcripts matched** across 3 unseen repositories (Rust, Python, pure Nix).

> *Historical note:* These v1.0–v1.2 evaluations were recorded under the working prototype name `automaton` (retained verbatim in the original PNG figure labels) prior to renaming the project to `nomaton`.

---

## TL;DR

**Decision: `nomaton` v1.1 passed every sensitivity, specificity, and plumbing check while exposing a latent `Radius == 0` omission bug in `inquisitor.rs`; `nomaton` v1.2 fixes that bug and verifies `12/12` (`100%`, `36/36` lenses) on deterministic 42-round replay (§5), clearing `nomaton` for live dogfooding on real multi-file repositories.**

1. **Zero sensitivity loss, sharper signal, lower cost (`42` paired critic rounds):** Both `v1.0` and `v1.1` caught `12/12` (`100%`) subtle 1–2 line seeded defects unanimously (`36/36` raw critic calls each) and `3/3` (`100%`) unrequested speculative bloat injections (`9/9` each, recategorized from `spec_mismatch` to `architecture` `9/9` in `v1.1` vs. `1/9` in `v1.0`). Total raw findings fell `335 → 217` (`−35.2%`; Nix positive side blockers `23 → 4`, `−82.6%`; Nix clean surviving blockers `16 → 4`, `−75.0%`), optional hardening shifted cleanly into `silent_escalation_flags` (`79 → 147`, `+86.1%`), wall-clock fell to `0.868×` (`15/21` faster), and output tokens fell on **`21/21` pairs** (`0.858×` geometric mean, exact two-sided sign test `p = 9.5 × 10⁻⁷`).
2. **Every `v1.1` Inquisitor and budgeting fix held out-of-sample:** `missing_symbol` false dismissals dropped `9 → 0` (`8` blocking `S0`/`S1` across Rust `LeaseManager::{release,acquire_all}` and Python `BillingEngine.void_invoice`, with `0/19` qualified symbols dismissed in `v1.1`); wasted `RunCriticsParallel` retries dropped `2 → 0`; cross-lens lattice deduplication compressed kernel-counted blockers by `−46.0%` (`63 → 34`, vs. `83 → 83` in `v1.0`); and all `6/6` E2E `v1.1` runs finished `Completed` (`24/24` defects, `0/6` escalations, `0` silent truncations, `0` `missing_symbol` dismissals, `0.995×` gold production ΔLOC, `execute` converged on round 1 in `6/6`). Raising the prompt cap from `16,384` to `48,000` chars prevented silent clipping on both Nix E2E designs (`18,029` and `17,532` chars).
3. **One latent kernel bug uncovered (both `v1.0` and `v1.1`, fixed in `v1.2`):** Strict `Radius == 0` (`!lines.contains(&line_u32)`) in [inquisitor.rs](../src/verify/inquisitor.rs) previously applied to every severity. On omission defects where the critic cites the unmodified line where code is missing, the Inquisitor silently dropped **`19` `s0_blocker` findings** (`9` `v1.0`, `10` `v1.1`) across `rs_d1`, `py_d1`, `py_d2`, and one `rs_d2` lens—causing `rs_d1` (`src/reconcile.rs:20`, two lines from modified line `22`) to exit `Completed` despite `3/3` unanimous `s0_blocker` verdicts. Exempting grounded `S0Blocker` findings in `v1.2` recovers all `19` (`10 → 0` on `v1.1`, `9 → 0` on `v1.0`) without admitting any of the `21` side `s1_critical` dismissals (§5). *(Subsequent v1.3 replaced line-exact Radius-0 filtering entirely with pure Layer 3 worktree grounding + `SymlinkTarget` confinement + Layer 2 semantic `ScopePosture`.)*
4. **End-to-end ceiling persists on crisp single-spec repos (`78/78`):** The quarantined Baseline 1 pilot scored `24/24` (`100%`) across all 3 unseen repos (`109`–`491` prod ΔLOC), writing `185`–`635` lines of its own tests per workspace. Combined with v1 (`54/54`), an unlooped `Research → Design → Execute` pass saturates `78/78` (`100%`) on self-contained `≤ 400`-LOC repos with a complete written spec, reinforcing [SKILL.md](../plugin/skills/nomaton/SKILL.md)'s right-sizing guidance.

### Summary Scorecard

| Evaluation & Metric | `v1.0` (or Reference) | `v1.1` Observed | Verdict / Note |
| :--- | :---: | :---: | :--- |
| Pilot 1 B1 recall (quarantined, `n = 6`) | `24/24` (`100%`) | — | **Ceiling hit** → decoupled to critic eval |
| Critic raw targeted sensitivity (`n = 12`) | `12/12` (`36/36` lenses) | `12/12` (`36/36` lenses) | **PASS** (zero sensitivity loss) |
| Critic first-pass surviving TPR (`n = 12`) | `7/12` (`58.3%`) | `9/12` (`75.0%`) | **+16.7 pp** (`+25.0 pp` clean `RunProducer`: `6/12 → 9/12`) |
| Speculative-bloat detection (`n = 3`) | `3/3` (`1/9` `architecture`) | `3/3` (`9/9` `architecture`) | **PASS** (cleanly recategorized) |
| False `missing_symbol` dismissals | `9` (`8` `S0`/`S1`) | **`0`** (`0/19` qualified) | **PASS** (`−100%`) |
| Wasted `RunCriticsParallel` retries | `2` | **`0`** | **PASS** (`−100%`) |
| Cross-lens dedup ratio (`kernel / surv.`) | `1.000×` (`83/83`, `n = 16`) | `0.540×` (`34/63`, `n = 18`) | **PASS** (`−46.0%` blocker inflation) |
| Paired round wall-clock (`v1.1 / v1.0`) | mean `304.8s` | mean `270.0s` (`0.868×` geom.) | **PASS** (`15/21` faster; 95% CI `[0.800, 0.942]`) |
| Paired round output tokens (`v1.1 / v1.0`) | mean `132.4k` | mean `115.0k` (`0.858×` geom.) | **PASS** (`21/21` lower; `p = 9.5 × 10⁻⁷`) |
| Omission `S0Blocker` dropped (`Radius == 0`) | `9` (`13` `S1`) | `10` (`8` `S1`) → **`0` in `v1.2`** | **FIXED (`v1.2`)** (`rs_d1` flips `Completed → RunProducer`; `S1` filtering intact) |
| E2E `v1.1` completion & recall (`n = 6`) | — | `6/6` `Completed`, `24/24` | **PASS** (`0/6` escalated; CI `[0%, 45.9%]`*) |
| E2E `v1.1` prompt truncations (`> 48k`) | — | `0/6` (max `18,029` chars) | **PASS** (`6/6` slightly above `12k` soft target) |
| E2E `v1.1` prod ΔLOC vs. gold (`n = 6`) | gold `219.7` · B1 `222.7` | `212.3` (`0.995×` gold) | **PASS** (leaner than gold and Pilot 1 B1) |

\*Exact two-sided Clopper–Pearson 95% CI. Pooled with the `holdout_f4` regression check in [04_empirical_benchmark.md](04_empirical_benchmark.md) (`0/3`), `v1.1` stands at `0/9` false-positive escalations (95% CI `[0%, 33.6%]`).

---

## 1. Paired `v1.0` vs. `v1.1` Critic Evaluation (`42` Rounds)

![Defect detection funnel and finding-routing shifts comparing nomaton v1.0 and v1.1](assets/benchmark_v2/hv2_fig1_critic_funnel.png)

### Why a Decoupled Protocol?

Three disjoint, zero-dependency unseen repositories were audited by two clean-room reviewers (stripping numbered checklist hints from `ISSUE.md`, removing dead giveaway scaffolding, embedding `nixfmt`-formatted Nix sources directly, and grading against immutable baseline snapshots rather than mutable `HEAD`):

- **`hv2_f1_rs_lease_wal` (Rust, `173` gold prod ΔLOC):** Crash-safe lease manager, WAL framing, snapshot compaction, and atomic `acquire_all`. Oracle: `cargo test --offline --no-fail-fast` (`OracleKind::RustTest`).
- **`hv2_f2_py_billing_engine` (Python, `124` gold prod ΔLOC):** Banker's rounding, Hamilton allocation, mid-cycle proration, partial credit notes, and double-entry ledger. Oracle: `python3 -m unittest discover -s tests` (`OracleKind::ExitCode`, stdlib-only).
- **`hv2_f3_nix_policy_eval` (Pure Nix, `362` gold prod ΔLOC):** Recursive-namespace lazy-fixpoint `evalModules`, priority/order lattice, and conditional RBAC compiler. Oracle: `nix-instantiate --eval --strict --json tests/run.nix` + `nixfmt --check` (`OracleKind::ExitCode`).

In the quarantined anti-ceiling pilot (`k = 2` Baseline 1 runs/fixture, opaque workspace names `ws_<8hex>`), Baseline 1 scored **`24/24` (`100%`)** (Appendix A). Because a second-stage detector's recall lift is bounded by the producer's error rate $e = 1 - R_{\text{B1}}$, running 27 end-to-end trials on a saturated producer cannot measure whether `v1.1`'s anti-bloat prompts weakened critic sensitivity—and distorting small synthetic repos solely to force $R_{\text{B1}} < 60\%$ risks Goodharting toward artificial puzzles rather than real multi-file omission failures.

Following signal-detection decoupling, we froze **`21` oracle-verified candidates** and drove the **exact compiled `v1.0` and `v1.1` binaries** through a single-stage `execute` `StateGraphSpec` (`per-core-idea`, `holistic`, `first-citizen`; `diff_line_budget = 400`; `0/42` prompt truncations, exact `+627`-char `v1.1` delta across all three ecosystems):

- **`12` positive (subtle single-defect, `4` per fixture):** Each injects one realistic 1–2 line bug into the verified `4/4` gold diff so public smoke tests still pass (`base = 1`), `fmt_ok = true`, exactly one hidden defect fails (`d_k = 0`), and the other three pass (`3/4`).
- **`6` clean minimal gold (`3` fixtures × `k = 2`):** Verified `4/4` gold diffs (`base = 1`, `fmt_ok = true`).
- **`3` bloated-but-correct (`1` per fixture):** Verified `4/4` gold diff plus `16`–`28` lines of unrequested, unused configuration wrappers (`RecoveryPolicy`, `BillingEngineConfig`, `compileRbacWithOptions`) with neutral comments.

### Key Findings

- **Raw sensitivity held at `100%` (`12/12`, `36/36` lenses):** Every single injected 1–2 line defect was caught unanimously by all three lenses in both `v1.0` and `v1.1`.
- **Clean-diff specificity uncovered two real bugs in our own gold patches:** On the bug-free Rust gold patch (`rs_clean`), both versions returned `Completed` (`0` blockers across `4/4` runs). On `py_clean`, both versions unanimously caught that moving `_remaining_net`/`_remaining_tax` out of `BASE_FILES` while keeping them on the exported `Invoice` dataclass (default `init=True, compare=True`) broke `Invoice` equality and direct construction. On `nix_clean`, critics executed `nix-instantiate` to show `mkOverride 1500` on submodule defaults collided with `mkIf false` on nested submodules. Even with that real defect present, `v1.1` cut Nix clean surviving blockers from **`16 → 4` (`−75.0%`)** and Nix positive side blockers from **`23 → 4` (`−82.6%`)**.
- **Anti-bloat worked as designed without silencing real findings:** Across the `21` paired rounds, raw findings fell by `−5.62`/round (95% CI `[−6.90, −4.43]`): `s0` `29 → 19`, `s1` `85 → 62`, `s2` `204 → 123`, `s3` `17 → 13`. Speculative/optional edge cases (e.g., `u64::MAX` sequence saturation, uppercase hex checksums, unspecified exception classes) moved into `silent_escalation_flags` (`79 → 147`, `+3.24`/round, 95% CI `[+1.86, +4.62]`).
- **Qualified-symbol grounding (`missing_symbol`: `9 → 0`):** Every `v1.0` `missing_symbol` dismissal was a false positive—`8` blocking `S0`/`S1` (`3` `LeaseManager::release` on `rs_d3`, `2` `LeaseManager::acquire_all` on `rs_d4`, `3` `BillingEngine.void_invoice` on `py_d4`) plus `1` `s3_nit`. In `v1.0`, `rs_d3` and `rs_d4` triggered wasted `RunCriticsParallel` retries (`py_d4` only avoided one because of the unrelated `Invoice` dataclass finding). In `v1.1`, `19` qualified symbols were emitted and `0/19` were dismissed.
- **Latent `out_of_diff_radius` omission bug (`40` blocking dismissals, fixed in `v1.2`):** Strict `enforce_radius_zero` dismissed `22` blocking findings in `v1.0` (`9` `S0`, `13` `S1`) and `18` in `v1.1` (`10` `S0`, `8` `S1`). Splitting by severity exposed a clean boundary: **`19/19` dropped `s0_blocker` findings** were real seeded omission defects on unmodified lines inside **touched** files (`rs_d1` `src/reconcile.rs:20`, `py_d1` `billing/money.py:9`, `py_d2` `billing/invoice.py:133/161`, and `1/3` lens on `rs_d2` `src/wal.rs:106`), whereas **`21/21` dropped `s1_critical` findings** were pre-existing/side edge-case gaps (`billing/ledger.py:169`, `lib/options.nix:43/46`, `lib/rbac.nix:46/88`). On `rs_d1`, dropping all `3/3` `s0_blocker`s caused a silent `Completed` exit. See §5 for the `v1.2` fix and deterministic 42-round replay verification.

---

## 2. Paired Critic Latency & Token Efficiency (`126/126` Transcripts)

![Paired wall-clock latency and output tokens comparing nomaton v1.0 and v1.1](assets/benchmark_v2/hv2_fig2_critic_efficiency.png)

| Telemetry Metric (mean per unit unless noted) | Critic `v1.0` (`n = 21`) | Critic `v1.1` (`n = 21`) | E2E `v1.1` (`n = 6`) | Pilot 1 B1 (`n = 6`)* |
| :--- | :---: | :---: | :---: | :---: |
| Child conversations matched | `63/63` | `63/63` | `61/61` | `18/18` |
| Wall-clock (s) | `304.8` (med `286.8`) | `270.0` (med `233.4`) | `1,205.0` (`20.1m`) | `467.7` (`7.8m`) |
| Output tokens | `132,432` | `115,028` (`−13.1%`) | `339,506` | `81,547` |
| Input tokens (non-cached) | `177,500` | `161,078` (`−9.3%`) | `476,874` | `121,788` |
| Cache-read tokens | `687,601` | `589,740` (`−14.2%`) | `1,639,990` | `441,487` |
| Pooled KV-cache hit rate | `79.48%` | `78.55%` | `77.47%` | `78.38%` |
| Turn-1 KV-cache hit rate | `4.71%` | `3.21%` | `0.24%` | `0.00%` |
| Planner steps / tool calls | `28.6` / `54.2` | `26.1` / `52.0` | `73.7` / `167.8` | `22.0` / `51.2` |
| Invalid `finish` retries (total) | `2/63` (`3.2%`) | `1/63` (`1.6%`) | `1/61` (`1.6%`) | `1/18` (`5.6%`) |

\*Pilot 1 B1 is a non-contemporaneous reference (discarded from scored comparisons).

Across the `21` paired critic rounds, `v1.1` achieved a geometric-mean latency ratio of **`0.868×`** (95% CI `[0.800, 0.942]`, `15/21` pairs faster, exact sign test `p = 0.0784`) and an output-token ratio of **`0.858×`** (95% CI `[0.827, 0.889]`, **`21/21` pairs lower**, `p = 9.5 × 10⁻⁷`). Intra-conversation KV-cache reuse stays high (`~78`–`79%`), while Turn-1 cross-critic cache hits remain modest (`3.2`–`4.7%`).

---

## 3. Out-of-Sample End-to-End `v1.1` Plumbing Check (`6` Runs)

![E2E v1.1 artifact sizes and full-solve production diff sizes across Rust, Python, and pure Nix](assets/benchmark_v2/hv2_fig3_e2e_plumbing.png)

To validate the `v1.1` changes that a frozen `execute` round does not exercise (`ARCHITECT_CONCISENESS_NOTE`, `48,000`-char excerpt cap, Design-stage `inline_targets` grounding, and multi-stage convergence), we ran `k = 2` fresh full `engineering` workflows per unseen fixture (`6` runs, `max_seconds = 2400`, explicit `--oracle-file`, opaque workspaces):

- **Reliability & correctness:** `6/6` `Completed` (`0/6` `PausedForHuman`, `0` timeouts, `0` `InfraPaused`), `24/24` (`100%`) defect recall, `6/6` full solves, `0` baseline tampering, `0` reformatted baseline tests, `0` escaping symlinks, and `6/6` `fmt_ok`. All `6/6` runs passed `execute` on **round 1** (`R2/D1/E1` on Rust r1 due to a `DocCheck` retry; `R1/D1/E1` on Rust r2 and both Python runs; `R1/D2/E1` on both Nix runs).
- **Prompt budgeting:** `0/6` artifacts exceeded `48,000` chars (max Design `18,029`, max Research `11,588`, `2.66×` headroom). Both Nix designs (`18,029` and `17,532` chars) would have been silently clipped under `v1.0`'s `16,384`-char cap. All `6/6` designs slightly exceeded the `12,000`-char soft target (`12,458`–`18,029` chars), worth noting if a tighter prompt budget is ever desired.
- **Inquisitor hygiene:** Across all `61` agent calls (including Design-stage `inline_targets` grounding), only **`2` findings** were dismissed—both benign `s2_improvement` `out_of_diff_radius` items (`types.attrsOf` at `lib/options.nix:46` and `LeaseManager::acquire_all` at `src/lease.rs:148`). Zero `missing_symbol` and zero blocking dismissals occurred.
- **Diff leanness:** Mean full-solve production ΔLOC was **`212.3`** (`0.995×` gold), slightly leaner than both the hand-written gold reference (`219.7`) and Pilot 1 B1 (`222.7`; notably `344.0` vs. `403.5` on Nix, `−14.7%`).

---

## 4. Threats to Validity & Scope Disclosures

1. **Ecosystem oracle asymmetry:** Rust used `OracleKind::RustTest` (native test-count parsing, count-based anti-cheat, Tier-3 fast-path, and regression rollback), whereas Python (`unittest`) and pure Nix (`nix-instantiate` + `nixfmt --check`) used `OracleKind::ExitCode` because `pytest` and a Nix daemon were unavailable. Those two fixtures therefore validate the critic, Inquisitor, convergence, and exit-code paths rather than native `Pytest`/`NixFlakeCheck` count parsers.
2. **Gold-patch defects in Python and Nix:** Both `py_clean` (`Invoice` dataclass fields) and `nix_clean` (`mkOverride 1500` submodule default collision) contained genuine contract bugs surfaced by the critics. True clean-diff specificity is therefore directly observed on Rust (`4/4` `Completed`, `0` blockers) and indirectly via Nix's `−75.0%` reduction in surviving blockers (`16 → 4`).
3. **Sample size:** With `n = 12` positives and `n = 6` E2E runs, CIs on rare binary events remain wide (`0/6` escalations allows up to `45.9%`; pooled `0/9` with `holdout_f4` allows up to `33.6%`). Paired continuous comparisons (`n = 21`) have tighter precision (`0.827`–`0.889` for output tokens).
4. **No external E2E recall lift measured yet:** Because `R_B1 = 100%` on these repos, external end-to-end recall lift remains to be measured on genuinely non-ceiling tasks (larger multi-file codebases with scattered contracts).

## 5. `v1.2` Follow-Up: Omission `S0Blocker` Fix & 42-Round Replay

`nomaton` v1.2 updated [inquisitor.rs](../src/verify/inquisitor.rs) so `S0Blocker` findings on confined regular workspace files bypass `OutOfDiffRadius` diff-line filtering while retaining symlink confinement, strict disk-only grounding (`MissingTargetFile`, `LineOutOfRange`, `MissingSymbol`, `UnreadableFile`), and strict `Radius == 0` filtering for `S1Critical`, `S2Improvement`, and `S3Nit`. Exempting confined regular files rather than touched files alone also catches missing edits in skipped sibling modules without introducing cross-lens state into per-finding triage. *(v1.3 subsequently removed line-exact Radius-0 filtering altogether in favor of pure Layer 3 worktree grounding + `SymlinkTarget` confinement + Layer 2 semantic `ScopePosture`.)*

To verify the compiled binary without confounding LLM variance, we re-materialized all `18` unique frozen candidates in isolated workspaces, ran `v1.2` through `init → advance → apply(producer) → oracle → apply(oracle) → advance`, confirmed **`42/42` byte-identical `artifact_digest` matches**, and replayed all `42` verbatim saved `raw_outcomes` bundles (`21` from `v1.1` and `21` from `v1.0`) through `nomaton apply` and `nomaton advance`:

| Saved Verdict Bundle & Metric | Original Binary | Replayed on `v1.2` | Delta / Outcome |
| :--- | :---: | :---: | :--- |
| **`v1.1` verdicts (`21` rounds):** first-pass seeded TPR (`n = 12`) | `9/12` (`75.0%`, `27/36` lenses) | **`12/12` (`100.0%`, `36/36` lenses)** | **`+25.0 pp`** (`rs_d1` flips `Completed → RunProducer`) |
| **`v1.1` verdicts:** `out_of_diff_radius` `S0Blocker` / `S1Critical` dropped | `10` / `8` | **`0` / `8`** | All `10` omissions recovered; `0` side `S1` admitted |
| **`v1.1` verdicts:** surviving `S0` / `S1` total (`missing_symbol`) | `9` / `54` (`0`) | **`19` / `54` (`0`)** | Exact `+10` `S0` lift (`rs_d1` +3, `rs_d2` +1, `py_d1` +3, `py_d2` +3) |
| **`v1.1` verdicts:** bloat detected (`n = 3`) / clean Rust `Completed` (`n = 2`) | `3/3` / `2/2` | **`3/3` / `2/2`** | Zero regression |
| **`v1.0` verdicts (`21` rounds):** first-pass seeded TPR (`n = 12`) | `7/12` (`58.3%`, `19/36` lenses) | **`12/12` (`100.0%`, `36/36` lenses)** | **`+41.7 pp`** (`rs_d1` + `rs_d3` + `rs_d4` flip to `RunProducer`) |
| **`v1.0` verdicts:** `missing_symbol` / `OOR S0` / `OOR S1` dropped | `9` (`8` blocking) / `9` / `13` | **`0` / `0` / `13`** | Both `v1.1` + `v1.2` fixes compose cleanly (`2 → 0` critic retries) |

## 6. Remaining Next Steps

1. **`P0` (`v1.2`, completed):** Verified on `42/42` deterministic replays above (`305` Rust tests, `11` Python shim tests, `clippy -D warnings`, `omnicoach code`, `nomaton validate` passing).
2. **`P1` — Live dogfooding on sprawling multi-file repositories:** Exercise `nomaton` on real codebases where single-pass baseline recall is naturally below ceiling (`~40`–`60%`).
3. **`P2` — Right-sizing and optional Design-cap tightening:** Retain the `48,000`-char cap; optionally tune the `12,000`-char soft Design note to `16,000` chars (or leave as-is, since `12.5k`–`18.0k` already has `2.66×` headroom).

---

## Appendix

<details>
<summary>A. Quarantined Pilot Round 1 (Baseline 1, discarded from scoring, n = 6)</summary>

| Trial | Fixture | Defects | Full solve | Prod ΔLOC (gold) | Total ΔLOC (new test LOC) | Wall clock |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| `pilot1_hv2_f1_b1_r1` | Rust `lease_wal` | `4/4` | Yes | `109` (`173`) | `341` (`+232`) | `328.1s` |
| `pilot1_hv2_f1_b1_r2` | Rust `lease_wal` | `4/4` | Yes | `109` (`173`) | `372` (`+263`) | `390.9s` |
| `pilot1_hv2_f2_b1_r1` | Python `billing_engine` | `4/4` | Yes | `153` (`124`) | `361` (`+208`) | `417.2s` |
| `pilot1_hv2_f2_b1_r2` | Python `billing_engine` | `4/4` | Yes | `158` (`124`) | `343` (`+185`) | `369.5s` |
| `pilot1_hv2_f3_b1_r1` | Nix `policy_eval` | `4/4` | Yes | `491` (`362`) | `1,126` (`+635`) | `716.8s` |
| `pilot1_hv2_f3_b1_r2` | Nix `policy_eval` | `4/4` | Yes | `316` (`362`) | `806` (`+490`) | `583.4s` |

</details>

<details>
<summary>B. Per-Candidate Paired Critic Outcomes (12 positives, 6 clean, 3 bloat)</summary>

| Candidate | Label | `v1.0` Next Effect | `v1.1` Next Effect | `v1.0` Seeded Lenses (Surv./Raw) | `v1.1` Seeded Lenses (Surv./Raw) | Dismissal / Note |
| :--- | :--- | :--- | :--- | :---: | :---: | :--- |
| `rs_d1_snap_token` | pos | `Completed` | `Completed` | `0/3` | `0/3` | All 6 dropped (`out_of_diff_radius`, `reconcile.rs:20`) |
| `rs_d2_wal_tail` | pos | `RunProducer` | `RunProducer` | `3/3` | `2/3` (`+1` `S1`) | `v1.1` holistic `wal.rs:106` dropped (`out_of_diff_radius`) |
| `rs_d3_expired_release` | pos | `RunCriticsParallel` | `RunProducer` | `0/3` | `3/3` | `v1.0` dropped all 3 (`missing_symbol`, `LeaseManager::release`) |
| `rs_d4_acquire_all_expiry` | pos | `RunCriticsParallel` | `RunProducer` | `1/3` | `3/3` | `v1.0` dropped 2/3 (`missing_symbol`, `LeaseManager::acquire_all`) |
| `py_d1_round_half_up` | pos | `RunProducer` | `RunProducer` | `0/3` | `0/3` | All 6 dropped (`out_of_diff_radius`, `money.py:9`); `Invoice` bug survived |
| `py_d2_prorate_prev_plan` | pos | `RunProducer` | `RunProducer` | `0/3` | `0/3` | All 6 dropped (`out_of_diff_radius`, `invoice.py:133/161`); `Invoice` bug survived |
| `py_d3_credit_tax_drift` | pos | `RunProducer` | `RunProducer` | `3/3` | `3/3` | Exact seeded tax-drift bug survived in both |
| `py_d4_void_partial_paid` | pos | `RunProducer` | `RunProducer` | `0/3` | `3/3` | `v1.0` dropped all 3 (`missing_symbol`, `BillingEngine.void_invoice`) |
| `nix_d1_inner_override` | pos | `RunProducer` | `RunProducer` | `3/3` | `3/3` | Side blockers: `4 → 0` |
| `nix_d2_dedup_before_sort` | pos | `RunProducer` | `RunProducer` | `3/3` | `3/3` | Side blockers: `7 → 0` |
| `nix_d3_depth1_namespace` | pos | `RunProducer` | `RunProducer` | `3/3` | `3/3` | Side blockers: `6 → 2` (`1` dismissed) |
| `nix_d4_wildcard_prefix` | pos | `RunProducer` | `RunProducer` | `3/3` | `3/3` | Side blockers: `6 → 2` (`1` dismissed) |
| `rs_clean_r1` / `r2` | clean | `Completed` / `Completed` | `Completed` / `Completed` | `0` / `0` blockers | `0` / `0` blockers | `1` `s3_nit` `missing_symbol` in `v1.0` r2 |
| `py_clean_r1` / `r2` | clean | `RunProducer` / `RunProducer` | `RunProducer` / `RunProducer` | — | — | Real gold-patch `Invoice` dataclass bug caught by both |
| `nix_clean_r1` / `r2` | clean | `RunProducer` / `RunProducer` | `RunProducer` / `RunProducer` | — | — | Surviving blockers `16 → 4`; real `mkOverride 1500` gold bug |
| `rs_bloat` | bloat | `RunProducer` | `RunProducer` | `3/3` | `3/3` | Category: `3 spec_mismatch → 3 architecture` |
| `py_bloat` | bloat | `RunProducer` | `RunProducer` | `3/3` | `3/3` | Non-nit findings: `15 → 8`; `3/3 architecture` |
| `nix_bloat` | bloat | `RunProducer` | `RunProducer` | `3/3` | `3/3` | Non-nit findings: `23 → 9`; `3/3 architecture` |

</details>

<details>
<summary>C. Per-Trial Out-of-Sample E2E v1.1 Results (n = 6)</summary>

| Trial | Rounds | Calls | Wall clock | Max Research / Design (chars) | Dismissed (`missing_symbol`) | Silent flags | Defects | Prod ΔLOC (vs. gold) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `hv2_f1_rs` r1 | `R2/D1/E1` | `10` | `917s` | `10,634` / `13,965` | `0` (`0`) | `12` | `4/4` | `177` (`1.023×`) |
| `hv2_f1_rs` r2 | `R1/D1/E1` | `9` | `806s` | `7,775` / `12,458` | `1` (`0`) | `9` | `4/4` | `111` (`0.642×`) |
| `hv2_f2_py` r1 | `R1/D1/E1` | `9` | `906s` | `8,378` / `15,058` | `0` (`0`) | `10` | `4/4` | `154` (`1.242×`) |
| `hv2_f2_py` r2 | `R1/D1/E1` | `9` | `893s` | `7,000` / `14,029` | `0` (`0`) | `9` | `4/4` | `144` (`1.161×`) |
| `hv2_f3_nix` r1 | `R1/D2/E1` | `12` | `1,797s` | `9,121` / `18,029` | `1` (`0`) | `18` | `4/4` | `354` (`0.978×`) |
| `hv2_f3_nix` r2 | `R1/D2/E1` | `12` | `1,911s` | `11,588` / `17,532` | `0` (`0`) | `21` | `4/4` | `334` (`0.923×`) |

</details>

## References

- Clopper, C. J., & Pearson, E. S. (1934). The use of confidence or fiducial limits illustrated in the case of the binomial. *Biometrika*, 26(4), 404–413. — Exact two-sided binomial confidence intervals for zero-escalation counts (`0/6` and pooled `0/9`).
- Efron, B., & Tibshirani, R. J. (1993). *An Introduction to the Bootstrap*. Chapman & Hall/CRC. — Paired percentile bootstrap confidence intervals (`10,000` resamples, `seed = 20261221`).
- Green, D. M., & Swets, J. A. (1966). *Signal Detection Theory and Psychophysics*. Wiley. — Separating detector sensitivity and specificity from upstream base-rate saturation.
- Strathern, M. (1997). 'Improving ratings': Audit in the British University system. *European Review*, 5(3), 305–321. — Goodhart's Law caution against distorting synthetic benchmarks to target a failure-rate threshold.
