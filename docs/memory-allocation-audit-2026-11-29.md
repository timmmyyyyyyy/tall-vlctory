# VIctory-Belobug-AMD memory-allocation audit

**Repository:** https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD  
**Branch:** `fix/by-address-l0-fallback`  
**Audited source revision:** `635e5405e44353fd953246b12a4f258b1ec1e7cb`  
**Audit date:** 2026-11-29  
**Scope:** Source-level review of title-address arenas, shadow resources, upload reservations, GPU-local admission, host-memory pressure, residency, texture staging/pools, and related accounting.

This document records the state of the branch at the audited revision. It is not a claim that the runtime has been tested on Windows or with GTA 6. Findings below distinguish code paths visible in source from runtime effects that still require measurement.

## Executive summary

The branch has addressed three defects called out in the earlier `a-publier` report:

1. The by-address L0 fallback no longer creates a second independent shared resource. It reuses the original staging resource when a device-local resource cannot be allocated.
2. The by-address GPU allocation quota is now tracked as live reserved bytes and released when the corresponding shadow is dropped, rather than remaining consumed for the process lifetime.
3. The window/card diagnostic counter is now incremented only when the device-local allocation succeeds, avoiding the earlier classification of L0 fallback bytes as card-backed bytes.

The source review still identifies important risks:

- Failed title-address arena and directory initialization paths can abandon committed upload address ranges without releasing them.
- GPU memory telemetry is treated permissively when unavailable, allowing allocation checks to fail open; some texture selection logic treats unavailable usage as zero.
- Local-memory admission is performed by separate allocation systems and is not one coordinated reservation across all resource classes.
- The by-address admission threshold can approach 97% of the reported local budget, leaving little headroom for allocations outside that allocator.
- Shared L0 resource creation does not have a universal host-memory/commit admission policy.
- Arena backing is allocated in 64 MiB units even when the remaining held-page allowance is smaller.
- Allocation-failure backoff is not applied consistently across all GPU buffer allocation paths.

The first three items above were already fixed at the audited source revision. The failed-reservation ownership finding has since been fixed in follow-up commits on this branch; the other outstanding findings remain open.

---

## 1. Confirmed improvements since the earlier report

### 1.1 Duplicate L0 fallback removed

**Status: Fixed in this branch**

**File:** `crates/victory-gpu/src/shadow.rs`, `by_address()`

Previously, the fallback branch called `host.shared_buffer(len)` a second time while retaining the first shared resource as staging. That produced two distinct L0 committed resources for one logical address range.

The current fallback reuses the existing staging resource (the source expresses this as `None => (staging.clone(), None)`). It does not create another shared resource for the fallback shader-facing buffer.

The resulting cases are:

| Outcome | CPU mapping / staging | Shader-facing resource |
|---|---|---|
| Device-local allocation succeeds | One L0 staging resource | One device-local resource |
| Device-local allocation unavailable | Existing L0 resource | Same L0 resource reused |

This removes the additional full-size L0 resource from this fallback path. It does not remove the intentional L0 staging + L1 device-local pair when local allocation succeeds.

### 1.2 By-address quota is released with the resource

**Status: Fixed in this branch**

**File:** `crates/victory-gpu/src/shadow.rs`

The previous process-lifetime `USED` counter was replaced by live reservation accounting for by-address card allocations. The current implementation reserves before attempting the allocation, rolls the reservation back when allocation fails, and releases the reservation from `Shadow::drop()`.

Tests in the branch cover reservation limits, overflow handling, and reuse after a reservation is released.

This fixes the earlier issue where successful allocations permanently consumed the quota after their resources had been dropped.

**Limitation:** this counter is scoped to by-address GPU allocations. It is not a complete measure or reservation of all VRAM used by VIctory, the title, the desktop, or other GPU clients.

### 1.3 Window/card diagnostic classification corrected

**Status: Fixed in this branch**

**File:** `crates/victory-gpu/src/shadow.rs`

The window/card byte counter is now incremented only in the successful device-local allocation branch. An L0 fallback is no longer classified as a local card allocation by this counter.

This corrects the earlier diagnostic classification defect. It does not by itself prove that every HUD category accounts for every resource class perfectly.

---

## 2. Outstanding findings

### 2.1 Failed arena and directory initialization can leak committed address ranges

**Severity: High**  
**Status: Fixed in the current branch after the audited source revision; failure-injection/runtime verification remains outstanding**

**Fix commits:** `d5ad065a2588746622910f261d1c7c07d539b2e2`, `4d0f93d7672f25beab771722340cc6fc2826424d`, `f94f8c157a13c28318462c566a61f3243571a3a0`, `d27f2408ddaa69036883472e2617ace298c48db7`, and the subsequent test-cleanup commit.

The raw reservation now has an RAII `upload::Reservation` owner. Its destructor releases the exact `VirtualAlloc2` base with `VirtualFree(..., 0, MEM_RELEASE)` unless ownership is explicitly transferred with `into_raw()`.

- `Memory::new()` keeps the directory reservation guarded while the directory shadow and fault buffer are created. Any early return drops the D3D12 shadow before the guard releases the CPU address range. Ownership is transferred only once initialization has completed.
- `Memory::another()` keeps a new arena guarded while its by-address shadow is created and registered in `self.copies`. If shadow creation or registration fails, the temporary shadow is dropped and the address range is released. On success, ownership transfers to the persistent arena.
- Release failures are logged with the Windows error code instead of being silently ignored.
- Windows-only tests inspect the address with `VirtualQuery` to verify that dropping the guard leaves it `MEM_FREE`, and that transferring ownership leaves it committed until explicit cleanup.

The generic `upload::reserve()` remains available for other existing long-lived reservations; this change only applies RAII ownership to the directory and by-address arena failure paths covered by this finding.

**Verification limitation:** the repository connector can verify the committed source and tests, but no Windows build or execution of these tests has been performed here. The fix is source-reviewed, not yet runtime-validated.

**Files:**
- `crates/victory-gpu/src/memory.rs`
- `crates/victory-gpu/src/upload.rs`

In `Memory::another()`, the code first obtains an address range using `upload::reserve(ARENA)`, then attempts to create the by-address shadow and register it with the memory allocator. If shadow creation or registration fails, the function returns without an evident matching release of the range reserved by `upload::reserve()`.

The same ownership concern exists during `Memory::new()`: the directory range is reserved before its shadow is created. If shadow creation fails, initialization returns without an evident release of that reservation.

The upload reservation uses `VirtualAlloc2` with `MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH`. A failed path can therefore leave a committed virtual-address range unavailable for reuse. This should be described as a committed-address/commit leak; it does not imply every byte immediately becomes resident physical RAM.

**Impact:** repeated initialization or arena-growth failures may consume additional address space and commit without adding usable arenas.

**Recommended correction:**
- Give each raw reservation explicit ownership (for example, an RAII guard).
- Release it with the matching `VirtualFree(..., MEM_RELEASE)` on every failure path.
- Transfer ownership to the persistent arena/directory only after all required shadow and bookkeeping steps succeed.
- Add tests that force shadow creation and registration failures, then verify that the reserved range is released/reusable.

Before changing this, confirm the upload allocator's reservation ownership and release API end-to-end; do not add a second release if the allocator already owns and reclaims the range elsewhere.

### 2.2 GPU memory telemetry failure is fail-open in allocation admission

**Severity: High**  
**Status: Unfixed in the audited source**

**Files:**
- `crates/victory-gpu/src/host.rs`
- `crates/victory-gpu/src/shadow.rs`
- `crates/victory-gpu/src/resource.rs`

The video-memory sampling path combines local and non-local DXGI queries. If either query fails, the combined result can become unavailable. In the by-address admission path, `Option::is_none_or(...)` treats an unavailable sample as permission to proceed. Thus, a telemetry failure can bypass the local-budget check, including when the local query might have succeeded but the non-local query did not.

A related texture-selection path uses a zero default for unavailable usage, which can make an unknown memory state look like zero utilization and select a less restrictive mip policy.

**Impact:** allocation policy can become least restrictive precisely when its memory telemetry is unavailable.

**Recommended correction:**
- Sample local and non-local DXGI segments independently.
- Preserve validity/unknown state separately for each segment.
- Never translate unknown local usage into zero usage.
- Choose an explicit conservative or bounded fallback policy when local telemetry is unavailable.
- Add tests for local-query failure, non-local-query failure, and both-query failure.

### 2.3 Allocation admission is not coordinated across all GPU resource classes

**Severity: High**  
**Status: Architectural limitation; not fixed by the by-address quota**

Relevant systems include by-address arenas, ordinary title-buffer card copies, card-backed windows, texture resources, placed texture pools, tiled texture heaps, and depth/stencil companion resources.

These paths use different counters, policies, or point-in-time DXGI samples. The by-address live reservation counter only protects its own allocation class. It does not reserve capacity for ordinary card buffers, textures, render targets, or other GPU clients.

Separate allocators may therefore make admission decisions using samples that do not include one another's pending allocations. This is a potential over-admission/race condition, especially during bursts of world, texture, and acceleration-structure allocation. The exact overshoot must be measured; the source review alone does not establish that every workload will overcommit.

**Recommended correction:**
- Introduce a shared reservation/admission layer for VIctory-managed local allocations.
- Track pending reservations as well as successfully created resources.
- Reconcile reservations with DXGI usage without double-counting resources already reflected in `CurrentUsage`.
- Keep allocation classes visible in diagnostics.
- Ensure reservation rollback on every failed creation and release on every resource destruction.

This should be designed before adding independent per-subsystem caps that can conflict with each other.

### 2.4 By-address local allocation threshold leaves little headroom

**Severity: High**  
**Status: Unchanged in the audited source**

**File:** `crates/victory-gpu/src/shadow.rs`, `by_address()`

The admission check permits a local allocation while the requested allocation remains below approximately 97% of the reported local budget.

That leaves little room for allocations not represented by the by-address counter, including title render targets, textures, other VIctory resource classes, and allocations by other processes. DXGI budget and usage can also change between sampling and resource creation.

**Recommended correction:** make the threshold configurable and coordinate it with a shared reservation policy. Do not blindly replace 97% with an arbitrary lower percentage; test representative workloads and record local budget, current usage, pending reservations, and allocation failures.

### 2.5 L0 shared allocations lack universal host-memory admission

**Severity: High**  
**Status: Unfixed in the audited source**

**Files:** `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/residency.rs`

The shared-buffer creation path can create committed L0 resources without a universal admission check against available system RAM and Windows commit. The residency subsystem provides useful pressure controls, but it is not a global gate for every shared resource allocation and is disabled by default unless enabled by configuration.

The duplicate L0 resource has been removed, but a single large L0 allocation can still fail or contribute to host-memory/commit pressure.

**Recommended correction:**
- Add a common admission policy for large L0 allocations.
- Consider available physical memory and available commit separately.
- Distinguish mandatory/demand allocations from speculative staging and prefetch.
- Ensure failed allocations trigger a controlled backoff rather than repeated immediate retries.
- Keep the policy independent from the DXGI non-local budget: the two measurements describe related but non-identical constraints.

### 2.6 Arena backing is allocated in full 64 MiB units

**Severity: Medium**  
**Status: Unchanged in the audited source**

**File:** `crates/victory-gpu/src/memory.rs`

The allocator uses 64 MiB arenas and a held-page limit of 3 GiB. The growth loop checks whether the current held-page count is below the limit before allocating another complete arena. It does not first establish that a full 1,024-page arena fits in the remaining allowance.

The page-holding limit is still enforced by page bookkeeping, but the backing arena capacity can exceed the remaining held-page allowance by up to one arena. This is a distinction between held/usable pages and committed arena backing.

**Recommended correction:** report arena capacity separately from held pages and either account for the final partial allowance or explicitly document the maximum overshoot. Avoid changing arena size without measuring the impact on lookup, mapping, and copy behavior.

### 2.7 Allocation-failure backoff is inconsistent

**Severity: Medium**  
**Status: Unfixed/needs confirmation across all creation paths**

**Files:** `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/residency.rs`

The texture/upload paths report some allocation errors to the residency pressure/backoff mechanism. The reviewed GPU buffer creation paths do not consistently route equivalent out-of-memory failures through the same mechanism.

**Impact:** repeated buffer allocation attempts may continue during memory pressure without the same retry delay used by other resource classes.

**Recommended correction:** centralize allocation-failure classification/reporting for committed resources, placed resources, shared buffers, and device-local buffers. Preserve HRESULT/error details and distinguish local-budget exhaustion from host commit exhaustion where possible.

---

## 3. Earlier findings that remain relevant but were not re-measured

These findings were documented in the earlier `a-publier` audit. This review did not establish new runtime measurements for them on the current branch.

### 3.1 Loose-memory window over-allocation

The earlier source documentation reported runs where allocated loose-window capacity materially exceeded bytes actually requested/copied. The current audit did not re-run the workload or establish that those historical ratios still apply to this branch.

**Next step:** collect per-window allocated bytes, requested bytes, high-water mark, lifetime, and root-view status on the current branch. Evaluate adaptive sizing only after measuring CPU copy overhead and overlap.

### 3.2 Texture staging retention and pool capacity

The earlier report documented large retained texture staging allocations and spare pool blocks. This audit did not reproduce those measurements on the current branch.

**Next step:** separately report live staging referenced by texture records, in-flight staging, idle retained staging, and empty pool capacity. Do not treat reducing spare blocks as equivalent to reclaiming live staging.

### 3.3 In-place memory pinning

The earlier report documented that opening title ranges through the in-place path can make pages resident/locked for the lifetime of the opened heap, with behavior controlled by configuration. This audit did not re-measure the working-set impact.

**Next step:** keep this path opt-in, report bytes opened and lifetime, and validate behavior under the actual target configuration.

### 3.4 Normal title-buffer two-sided backing

The ordinary card-buffer path intentionally keeps CPU-visible staging and a device-local shader-facing copy when local placement succeeds. This is not the same defect as the duplicate-L0 fallback. It is a deliberate synchronization design with a real host-memory plus VRAM cost.

**Next step:** retain separate accounting for L0 staging and L1 copies; do not label all two-sided backing as accidental duplication.

---

## 4. Recommended priority order

| Priority | Work | Reason |
|---|---|---|
| Done (source fix) | Reservation ownership/release on failed arena and directory initialization | RAII guard added; Windows failure-path tests still need execution |
| P0 | Make local-memory telemetry validity explicit and remove fail-open admission | Prevents unknown telemetry from authorizing allocations |
| P1 | Coordinate local-memory reservations across VIctory allocation classes | Prevents independent allocators from spending the same apparent headroom |
| P1 | Add common L0 host-memory/commit admission | Protects large shared allocations under host pressure |
| P1 | Rework 97% admission threshold with shared reservations | Preserves headroom for other allocation classes |
| P2 | Account for full arena backing vs held pages | Makes the 3 GiB limit and actual backing understandable |
| P2 | Unify allocation-failure reporting/backoff | Reduces repeated allocation attempts under pressure |
| P2 | Re-measure loose windows, texture staging, pools, and in-place memory | Separates current behavior from historical measurements |

## 5. Required diagnostics

A useful memory report should distinguish at least:

- Title-address virtual ranges reserved and committed.
- Arena capacity, held pages, and unused arena capacity.
- L0 shared staging resources.
- L0 shader-facing fallback resources (including reused-resource cases, without double-counting).
- L1/device-local resources.
- Pending local-memory reservations.
- Texture staging: live, in-flight, idle-retained, and empty pool capacity.
- In-place opened ranges and their lifetime.
- DXGI local and non-local budget, usage, and query validity.
- Windows available physical memory and available commit.
- Allocation failures grouped by resource class and HRESULT.

Do not add DXGI `CurrentUsage` to VIctory resource counters as if they were disjoint totals. Use the counters for attribution and DXGI for system-level reconciliation.

## 6. Verification status and limitations

This is a source-level audit of the branch revision listed at the top of this document. It does not claim:

- A successful Windows build.
- A successful GTA 6 runtime session.
- That the identified failure paths have been reproduced.
- That historical loose-window or texture-staging measurements remain numerically unchanged.
- That all possible resource creation and destruction paths have been exhaustively tested.

Before marking an outstanding finding fixed, add targeted tests where possible and run a Windows runtime test with allocation/telemetry diagnostics enabled. In particular, force failure at each step of arena and directory creation and verify that every reserved range and byte reservation is released exactly once.

## Final assessment

The branch has fixed the original duplicate-L0 fallback, the process-lifetime by-address quota exhaustion, and the identified window/card accounting error. Those are meaningful corrections.

The highest-risk remaining issues are failure-path ownership of committed address ranges and fail-open behavior when DXGI telemetry is unavailable. After those, the main architectural concern is that independent GPU allocation classes do not share a single reservation/admission policy, while large L0 allocations lack a universal host-memory gate.

The next changes should target those concrete ownership and admission problems before tuning arena sizes, window sizes, or arbitrary memory thresholds.
