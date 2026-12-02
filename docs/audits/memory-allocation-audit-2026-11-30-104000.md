# Memory-allocation audit — tall-vlctory

- **Audit timestamp:** 2026-11-30 10:40:00 -05:00 (America/Toronto)
- **Repository:** https://github.com/timmmyyyyyyy/tall-vlctory
- **Branch audited:** `Tall-vlctory-main` (repository default branch at audit time)
- **Exact commit audited:** `150365904a7a75d4763087c82267c6ec9a31d6de`
- **Commit date:** 2026-11-30 07:01:43 UTC
- **Scope:** source-level review of GPU local/non-local memory allocation, host RAM/commit admission, title-address virtual-memory arenas, resource pools, texture/tiled allocations, and allocation accounting/lifetime.
- **Change policy:** this audit changes documentation only. No runtime/source code, configuration, or workflow files are modified.
- **Verification limitation:** no Windows build, test suite, failure-injection run, GPU workload, or GTA VI session was executed for this audit. Findings below are source-confirmed control-flow or accounting risks, not claims of runtime reproduction.

## Executive assessment

The current branch has moved beyond the older fragmented-allocation state: it now has a shared local-VRAM reservation ledger, reservations retained by several major resource owners, local and non-local DXGI segment sampling, an L0 host-memory admission path, and separate system physical-memory/commit pressure controls.

That is meaningful progress, but it is not yet a complete end-to-end memory budget. The most important remaining concerns are:

1. **High — the shared local-VRAM ledger can undercount when DXGI usage rises for allocations not represented by the ledger while earlier reservations are still pending.**
2. **High — not every host allocation primitive enforces the same local-VRAM reservation contract; the GPU_UPLOAD path is an especially important caller-path audit target.**
3. **High — committed title-address arenas are a separate system-commit consumer; the 3 GiB held-page limit is not a strict cap on all committed bytes used by the address-arena mechanism.**
4. **Medium — several limits are policy ceilings for one allocation class, not a global cap on process RAM, system commit, or all GPU-visible memory.**
5. **Medium — the adapter description exposed to the title reports the console's configured memory split, not measured host GPU capacity; it must not be used as host-memory telemetry.**

The source does **not** support the simple conclusion that the runtime is unconditionally treating all game memory as GPU VRAM or that a single allocation counter explains high process RAM. The implementation creates several distinct backing classes, and the diagnostic counters must be interpreted by class and by whether they are live or cumulative.

---

## 1. High — local-VRAM reconciliation can hide pending reservations

**Status:** Confirmed limitation in the current source  
**Files:** `crates/victory-gpu/src/shadow.rs`

The shared ledger stores a baseline DXGI usage sample and the sum of reservations made through the ledger. Its effective-use calculation is:

```rust
used.max(baseline_usage.saturating_add(reserved))
```

The reservation check similarly compares the greater of the latest DXGI sample and baseline-plus-pending-reservations against the configured percentage of the budget.

This avoids double-counting when DXGI catches up with the layer's own tracked allocation. However, it cannot attribute an increase in `CurrentUsage` to a particular reservation. If a tracked allocation is still pending in the ledger while a separate, untracked allocation appears in DXGI's usage sample, the increase can be mistaken for the tracked allocation having appeared. The maximum then hides part of the pending reservation.

Example (illustrative accounting, not a measured run):
- baseline: 100 MiB;
- tracked reservation not yet reflected: 20 MiB;
- a separate 10 MiB allocation becomes visible in DXGI;
- sampled usage becomes 110 MiB;
- `max(110, 120)` reports 120 MiB, although the combined actual usage may be 130 MiB.

The risk is most relevant where local allocations are not all serialized through the same reservation lifecycle, or where driver accounting is delayed.

**Recommendation:** make reservation publication and the relevant allocation operation one coordinated admission transaction, and ensure every VIctory-managed local allocation is either represented in the ledger or explicitly accounted for by a coordinated policy. Add deterministic tests that interleave tracked reservations, untracked allocations, partial DXGI catch-up, release, and budget changes. The existing tests cover stale-sample catch-up but do not establish attribution in the mixed-allocation case.

Relevant source: `shadow.rs`, `LocalVramLedger::effective_usage`, `LocalVramLedger::reserve`, `local_vram_usage`.

## 2. High — local allocation accounting is not enforced by every primitive itself

**Status:** Confirmed split responsibility; full caller coverage needs runtime/source call-graph verification  
**Files:** `crates/victory-gpu/src/host.rs`, `shadow.rs`, `resource.rs`, `pool.rs`, `tiles.rs`

The current code does retain local reservations for several important paths:
- by-address shadows reserve before creating their DEFAULT-heap UAV buffer and retain the reservation with the shadow;
- ordinary host textures obtain a reservation based on `GetResourceAllocationInfo`;
- depth/stencil companion resources reserve their allocation sizes;
- the ordinary texture pool retains a reservation for the backing heap;
- the on-demand tiled-texture pool reserves the full 64 MiB heap before `CreateHeap`.

However, the lower-level `Host::uav_buffer` and `Host::mapped_card_buffer` helpers do not themselves acquire a `LocalVramReservation`. `mapped_card_buffer` creates a `D3D12_HEAP_TYPE_GPU_UPLOAD` resource, which is a CPU-mappable local-memory path when supported. Its admission therefore depends on its callers and their separate limits. A helper-level guarantee is absent.

This is not proof that every call through those helpers bypasses all limits: callers may apply class-specific checks. It does mean the shared ledger is not a universal invariant at the allocation primitive boundary, and every call site must be checked whenever a new caller is added.

**Recommendation:**
- Enumerate every call site of `uav_buffer` and `mapped_card_buffer`, and every direct DEFAULT/GPU_UPLOAD `CreateCommittedResource` and `CreateHeap` call.
- For each, record the exact admission mechanism, amount reserved, rollback on create/residency/map failure, and lifetime of the reservation.
- Prefer a single wrapper that requires an admission token for local allocations, or make the class-specific exception explicit and testable.
- Do not assume the HUD's `vram_breakdown` is the admission authority; it is reporting/accounting, not a complete allocator lock.

## 3. High — title-address arenas consume committed system memory outside the GPU-local ledger

**Status:** Confirmed allocation path and accounting distinction  
**Files:** `crates/victory-gpu/src/upload.rs`, `memory.rs`, `residency.rs`

The address allocator uses `VirtualAlloc2` with `MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH`. These are committed host virtual-memory ranges, not GPU-local VRAM allocations. The RAII `upload::Reservation` correctly releases abandoned reservations unless ownership is transferred; the lifetime fix is valuable and should be retained.

The by-address memory manager obtains new arenas in 64 MiB units. `memory.rs` defines `MOST = 3 GiB` as the maximum number of held 64 KiB pages, not as a strict cap on all committed bytes attributable to the address-arena mechanism. The arena granularity and other address reservations mean the number must not be described as a universal process-commit ceiling.

The `residency` module samples available physical memory and commit and gates texture-pass admission and new staging growth when enabled. Those gates do not, by themselves, wrap every `VirtualAlloc2` reservation made by the title-address allocator.

**Impact:** the GPU-local ledger cannot explain or bound this host-commit component. A machine can have VRAM headroom while host commit or physical RAM is the limiting resource.

**Recommendation:**
- Add a host-memory admission token to committed title-address arena growth, using the same physical/commit reserve policy as other large host allocations.
- Count the full committed arena size at reservation time and release the count only when the address range is actually released.
- Keep separate live counters for reserved address space, committed address space, held pages, L0 D3D resources, and device-local shadows. Do not add overlapping counters together as if they were disjoint.
- Test repeated arena growth, failed shadow creation, successful ownership transfer, and teardown while host commit is near the configured reserve.

## 4. Medium — host-visible L0 admission and local-VRAM admission are separate budgets

**Status:** Confirmed architecture  
**Files:** `crates/victory-gpu/src/host.rs`, `resource.rs`

`shared_buffer`, `upload_buffer`, and `read_back_buffer` call `admit_non_local`. That path serializes admissions, samples the local and non-local DXGI groups, checks whether the device reports UMA, samples host RAM, and uses `HostMemoryAdmission` to account for concurrent pending requests while preserving physical-memory and commit reserves.

This is a distinct control from the local-VRAM ledger. It is appropriate to keep L0/system-memory pressure separate from device-local pressure, but the two budgets should not be collapsed into one “GPU memory” number in diagnostics.

The `HostMemoryAdmission` token is scoped to the allocation operation and is dropped after the D3D resource has been created and mapped. This is a pending/concurrent-admission guard, not a persistent live-byte counter for every L0 resource. Subsequent admission relies on fresh OS/DXGI telemetry to reflect completed allocations.

**Recommendation:** label this counter as pending admission, not live L0 allocation. Add diagnostics for live L0 resource bytes separately, and test whether the OS/DXGI telemetry reflects a just-created large resource before the next admission. Preserve the serial lock and fail-closed behavior when required telemetry is unavailable.

## 5. Medium — the adapter memory description is a console-facing compatibility value, not host telemetry

**Status:** Confirmed intentional shortcut  
**Files:** `crates/victory-gpu/src/dxgi.rs`, `host.rs`

The emulated adapter description sets dedicated video and shared system memory from `console::current().title_memory()`. The source comment explicitly says this is the title's GPU-optimal/standard split and is not measured.

Actual host budget/usage is queried separately through the host adapter's DXGI video-memory information. Any diagnostic or future policy that reads the emulated adapter description as if it were the RX 9070 XT's actual VRAM/shared-memory budget will be wrong.

**Recommendation:** retain the distinction in code comments and logs. Name the values “console-reported title memory” versus “host DXGI local/non-local budget” everywhere they are exposed.

## 6. Existing protections that should not be regressed

- Missing local DXGI telemetry is rejected by `LocalVramLedger::reserve`; a zero local budget is also rejected.
- `resource::room` fails closed if local memory telemetry is unavailable and includes the shared ledger's tracked reservations.
- By-address DEFAULT allocation failure releases both its by-address quota and its local-VRAM reservation, then reuses the existing L0 staging resource rather than creating a duplicate L0 copy.
- Texture-pool and tiled-heap reservations are attached to the lifetime of their backing heaps.
- Host L0 allocation admission rejects missing host-visible segment or RAM telemetry.
- The title-address `Reservation` guard releases failed initialization paths; ownership is transferred only after the directory/arena is installed.
- The residency policy has explicit physical-memory and commit thresholds, allocation-failure backoff, and reduced prefetch limits under pressure.

These are source observations, not a claim that all error paths have been exercised on Windows.

## 7. Runtime verification required before declaring memory allocation fixed

The following tests are still required on the target Windows machine:

1. Capture local and non-local DXGI budget/usage, available physical RAM, system commit, process working set/private bytes, and VIctory's live allocation categories at a fixed interval from launch through world entry.
2. Separate live bytes from cumulative “made so far” counters. A cumulative count of created buffers is not a current allocation total.
3. Record the live count and bytes for L0 shared resources, device-local shadows, GPU_UPLOAD resources, ordinary textures, texture-pool heaps, tiled heaps, by-address arenas, and staging/readback resources.
4. Verify each resource class reaches a stable plateau after world loading and that releasing/evicting resources reduces the corresponding live count.
5. Run allocation-failure tests at controlled local-VRAM, physical-RAM, and commit thresholds; verify rollback and retry behavior.
6. Compare a cold run and a warm shader-cache run with the same game scene, settings, driver, and background processes.
7. Record the exact build commit, driver version, RAM capacity, page-file/commit limit, and all relevant `VICTORY_*` switches.

## Final status

**The branch has substantially improved allocation ownership and admission, but the memory system is not yet proven globally bounded.** The most important source-level follow-ups are the mixed-allocation DXGI reconciliation case, a complete call-site audit for local allocations (especially GPU_UPLOAD), and explicit host-commit accounting for title-address arena growth.

No runtime conclusion should be drawn from source review alone. In particular, high process RAM, high shared GPU memory, and high cumulative allocation counters are different measurements and need to be correlated rather than treated as interchangeable.
