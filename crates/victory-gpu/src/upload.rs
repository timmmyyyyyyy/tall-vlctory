//! Memory `allocate_upload` (`list.rs`) hands out: the title's CPU writes
//! it and its shaders read it at the same address (the structure builder's
//! instance descriptions lie there).
//!
//! The console's GPU addresses have 40 bits, and a translated shader that
//! reads by address has no more (`victory_shader`'s `Lower::memory`): memory
//! from the process heap lies above 2^40 and was read at another address, as
//! zeros. So this memory is taken in blocks of 64 KiB out of arenas in
//! [4 GiB, 2^37), as upstream VIctory 0f637570 and 6d021fe3 place it (there
//! an allocation of its own each). An arena is a title buffer to the host
//! copies ([`crate::shadow`]) and lives as long as the process: the directory
//! of memory by address ([`crate::memory`]) keeps the copy it found at an
//! address for good, so the same addresses must stay the same copy.
//! `VICTORY_UPLOAD_LOW=0`: from the process heap, as before.

use std::sync::{Mutex, OnceLock};

/// What blocks are cut on: a page of the directory of memory by address.
const BLOCK: usize = 64 << 10;
/// An arena's size, if one request does not need more.
const ARENA: usize = 4 << 20;
/// Total low-address upload arenas retained for the process. The same
/// address ranges are registered as shader-visible shadows and cannot be
/// released while their directory entries may still be used.
const MAX_ARENA_BYTES: usize = 3 << 30;

struct Arena {
    at: usize,
    /// Per block, the first block's index plus one for its owning allocation;
    /// zero means free. Adjacent allocations must remain distinguishable.
    owners: Vec<usize>,
    /// Exact requested byte length at each allocation's first block.
    lengths: Vec<usize>,
}

static ARENAS: Mutex<Vec<Arena>> = Mutex::new(Vec::new());

/// Upload memory of one request, zeroed, given back when dropped.
pub(crate) struct Upload(Kind);

enum Kind {
    /// Address, bytes.
    Low(usize, usize),
    Heap(Vec<u8>),
}

fn low() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_LOW").is_none_or(|v| v != "0"))
}

/// The first place of `n` free blocks side by side.
fn gap(owners: &[usize], n: usize) -> Option<usize> {
    let mut free = 0;
    for (i, &owner) in owners.iter().enumerate() {
        free = if owner != 0 { 0 } else { free + 1 };
        if free == n {
            return Some(i + 1 - n);
        }
    }
    None
}

fn retained_arena_bytes(arenas: &[Arena]) -> Option<usize> {
    arenas.iter().try_fold(0usize, |total, arena| {
        total.checked_add(arena.owners.len().checked_mul(BLOCK)?)
    })
}

fn can_add_arena(retained: usize, requested: usize) -> bool {
    retained.checked_add(requested).is_some_and(|total| total <= MAX_ARENA_BYTES)
}

/// The exact allocation span containing a block, without absorbing a
/// neighbouring allocation that happens to be adjacent in the arena.
fn allocation_span(owners: &[usize], index: usize) -> Option<(usize, usize)> {
    let owner = *owners.get(index)?;
    if owner == 0 {
        return None;
    }
    let first = owner - 1;
    if owners.get(first) != Some(&owner) {
        return None;
    }
    let blocks = owners[first..].iter().take_while(|&&other| other == owner).count();
    (blocks > 0).then_some((first, blocks))
}

/// Exact byte span of the allocation containing this byte within a block.
/// The rounded final block is not readable allocation data.
fn allocation_bytes(
    owners: &[usize],
    lengths: &[usize],
    index: usize,
    offset: usize,
) -> Option<(usize, usize)> {
    let (first, _) = allocation_span(owners, index)?;
    let len = *lengths.get(first)?;
    let within = (index - first).checked_mul(BLOCK)?.checked_add(offset)?;
    (len > within).then_some((first, len))
}

/// A committed, write-watched title-address range that is released unless
/// ownership is transferred to a persistent title-memory allocation.
pub(crate) struct Reservation(Option<usize>);

impl Reservation {
    /// Reserves a range whose lifetime is tied to this guard until ownership transfer.
    pub(crate) fn new(len: usize) -> Option<Self> {
        // Hold admission across the commit operation to serialize the free-memory check.
        let _admission = crate::resource::HostMemoryAdmission::new(len as u64)?;
        reserve(len).map(|at| Self(Some(at)))
    }

    /// The base address of the reservation.
    pub(crate) fn address(&self) -> usize {
        self.0.expect("live upload reservation")
    }

    /// Transfers the range to an owner that keeps it for the process lifetime.
    pub(crate) fn into_raw(mut self) -> usize {
        self.0.take().expect("live upload reservation")
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let Some(at) = self.0.take() else { return };
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
        // SAFETY: at is the exact base returned by VirtualAlloc2; a zero
        // size with MEM_RELEASE releases the complete reservation.
        if unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) } == 0 {
            tracing::error!(
                at = format_args!("{at:#x}"),
                error = unsafe { windows_sys::Win32::Foundation::GetLastError() },
                "failed to release an abandoned title-address reservation"
            );
        }
    }
}

/// Fresh zeroed memory in [4 GiB, 2^37) (where the directory of memory by
/// address reaches, `MEMORY_PAGES`), write-watched as the title's own
/// pools are (copies then take only written pages).
pub(crate) fn reserve(len: usize) -> Option<usize> {
    reserve_aligned(len, BLOCK)
}

/// Fresh zeroed memory in the console-addressable range, with the requested
/// alignment. The directory in `memory.rs` covers [4 GiB, 2^37), so keeping
/// ordinary resource backing here makes GetGPUVirtualAddress usable by raw
/// address shader paths as well as by descriptor-based paths.
pub(crate) fn reserve_aligned(len: usize, alignment: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER, MEM_RESERVE, MemExtendedParameterAddressRequirements,
        PAGE_READWRITE, VirtualAlloc2,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;
    let alignment = alignment.max(BLOCK);
    if !alignment.is_power_of_two() || !alignment.is_multiple_of(BLOCK) {
        return None;
    }
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: (1usize << 32) as *mut _,
        HighestEndingAddress: ((1usize << 37) - 1) as *mut _,
        Alignment: alignment,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: a fresh allocation; the parameter points at `requirements`,
    // which outlives the call.
    let size = len.max(1);
    let at = unsafe {
        VirtualAlloc2(
            std::ptr::null_mut(),
            std::ptr::null(),
            size,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
            &mut parameter,
            1,
        )
    } as usize;
    if at == 0 {
        return None;
    }

    // Address requirements constrain the allocation request, but validate
    // the returned range as well before exposing it as a shader-visible GPU
    // address. A valid start alone is insufficient if the allocation crosses
    // the directory's exclusive upper bound.
    if !console_address_range(at, size, alignment) {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
        // SAFETY: at is the exact base returned by VirtualAlloc2.
        if unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) } == 0 {
            tracing::error!(
                at = format_args!("{at:#x}"),
                error = unsafe { windows_sys::Win32::Foundation::GetLastError() },
                "failed to release an out-of-range console-address allocation"
            );
        }
        tracing::warn!(
            at = format_args!("{at:#x}"),
            size,
            alignment,
            "VirtualAlloc2 returned memory outside the console GPU-address directory"
        );
        return None;
    }
    Some(at)
}

fn console_address_range(address: usize, size: usize, alignment: usize) -> bool {
    const FIRST: usize = 1 << 32;
    const END: usize = 1 << 37;
    address >= FIRST
        && address.checked_add(size).is_some_and(|end| end <= END)
        && alignment.is_power_of_two()
        && address.is_multiple_of(alignment)
}

impl Upload {
    pub(crate) fn new(len: usize) -> Option<Upload> {
        if !low() {
            // This fallback is ordinary process-heap memory rather than a
            // low-address arena, but it still consumes committed host RAM.
            // Apply the same headroom admission and make allocation failure
            // recoverable instead of panicking in vec![0; len].
            let size = len.max(1);
            let _admission = crate::resource::HostMemoryAdmission::new(size as u64)?;
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(size).ok()?;
            bytes.resize(size, 0);
            return Some(Upload(Kind::Heap(bytes)));
        }
        let n = len.max(1).div_ceil(BLOCK);
        let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
        let found = arenas.iter().enumerate().find_map(|(a, arena)| Some((a, gap(&arena.owners, n)?)));
        let (a, first) = match found {
            Some(place) => place,
            None => {
                let blocks = n.max(ARENA / BLOCK);
                let bytes = blocks.checked_mul(BLOCK)?;
                let retained = retained_arena_bytes(&arenas)?;
                if !can_add_arena(retained, bytes) {
                    tracing::warn!(
                        retained_mib = retained >> 20,
                        requested_mib = bytes >> 20,
                        limit_mib = MAX_ARENA_BYTES >> 20,
                        "low-address upload arena budget exhausted"
                    );
                    return None;
                }
                // This arena is committed host memory and is retained for
                // the process lifetime. Serialize its admission with the
                // other large host allocations and preserve physical/commit
                // headroom before asking Windows to commit the range.
                let _admission = crate::resource::HostMemoryAdmission::new(bytes as u64)?;
                let at = reserve(bytes)?;
                crate::shadow::register(at, at as u64, bytes as u64);
                tracing::info!(at = format_args!("{at:#x}"), bytes, "memory for lists' uploads, where shaders reach it by address");
                arenas.push(Arena { at, owners: vec![0; blocks], lengths: vec![0; blocks] });
                (arenas.len() - 1, 0)
            }
        };
        let arena = &mut arenas[a];
        arena.owners[first..first + n].fill(first + 1);
        arena.lengths[first] = len;
        let at = arena.at + first * BLOCK;
        // SAFETY: the blocks are the arena's and nobody else's now.
        unsafe { std::ptr::write_bytes(at as *mut u8, 0, len) };
        Some(Upload(Kind::Low(at, len)))
    }

    pub(crate) fn start(&mut self) -> *mut u8 {
        match &mut self.0 {
            Kind::Low(at, _) => *at as *mut u8,
            Kind::Heap(block) => block.as_mut_ptr(),
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let Kind::Low(at, len) = self.0 else { return };
        let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(arena) = arenas.iter_mut().find(|a| (a.at..a.at + a.owners.len() * BLOCK).contains(&at)) {
            let first = (at - arena.at) / BLOCK;
            let end = first + len.max(1).div_ceil(BLOCK);
            if arena.owners.get(first) == Some(&(first + 1)) {
                arena.owners[first..end].fill(0);
                arena.lengths[first] = 0;
            }
        }
    }
}

/// The allocation handed out that contains `address`: its start and exact
/// requested byte length (not the padding in its last [`BLOCK`]).
pub(crate) fn block(address: usize) -> Option<(usize, usize)> {
    let arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    let arena = arenas.iter().find(|a| (a.at..a.at + a.owners.len() * BLOCK).contains(&address))?;
    let index = (address - arena.at) / BLOCK;
    let offset = (address - arena.at) % BLOCK;
    let (first, len) = allocation_bytes(&arena.owners, &arena.lengths, index, offset)?;
    Some((arena.at + first * BLOCK, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_upload_arenas_cannot_exceed_the_global_budget() {
        assert!(can_add_arena(MAX_ARENA_BYTES - ARENA, ARENA));
        assert!(!can_add_arena(MAX_ARENA_BYTES, ARENA));
        assert!(!can_add_arena(usize::MAX, ARENA));
    }

    #[test]
    fn retained_upload_arena_bytes_are_summed_without_overflow() {
        let arenas = [
            Arena { at: 0, owners: vec![0; 4], lengths: vec![0; 4] },
            Arena { at: 4 * BLOCK, owners: vec![0; 8], lengths: vec![0; 8] },
        ];
        assert_eq!(retained_arena_bytes(&arenas), Some(12 * BLOCK));
    }

    #[test]
    fn dropping_a_reservation_releases_the_committed_range() {
        use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, MEM_FREE, VirtualQuery};

        let reservation = Reservation::new(64 << 10).expect("reserve title address range");
        let at = reservation.address();
        drop(reservation);

        let mut info = std::mem::MaybeUninit::<MEMORY_BASIC_INFORMATION>::zeroed();
        // SAFETY: info points to writable storage of the required size.
        let queried = unsafe {
            VirtualQuery(at as *const _, info.as_mut_ptr(), std::mem::size_of::<MEMORY_BASIC_INFORMATION>())
        };
        assert_ne!(queried, 0, "VirtualQuery failed for the released address");
        // SAFETY: VirtualQuery succeeded and initialized the structure.
        let info = unsafe { info.assume_init() };
        assert_eq!(info.State, MEM_FREE, "reservation was not released");
    }

    #[test]
    fn transferring_a_reservation_keeps_the_range_committed() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEMORY_BASIC_INFORMATION, VirtualFree, VirtualQuery,
        };

        let reservation = Reservation::new(64 << 10).expect("reserve title address range");
        let at = reservation.into_raw();

        let mut info = std::mem::MaybeUninit::<MEMORY_BASIC_INFORMATION>::zeroed();
        // SAFETY: info points to writable storage of the required size.
        let queried = unsafe {
            VirtualQuery(at as *const _, info.as_mut_ptr(), std::mem::size_of::<MEMORY_BASIC_INFORMATION>())
        };
        // Read the state only when the query initialized the structure.
        let state = (queried != 0).then(|| {
            // SAFETY: VirtualQuery succeeded and initialized the structure.
            unsafe { info.assume_init().State }
        });
        // SAFETY: at is the exact base returned by VirtualAlloc2.
        let released = unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        assert_ne!(queried, 0, "VirtualQuery failed for the transferred address");
        assert_ne!(released, 0, "test cleanup failed to release transferred range");
        assert_eq!(state, Some(MEM_COMMIT), "transferred reservation was released early");
    }

    #[test]
    fn blocks_lie_below_40_bits_and_are_used_again_zeroed() {
        let mut a = Upload::new(100).unwrap();
        let mut b = Upload::new(BLOCK + 1).unwrap();
        let (pa, pb) = (a.start(), b.start());
        assert!((pa as usize) >= 1 << 32 && (pb as usize) + 2 * BLOCK <= 1 << 40);
        assert!((pa as usize).is_multiple_of(BLOCK) && pa != pb);
        // SAFETY: 100 bytes were handed out.
        unsafe { pa.write_bytes(0xab, 100) };
        drop(a);
        // The lowest free place (another test may have taken it meanwhile;
        // zeroed either way).
        let mut c = Upload::new(100).unwrap();
        // SAFETY: as above.
        assert!(unsafe { std::slice::from_raw_parts(c.start(), 100) }.iter().all(|&x| x == 0));
        // More than an arena.
        let mut d = Upload::new(ARENA + 1).unwrap();
        // SAFETY: the bytes were handed out.
        unsafe { d.start().add(ARENA).write(1) };
        drop(b);
    }

    #[test]
    fn console_address_range_checks_the_entire_allocation() {
        const FIRST: usize = 1 << 32;
        const END: usize = 1 << 37;
        const ALIGN: usize = 64 << 10;

        assert!(console_address_range(FIRST, ALIGN, ALIGN));
        assert!(console_address_range(END - ALIGN, ALIGN, ALIGN));
        assert!(!console_address_range(FIRST - ALIGN, ALIGN, ALIGN));
        assert!(!console_address_range(END - ALIGN + 1, ALIGN, ALIGN));
        assert!(!console_address_range(END - ALIGN, ALIGN + 1, ALIGN));
        assert!(!console_address_range(FIRST + 1, ALIGN, ALIGN));
        assert!(!console_address_range(FIRST, ALIGN, 3));
        assert!(!console_address_range(usize::MAX - 7, 16, ALIGN));
    }

    #[test]
    fn adjacent_upload_allocations_keep_distinct_spans() {
        let owners = [1, 1, 3, 3, 5, 0];
        assert_eq!(allocation_span(&owners, 0), Some((0, 2)));
        assert_eq!(allocation_span(&owners, 1), Some((0, 2)));
        assert_eq!(allocation_span(&owners, 2), Some((2, 2)));
        assert_eq!(allocation_span(&owners, 3), Some((2, 2)));
        assert_eq!(allocation_span(&owners, 4), Some((4, 1)));
        assert_eq!(allocation_span(&owners, 5), None);
    }

    #[test]
    fn upload_block_lookup_excludes_padding_and_neighbour_allocations() {
        let owners = [1, 1, 3, 3, 0];
        let lengths = [100, 0, BLOCK + 1, 0, 0];
        assert_eq!(allocation_bytes(&owners, &lengths, 0, 99), Some((0, 100)));
        assert_eq!(allocation_bytes(&owners, &lengths, 0, 100), None);
        // The second owned block is padding beyond the 100-byte allocation.
        assert_eq!(allocation_bytes(&owners, &lengths, 1, 0), None);
        assert_eq!(allocation_bytes(&owners, &lengths, 2, 0), Some((2, BLOCK + 1)));
        assert_eq!(allocation_bytes(&owners, &lengths, 3, 1), None);
        assert_eq!(allocation_bytes(&owners, &lengths, 4, 0), None);
    }

    #[test]
    fn a_gap_is_blocks_side_by_side() {
        assert_eq!(gap(&[1, 0, 3, 0, 0, 6], 1), Some(1));
        assert_eq!(gap(&[1, 0, 3, 0, 0, 6], 2), Some(3));
        assert_eq!(gap(&[1, 0, 3, 0, 0, 6], 3), None);
    }
}
