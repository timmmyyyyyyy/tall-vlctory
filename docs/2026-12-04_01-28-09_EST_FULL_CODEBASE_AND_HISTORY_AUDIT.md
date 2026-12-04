# Full Codebase and Historical Evolution Audit

**Audit created:** 2026-12-04 01:28:09 EST (America/Toronto, UTC-05:00)  
**Repository:** `timmmyyyyyyy/tall-vlctory`  
**Audited branch:** `Tall-vlctory-main` (the existing default branch)  
**HEAD at audit:** `1501114b18eaef8fd2e0f0125eff3041bf76fd91`  
**HEAD commit date:** 2026-12-04 06:23:42 UTC  
**Historical window:** the 2,500 most recent first-parent commits ending at the audited HEAD  
**Oldest commit in that 2,500-commit window:** `2f1f4f20194d553b7ac688dbad48d5a444bf21ed` — 2026-11-30 17:54:30 UTC  
**Repository ancestry:** GitHub identifies this repository as a fork of `Belobug/VIctory-Belobug-AMD`.  
**Method:** GitHub commit history, repository metadata, current tree and current documentation/source paths. Commit subjects are used as historical navigation aids, not as proof that a feature is currently active. Current-state claims must be checked against HEAD source.

> This is a dated snapshot, not a guarantee that later commits preserve these findings. The repository may change immediately after this commit.

---

## 1. Executive summary

This repository is no longer accurately described by reading its inherited Belobug documentation alone. The current tree is a Rust workspace organized around a Windows compatibility shim, with substantial host-runtime, memory-management, shader translation, pipeline preparation/warming, asset, diagnostic, and test infrastructure.

The 2,500-commit window is exceptionally dense: it spans 2026-11-30 through 2026-12-04. The history contains major subsystem work as well as many small corrective commits, test-fixture repairs, documentation changes, and CI fixes. A commit count must not be mistaken for 2,500 independent features.

A particularly important theme is **retirement and replacement**. Some controls and implementation paths that existed during development were removed or superseded. Historical documentation, old experiment notes, commit messages, and environment-variable references can therefore describe behavior that is no longer active. This report deliberately separates:
- **ACTIVE** — present in the current implementation and used by the current path;
- **RETIRED** — removed from the active implementation; a historical mention is not an instruction to use it;
- **REPLACED** — an older implementation/control was superseded by a newer path;
- **HISTORICAL** — a dated measurement, experiment, or former design, not a current guarantee;
- **UNVERIFIED** — the available evidence does not establish current runtime behavior.

Do not infer ACTIVE status from a Markdown mention, a test fixture, a string literal, or an old commit subject.

## 2. Repository identity and audit boundary

GitHub repository metadata identifies:
- this repository as `timmmyyyyyyy/tall-vlctory`;
- its default branch as `Tall-vlctory-main`;
- its parent and source repository as `Belobug/VIctory-Belobug-AMD`;
- the parent repository's default branch as `a-publier`.

The audited HEAD is `1501114b18eaef8fd2e0f0125eff3041bf76fd91`. The 2,500-commit window is bounded by that HEAD and the 2,500th commit, `2f1f4f20194d553b7ac688dbad48d5a444bf21ed`. The oldest commit in this window is dated after the fork repository's creation, so this window captures the recent development history rather than the full inherited ancestry.

The audit does **not** claim that the 2,500 commits are all authored by one person, that every commit adds a feature, or that all older inherited history has been exhaustively re-reviewed. The repository's Git ancestry and the fork's GitHub parent relationship are distinct facts.

## 3. Current structure observed at HEAD

The current tree contains, among other paths:
- `apps/victory/` — the application/CLI and orchestration surface, including preparation, runtime, replay, shader translation, pipeline handling, audio cache, and diagnostics;
- `crates/victory-core/` — shared configuration, policy, and logging;
- additional `crates/` workspaces for the runtime, graphics, formats, shader and supporting subsystems;
- `docs/` — architecture, shim model, preparation, replay, asset policy, GPU memory placement, findings, graphics notes, attributions, and audit material;
- `xtask/` and CI/build infrastructure for repository checks and test classification.

The presence of a file establishes that code or documentation exists, not that every function in it is reachable in normal gameplay. Reachability and runtime use must be established from callers, feature gates, configuration defaults, and the actual launch path.

## 4. Major development themes visible in the 2,500-commit window

### 4.1 GPU memory placement and accounting

The history shows a substantial move toward explicit, policy-driven GPU memory placement:
- local/device memory admission and budget tracking;
- explicit distinction between shader-visible resources and CPU-visible staging/readback resources;
- local-first allocation for title buffers and exact views;
- bounded loose title-memory windows;
- allocation rollback and accounting fixes;
- separation of local and non-local memory reporting;
- fail-closed behavior where a required local allocation cannot be admitted or created;
- tests for budget shrink, external DXGI usage, accounting rollback, and boundary conditions.

Current documentation in `docs/gpu-memory-placement.md` describes DEFAULT-heap shader-visible resources, UPLOAD/READBACK staging roles, local-first title-buffer placement, and the restrictions on loose windows. It also explicitly warns that the application's local-VRAM admission ledger is not a physical residency pin: WDDM may still migrate or back GPU_UPLOAD allocations in system memory under pressure. Do not document the ledger as a guarantee that Windows will never place backing in system RAM.

### 4.2 XMem and title-memory correctness

Recent history includes work on:
- XMem reservation cleanup and accounting;
- preserving flags across partial commits and mapped placeholder views;
- rejecting exhausted physical-page identifiers and overflowing placement totals;
- deferred shader-memory page faults;
- keeping GPU census work outside page-table locks;
- exposing a nonblocking title-memory read guard;
- stress-test race and starvation corrections.

These are correctness and concurrency changes, not merely diagnostic additions. A test-only stress path must not be described as a production execution path.

### 4.3 Shader translation and native RayQuery analysis

The current tree includes shader translation and analysis modules. Recent history contains:
- native RayQuery lifting and validation work;
- root descriptor/address and PHI analysis;
- loop/traversal recognition and fail-closed rejection cases;
- cache invalidation and offline shader catalog preparation;
- active IEEE-754 conversion/division regression work;
- removal of an obsolete FTZ test that conflicted with the active IEEE conversion test.

A native RayQuery analysis or cache entry is not proof that every title shader is successfully lifted or that hardware ray tracing is used for every dispatch. The current selection contract must be respected: native selection is conditional on the required acceleration structures and compatible root bindings; software remains the fallback when the native path cannot be proven safe.

### 4.4 Offline preparation, pipeline recording and warming

The current `docs/shim-model.md` describes an offline-first prepare/cache/runtime-fallback model. It identifies shader preparation, audio pre-decode, native graphics shader catalog construction, and pipeline warming as preparation stages.

The same document states that pipeline recording is enabled by default and that `VICTORY_PIPELINE_BOOK=0` disables it. Do not repeat older documentation claiming recording is opt-in. Preparation and warming are not equivalent to complete offline coverage: runtime-generated or undiscovered content can still require live fallback.

Recent history adds offline compute PSO extraction, provenance sidecars, bounded imports, deduplication, cache invalidation, and warm-result accounting. Those are separate capabilities; do not collapse them into an unsupported claim that every compute pipeline is already extracted and warmed.

### 4.5 Test and CI infrastructure

The latest history includes extensive repairs to Windows CI, Clippy, test fixtures, and the ignored-test reporting system. The ignored-test classifier now distinguishes intentional/acceptable ignores from problematic or setup-broken ignores, and diagnostics are exposed through `xtask`.

The test suite's passing count is a snapshot tied to a particular commit and environment. An intentionally ignored manual GPU test is not a passing runtime validation. Conversely, an ignored test with a broken setup should not be silently counted as an intentional ignore.

## 5. Removed, retired, and replaced behavior — documentation warning register

This section is deliberately conservative. It records retirement evidence visible in the recent history and current documentation. It does not treat every old environment-variable name found in Git history as a live setting.

| Item / area | Status | Evidence and interpretation |
|---|---|---|
| Obsolete loose-window placement switch | **RETIRED** | Commit `f624c52a1ae4a5b5a4acb48c69c83e5531af3b6a` is titled “Remove obsolete loose-window placement switch”. Do not instruct users to set the removed switch. The current placement contract is described in `docs/gpu-memory-placement.md`. |
| Former configurable small-card-buffer thresholds | **RETIRED / HISTORICAL** | Current `docs/findings.md` explicitly calls the former configurable small-buffer thresholds retired. Do not present those thresholds as current knobs or imply they control present allocations. |
| Old card-buffer switch references | **HISTORICAL ONLY unless current source proves otherwise** | Recent commits explicitly mark retired card-buffer switches as historical and remove retired switches from current findings. A reference in an old report or audit is not evidence of a live setting. |
| Optional loose-window fallback assumptions | **REPLACED** | The current memory-placement documentation describes bounded, admitted GPU_UPLOAD loose windows and refusal when disabled, unsupported, or unadmittable. Do not describe a silent L0 or direct-title-memory fallback as the current loose-window policy. |
| L0 shader-visible fallback for resources requiring local placement | **RETIRED / REJECTED BY CURRENT POLICY** | Current GPU memory placement documentation says required-local title resources are refused when local admission/creation fails; they are not silently rebound to L0 as shader-visible resources. |
| Pipeline recording being opt-in | **OUTDATED DOCUMENTATION** | Current `docs/shim-model.md` says recording is enabled by default and `VICTORY_PIPELINE_BOOK=0` disables it. Update any other Markdown that still calls recording opt-in. |
| Obsolete FTZ regression test | **REMOVED** | Commit `f16dd380a08c198a0da517f930ce9a4b64688b49` removes the obsolete FTZ test because it contradicted the active IEEE conversion test. Do not cite the deleted test as current coverage. |
| Temporary RayQuery / IEEE diagnostic scaffolding | **REMOVED** | Recent commits remove temporary diagnostics and stale fixture branches. Do not mistake removed debugging output or intermediate fixture logic for production behavior. |

### Required rule for all other Markdown files

When a document mentions a control, fallback, subsystem, or test, it must label it as one of:
1. **Current** — verified against the current source and reachable caller/configuration path.
2. **Historical** — existed in a prior revision or experiment; not a current user instruction.
3. **Removed** — no longer present in the active implementation.
4. **Replaced** — a newer implementation or policy superseded it.
5. **Unverified** — not yet confirmed.

A historical switch name may be retained for searchability, but the same paragraph must clearly say **RETIRED — DO NOT USE** and point to the current replacement. Do not leave a retired name in a list of current configuration options.

## 6. Existing documentation that must be read with its date and scope

- `docs/findings.md` is a dated hardware/benchmark investigation from 2026-11-23 to 2026-11-25 on a specific RX 7900 XTX system. Its measured timings, bottlenecks, and proposed next steps are historical observations, not current universal performance claims. It already notes that former small-buffer thresholds were retired. Do not apply its old tuning suggestions without checking current source.
- `docs/gpu-memory-placement.md` is the current memory-placement policy note and should take precedence over older experiments when describing current placement behavior.
- `docs/shim-model.md` describes the intended/current prepare-cache-fallback architecture, but its coverage statements must still be checked against current implementation and tests.
- `docs/architecture.md` describes architecture; it should not be treated as an authoritative list of every current environment variable or runtime default.
- `docs/asset-policy.md` and the current source policy checks should be used together when discussing accepted input assets and exceptions.

The existence of a statement in documentation does not make it current. Where docs conflict, current source plus current tests determine behavior; then the docs should be corrected.

## 7. Current-state claims that must not be overstated

1. **VRAM placement:** admission/accounting is not a guarantee of physical residency. Windows memory management remains involved.
2. **Native RayQuery:** analysis, cache generation, and conditional native selection do not prove universal HWRT execution.
3. **Offline preparation:** the pipeline is incremental; it does not prove every dynamic asset, shader, or PSO is prepared before launch.
4. **Pipeline warming:** recorded/known pipelines can be warmed; unknown runtime pipelines may still be created live.
5. **Tests:** unit/integration success does not substitute for running the title on target hardware. Manual GPU tests and unavailable title dumps must be reported as such.
6. **Historical measurements:** figures in dated findings are not current benchmarks unless rerun on the current revision and documented hardware.
7. **Environment variables:** only settings read by current source and wired into the active execution path should be listed as supported controls.

## 8. Follow-up audit work recommended

This snapshot establishes the high-level evolution and several important retirements. A complete per-control documentation reconciliation should continue as a separate pass:
- enumerate every documented `VICTORY_*` setting and every source read;
- classify each as active, retired, historical, test-only, or unknown;
- inspect every removed/renamed file and symbol across the full 2,500-commit range;
- compare each major subsystem at the range boundary with HEAD, not just commit subjects;
- update conflicting current Markdown and add a single authoritative current-settings index;
- verify the full Windows build/test matrix and distinguish hardware-dependent tests from portable CI.

Until that reconciliation is complete, this document should be treated as a **historical and architectural audit with a verified retirement warning register**, not as proof that every stale Markdown reference in the repository has already been corrected.

---

## 9. Audit provenance

- Repository: `https://github.com/timmmyyyyyyy/tall-vlctory`
- Branch: `Tall-vlctory-main`
- Audited HEAD: `1501114b18eaef8fd2e0f0125eff3041bf76fd91`
- 2,500th commit boundary: `2f1f4f20194d553b7ac688dbad48d5a444bf21ed`
- Parent repository: `https://github.com/Belobug/VIctory-Belobug-AMD`
- Audit timestamp: 2026-12-04 01:28:09 EST (UTC-05:00)

To reproduce the commit window locally:

```powershell
git log --first-parent --oneline -n 2500 1501114b18eaef8fd2e0f0125eff3041bf76fd91
```

To inspect the audited tree:

```powershell
git checkout --detach 1501114b18eaef8fd2e0f0125eff3041bf76fd91
git status --short
```

Do not leave the working tree detached as a substitute for returning to the user's normal branch.
