//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Fixed block size for staging. Texture heaps use 16, 32, or 64 MiB classes.
const BLOCK: u64 = 64 << 20;
const TEXTURE_HEAP_16: u64 = 16 << 20;
const TEXTURE_HEAP_32: u64 = 32 << 20;
const TEXTURE_HEAP_64: u64 = 64 << 20;

fn texture_heap_size(bytes: u64) -> Option<u64> {
    match bytes {
        0 => None,
        1..=TEXTURE_HEAP_16 => Some(TEXTURE_HEAP_16),
        _ if bytes <= TEXTURE_HEAP_32 => Some(TEXTURE_HEAP_32),
        _ if bytes <= TEXTURE_HEAP_64 => Some(TEXTURE_HEAP_64),
        _ => None,
    }
}
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]); texture classes make the
/// retained byte total depend on the sizes of their heaps.
const SPARE_KEPT: usize = 64;
/// Empty staging blocks are GPU_UPLOAD allocations charged to the local
/// segment on discrete adapters (and the unified local segment on UMA).
/// Do not retain any by default: once their pieces have rested, release the
/// blocks instead of keeping up to 512 MiB of adapter-local memory resident.
/// Users may opt into a bounded cache with `VICTORY_STAGE_POOL_MB`.
const STAGING_KEPT: usize = 8;
/// Default empty staging-cache budget: none. An explicit
/// VICTORY_STAGE_POOL_MB may opt into at most STAGING_KEPT blocks.
const STAGING_DEFAULT: usize = 0;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Maximum empty staging blocks retained (`VICTORY_STAGE_POOL_MB`). The pool
/// holds 64 MiB blocks; round a requested byte budget up to whole blocks.
/// Unset retains no empty blocks; set a positive value to opt into caching.
fn staging_spares_for_mb(mb: Option<u64>) -> usize {
    let default_mb = (STAGING_DEFAULT as u64) * (BLOCK >> 20);
    mb.unwrap_or(default_mb)
        .div_ceil(BLOCK >> 20)
        .min(STAGING_KEPT as u64) as usize
}

fn staging_spares() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        let mb = std::env::var("VICTORY_STAGE_POOL_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        staging_spares_for_mb(mb)
    })
}

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let residency = crate::residency::on();
    // Include local allocations admitted since the last DXGI sample. Without
    // this, a newly created texture heap can leave the pool at its 4 GiB
    // retention setting until CurrentUsage catches up.
    let memory = memory.map(|[budget, used, shared_budget, shared_used]| {
        let used = crate::shadow::local_vram_usage(used);
        let used = local_pressure_usage(
            used,
            crate::shadow::card_room_kept(),
            crate::resource::targets_room_kept(),
        );
        [budget, used, shared_budget, shared_used]
    });
    let pressure = residency && crate::residency::pressured();
    let kept = kept_spares_for(
        crate::host::local_vram_admission_percent() >= 95,
        ahead(),
    );
    let limit = spares_with_keep(memory, crate::host::keep_freed() && !pressure, kept);
    let previous = SPARES.swap(limit, Ordering::Relaxed);
    if previous != limit {
        tracing::info!(
            previous_spare_blocks = previous,
            spare_blocks = limit,
            spare_limit_blocks = limit,
            "texture pool empty-block retention limit changed"
        );
    }
    let tick = now();
    // Texture heaps are DEFAULT/local-VRAM allocations. Reclaim them on the
    // periodic VRAM sweep even when the optional system-RAM residency policy
    // is disabled; otherwise a large set of empty 64 MiB heaps can stay
    // resident indefinitely after the usage threshold has fallen to 2 spares.
    if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, limit, true);
    }
    // Staging blocks are GPU_UPLOAD allocations, so their retention follows
    // the adapter-local segment rather than the non-local system-memory
    // budget. Sweep them on every budget tick, even when optional residency
    // policy is disabled.
    // The default retention cap is zero; an explicit VICTORY_STAGE_POOL_MB
    // opt-in is still bounded by STAGING_KEPT.
    if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = staging_retention_limit(
            memory,
            limit,
            (residency && crate::residency::critical_commit()) || pressure || crate::host::host_ram_pressured(),
        );
        pool.reclaim(tick, staging_limit, true);
    }
}

fn local_pressure_usage(used: u64, card_reserved: u64, target_reserved: u64) -> u64 {
    used.saturating_add(card_reserved).saturating_add(target_reserved)
}

fn spares_with_keep(memory: Option<[u64; 4]>, keep: bool, kept: usize) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => kept,
        _ => SPARE,
    }
}

#[cfg(test)]
fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    spares_with_keep(memory, keep, SPARE_KEPT)
}

/// On 16 GiB-class adapters, keep only the empty-block runway used by
/// Ripe (12 blocks by default). Empty heaps retain their actual class size
/// and still count against DXGI CurrentUsage even though no texture uses them.
/// This changes only empty-block caching; live and partially occupied heaps
/// are never moved or released by this cap.
fn kept_spares_for(full_budget_adapter: bool, ahead_blocks: usize) -> usize {
    if full_budget_adapter {
        ahead_blocks.max(SPARE).min(SPARE_KEPT)
    } else {
        SPARE_KEPT
    }
}

/// GPU_UPLOAD staging blocks use adapter-local memory on discrete adapters
/// and the unified local segment on UMA. Their retention follows the local
/// budget; missing telemetry is conservatively treated as no spare capacity.
fn staging_retention_limit(
    memory: Option<[u64; 4]>,
    local_limit: usize,
    critical: bool,
) -> usize {
    if critical {
        return 0;
    }
    let Some([budget, used, ..]) = memory else {
        return 0;
    };
    if budget != 0 && u128::from(used) * 100 < u128::from(budget) * 85 {
        local_limit.min(staging_spares())
    } else {
        0
    }
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The first range that can fit `len` bytes at a multiple of `align`.
    /// Keep this non-mutating so callers can compare blocks before choosing one.
    fn fitting(&self, len: u64, align: u64) -> Option<(u64, u64, u64)> {
        self.0.iter().find_map(|(&start, &size)| {
            let at = start.checked_next_multiple_of(align)?;
            let end = at.checked_add(len)?;
            let range_end = start.checked_add(size)?;
            (end <= range_end).then_some((start, size, at))
        })
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.fitting(len, align)?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    size: u64,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// Pieces handed out but not yet returned; reserve a queue slot for
    /// every live piece before allowing it to leave the pool.
    outstanding: usize,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    /// Staging pools have a separately configurable host-memory retention cap.
    staging: bool,
    /// No new block is asked for before this time after one was refused
    /// ([`Pool::grow`]).
    retry_growth_at: u64,
    texture_size_classes: bool,
}

impl<B: Clone> Pool<B> {
    #[cfg(test)]
    const fn new(most: usize) -> Pool<B> {
        Pool { blocks: Vec::new(), resting: VecDeque::new(), outstanding: 0, spare: 0, most, staging: false, retry_growth_at: 0, texture_size_classes: false }
    }

    const fn staging(most: usize) -> Pool<B> {
        Pool { blocks: Vec::new(), resting: VecDeque::new(), outstanding: 0, spare: 0, most, staging: true, retry_growth_at: 0, texture_size_classes: false }
    }

    const fn textures(most: usize) -> Pool<B> {
        Pool { blocks: Vec::new(), resting: VecDeque::new(), outstanding: 0, spare: 0, most, staging: false, retry_growth_at: 0, texture_size_classes: true }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a suitably sized block when none has room.
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut(u64) -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few of the requested size class are empty.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        make: impl FnMut(u64) -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        self.take_ripe_with(len, align, now, ripe, true, make)
    }

    /// The same as take_ripe, but may be restricted to existing blocks.
    fn take_ripe_with(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        allow_grow: bool,
        mut make: impl FnMut(u64) -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        // Texture heaps are selected by requested allocation size. Staging
        // keeps its fixed 64 MiB blocks and existing half-block limit.
        let block_size = if self.texture_size_classes { texture_heap_size(len)? } else { BLOCK };
        if len == 0 || (!self.texture_size_classes && len > if ripe.ahead > 0 { block_size } else { block_size / 2 }) {
            return None;
        }
        self.rested(now);
        // A piece may be returned by a COM release or staging-drop long
        // after this call. Reserve queue capacity for every outstanding
        // piece plus the one about to leave the pool.
        self.reserve_return_slot()?;
        let mut found = None;
        for (i, block) in self.blocks.iter_mut().enumerate() {
            if let Some(block) = block
                && ripe.is(block)
                && block.size == block_size
                && let Some(start) = block.free.take(len, align)
            {
                found = Some((i, start));
                break;
            }
        }
        if found.is_none() && ripe.ahead > 0 {
            // The oldest block of this size class that can fit the piece.
            // Find it in place rather than allocating and sorting a candidate
            // vector on every miss while the runway is still unripe.
            let oldest = self.blocks.iter().enumerate().filter_map(|(i, b)| {
                let block = b.as_ref()?;
                (block.size == block_size && block.free.fitting(len, align).is_some())
                    .then_some((block.made, i))
            }).min();
            found = oldest.and_then(|(_, i)| {
                self.blocks[i].as_mut()?.free.take(len, align).map(|start| (i, start))
            });
        }
        let (i, start) = match found {
            Some(found) => found,
            None => {
                if !allow_grow {
                    return None;
                }
                let memory = self.grow(now, block_size, &mut make)?;
                let i = self.add_sized(memory, ripe.started, block_size)?;
                (i, self.blocks[i].as_mut()?.free.take(len, align)?)
            }
        };
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            let empty = self.blocks.iter().flatten().filter(|b| b.size == block_size && b.free.whole(b.size)).count();
            if allow_grow
                && empty < ripe.ahead
                && let Some(memory) = self.grow(now, block_size, &mut make)
            {
                // The main allocation already has its block slot. If this
                // optional prewarm slot cannot grow, keep the live piece.
                let _ = self.add_sized(memory, ripe.started, block_size);
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        self.outstanding += 1;
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    /// A new block from `make`, unless one was refused less than 500 ms ago
    /// (codec-d/cool_fox 08e4574d: a refused block is not asked for again
    /// for every small texture; existing blocks are still used).
    fn grow(&mut self, now: u64, size: u64, make: &mut impl FnMut(u64) -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make(size);
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn reserve_return_slot(&mut self) -> Option<()> {
        let additional = self.outstanding.checked_add(1)?;
        self.resting.try_reserve(additional).ok()?;
        Some(())
    }

    fn add_sized(&mut self, memory: B, made: u64, size: u64) -> Option<usize> {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.try_reserve(1).ok()?;
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, size, free: Ranges::new(size), used_to: 0, made, since: crate::host::now_ms() });
        Some(i)
    }

    fn give(&mut self, piece: Piece, now: u64) {
        if self.outstanding == 0 {
            // Defensive recovery for a mismatched return; this path is not
            // used by normal texture/staging ownership.
            if self.resting.try_reserve(1).is_err() {
                tracing::error!("pool: could not queue a returned piece; retaining it as unavailable");
                return;
            }
        } else {
            self.outstanding -= 1;
        }
        self.resting.push_back((now.saturating_add(REST), piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, SPARES.load(Ordering::Relaxed), false);
    }

    /// [`Pool::rested`] with at most `limit` empty blocks kept; `sweep`: the
    /// empty blocks are looked at even if no piece came back.
    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                any |= block.free.whole(block.size);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let cap = if self.staging { staging_spares() } else { self.most };
        let most = limit.min(cap);
        if sweep || any || most < self.spare {
            self.spare = most;
            let mut spare = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(b.size)) {
                    spare += 1;
                    if spare > most {
                        *block = None;
                    }
                }
            }
        }
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    fn allocated_bytes(&self) -> u64 {
        self.blocks.iter().flatten().map(|block| block.size).sum()
    }
}

/// A mapped GPU_UPLOAD buffer's memory and its local-budget reservation.
#[derive(Clone)]
struct Upload {
    buffer: ID3D12Resource,
    data: *mut u8,
    _reservation: std::sync::Arc<crate::shadow::LocalVramReservation>,
}
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

#[derive(Clone)]
struct TextureBlock {
    heap: ID3D12Heap,
    _reservation: std::sync::Arc<crate::shadow::LocalVramReservation>,
}

static TEXTURES: Mutex<Pool<TextureBlock>> = Mutex::new(Pool::textures(SPARE_KEPT));
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::staging(STAGING_KEPT));

std::thread_local! {
    /// Restricts texture allocation to free holes in already-resident heaps.
    static EXISTING_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The current scoped attempt could not obtain an existing pool piece.
    static EXISTING_ONLY_MISS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn existing_only() -> bool {
    EXISTING_ONLY.with(std::cell::Cell::get)
}

pub(crate) fn existing_only_miss() -> bool {
    EXISTING_ONLY_MISS.with(std::cell::Cell::get)
}

pub(crate) fn clear_existing_only_miss() {
    EXISTING_ONLY_MISS.with(|miss| miss.set(false));
}

pub(crate) fn mark_existing_only_miss() {
    EXISTING_ONLY_MISS.with(|miss| miss.set(true));
}

/// Runs f with heap growth disabled, restoring the prior mode and miss state
/// on every exit, including nested calls and unwinding.
pub(crate) fn with_existing_only<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset {
        mode: bool,
        miss: bool,
    }
    impl Drop for Reset {
        fn drop(&mut self) {
            EXISTING_ONLY.with(|flag| flag.set(self.mode));
            EXISTING_ONLY_MISS.with(|miss| miss.set(self.miss));
        }
    }
    let previous_mode = EXISTING_ONLY.with(|flag| flag.replace(on));
    let previous_miss = EXISTING_ONLY_MISS.with(|miss| miss.replace(false));
    let _reset = Reset { mode: previous_mode, miss: previous_miss };
    f()
}

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Allocation bytes currently occupied by texture pieces in the pooled
/// DEFAULT heaps. The full heap blocks are reported separately by memory().
pub(crate) fn held_texture_bytes() -> u64 {
    HELD.load(Ordering::Relaxed)
}

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    lock(&TEXTURES).allocated_bytes().saturating_sub(HELD.load(Ordering::Relaxed))
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
pub(crate) fn memory() -> [u64; 2] {
    [lock(&TEXTURES).allocated_bytes() >> 20, lock(&STAGING).blocks() as u64 * (BLOCK >> 20)]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// Align a staging allocation to the copyable-footprint placement boundary.
fn aligned_staging_bytes(bytes: u64) -> Option<u64> {
    bytes.checked_next_multiple_of(512)
}

#[cfg(test)]
mod staging_alignment_tests {
    use super::aligned_staging_bytes;

    #[test]
    fn staging_alignment_rejects_overflow() {
        assert_eq!(aligned_staging_bytes(0), Some(0));
        assert_eq!(aligned_staging_bytes(1), Some(512));
        assert_eq!(aligned_staging_bytes(512), Some(512));
        assert_eq!(aligned_staging_bytes(u64::MAX), None);
        assert_eq!(aligned_staging_bytes(u64::MAX - 510), None);
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = aligned_staging_bytes(bytes)?;
    let (piece, memory, again) = lock(&STAGING).take(bytes, 512, now(), |_| {
        // (`VICTORY_RESIDENCY=1`: no new block for a texture picked by index
        // while commit is short; those a draw samples now still get one.)
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return None;
        }
        let (buffer, data, reservation) = host.mapped_card_buffer_reserved(BLOCK, false)?;
        crate::host::name(&buffer, || "texture staging (GPU_UPLOAD local block)".into());
        Some(Upload { buffer, data, _reservation: std::sync::Arc::new(reservation) })
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.data.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.buffer, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            lock(&TEXTURES).give(gone.piece, now());
        }
        left
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block, where the host allows it (`VICTORY_POOL_SMALL=1`; otherwise
/// at multiples of 64 KiB, as every other texture).
///
/// The two device losses of the night of 2026-11-25 with the pool in the
/// report (runs steps-ab2 and start-3) faulted in the same kind of texture:
/// 256x256, block-compressed, 7 levels, placed at a 4 KiB multiple that is no
/// 64 KiB one (offsets 0x406000 and 0x3fe6000 of their blocks), never used
/// before, read by the card the moment its slot was made; the descriptor's
/// base of both lies 0xa000 into the piece, on a 64 KiB multiple, and its
/// first level of 32 KiB from there ends 0x2000 past the piece. Why the card
/// faulted there is not proven; textures at 64 KiB multiples have none of
/// that, for some memory (at most 60 KiB a small texture).
fn small_placement() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL").is_some_and(|v| v != "0"))
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly.
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else { return };
    let Some(seen) = base.checked_sub(piece.start) else { return };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, None, None, None, Some(&raw mut level)) };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            // (Debug only: it assumes a texture's address is its block's
            // start and its piece's offset, which this driver does not
            // keep: 56 false alarms in run pool-1.)
            tracing::debug!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

fn prune_recent_entries(recent: &mut VecDeque<(usize, u64)>, now: u64) -> usize {
    let before = recent.len();
    while recent.front().is_some_and(|entry| now.saturating_sub(entry.1) > 1000) {
        recent.pop_front();
    }
    before - recent.len()
}

/// Release expired recent-texture keys even when texture creation has gone
/// quiet. Without a periodic pass, the last burst of a world load remains in
/// this process-lifetime queue indefinitely despite every entry being stale.
pub(crate) fn sweep_recent() {
    let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    prune_recent_entries(&mut recent, now());
}

#[cfg(test)]
mod recent_texture_registry_tests {
    use super::prune_recent_entries;
    use std::collections::VecDeque;

    #[test]
    fn idle_maintenance_releases_old_texture_addresses() {
        let mut recent = VecDeque::from([
            (0x1000usize, 100u64),
            (0x2000usize, 500u64),
            (0x3000usize, 1_000u64),
            (0x4000usize, 1_001u64),
        ]);
        // At 2,001 ms, timestamps below 1,001 ms are older than the
        // one-second retention window; the 1,001 ms entry is still fresh.
        assert_eq!(prune_recent_entries(&mut recent, 2_001), 3);
        assert_eq!(recent, VecDeque::from([(0x4000, 1_001)]));
        assert_eq!(prune_recent_entries(&mut recent, 2_001), 0);
        assert_eq!(prune_recent_entries(&mut recent, 2_002), 1);
        assert!(recent.is_empty());
    }
}

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    // Sample time while holding the same lock used by made_now: this queue
    // is traversed newest-first and pruned oldest-first, so its timestamps
    // must follow insertion order even when textures are made concurrently.
    let recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    let since = now().saturating_sub(1000);
    recent.iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn prune_unseen_entries(
    unseen: &mut std::collections::HashMap<usize, u64>,
    finished: u64,
) -> usize {
    let before = unseen.len();
    unseen.retain(|_, created_at| *created_at > finished);
    before - unseen.len()
}

fn prune_unseen_if_completed(
    unseen: &mut std::collections::HashMap<usize, u64>,
    finished: u64,
) -> usize {
    let swept = LAST_UNSEEN_SWEEP_FINISHED.load(Ordering::Relaxed);
    if finished <= swept {
        return 0;
    }
    let removed = prune_unseen_entries(unseen, finished);
    LAST_UNSEEN_SWEEP_FINISHED.store(finished, Ordering::Relaxed);
    removed
}

#[cfg(test)]
mod unseen_registry_tests {
    use super::prune_unseen_entries;
    use std::collections::HashMap;

    #[test]
    fn completed_submission_cleanup_releases_all_obsolete_texture_keys() {
        let mut unseen = HashMap::from([
            (0x1000usize, 4u64),
            (0x2000usize, 7u64),
            (0x3000usize, 8u64),
        ]);
        assert_eq!(prune_unseen_entries(&mut unseen, 7), 2);
        assert_eq!(unseen, HashMap::from([(0x3000, 8)]));
        assert_eq!(prune_unseen_entries(&mut unseen, 7), 0);
        assert_eq!(prune_unseen_entries(&mut unseen, 8), 1);
        assert!(unseen.is_empty());
    }
}

fn made_now(texture: &ID3D12Resource) {
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        // Capture time only after taking the lock. Capturing it beforehand
        // lets a delayed thread append an older timestamp after a newer one,
        // breaking both newest-first lookup and oldest-first pruning.
        let now = now();
        prune_recent_entries(&mut recent, now);
        if recent.try_reserve(1).is_ok() {
            recent.push_back((raw, now));
        } else {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| tracing::warn!("texture pool: recent-texture tracking allocation failed"));
        }
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // The map is queried by descriptor binding, so stale entries may be
    // pruned once per newly completed submission, not once per texture
    // creation. Texture-heavy loads often create thousands in one frame.
    prune_unseen_if_completed(&mut unseen, finished);
    if unseen.try_reserve(1).is_ok() {
        unseen.insert(raw, begun);
    } else {
        // Conservatively defer all texture bindings until the work that
        // predates this allocation has completed; never omit the hazard.
        UNKNOWN_UNSEEN_BEGUN.fetch_max(begun, Ordering::Relaxed);
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| tracing::warn!("texture pool: per-texture submission tracking allocation failed; using conservative global deferral"));
    }
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> = std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);
/// Last completed-submission count for which the per-texture registry was swept.
static LAST_UNSEEN_SWEEP_FINISHED: AtomicU64 = AtomicU64::new(0);
/// Conservative fallback when the per-texture registry cannot grow.
static UNKNOWN_UNSEEN_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Prune the per-texture in-flight hazard registry after submissions complete.
/// This is metadata-only cleanup and runs even when optional cache eviction
/// is disabled; otherwise dead COM-pointer keys persist until another pooled
/// texture happens to be created.
pub(crate) fn sweep_unseen() {
    let finished = crate::host::submissions().1;
    if finished <= LAST_UNSEEN_SWEEP_FINISHED.load(Ordering::Relaxed) {
        return;
    }
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    prune_unseen_if_completed(&mut unseen, finished);
}

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
pub(crate) fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index ([`crate::descriptor::host::show_new_later`]).
/// Every device loss with the pool in the report (runs n08, n11, n15,
/// steps-ab2, start-3 and the user's play-1125-2107) was a page fault at the
/// first byte of a texture made that very millisecond, its title slot
/// changed "at once" while lists sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unknown = UNKNOWN_UNSEEN_BEGUN.load(Ordering::Relaxed);
    if unknown > finished {
        return Some(unknown);
    }
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece) {
    const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = if small_placement() { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = lock(&TEXTURES).take_ripe_with(
        info.SizeInBytes,
        info.Alignment.max(1),
        now(),
        Ripe::now(),
        !existing_only(),
        |heap_size| {
            let memory = crate::host::host().and_then(|host| host.video_memory());
            let reservation = crate::shadow::reserve_tile_heap(memory, heap_size)?;
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: heap_size,
                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
            };
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: plain creation.
            if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, "no block of texture memory");
            }
            let heap = heap?;
            if let Err(e) = crate::host::resident(device, &heap).and_then(|()| crate::host::mapped(device)) {
                tracing::warn!(error = %e, "a block of texture memory is not resident");
                return None;
            }
            Some(TextureBlock { heap, _reservation: std::sync::Arc::new(reservation) })
        },
    )?;
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap.heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap.heap, &made, piece);
                let heap_size = lock(&TEXTURES).blocks[piece.block].as_ref().map_or(BLOCK, |block| block.size);
                crate::book::block(&heap.heap, &made, piece.start, heap_size);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(&TEXTURES).give(piece, now());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_sweep_releases_empty_local_texture_heaps_without_residency() {
        let mut pool: Pool<u32> = Pool::new(SPARE_KEPT);
        for block in 0..8 {
            pool.add_sized(block, 0, BLOCK).unwrap();
        }
        // A local-VRAM pressure tick lowers the retention target to the
        // ordinary two spares. This reclaim is independent of system-RAM
        // residency being enabled.
        pool.reclaim(0, SPARE, true);
        assert_eq!(pool.blocks(), SPARE);
    }

    #[test]
    fn gpu_upload_staging_retention_follows_local_vram_pressure() {
        let roomy_local = Some([16 << 30, 8 << 30, 32 << 30, 31 << 30]);
        let pressured_local = Some([16 << 30, 15 << 30, 32 << 30, 1 << 30]);
        assert_eq!(staging_retention_limit(roomy_local, SPARE_KEPT, false), staging_spares());
        assert_eq!(staging_retention_limit(pressured_local, SPARE_KEPT, false), 0);
        assert_eq!(staging_retention_limit(None, SPARE_KEPT, false), 0);
        assert_eq!(staging_retention_limit(Some([1, 0, 0, 0]), SPARE_KEPT, false), 0);
        assert_eq!(staging_retention_limit(roomy_local, SPARE_KEPT, true), 0);
        let roomy_uma = Some([32 << 30, 8 << 30, 0, 0]);
        let pressured_uma = Some([32 << 30, 28 << 30, 0, 0]);
        assert_eq!(staging_retention_limit(roomy_uma, SPARE_KEPT, false), staging_spares());
        assert_eq!(staging_retention_limit(pressured_uma, SPARE_KEPT, false), 0);
    }

    #[test]
    fn staging_retention_budget_rounds_up_to_whole_blocks_and_never_exceeds_old_cap() {
        assert_eq!(staging_spares_for_mb(None), STAGING_DEFAULT);
        assert_eq!(staging_spares_for_mb(Some(0)), 0);
        assert_eq!(staging_spares_for_mb(Some(1)), 1);
        assert_eq!(staging_spares_for_mb(Some(64)), 1);
        assert_eq!(staging_spares_for_mb(Some(65)), 2);
        assert_eq!(staging_spares_for_mb(Some(512)), STAGING_KEPT);
        assert_eq!(staging_spares_for_mb(Some(4096)), STAGING_KEPT);
    }

    #[test]
    fn texture_heap_classes_round_up_to_the_smallest_fitting_heap() {
        assert_eq!(texture_heap_size(1), Some(TEXTURE_HEAP_16));
        assert_eq!(texture_heap_size(TEXTURE_HEAP_16), Some(TEXTURE_HEAP_16));
        assert_eq!(texture_heap_size(TEXTURE_HEAP_16 + 1), Some(TEXTURE_HEAP_32));
        assert_eq!(texture_heap_size(TEXTURE_HEAP_32), Some(TEXTURE_HEAP_32));
        assert_eq!(texture_heap_size(TEXTURE_HEAP_32 + 1), Some(TEXTURE_HEAP_64));
        assert_eq!(texture_heap_size(TEXTURE_HEAP_64), Some(TEXTURE_HEAP_64));
        assert_eq!(texture_heap_size(TEXTURE_HEAP_64 + 1), None);
    }

    #[test]
    fn texture_pool_keeps_size_classes_separate_and_accounts_actual_heap_bytes() {
        let mut pool: Pool<u32> = Pool::textures(SPARE);
        let mut sizes = Vec::new();
        let (small, medium, large) = {
            let mut make = |size| { sizes.push(size); Some(size as u32) };
            let (small, _, _) = pool.take(8 << 20, 65536, 0, &mut make).unwrap();
            let (medium, _, _) = pool.take(20 << 20, 65536, 0, &mut make).unwrap();
            let (large, _, _) = pool.take(40 << 20, 65536, 0, &mut make).unwrap();
            (small, medium, large)
        };
        assert_eq!(sizes, [TEXTURE_HEAP_16, TEXTURE_HEAP_32, TEXTURE_HEAP_64]);
        assert_eq!(pool.allocated_bytes(), 112 << 20);
        assert_eq!(pool.blocks[small.block].as_ref().unwrap().size, TEXTURE_HEAP_16);
        assert_eq!(pool.blocks[medium.block].as_ref().unwrap().size, TEXTURE_HEAP_32);
        assert_eq!(pool.blocks[large.block].as_ref().unwrap().size, TEXTURE_HEAP_64);
    }

    #[test]
    fn existing_only_reuses_holes_without_growing_or_setting_backoff() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let calls = std::cell::Cell::new(0u32);
        let mut make = |_| {
            calls.set(calls.get() + 1);
            Some(calls.get())
        };
        let (first, _, _) = pool.take_ripe_with(BLOCK / 2, 65536, 0, Ripe::ALL, true, &mut make).unwrap();
        let (_second, _, _) = pool.take_ripe_with(BLOCK / 2, 65536, 0, Ripe::ALL, true, &mut make).unwrap();
        assert_eq!(calls.get(), 1);
        assert!(pool.take_ripe_with(65536, 65536, 0, Ripe::ALL, false, &mut make).is_none());
        assert_eq!(calls.get(), 1);
        assert_eq!(pool.retry_growth_at, 0);
        pool.give(first, 0);
        let (reused, _, _) = pool.take_ripe_with(65536, 65536, REST, Ripe::ALL, false, &mut make).unwrap();
        assert_eq!(reused.block, first.block);
        assert_eq!(reused.start, first.start);
        assert_eq!(calls.get(), 1);
        assert_eq!(pool.retry_growth_at, 0);
    }

    #[test]
    fn existing_only_scope_restores_nested_and_unwinding_state() {
        assert!(!existing_only());
        with_existing_only(true, || {
            assert!(existing_only());
            assert!(!existing_only_miss());
            mark_existing_only_miss();
            assert!(existing_only_miss());
            clear_existing_only_miss();
            assert!(!existing_only_miss());
            mark_existing_only_miss();
            with_existing_only(false, || {
                assert!(!existing_only());
                assert!(!existing_only_miss());
                mark_existing_only_miss();
            });
            assert!(existing_only());
            assert!(existing_only_miss());
        });
        assert!(!existing_only());
        assert!(!existing_only_miss());
        let panicked = std::panic::catch_unwind(|| with_existing_only(true, || panic!("reset test")));
        assert!(panicked.is_err());
        assert!(!existing_only());
        assert!(!existing_only_miss());
    }

    #[test]
    fn existing_only_does_not_prewarm_ripe_blocks() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let calls = std::cell::Cell::new(0u32);
        let mut make = |_| {
            calls.set(calls.get() + 1);
            Some(calls.get())
        };
        let first = Ripe { started: 1, finished: 0, ahead: 0 };
        let _ = pool.take_ripe_with(BLOCK / 2, 65536, 0, first, true, &mut make).unwrap();
        let unripe = Ripe { started: 2, finished: 0, ahead: 1 };
        assert!(pool.take_ripe_with(BLOCK / 2, 65536, 1, unripe, false, &mut make).is_some());
        assert_eq!(calls.get(), 1);
        assert_eq!(pool.blocks(), 1);
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = |_| {
            calls.set(calls.get() + 1);
            None
        };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, |_| Some(1)).is_some());
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, |_| Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, |_| Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add_sized(i, 0, BLOCK).unwrap();
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn outstanding_piece_returns_are_reserved_before_issuance() {
        let mut pool: Pool<u32> = Pool::new(2);
        let (first, _, _) = pool.take(64, 1, 0, |_| Some(1)).unwrap();
        let (second, _, _) = pool.take(64, 1, 0, |_| Some(2)).unwrap();
        assert_eq!(pool.outstanding, 2);
        assert!(pool.resting.capacity() >= pool.resting.len() + pool.outstanding);
        pool.give(first, 1);
        assert_eq!(pool.outstanding, 1);
        assert!(pool.resting.capacity() >= pool.resting.len() + pool.outstanding);
        pool.give(second, 1);
        assert_eq!(pool.outstanding, 0);
        assert!(pool.resting.capacity() >= pool.resting.len());
    }

    #[test]
    fn overflowing_outstanding_return_count_refuses_a_new_piece() {
        let mut pool: Pool<u32> = Pool::new(2);
        pool.outstanding = usize::MAX;
        assert!(pool.reserve_return_slot().is_none());
        assert!(pool.take(64, 1, 0, |_| Some(1)).is_none());
        assert!(pool.blocks.is_empty());
    }

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    #[test]
    fn reserved_card_and_target_room_count_toward_pool_pressure() {
        assert_eq!(local_pressure_usage(80, 5, 10), 95);
        assert_eq!(local_pressure_usage(u64::MAX - 2, 5, 10), u64::MAX);
        assert_eq!(spares(Some([100, local_pressure_usage(80, 5, 10), 0, 0]), true), SPARE);
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
    }

    #[test]
    fn sixteen_gib_adapters_keep_only_the_ripe_texture_heap_runway() {
        assert_eq!(kept_spares_for(true, 12), 12);
        assert_eq!(kept_spares_for(true, 0), SPARE);
        assert_eq!(kept_spares_for(true, 80), SPARE_KEPT);
        assert_eq!(kept_spares_for(false, 12), SPARE_KEPT);
        assert_eq!(spares_with_keep(Some([100, 84, 0, 0]), true, 12), 12);
        assert_eq!(spares_with_keep(Some([100, 85, 0, 0]), true, 12), SPARE);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = |_| {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK + 1, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, |_| None).is_none());
    }

    #[test]
    fn unripe_search_skips_oldest_block_when_it_cannot_fit() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        pool.add_sized(10, 1, BLOCK).unwrap();
        pool.add_sized(20, 2, BLOCK).unwrap();
        pool.blocks[0].as_mut().unwrap().free = Ranges(BTreeMap::from([(0, 1)]));

        let ripe = Ripe { started: 3, finished: 0, ahead: 1 };
        let (piece, memory, _) = pool
            .take_ripe_with(64, 1, 0, ripe, false, |_| None)
            .unwrap();

        assert_eq!(piece.block, 1);
        assert_eq!(memory, 20);
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = |_| {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2 };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// A texture placed in a heap holds no reference to it that its count
    /// shows (this host, 2026-11-25: 1 before placing, 1 with the texture):
    /// the pool must not count on one, and does not (a block goes only with
    /// every piece back and rested, [`Pool::rested`]). Said here, and the
    /// count is the same again once the texture went.
    #[test]
    fn a_placed_texture_holds_its_heap() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: 1 << 20,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        unsafe { host.device.CreateHeap(&desc, &mut heap) }.unwrap();
        let heap = heap.unwrap();
        let before = crate::host::references(&heap);
        let texture_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: a live heap, a valid description.
        unsafe { host.device.CreatePlacedResource(&heap, 0, &texture_desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made) }.unwrap();
        let made = made.unwrap();
        let held = crate::host::references(&heap);
        println!("heap references: {before} before placing, {held} with a texture in it");
        assert!(held >= before);
        drop(made);
        assert_eq!(crate::host::references(&heap), before);
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data) = staging(host, 4096).unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }
}
