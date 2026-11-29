# Memory allocation audit — `fix/by-address-l0-fallback`

**Audited revision:** `7adc01fa97a113f8fb048b0da1c3fff73e1a01c6`  
**Scope:** memory ownership, allocation, mirroring, residency, budget admission, reclamation and accounting in the branch's GPU/runtime implementation. This is a source audit, not a claim that the runtime was exercised on physical hardware. No source code was changed as part of this audit.

## Executive summary

The runtime does not use one unified allocation pool. It creates several independent classes of Windows and D3D12 memory:

1. CPU-visible D3D12 L0 committed resources (`shared_buffer`) for title-memory mirrors and shader read/write data.
2. Device-local D3D12 DEFAULT committed resources (`uav_buffer`) for GPU-side mirrors and working data.
3. D3D12 UPLOAD and READBACK committed resources for transfer paths.
4. GPU_UPLOAD resources when the driver exposes a CPU-mappable local-memory heap.
5. Committed DEFAULT textures, 64 MiB placed-texture blocks, and reserved/tiled textures backed by separately allocated DEFAULT heaps.
6. CPU virtual-memory arenas used to preserve console-style GPU virtual addresses, plus descriptor and bookkeeping allocations.

The by-address fallback in this branch is structurally sensible: it creates one L0 shared resource first, optionally creates a second DEFAULT-heap resource, and uses the L0 resource alone if the DEFAULT allocation fails. It does **not** create two L0 copies on that failure path.

The major concern is not that fallback. It is that **the branch's memory admission and accounting are fragmented across allocation classes**. The by-address quota is a separate 4 GiB live counter, the ordinary shadow/card quota is separate, the texture/placed-heap systems use other rules, and the global DXGI budget check is a point-in-time observation rather than a reservation shared by all allocators. The 3 GiB page limit in `memory.rs` is not a 3 GiB total-memory limit.

## Allocation map

### 1. Host adapter memory telemetry

`Host::video_memory()` returns four values: local-segment budget and current usage, followed by non-local-segment budget and current usage. The underlying query calls `QueryVideoMemoryInfo` independently for LOCAL and NON_LOCAL segments. The companion `video_memory_groups()` also exposes available-for-reservation and current-reservation values. See `crates/victory-gpu/src/host.rs:10039-10115`.

Important distinction: DXGI's `CurrentUsage` is process usage reported by WDDM for that segment, not a sum of the Rust allocator's own counters. It can include allocations made through different D3D12 paths and other process GPU allocations. The code does not reserve budget through DXGI; it samples and compares.

### 2. L0 shared resources

`Host::shared_buffer(size)` creates a committed D3D12 buffer with:
- `D3D12_HEAP_TYPE_CUSTOM`
- `D3D12_CPU_PAGE_PROPERTY_WRITE_BACK`
- `D3D12_MEMORY_POOL_L0`
- UAV capability
- COMMON initial state
- CPU mapping retained by the caller

See `crates/victory-gpu/src/host.rs:10117-10172`.

This is a real D3D12 resource allocation in system memory that is GPU-visible; it is not a zero-cost pointer alias to the title's original allocation. The returned CPU pointer and GPU virtual address belong to this resource. It is used for title-memory shadows, memory-directory/fault buffers, and other CPU-written or shader-written data.

The allocation path has no explicit per-call system-RAM/commit admission test in `shared_buffer`. D3D12 creation, residency, mapping, and the OS ultimately decide whether it succeeds. The optional `residency` policy does not wrap every call to this function.

### 3. L1 device-local resources and GPU_UPLOAD

`Host::uav_buffer(size)` creates a committed `D3D12_HEAP_TYPE_DEFAULT` buffer with UAV capability. It calls the layer's `resident` and `mapped` helpers after creation. See `crates/victory-gpu/src/host.rs:10260-10304`.

`mapped_card_buffer` is a separate optional path using `D3D12_HEAP_TYPE_GPU_UPLOAD`; it is only attempted if `CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16)` reports GPU upload heap support. This is not the same as ordinary L0 shared memory. See `crates/victory-gpu/src/host.rs:10176-10258`.

The DEFAULT and GPU_UPLOAD resources increment the host's general made-resource counters, but those counters are not themselves a unified admission ledger for every GPU allocation class.

### 4. By-address title memory

The shader-visible memory directory is initialized in `Memory::new`: an address-constrained upload arena is reserved for the directory, mirrored through `shadow::by_address`, and a separate L0 shared fault buffer is created. See `crates/victory-gpu/src/memory.rs:210-245`.

The address arena allocator uses:
- 64 KiB directory pages (`PAGE`)
- 64 MiB arenas (`ARENA`)
- 3 GiB maximum held-page payload (`MOST`)
- 512-page ceiling for the special small-title-buffer windows
- a 64 MiB packed-structure limit

See `crates/victory-gpu/src/memory.rs:80-115`.

When another arena is needed, `Memory::another` reserves a 64 MiB low-address upload arena and calls `shadow::by_address` for that **entire 64 MiB range**. The page allocator then hands out individual 64 KiB pages from that arena. See `crates/victory-gpu/src/memory.rs:345-415`.

This distinction matters: the 3 GiB limit counts held pages, not the full size of every mirrored 64 MiB arena. An arena can therefore have a 64 MiB shadow resource even when only a portion of its pages have been handed out. Do not interpret `MOST = 3 GiB` as a strict cap on all by-address L0/L1 allocations or all process memory.

The upload allocator in `crates/victory-gpu/src/upload.rs` separately allocates address-constrained, write-watched memory between 4 GiB and 2^37, in 64 KiB blocks from 4 MiB arenas. Those arenas are retained for process lifetime because the by-address directory assumes stable addresses. See `upload.rs:1-115`. This is CPU virtual memory/commit, not GPU VRAM, but it contributes to system commit and the shadowing overhead.

### 5. By-address L0 fallback and L1 admission

The current branch's `shadow::by_address(start, len)` does the following in order (`crates/victory-gpu/src/shadow.rs:5543-5618`):

1. Requires a host device, card-buffer feature enabled, and the card compare machinery ready.
2. Reads `VICTORY_MEMORY_CARD_MB`; default local-memory allowance is 4096 MiB.
3. Samples local DXGI budget/usage and permits the device-local attempt while `used + len < 97% of local budget`. **If telemetry is unavailable, `is_none_or` makes this check pass.**
4. Allocates the L0 shared buffer unconditionally before attempting the L1 resource.
5. Reserves `len` against the separate atomic by-address quota.
6. If both checks pass, tries a DEFAULT-heap UAV buffer.
7. If that DEFAULT allocation fails, releases the atomic reservation and uses the already-created L0 resource as the only shader-visible resource.
8. If DEFAULT succeeds, retains both resources: L0 staging/CPU side and L1 device-local side.

The atomic quota uses checked addition and compare-exchange, and the reservation is released when the associated `Shadow` drops. See `shadow.rs:255-312` and `shadow.rs:2693-2715`. That part correctly avoids charging a failed DEFAULT allocation permanently.

**Conclusion on fallback:** this path does not duplicate the full range in a second L0 allocation when L1 fails. It does, however, always allocate the L0 resource first; so the fallback still consumes a full L0 committed resource of `len`. The L1 attempt is additive memory when successful, not a migration of the L0 allocation into VRAM.

### 6. Ordinary shadow/card buffers and windows

Ordinary title-buffer copies use a separate policy in `shadow.rs:424-535`. `card_room_for` applies configurable size limits and a local-budget threshold (normally 80%, or 97% with the relevant room-kept setting), then reserves bytes against `CARD_BYTES`. If the device-local allocation fails, it releases that reservation. A special `VICTORY_CARD_ALL=1` path can instead make both sides shared L0.

Window copies have their own counters and opt-in limits:
- `VICTORY_CARD_WINDOWS_MB` for an additional L1 copy
- `VICTORY_WINDOWS_BAR_MB` for GPU_UPLOAD-mapped local memory
- `VICTORY_WINDOWS_OWN` for enabling the relevant window-copy behavior

These are separate from the by-address 4 GiB quota. The HUD's `vram_breakdown()` combines several counters, but it is a reporting breakdown—not the admission authority for every allocation. See `shadow.rs:255-390`.

### 7. Textures, placed blocks and tiled resources

Host textures are normally committed DEFAULT-heap resources. Some fill-only, non-render-target textures can instead be placed into a reusable block through `pool::texture`; the pool creates DEFAULT heaps of `BLOCK` bytes and creates placed resources from them. See `resource.rs:2524-2640` and `pool.rs:640-710`.

Reserved textures have no backing allocation at creation. The tiled-texture system allocates DEFAULT heaps separately, then maps tile ranges into reserved textures with `UpdateTileMappings`. The pool records total heap bytes and bytes currently given to textures. See `tiles.rs:120-190`, `tiles.rs:530-585`, and `tiles.rs:920-1005`.

These paths can allocate significant local memory without incrementing the by-address quota. Texture sizing also has a separate local-budget policy: `resource::video_memory_percent` uses local current usage/budget and texture mip caps change at 92% and 97%. That policy is useful, but it is not a global allocator lock or a reservation shared with the by-address and shadow paths. See `resource.rs:1282-1335`.

Depth textures can create extra DEFAULT-heap colour/depth-plane twins and, for stencil cases, an intermediate UAV buffer. These are additional allocations beyond the original host texture. See `resource.rs:450-585`.

### 8. Upload, readback, capture and descriptor allocations

`Host::upload_buffer` and `read_back_buffer` create committed UPLOAD and READBACK buffers, respectively. The former is mapped and used for CPU-to-GPU transfer; the latter is a readback destination. See `host.rs:9103-9185`. Texture prefill also allocates upload buffers sized to the computed copy footprints (`texture.rs:900-970`). Capture code creates its own readback resources (`capture.rs:260-310`, `capture.rs:760-800`).

Descriptor heaps are another D3D12 allocation class. The host view heap also allocates an upload buffer for per-slot element strides. Descriptor bookkeeping and host descriptor state additionally use CPU-side vectors and maps. See `descriptor/host.rs:1680-1770` and `descriptor.rs:1860-1920`.

## Findings

### F-1 — By-address L1 admission is fail-open when either DXGI segment query fails
**Severity: High.** `video_memory()` requires successful LOCAL and NON_LOCAL queries before it returns `Some`; `by_address` treats `None` as permission to proceed. A failure querying the non-local segment therefore disables the local-budget guard even if local telemetry itself would have been available. This is not evidence that the GPU allocation will succeed; it means the policy no longer rejects it before attempting it.  
**Evidence:** `host.rs:10039-10115`; `shadow.rs:5555-5561`.  
**Recommendation:** expose/query local telemetry independently for local admission; treat missing local budget as unknown and either deny new L1 by-address allocations or use a conservative explicit fallback. Log the reason and selected policy.

### F-2 — By-address 4 GiB quota is not a global local-VRAM reservation
**Severity: High.** `BY_ADDRESS_CARD_USED` only coordinates by-address shadows. Ordinary card copies, window copies, GPU_UPLOAD mappings, committed textures, depth twins, placed-texture heaps and tiled heaps use other counters or no equivalent shared reservation. The DXGI current-usage sample sees process usage, but the sample is not atomically reserved across these paths. Concurrent allocations can all pass their individual checks against the same earlier usage sample.  
**Evidence:** `shadow.rs:255-312`, `shadow.rs:424-535`, `shadow.rs:5543-5618`; `resource.rs:450-585`, `resource.rs:2524-2640`; `tiles.rs:120-190`; `pool.rs:640-710`.  
**Recommendation:** introduce one shared local-memory admission/reservation ledger for speculative layer-owned L1 allocations, with class tags and RAII release. Reconcile it periodically against DXGI local CurrentUsage; do not double-count externally owned allocations.

### F-3 — The 97% by-address threshold leaves very little local-budget headroom
**Severity: High on constrained budgets; medium otherwise.** The by-address path can begin a new L1 allocation until the sampled local usage plus the requested size reaches 97% of the WDDM local budget. That leaves only about 3% for other allocations and budget changes. The ordinary card-copy policy usually uses a more conservative 80% threshold. The branch's separate 4 GiB cap does not make 97% safe on a smaller WDDM budget.  
**Evidence:** `shadow.rs:5548-5561`; compare `shadow.rs:470-535`.  
**Recommendation:** make the threshold configurable and use a conservative default tied to current local budget and existing reservations; test the policy with concurrent texture streaming and card-copy creation.

### F-4 — 3 GiB page cap is not a cap on by-address mirror allocations
**Severity: High for memory-footprint interpretation.** `memory::MOST` caps held 64 KiB pages at 3 GiB, but `Memory::another` reserves a 64 MiB arena and creates a by-address shadow for the full arena before individual pages are handed out. The directory and special windows also have their own shadows. The total L0 mirror footprint and optional L1 footprint therefore cannot be inferred from `MOST` alone.  
**Evidence:** `memory.rs:80-115`, `memory.rs:210-245`, `memory.rs:345-415`, `shadow.rs:5543-5618`.  
**Recommendation:** track separately (a) reserved virtual address bytes, (b) committed CPU bytes, (c) L0 mirror bytes, (d) L1 mirror bytes, and (e) actually populated 64 KiB pages. Put explicit limits on full arena mirrors, not only held pages.

### F-5 — L0 shared allocations are not gated by the optional residency policy
**Severity: High on low-system-memory/commit machines.** `shared_buffer` creates a committed L0 resource and maps it without consulting `residency::admit_texture_pass`, `allow_staging_growth`, or host-pressure state. The residency module itself is opt-in (`VICTORY_RESIDENCY=1)) and its primary controls are texture prefetch/staging growth. Thus enabling or disabling it does not constitute a universal system-RAM/commit guard for by-address L0 mirrors.  
**Evidence:** `host.rs:10117-10172`; `residency.rs:1-20`, `residency.rs:80-120`.  
**Recommendation:** apply an explicit L0/commit admission check to large shadow allocations, or document that these are demand allocations whose only limit is OS/D3D12 allocation success. Do not conflate the texture residency switch with total host-memory protection.

### F-6 — Several allocation classes are additive copies, not migrations
**Severity: Medium.** By-address L1 mode holds an L0 shared resource plus a DEFAULT resource. Texture twins, stencil intermediates, upload/readback buffers, and tile heaps can also coexist with their source/target resources. These copies are often functionally necessary, but memory estimates must include both sides and transient transfer resources.  
**Evidence:** `shadow.rs:5543-5618`; `resource.rs:450-585`; `host.rs:9103-9185`; `texture.rs:900-970`; `tiles.rs:530-585`.  
**Recommendation:** publish per-class live and peak counters, including transient bytes and paired-resource ratios. Report L0 and L1 separately.

### F-7 — Reusable memory has different lifetimes and reclamation rules
**Severity: Medium.** Address-constrained upload arenas are retained for process lifetime to keep by-address mappings stable. Placed texture blocks and tiled heaps have their own pool/reuse/release behavior. These are not equivalent to ordinary RAII committed resources, and a single “allocated bytes” total can mislead if it does not distinguish reserved, committed, live, reusable and mapped bytes.  
**Evidence:** `upload.rs:1-115`; `pool.rs:640-710`; `tiles.rs:120-190`.  
**Recommendation:** expose retained/free pool bytes and committed-but-unused arena bytes separately from live resource bytes.

## What the branch does correctly

- The by-address reservation uses checked addition and an atomic compare-exchange loop, preventing concurrent by-address reservations from exceeding its configured cap.
- A failed DEFAULT allocation releases its by-address reservation.
- The L0 fallback reuses the already-created shared resource; it does not allocate a second L0 resource of the same size.
- The code queries both local and non-local DXGI segments for telemetry and logs budget changes.
- Texture prefetch/staging has a separate opt-in system-memory/commit pressure policy, and failed GPU allocations trigger a short upload retry pause.

These are useful safeguards, but they do not combine into one global memory budget.

## Runtime validation plan

Source review alone cannot determine actual WDDM heap placement, residency, compression, driver overhead, or peak transient usage on a specific adapter. Validate on the target PC with the same game scene and repeatable capture:

1. Record LOCAL and NON_LOCAL `Budget`, `CurrentUsage`, `AvailableForReservation`, and `CurrentReservation` before world load, during world load, and during steady traversal.
2. Record the layer's L0 shared bytes, by-address L1 bytes, ordinary card-copy bytes, window GPU_UPLOAD bytes, committed texture bytes, placed-pool heap bytes, tiled heap bytes, upload bytes and readback bytes separately.
3. Log every by-address request's `len`, local budget/usage sample, telemetry validity, L1 reservation before/after, and whether DEFAULT creation succeeded.
4. Compare the 64 MiB arena bytes reserved by `Memory::another` with the 64 KiB pages actually held. This directly tests arena over-allocation.
5. Run controlled variants: by-address L1 disabled, L1 cap reduced, L0 fallback only, and texture streaming reduced. Keep the scene, frame capture and driver constant.
6. Correlate allocation events with GPU busy/queue gaps, shared-segment usage, local-segment usage, commit, and page faults. Do not attribute a slowdown to UMA or ReBAR solely from a high shared-memory counter.

## Bottom line

The branch's L0 fallback itself is not the obvious duplicate-allocation bug: it correctly falls back to the one shared resource already created. The larger architectural risk is **independent allocators making independent admission decisions** while the game and driver are also consuming the same WDDM budgets. In addition, the 3 GiB held-page ceiling does not cap the full 64 MiB arena shadows that back those pages. The highest-value next engineering change is a shared, telemetry-aware L1 reservation policy plus explicit accounting/admission for large L0 mirrors and full arena sizes.
