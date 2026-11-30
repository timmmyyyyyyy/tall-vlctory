# VIctory-Belobug-AMD memory-allocation audit — post shared-ledger commit

**Repository:** https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD  
**Branch:** `fix/by-address-l0-fallback`  
**Audited revision:** `34fc3b15c135ab7e6a1a0ad950103cf2fcba3207`  
**Audit date:** 2026-11-29 (local date)  
**Scope:** Full source-level follow-up of the GPU and title-memory allocation paths affected by the previous memory audits and the shared local-VRAM reservation commit. This includes local/default heaps, L0 shared buffers, resource pools, texture/tiled allocations, title-address arenas, residency, and resource lifetime/accounting.

This is a source audit. No Windows build, test suite, allocation-failure injection, or GTA 6 runtime session was run for this document. Findings are marked as compile-time-confirmed, source-confirmed control-flow defects, or runtime risks where appropriate.

## Executive summary

The latest commit attempts to introduce a shared local-VRAM reservation ledger across card-backed shadows and use that ledger when deciding whether to admit more texture memory. The implementation is incomplete in its current committed state.

The most important result is that the current branch has source-visible Windows compilation failures:

1. `resource::room()` calls `crate::shadow::local_vram_usage()`, but no such function is defined in `shadow.rs`.
2. The zero-budget unit test calls `texture_room_admitted()` with seven arguments, while its definition requires eight.

Even after those compile blockers are corrected, the ledger does not yet cover all GPU allocation classes. In particular, tiled-resource allocations made for GPU writes bypass the room check, and ordinary host texture creation/pool growth is not admitted through the same gate. The ledger's current reconciliation formula also cannot reliably distinguish reservations that DXGI has not yet reported from unrelated allocations that have appeared in the usage sample.

The earlier duplicate-L0 by-address fallback is fixed in the current source. The earlier concern that a failed non-local DXGI query invalidates a successful local query is also no longer accurate: the current helper requires local telemetry but treats the non-local segment as optional. However, a separate mip-selection path still treats missing local telemetry as zero usage and therefore chooses its least restrictive setting.

## Severity and confidence

- **P0 — Build blocker:** the checked-in source cannot compile for the affected target/configuration.
- **P1 — Critical allocation/admission defect:** a code path can allocate outside the intended budget gate or the ledger can materially under-account.
- **P2 — Significant pressure/retention issue:** can cause avoidable memory pressure, delayed recovery, or persistent capacity loss.
- **P3 — Lower-priority accounting/diagnostic issue:** does not by itself establish unsafe allocation, but makes actual usage harder to reason about.

“Confirmed” means the relevant control flow is directly present in the audited source. It does not mean the resulting runtime failure was reproduced.

---

## 1. P0 — Windows build references a missing local-VRAM accessor

**Status:** Confirmed source defect  
**Affected files:**
- `crates/victory-gpu/src/resource.rs`
- `crates/victory-gpu/src/shadow.rs`

**Evidence:**
- [resource.rs — room(), call to local_vram_usage](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L1818-L1842)
- [shadow.rs — complete LocalVramLedger implementation and reservation helpers](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/shadow.rs#L260-L320)

`resource::room()` calls:

```rust
let used = crate::shadow::local_vram_usage(used);
```

The audited `shadow.rs` defines `LocalVramLedger`, `reserve_local_vram()`, `release_local_vram()`, and `LocalVramReservation`, but does not define or re-export `local_vram_usage()`. A repository-wide source search found no definition elsewhere.

Because `resource::room()` is compiled under `cfg(windows)`, the Windows build encounters an unresolved function reference. This is not a runtime-only concern: the branch cannot reach meaningful Windows testing until the symbol is implemented or the call is removed/replaced.

**Required correction:**
- Implement the accessor in the owning module and make its semantics explicit, or remove the call and use a correctly defined API.
- The accessor must use the same ledger state and lock as reservation/release.
- Define whether the returned value is the effective local usage, and how it reconciles DXGI `CurrentUsage` with pending reservations.
- Add unit tests for no reservations, pending reservations, DXGI catching up, usage moving independently, budget changes, and all reservations being released.

Do not simply return `used + reserved`: that can double-count reservations already reflected by DXGI.

## 2. P0 — The zero-budget admission test has the wrong argument count

**Status:** Confirmed source defect  
**File:** `crates/victory-gpu/src/resource.rs`

**Evidence:**
- [texture_room_admitted definition and tests](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L1782-L1878)

`texture_room_admitted()` takes eight arguments:

1. local budget
2. local usage
3. texture-class bytes already filled
4. card-buffer reservation
5. render-target reservation
6. optional texture-class limit
7. floor
8. normal percentage threshold

The test `zero_budget_never_admits` calls it with only seven:

```rust
assert!(!texture_room_admitted(0, 0, 0, 0, None, 0, 90));
```

The missing value is the render-target reservation argument (or, if the intended parameter order changes, the test must be updated to match the final signature). The test target therefore has an independent compile error.

**Required correction:**
- Supply all eight arguments in the intended order.
- Keep the test focused on the zero-budget behavior.
- Compile the test target after fixing finding 1; do not treat the current tests as passing.

---

## 3. P1 — GPU writes to tiled textures allocate physical heaps without the room gate

**Status:** Confirmed source control-flow defect; applies when on-demand tiled textures are enabled  
**Affected files:**
- `crates/victory-gpu/src/texture.rs`
- `crates/victory-gpu/src/resource.rs`
- `crates/victory-gpu/src/tiles.rs`

**Evidence:**
- [texture.rs — card_writes defers the card_wrote operation](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/texture.rs#L1051-L1129)
- [resource.rs — OnDemand::card_wrote](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L2770-L2798)
- [tiles.rs — card_wrote_on calls give_locked without a room argument](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/tiles.rs#L393-L430)
- [tiles.rs — take creates a 64 MiB default heap](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/tiles.rs#L145-L190)

The upload path uses `Tiled::uploaded(..., room)`; that path can refuse to give additional tiles when the card has no room. The GPU-write path is different:

1. `texture::card_writes()` claims levels and defers a host-side step.
2. The deferred step calls `OnDemand::card_wrote()`.
3. `Tiled::card_wrote()` calls `card_wrote_on()`.
4. `card_wrote_on()` calls `give_locked()` for the written levels.
5. `give_locked()` calls `tiles::take()` if the levels do not already have tiles.
6. `tiles::take()` creates a new 64 MiB default heap when no existing heap has enough free tiles.

There is no local-budget or shared-ledger admission argument on this path. The `room` boolean is only passed to the upload path. A GPU write can therefore allocate tile memory even when the ordinary texture-upload path has already decided there is no room.

This is conditional on `VICTORY_LEVELS_ON_DEMAND=1`, but it is a real bypass in that feature's allocation path. The tile heap allocation also does not create a `LocalVramReservation`.

**Impact:**
- A write into a previously unbacked level can create another 64 MiB local heap after the texture queue has stopped admitting uploads.
- Multiple textures/levels can grow the tile heap pool beyond the intended texture-room threshold.
- The DXGI usage sample may not reflect a newly created heap immediately, and there is no reservation to cover that interval.
- The tile pool can retain one empty 64 MiB heap by design; additional empty heaps are released only when a texture gives all of their runs back.

**Required correction:**
- Make tile-heap growth go through local-memory admission/reservation, not just the upload caller.
- Reserve the full heap size before `CreateHeap`, not merely the number of tiles requested; release on every failed creation and when the heap is actually released.
- Decide explicitly how mandatory GPU writes behave when the budget is exhausted. They must not silently bypass the budget; use a documented fallback/failure policy.
- Add tests for concurrent tile requests, a full budget, heap-creation failure, and GPU-write allocation after upload admission has closed.

## 4. P1 — Ordinary host-texture creation is outside the shared room/admission gate

**Status:** Confirmed source architecture gap  
**Affected files:**
- `crates/victory-gpu/src/resource.rs`
- `crates/victory-gpu/src/pool.rs`
- `crates/victory-gpu/src/draw.rs`

**Evidence:**
- [resource.rs — hosted() makes a host texture on first use](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L1635-L1710)
- [resource.rs — host_texture_as() creates pooled or committed textures](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L2587-L2730)
- [pool.rs — texture() grows a 64 MiB default-heap block](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/pool.rs#L646-L735)
- [draw.rs — room gate for the heap-texture staging pass](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/draw.rs#L2280-L2325)

`resource::room()` is used by the texture-by-index staging pass and by the on-demand tiled upload path. It is not a universal gate around `hosted()` or `host_texture_as()`.

When a title texture is first used, `hosted()` can call `host_texture()`. That path either:
- obtains a placed texture from `pool::texture()`, which may grow a new 64 MiB default heap; or
- creates a committed default-heap texture directly.

Neither operation first reserves bytes through the shared local-VRAM ledger or requires `resource::room()` to approve the allocation. The pool's own retry delay and resident/mapped checks are not a VRAM budget.

This means the new ledger does not govern the full population of host textures. Even if the missing `local_vram_usage()` accessor is implemented, this path can still make local allocations between DXGI samples without a corresponding reservation.

**Impact:**
- First-use texture creation can consume local VRAM independently of the texture-room gate.
- Pooled texture growth can add a full 64 MiB heap when the pool has no fitting free range.
- Direct committed textures and depth companion resources can add more local allocations while the texture-by-index queue is stopped.
- The 97% ceiling in `resource::room()` is not a global ceiling while this class remains outside it.

**Required correction:**
- Identify every local allocation site, including committed textures, placed texture heaps, depth twins, target resources, tiled heaps, UAV buffers, mapped GPU-upload buffers, and by-address shadows.
- Route each local allocation class through one shared reservation mechanism, or document and enforce a separate bounded policy with coordinated headroom.
- Make the reservation correspond to the actual allocation size (heap size for a heap, not only the texture piece size).
- Ensure rollback on creation/residency failure and release when the underlying heap/resource is actually destroyed.

## 5. P1 — The local-VRAM ledger is not yet a reliable global reconciliation mechanism

**Status:** Confirmed architectural limitation in the current implementation  
**File:** `crates/victory-gpu/src/shadow.rs`

**Evidence:**
- [LocalVramLedger::reserve and release](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/shadow.rs#L260-L320)
- [unreserved host-texture and tile allocation paths](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L1635-L1710)
- [unreserved tile-heap growth](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/tiles.rs#L145-L190)

The ledger tracks only allocations that explicitly call `reserve_local_vram()`: card-backed buffer copies, their optional before buffers, mapped/card-backed windows, and by-address device-local shadows.

Other local allocations still occur outside that ledger, including ordinary host textures, texture-pool heaps, tiled heaps, and various host-created resources. Those allocations appear in DXGI `CurrentUsage` only when the system's sample catches up.

The current reservation formula is:

```rust
effective = max(used, baseline_usage + next_reserved)
```

This is useful for one narrow case: DXGI's sample is stale and has not yet reflected the tracked allocations. It avoids simply adding all tracked reservations to a usage sample that may already include them.

However, it cannot reliably distinguish a tracked reservation that has appeared in `CurrentUsage` from a separate, untracked allocation that appeared in the same interval. For example, if the baseline was 100 MiB, 20 MiB is reserved but not yet reflected, and an unrelated 10 MiB allocation is reflected first, `max(110, 120)` reports 120 MiB even though the real total can be 130 MiB. The observed usage increase has effectively hidden part of the still-pending reservation.

This is not a claim that DXGI always updates in this order. It is a concrete limitation of using `max()` without either global allocation serialization or attribution of the usage delta.

**Required correction:**
- Finish the shared accessor and define its reconciliation model.
- Bring all VIctory-managed local allocation paths under the same reservation/admission mechanism, or explicitly account for each untracked class before allowing another reservation.
- Consider allocation creation and reservation publication as one serialized operation, so another allocator cannot spend the same apparent headroom.
- Keep DXGI usage as system reconciliation, not as a substitute for tracking allocations made between samples.
- Add deterministic tests that interleave tracked reservations, untracked allocations, delayed DXGI samples, partial sample catch-up, and budget changes.

## 6. P1 — Missing local telemetry still makes mip selection fail open

**Status:** Confirmed source behavior  
**Affected file:** `crates/victory-gpu/src/resource.rs`

**Evidence:**
- [video_memory_percent() maps unavailable telemetry to zero](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L1292-L1338)
- [over_cap() chooses its mip cap from that percentage](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L1316-L1338)
- [hosted() uses base_level() for eligible placed textures](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L1678-L1708)

`video_memory_percent()` turns a missing local-memory sample into `0` with `unwrap_or(0)`. `over_cap()` interprets 0% as the least pressured range and selects a maximum dimension of 1024 rather than the more restrictive 512/256 choices used at higher reported usage.

Therefore, if the local DXGI query fails, the mip-selection policy can choose the least restrictive host-copy size. The main `resource::room()` path does fail closed when its local telemetry is missing, but that does not protect all first-use host texture creation: `hosted()` can still call `base_level()` and `host_texture()`.

**Important distinction from the older audit:** the current `video_memory_from_segments()` helper requires the local segment but defaults a missing non-local segment to zero. A failed non-local query no longer invalidates a successful local sample. The remaining issue here is specifically the local-query failure being translated into 0% for mip selection.

**Required correction:**
- Preserve `Option`/validity through the mip policy instead of converting missing telemetry to 0%.
- Choose a conservative bounded mip policy, or refuse optional host-copy growth, when local usage is unknown.
- Add tests for local query success, local query failure, and non-local query failure independently.

## 7. P1 — L0 shared buffers and title-address arenas have no universal host-commit admission

**Status:** Confirmed source policy gap  
**Affected files:**
- `crates/victory-gpu/src/host.rs`
- `crates/victory-gpu/src/upload.rs`
- `crates/victory-gpu/src/memory.rs`
- `crates/victory-gpu/src/residency.rs`

**Evidence:**
- [host.rs — shared_buffer() creates a committed L0 resource](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/host.rs#L10155-L10210)
- [upload.rs — VirtualAlloc2 reservation and commit](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/upload.rs#L96-L125)
- [memory.rs — 64 MiB arena growth](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/memory.rs#L390-L430)
- [residency.rs — opt-in host-memory pressure controls](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/residency.rs#L1-L115)

`Host::shared_buffer()` creates committed CPU-visible L0 resources and maps them. The title-address allocator also reserves and commits virtual memory in 64 MiB arena units through `upload::Reservation`.

The residency subsystem has useful host-commit and speculative-growth controls, but it is opt-in (`VICTORY_RESIDENCY=1`) and is not a universal admission gate for all shared buffers or all title-address arena growth. A successful GPU-local reservation does not imply that the PC has enough available commit or physical RAM for the required CPU-side staging allocation.

**Impact:**
- A large by-address request can fail at the L0 staging allocation before the local-VRAM fallback decision is reached.
- Repeated large L0 commits can add host commit pressure even when local VRAM is available.
- GPU-local and system-commit pressure can be confused if the two budgets are treated as one number.

**Required correction:**
- Add a common host-memory admission policy for large L0 committed resources and title-address arena growth.
- Track available physical memory and available commit separately.
- Separate mandatory live allocations from speculative staging/prefetch.
- Ensure all failure paths return temporary title-address reservations and release D3D12 resources in the correct order.

## 8. P2 — Several allocation failures do not feed the common residency backoff

**Status:** Confirmed source inconsistency  
**Affected files:**
- `crates/victory-gpu/src/host.rs`
- `crates/victory-gpu/src/resource.rs`
- `crates/victory-gpu/src/tiles.rs`

**Evidence:**
- [host.rs — shared_buffer() failure path](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/host.rs#L10155-L10210)
- [host.rs — mapped_card_buffer() and uav_buffer() failure paths](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/host.rs#L10215-L10320)
- [resource.rs — host texture resident/mapped failure path](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L2690-L2725)
- [tiles.rs — tile heap creation failure path](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/tiles.rs#L154-L185)
- [residency.rs — allocation_error() retry window](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/residency.rs#L35-L60)

Some creation paths call `residency::allocation_error()` when `CreateCommittedResource` or `CreateHeap` fails. Other equivalent failures only log and return `None`:

- `shared_buffer()`
- `uav_buffer()`
- `mapped_card_buffer()`
- the tile heap creation path
- resident/mapped failure of an ordinary host texture

This makes failure handling inconsistent. A repeated call site can retry an expensive allocation immediately even though another resource class would have activated the retry window.

**Required correction:**
- Centralize error classification for create, make-resident, and map failures.
- Route equivalent OOM/residency failures through one backoff mechanism.
- Keep resource-class and HRESULT details in logs.
- Avoid applying the same backoff to permanent invalid-argument/device-removed errors without classification.

## 9. P2 — The 97% local-budget policy leaves very little unreserved headroom

**Status:** Confirmed policy; runtime impact depends on concurrent resource classes and WDDM budget changes  
**Files:** `crates/victory-gpu/src/shadow.rs`, `crates/victory-gpu/src/resource.rs`

**Evidence:**
- [shadow.rs — by-address and card-copy reservation percentages](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/shadow.rs#L540-L730)
- [resource.rs — hard 97% local ceiling](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L1782-L1842)

By-address allocations use a strict 97% limit. Card copies and their before buffers can also use 97% when the card-room reservation policy is enabled (the default unless disabled). The texture gate also has a hard 97% ceiling.

A 3% margin can be small in absolute terms on a large card, but it is not a guarantee of safe headroom when some resource classes are not in the ledger, the budget can change, and allocation operations are not all serialized through one reservation system.

**Required correction:**
- Do not tune this percentage in isolation.
- First complete global accounting/admission and include in-flight allocations.
- Then measure real budget movement, allocation latency, and non-ledger resource growth before choosing a threshold.
- Keep the hard ceiling configurable only if the resulting policy remains bounded and tested.

## 10. P2 — Texture pool policy can retain up to 4 GiB of empty local heaps

**Status:** Confirmed configured/default retention behavior; not necessarily a leak  
**File:** `crates/victory-gpu/src/pool.rs`

**Evidence:**
- [pool.rs — 64 MiB block size, 64 kept empty blocks, and default ahead count](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/pool.rs#L20-L95)
- [pool.rs — reclaim policy](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/pool.rs#L300-L365)

The texture pool uses 64 MiB default-heap blocks. When the keep-freed policy is enabled and local usage is below 85% of budget, it can retain up to 64 empty texture blocks (4 GiB). The default is to keep freed memory unless `VICTORY_KEEP_FREED=0`. The pool can also make blocks ahead; the default `VICTORY_RIPE_BLOCKS` value is 12.

This is an intentional cache policy, not proof of a leak. However, it can retain a substantial amount of local memory after the textures that originally needed it have gone away. The retained blocks remain part of system-level GPU usage and reduce headroom for other resource classes.

**Required correction:**
- Report live texture bytes, partially used heap capacity, and fully empty retained heaps separately.
- Reconsider the 4 GiB retained ceiling for lower-budget adapters.
- Scale the spare limit to local budget and current pressure rather than only a binary below-85% test.
- Ensure pool trimming is triggered promptly after a budget reduction.

## 11. P2 — A 64 MiB title-address arena can overshoot the remaining held-page allowance

**Status:** Previously documented; still relevant in the current source  
**Files:** `crates/victory-gpu/src/memory.rs`, `crates/victory-gpu/src/upload.rs`

**Evidence:**
- [memory.rs — arena growth](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/memory.rs#L390-L430)
- [upload.rs — 64 KiB page and VirtualAlloc2 reservation](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/upload.rs#L90-L125)

The title-address memory manager grows in 64 MiB arenas. Its held-page limit is enforced when pages are admitted, but the arena backing is acquired in a full unit. If less than 64 MiB remains under the page allowance, the next successful growth can reserve a complete additional arena even though only part of it can be used before the held-page limit is reached.

The maximum overshoot attributable to one final arena is less than or equal to one 64 MiB arena. This is backing capacity/commit, not necessarily 64 MiB of pages actively used by the title.

**Required correction:**
- Track arena capacity separately from pages actually held.
- Either cap the final reservation to the remaining allowance (if the allocator supports it safely) or document the maximum overshoot as part of the budget.
- Add a boundary test with the held-page count just below the limit.

## 12. P3 — Texture pool callback failure permanently strands a piece

**Status:** Confirmed deliberate failure policy; low-frequency leak/capacity-loss risk  
**File:** `crates/victory-gpu/src/pool.rs`

**Evidence:**
- [pool.rs — give_back_with() and SetPrivateDataInterface failure](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/pool.rs#L580-L635)

The pool attaches a small COM reclaim object to each pooled texture so the piece is returned when the texture's final reference is released. If `SetPrivateDataInterface` fails, the code deliberately forgets the object and never returns the piece.

The comment explains the safety reason: reusing the piece while a texture might still be alive would corrupt resource backing. This is safer than premature reuse, but it means a failure in the callback-registration step permanently consumes that piece until the entire pool/device is destroyed.

**Required correction:**
- Keep the no-reuse safety property.
- Add a counter and explicit warning for stranded bytes/pieces.
- If practical, use an alternative lifetime association that can recover the piece when the resource is destroyed; do not return it early merely to avoid the leak.

---

## 13. Earlier findings rechecked against this revision

### 13.1 Duplicate L0 fallback allocation

**Status: Fixed in the current source**

The by-address path creates one shared L0 staging resource first. If device-local allocation is unavailable, it reuses that same resource as the shader-visible fallback rather than creating a second full-size L0 resource. See [shadow.rs — by_address()](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/shadow.rs#L5635-L5725).

### 13.2 By-address live quota release

**Status: Source fix present**

The by-address quota is reserved before the local UAV resource is created and rolled back if creation fails. The live quota is released when the owning shadow is dropped. The new `LocalVramReservation` token also releases the local-VRAM ledger reservation when its owner is dropped. Runtime destruction/failure paths still need Windows verification.

### 13.3 Depth-twin residency and mapping

**Status: Source fix present**

The colour twin and optional depth-plane twin now require both resident and mapped checks before being exposed. Failures call `residency::allocation_error()` and return no unusable twin. See [resource.rs — twin_texture()](https://github.com/timmmyyyyyyy/VIctory-Belobug-AMD/blob/fix/by-address-l0-fallback/crates/victory-gpu/src/resource.rs#L480-L610).

### 13.4 DXGI local/non-local query behavior

**Status: Earlier combined-query finding is no longer accurate**

The current `video_memory_from_segments()` requires the local segment and substitutes a zeroed non-local segment when that query is unavailable. A failed non-local query therefore does not discard a successful local sample. A failed local query still returns `None`, and the mip-selection fallback described in finding 6 remains.

### 13.5 Texture budget override and hard ceiling

**Status: Improved in current source**

`VICTORY_TEXTURE_BUDGET_MB` is checked together with the adapter's local-memory hard ceiling. The explicit class limit no longer bypasses the 97% local ceiling in `texture_room_admitted()`.

### 13.6 Failed title-address reservation ownership

**Status: RAII fix present; runtime verification outstanding**

The current memory allocator uses `upload::Reservation` so failed directory/arena initialization drops the D3D12 shadow before releasing the committed title-address reservation. The existing Windows tests inspect the released/transferred address state. Those tests have not been executed as part of this audit.

---

## 14. Recommended correction order

| Priority | Finding | Why this order |
|---|---|---|
| P0 | Missing `shadow::local_vram_usage` | Windows build blocker |
| P0 | Wrong zero-budget test argument count | Test-build blocker |
| P1 | Tiled GPU-write path bypasses room gate | Direct allocation bypass after room is exhausted |
| P1 | Ordinary host-texture/pool allocations bypass shared admission | Large class of local allocations is outside the new gate |
| P1 | Ledger reconciliation and class coverage are incomplete | Current ledger cannot serve as a global budget |
| P1 | Missing local telemetry maps to 0% in mip selection | Unknown usage selects the least restrictive mip policy |
| P1 | L0/commit admission is not universal | Host-memory exhaustion can occur independently of VRAM headroom |
| P2 | Allocation-failure backoff is inconsistent | Repeated attempts during pressure |
| P2 | 97% policy margin | Too little untracked headroom until global accounting is complete |
| P2 | 4 GiB empty texture-pool retention | Significant intentional VRAM retention |
| P2 | Final 64 MiB arena overshoot | Backing capacity can exceed the remaining held-page allowance |
| P3 | Failed pool callback strands a piece | Rare but permanent pool-capacity loss |

## 15. Verification status

- Audited the exact branch revision named at the top of this document.
- Read the current reservation ledger and its callers.
- Traced by-address shadows, ordinary card copies, before buffers, mapped windows, and their release paths.
- Traced the texture-room gate and the separate ordinary host-texture and tiled-resource creation paths.
- Rechecked DXGI local/non-local sampling and the mip-selection fallback.
- Rechecked L0 shared buffers, title-address arena growth, pool growth/reclamation, and residency backoff.
- No Windows build or unit tests were run.
- No GTA 6 runtime session, allocation-failure injection, DXGI budget-pressure reproduction, or host-commit-pressure reproduction was run.

The two P0 findings are source-visible compile errors and should be fixed before treating any runtime behavior or tests as verified. All P1/P2 findings are source-level control-flow/accounting issues or bounded-policy risks; their exact frame-time and byte impact still needs measurement on Windows.

## Final assessment

The previous fixes to duplicate L0 fallback allocation, by-address quota lifetime, and depth-twin residency checks are present. The new shared local-VRAM ledger is a useful direction, but the current commit is not a complete implementation: it references an accessor that is absent, has a malformed unit-test call, and does not cover all local allocation classes.

The most important work after the compile blockers is to close the allocation paths that bypass admission—especially tiled GPU writes and ordinary host-texture/pool growth—then finish a reservation model that accounts for all in-flight local allocations without double-counting DXGI usage. Host L0/commit admission must remain a separate budget from local VRAM.

Do not mark the memory-admission work complete until Windows CI/build succeeds, targeted ledger and tile-budget tests pass, and a runtime capture confirms that local usage, pending reservations, and allocation-class counters reconcile under a real workload.
