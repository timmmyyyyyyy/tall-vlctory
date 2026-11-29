# GPU and title-memory allocation audit — 2026-11-29 18:50:04 -05:00

- **Created at:** 2026-11-29T18:50:04-05:00
- **Timezone:** America/Toronto (UTC-05:00)
- **Repository:** `timmmyyyyyyy/VIctory-Belobug-AMD`
- **Branch audited:** `fix/by-address-l0-fallback`
- **Exact source revision audited:** `dad7969cda514ec56384632bec4528d9de4ea3cf`
- **Audit type:** source-level review of GPU resources, title address memory, upload/staging storage, pools, residency, and lifetime accounting
- **Scope note:** this is a fresh audit document, separate from `memory-allocation-audit-2026-11-29.md`. It records the state of the branch at the source revision above. No source code was changed while preparing this audit.

## Executive assessment

The branch now has correct source-level ownership for the failed directory/arena reservation paths identified in the previous audit. The earlier duplicate L0 allocation in by-address fallback is also gone, and the by-address local-VRAM reservation is live-accounted and released with the shadow.

The remaining architectural weakness is **there is no single admission/reservation system for either local VRAM or system-memory/commit**. Allocation classes protect themselves with different counters, snapshots, thresholds, and optional policies. Several major allocations do not participate in the same budget. Consequently, passing one class's check does not prove that the adapter or system has enough headroom for the total workload.

This audit identifies the following current risks:

1. **High — L0/system-memory committed allocations have no universal admission budget.**
2. **High — local-VRAM telemetry failure can permit by-address allocations instead of rejecting or degrading conservatively.**
3. **High — GPU allocation classes can collectively exceed the intended budget; the texture floor and some texture creation paths bypass a unified check.**
4. **High — opt-in in-place memory admission has a check-then-increment race at level 2.**
5. **Medium/High — the system-memory residency safeguards are opt-in and fail open when the OS commit sample is unavailable.**
6. **Medium — OOM backoff is not applied consistently to all resource creation and MakeResident failures.**
7. **Medium — idle pools and process-lifetime address arenas can retain substantial committed memory after demand falls.**
8. **Medium — some logical “card copy” counters include L0 fallback resources, distorting local-VRAM diagnostics and reservation calculations.**
9. **Medium — descriptor mirroring can have a large, delayed host-commit and metadata footprint.**
10. **Medium — snapshot and deferred-resource lifetimes can retain large transient or cached allocations; one snapshot can exceed the nominal pool byte cap.**

These are source findings and design risks, not proof that every run hits every limit. Actual byte totals depend on title activity, adapter budgets, environment variables, and the driver's allocation behavior.

---

## 1. Allocation topology as implemented

### 1.1 Title address-space allocations

**Files:** `upload.rs`, `memory.rs`, `shadow.rs`

- `upload::reserve()` uses `VirtualAlloc2` with `MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH`, constrained to the address range [4 GiB, 2^37).
- `upload::Upload::new()` normally allocates title-visible upload arenas in 64 KiB blocks. Its default arena is 4 MiB, enlarged to fit a larger request. Dropping an `Upload` marks blocks free for reuse; it does not release the containing arena. This is intentional because the title's GPU-visible addresses must remain stable.
- `memory::Memory::new()` allocates the by-address directory as `MEMORY_PAGES * 8` bytes, then creates a host shadow for it and a separate shared L0 fault buffer.
- `memory::Memory::another()` allocates 64 MiB arenas. Each arena is fully committed by `VirtualAlloc2`, even though its pages are handed out in 64 KiB units.
- The directory's entries are intentionally monotonic: once a page/copy mapping is published, the address-to-copy identity must remain stable.
- Successful directory and arena reservations are process-lifetime allocations. The new RAII guard only releases reservations that fail before ownership transfer.

**Current state:** the failed-initialization leak is fixed at source level. The persistent allocations are deliberate, but their total committed size is not covered by a global host-commit budget.

### 1.2 GPU resources

The current code uses several materially different allocation types:

| Path | Resource class | Physical backing |
|---|---|---|
| `Host::shared_buffer` | custom write-back, L0, CPU mapped, UAV | system memory shared with GPU |
| `Host::upload_buffer` | D3D12 upload heap, CPU mapped | system memory / upload memory |
| `Host::uav_buffer` | default heap, UAV | device-local memory |
| `Host::mapped_card_buffer` | GPU upload heap, CPU mapped | device-local memory / BAR path |
| `resource::host_texture` | committed default-heap texture, or reserved texture | device-local memory or tile-backed heaps |
| `pool::texture` | placed texture in 64 MiB heap blocks | device-local memory |
| `tiles::take` | 64 KiB tiles from 64 MiB heaps | device-local memory |
| `inplace::place_for` | placed buffer over opened title memory | existing system memory, opened/locked by D3D12 |
| `shadow::by_address` | shared L0 staging plus optional device-local UAV twin | system memory plus optional local VRAM |

The two-sided by-address path is intentional: the L0 side is the CPU's writable source and the L1 side is what shaders access. The fallback now correctly reuses the original L0 resource as the shader-visible resource instead of allocating a duplicate L0 resource.

---

## 2. Findings

### 2.1 High — no universal L0/system-memory admission budget

**Files:** `host.rs`, `memory.rs`, `shadow.rs`, `texture.rs`, `pool.rs`, `residency.rs`, `descriptor/host.rs`

`Host::shared_buffer()` creates a committed custom L0 resource and maps it. It does not reserve against a process-wide L0 allowance, available physical RAM, or available commit. The same is true of the general `Host::upload_buffer()` path. Those functions are used by multiple subsystems, including:

- title-buffer shadows and by-address L0 staging;
- the directory and fault buffers;
- texture staging when a pooled block is unavailable or the texture is too large to pool;
- list uploads and scratch buffers;
- some descriptor/list helper buffers;
- card-copy staging and other CPU-visible resource paths.

The optional `residency` policy does not solve this globally:

- `VICTORY_RESIDENCY` is **off by default**.
- When enabled, its checks primarily throttle texture prefetch and speculative staging growth.
- Ordinary shared buffers, the by-address directory/arenas' L0 shadows, general upload buffers, and all other L0 users do not pass through one shared byte reservation.
- The policy samples available commit, not a reservation ledger that accounts for pending allocations from all callers.

**Impact:** independent subsystems can commit substantial system memory while each believes its own operation is acceptable. DXGI's non-local budget is not a substitute for a system-wide committed-memory limit, and neither current physical RAM nor commit is reserved atomically before allocation.

**Recommended direction:** add a shared L0 admission/reservation API with separate physical-RAM and system-commit headroom inputs. Reservations must be made before resource creation, rolled back on failure, and transferred to a resource-lifetime owner on success. Separate demand-critical allocations from speculative prefetch. Do not simply cap all L0 allocations at one arbitrary number.

### 2.2 High — local-VRAM query failure is fail-open for by-address allocation

**Files:** `host.rs::video_memory()`, `host.rs::query_video_memory_groups()`, `shadow.rs::by_address()`

`Host::video_memory()` returns `None` unless **both** local and non-local DXGI queries succeed. The by-address allocator then evaluates:

```rust
let room = host.video_memory().is_none_or(|[budget, used, ..]| {
    used.saturating_add(len) < budget / 100 * 97
});
```

Therefore, if either segment query fails—including a failure of the non-local query while local data might otherwise be available—`room` becomes true. The allocator can continue trying local-VRAM allocations without a valid local-budget sample. The per-class `BY_ADDRESS_CARD_USED` allowance still caps this class (4 GiB by default), but it does not prove that the adapter has that much available.

Other optional gates in `shadow.rs` and `resource.rs` similarly skip their DXGI percentage check when `video_memory()` is `None`; some have independent class caps, but none receives an explicit “local query valid / invalid” state.

**Impact:** telemetry loss can turn a protective budget check into permission to allocate. The local by-address cap limits the damage but is not a replacement for a current adapter budget.

**Recommended direction:** query local and non-local segments independently and preserve validity per segment. Any local-VRAM admission decision must use a valid local sample or take a conservative fallback path. Do not conflate “query unavailable” with “zero usage” or “unlimited room.” Add tests for local-query failure, non-local-query failure, and both failing.

### 2.3 High — independent GPU allocators do not reserve against one shared budget

**Files:** `shadow.rs`, `resource.rs`, `pool.rs`, `tiles.rs`, `host.rs`

The branch has useful per-class controls, but they are not one allocator:

- By-address local allocations use `BY_ADDRESS_CARD_USED` and the 97% DXGI threshold.
- Ordinary title-buffer copies use `CARD_BYTES` and `card_limits()`.
- Window card copies and mapped-card windows use separate counters and limits.
- Texture copies use `resource::room()`, `KINDS`, `tiles::given_total()`, and the generic texture pool.
- Tile-backed textures allocate heaps through a separate tile pool.
- Render targets and depth/stencil twins are created through committed-resource paths and do not all pass through the same texture-queue admission test.
- D3D12's `CurrentUsage` is sampled at allocation time; pending creations from other classes are not reserved in a shared ledger.

Two specific issues make the texture admission rule weaker than a unified budget:

1. In `resource::room()`, the initial `filled < texture_floor_bytes(...)` check returns true before comparing current DXGI usage with the local budget. The floor is up to 2 GiB, capped at one quarter of the reported local budget. It guarantees a minimum amount of texture-copy admission even if other classes have already consumed most of the adapter budget.
2. `VICTORY_TEXTURE_BUDGET_MB`, when set, makes `room()` compare only the texture-class `filled` count against that configured limit and returns without checking current DXGI local usage. A configured limit larger than actual available headroom can therefore over-admit.

The render-target reservation helper `targets_room_kept()` influences the texture queue's room calculation; it does not itself reserve VRAM or prevent the render-target/twin creation path from allocating.

**Impact:** the 97% or 90% checks are point-in-time samples, and class-local counters do not include all other classes' pending reservations. A class can pass its own test while the total workload is near or beyond the adapter budget.

**Recommended direction:** implement a central local-VRAM reservation ledger shared by committed buffers, by-address twins, ordinary card copies, texture heaps, tile heaps, render targets, and depth twins. Reserve before creating resources; commit on success; release when the owning resource is destroyed. Reconcile against DXGI without double-counting its `CurrentUsage`. Make the texture floor a priority policy inside the global budget, not an unconditional bypass.

### 2.4 High — in-place memory cap has a concurrent check-then-increment race

**File:** `inplace.rs::place_for()`

The function checks:

```rust
STATS[1].load(...) + STATS[3].load(...) + len > most()
```

It only increments the corresponding live-byte counter after opening the title memory and successfully creating the placed buffer. The check and the later increment are not one atomic reservation.

At `VICTORY_INPLACE=2`, both title-buffer and loose-window paths can call this function. Those paths are protected by different maps/locks, so concurrent calls can both observe enough room and both open memory before either increments the counter. The configured `VICTORY_INPLACE_MB` cap (4 GiB by default) is therefore not a strict concurrent cap at level 2.

The code comments also correctly note that opening private address memory can lock pages into system RAM, including pages not yet touched. While such a heap is open, the title cannot decommit, release, or protect those pages successfully. The mode is opt-in (off by default), and `VICTORY_INPLACE=2` must not be combined with late-wait mode according to the source comments.

**Recommended direction:** reserve the byte count atomically before opening the heap; roll it back on every failure and transfer it to the `Placed` lifetime on success. Keep the title-memory-freeing notification contract explicit and test it against actual runtime decommit/free calls.

### 2.5 Medium/High — system-memory pressure safeguards are optional and fail open on a failed sample

**File:** `residency.rs`

The memory-pressure policy is enabled only with `VICTORY_RESIDENCY=1`. With it off, `refresh()`, commit throttling, and pressure-based pool trimming do not run.

When enabled, `sample_commit()` leaves `AVAILABLE_COMMIT` at `u64::MAX` if the first `GlobalMemoryStatusEx` sample fails. The admission helpers then interpret that value as abundant commit:

- `has_upload_reserve(u64::MAX, ...)` returns true;
- `has_growth_reserve(u64::MAX, ...)` returns true;
- `critical_commit()` does not enter critical mode based on the unavailable sample.

The periodic `refresh()` keeps the previous pressure state on a failed sample; if no valid sample has ever succeeded, that state begins unpressured. This is another fail-open telemetry path.

**Impact:** enabling the feature does not guarantee conservative behavior when the OS memory query fails. With the feature disabled (default), these safeguards do not protect the general L0 allocation paths at all.

**Recommended direction:** represent sample validity separately from the numeric value. A failed first sample should not become `u64::MAX`; speculative growth should stop or be tightly limited until a valid sample exists. Keep essential demand allocations distinguishable from speculative ones.

### 2.6 Medium — OOM retry/backoff is not applied consistently

**Files:** `residency.rs`, `host.rs`, `resource.rs`, `texture.rs`, `pool.rs`

`residency::allocation_error()` establishes a 500 ms retry delay for `E_OUTOFMEMORY`, but the reviewed allocation paths do not consistently report failures to it:

- `resource::host_texture()` reports a failed `CreateCommittedResource` call.
- `Host::shared_buffer()` logs failures but does not report them to `allocation_error()`.
- `Host::upload_buffer()` logs failures but does not report them.
- `Host::uav_buffer()` and `Host::mapped_card_buffer()` do not report creation or `MakeResident` failures to the retry policy.
- `Host::resident()` returns a `MakeResident` error but does not itself feed the OOM backoff.
- Texture-pool and tile-heap creation failures are not consistently routed through the same policy.
- In `resource::host_texture()`, a later `resident()` or mapping failure is distinct from the earlier committed-resource creation error and is not reported through the same OOM path.

**Impact:** after an OOM in one allocation class, other paths can continue retrying allocations during the same pressure episode. The throttle currently protects only some texture-creation failures, not the whole allocator.

**Recommended direction:** centralize allocation failure classification around resource creation and residency. Preserve HRESULTs and distinguish local-VRAM exhaustion, host-commit exhaustion, device removal, unsupported resource type, and mapping failure. Apply backoff only to the relevant pressure classes.

### 2.7 Medium — pool retention can hold substantial memory after demand falls

**Files:** `pool.rs`, `host.rs`, `shadow.rs`, `texture.rs`

The pool sizes are deliberate performance trade-offs, but the retained amounts are material:

- Generic texture pool blocks are 64 MiB. When the sampled local usage is below 85% and `keep_freed()` is true (the default), `SPARES` can be 64 empty blocks: up to **4 GiB** of local heap capacity retained for reuse. Otherwise the target is two blocks.
- Staging pool blocks are also 64 MiB and retain up to eight empty blocks: up to **512 MiB** of system/upload memory.
- List scratch chunks are 4 MiB (first chunk can be 256 KiB). The idle scratch pool can retain up to **1 GiB** when `keep_freed()` is true and the host is not classified as limited RAM; otherwise its cap is 128 MiB.
- Snapshot storage has its own pool, described in section 2.8.
- `pool::room()` with `VICTORY_RESIDENCY=0` updates the desired spare count and returns without actively sweeping both pools. The lower target is applied on a later pool take/reclaim. With residency enabled, the pool is swept and idle blocks can be released each second.

**Impact:** these are reusable caches, not necessarily leaks, but a reduction in budget or system headroom may not immediately release all idle blocks when the optional residency policy is off. Their bytes also belong in a shared accounting model so one pool's reusable capacity is not invisible to other allocation classes.

**Recommended direction:** make pressure-driven trimming independent of speculative-texture admission, and report held, free, and reclaimable bytes separately. Consider smaller defaults or a pressure-triggered trim path that remains active even when speculative residency throttling is disabled.

### 2.8 Medium — snapshot cache has a one-buffer exception to its nominal 512 MiB cap

**File:** `shadow.rs::give_back()`

The snapshot pool sorts returned `Vec<u8>` buffers largest first. It keeps the largest buffer even if that first buffer alone exceeds the nominal `KEPT = 512 MiB` limit; the byte-limit check is only applied after at least one buffer has already been kept. This behavior is consistent with the comment that the largest one is kept, but it means 512 MiB is not a strict maximum. A single very large snapshot can remain cached for the process lifetime (unless later replaced by pool policy or process exit).

**Impact:** the pool's actual retained bytes can exceed 512 MiB by the size of its largest cached snapshot.

**Recommended direction:** decide explicitly whether retaining one oversized buffer is intended. If a hard cap is required, reject or trim a buffer larger than the remaining budget and expose the oversized retained buffer in diagnostics.

### 2.9 Medium — logical card-copy counters include some L0 fallback allocations

**File:** `shadow.rs::card_for()`, `shadow.rs::window_card_for()`, `shadow.rs::vram_breakdown()`

When `VICTORY_CARD_ALL=1`, `card_for()` can fall back to `host.shared_buffer()` if a device-local card copy could not be made; it still increments `CARD_BYTES[0]`. Similarly, with `VICTORY_WINDOWS_OWN=1`, `window_card_for()` can fall back to an L0 shared buffer and still increments `WINDOW_CARD_BYTES`.

Those counters therefore describe the logical second-side/copy class in these fallback cases, not strictly device-local bytes. `vram_breakdown()` uses them in a local-VRAM breakdown, and `card_room_kept()` uses `CARD_BYTES[0]` when reserving texture room.

**Impact:** local-VRAM diagnostics can overstate actual local allocation, and texture-room reservation can be more conservative than actual local usage when these fallbacks are active. This is distinct from the by-address fallback counter fix already made on this branch.

**Recommended direction:** separate logical copy bytes from physical local-VRAM bytes. Use only the physical local counter in local-VRAM breakdowns and VRAM reservation arithmetic.

### 2.10 Medium — descriptor mirroring can add a large delayed host-memory footprint

**Files:** `descriptor.rs`, `descriptor/host.rs`

The host descriptor heap is deliberately created lazily because the source notes that a host view heap the size of the title costs **over 100 MiB of commit**. On AMD-sized heaps the implementation can target 2^21 view descriptors (or attempt 2^22 descriptors when raw twins are enabled), and it may probe heap sizes by creating temporary shader-visible heaps before choosing the final size.

The host-side mirror also allocates per-slot metadata: atomic generation keys, quick lookup keys, per-slot resource-holding mutexes, slot flags, tabled-frame state, and optional diagnostics write tracking. These vectors scale with the title descriptor count and are separate from the driver's descriptor-heap allocation.

**Impact:** descriptor mirroring can create a substantial commit spike well after boot, when the first shader-visible heap is first used. A process can therefore pass early startup and still experience a large later host-memory increase.

**Recommended direction:** expose descriptor heap counts, requested/final descriptor counts, metadata byte estimates, probe attempts, and actual process-commit deltas. Avoid assuming the GPU descriptor heap's nominal size captures the full host-side cost.

---

## 3. Previously identified fixes still present at this revision

The following fixes were rechecked in the source at `dad7969cda514ec56384632bec4528d9de4ea3cf`:

1. **Duplicate by-address L0 allocation:** fixed. `shadow::by_address()` reuses the original shared staging resource in the fallback branch; it does not create a second same-sized shared buffer.
2. **By-address live local-VRAM reservation:** fixed. `BY_ADDRESS_CARD_USED` is reserved with an atomic compare/exchange, rolled back if the local UAV allocation fails, and released from `Shadow::drop()`.
3. **By-address fallback local-VRAM diagnostics:** fixed. The by-address-specific local counters are only incremented when a device-local resource was actually created.
4. **Directory/arena failed-reservation leak:** fixed at source level. `upload::Reservation` releases the exact `VirtualAlloc2` base with `VirtualFree(..., 0, MEM_RELEASE)` unless `into_raw()` transfers ownership. Both `Memory::new()` and `Memory::another()` use the guard around fallible initialization.
5. **Reservation tests added:** tests check `MEM_FREE` after guard drop and `MEM_COMMIT` after ownership transfer followed by explicit cleanup. They have not been executed in this audit environment.

The normal title-buffer two-sided path (L0 staging plus L1 local copy) remains intentional and is not the duplicate-L0 defect.

---

## 4. Recommended priority order

| Priority | Work | Reason |
|---|---|---|
| P0 | Build a shared local-VRAM reservation/admission layer | Prevent independent allocators from collectively over-admitting the adapter |
| P0 | Add global L0/system-RAM/commit admission | Protect the host from unbounded aggregate committed memory |
| P1 | Make DXGI and OS-memory telemetry validity explicit and fail conservatively | Prevent failed samples from granting allocation permission |
| P1 | Make all OOM/MakeResident failures feed a shared classified backoff | Stop repeated allocation attempts during pressure |
| P1 | Make in-place cap reservation atomic | Enforce `VICTORY_INPLACE_MB` under concurrent calls |
| P1 | Add active pool trimming on pressure even when speculative residency is off | Release idle local and host memory promptly |
| P2 | Separate logical-copy counters from physical local-VRAM counters | Make diagnostics and budget decisions reflect actual memory tiers |
| P2 | Bound/report snapshot, descriptor, scratch, staging, and upload-arena retention | Make delayed commit spikes and persistent caches visible |

Do not implement a single arbitrary global percentage as the fix. The allocator needs separate local-VRAM, physical-RAM, and system-commit budgets, with per-class priorities and pending reservations.

---

## 5. Diagnostics required to validate this audit at runtime

A useful per-frame/per-second memory report should separate:

### Device-local
- DXGI local budget, current usage, available reservation, and query validity.
- Pending local reservations by class.
- Live local bytes: by-address, title-buffer copies, window copies, GPU-upload/BAR windows, texture committed resources, texture-pool heaps (held/free), tile heaps (held/free), render targets, depth/stencil twins, indirect/batch buffers.
- Bytes retained in empty pools and bytes eligible for release.
- CreateCommittedResource/CreateHeap/MakeResident failures by HRESULT and class.

### System memory and commit
- Available physical RAM, available commit, total commit, and sample validity.
- L0 shared buffers, upload buffers, texture staging, pooled staging blocks, list scratch, snapshot buffers, descriptor metadata, title address arenas, directory, in-place opened pages, and deferred-retirement bytes.
- For each pool: live bytes, free cached bytes, oldest idle age, configured cap, and actual retained bytes.
- Failed allocations and MakeResident errors by class.

### Title-address allocator
- Directory bytes and reservation lifetime.
- Arena capacity versus pages currently held versus free pages.
- Number of 64 MiB arenas, total committed arena bytes, held-page limit, and the one-arena overshoot.
- 4 MiB upload-arena capacity, used blocks, free blocks, and total committed bytes.
- By-address L0 and L1 bytes separately, fallback count, and local-query validity.

Do not add DXGI `CurrentUsage` to the process's resource counters as though they were disjoint: DXGI usage already includes resources represented by those counters. Use the counters to explain the DXGI total, not to add a second copy of it.

---

## 6. Verification limits

- This was a source-level review of the exact branch revision recorded at the top.
- The current branch source was fetched for the allocator, shadow, host resource creation, texture staging, texture and tile pools, residency, in-place memory, descriptor mirroring, and lifetime/release paths.
- No Windows build was run.
- No Windows unit tests were executed.
- No GTA 6 runtime session, allocation-failure injection, DXGI budget-pressure reproduction, or Windows commit-pressure reproduction was run.
- Therefore the findings are source-confirmed control-flow/accounting issues or clearly described retention policies; their real-world byte impact still needs runtime measurement.
- No code fix is claimed for the outstanding findings in this document.
