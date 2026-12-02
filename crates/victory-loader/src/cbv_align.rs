//! Applies the title's 256-byte constant-buffer placement alignment.
//! Ported from ImperialSpy/Nova commit 741c6eb42e3363b9aa0604b834744dcc82e272ad
//! (which credits Lucid). Exact executable hash and all six instruction signatures
//! are checked before any write. The separate material-heap rewrite is excluded.
use windows_sys::Win32::System::{
    Diagnostics::Debug::FlushInstructionCache,
    Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect},
    Threading::GetCurrentProcess,
};
const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const SITES: [usize; 6] = [0x378dd, 0x248d6ed, 0x4d9f530, 0x4c11d, 0x248d79d, 0x4eeccd0];
const EXPECT: [u8; 6] = [0x41, 0xb8, 0x10, 0, 0, 0];
/// 0 disables the patch; 1 (default) aligns transient title CBVs to 256 bytes.
pub fn level() -> u32 {
    static LEVEL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("VICTORY_CBV_ALIGN").ok()
        .and_then(|v| v.trim().parse::<u32>().ok()).filter(|v| *v <= 1).unwrap_or(1))
}
/// Called after mapping and TLS redirection, before any title code executes.
pub(super) fn install(base: usize, hash: &blake3::Hash) {
    if level() == 0 || hash.to_hex().as_str() != BUILD { return; }
    let valid = SITES.iter().all(|rva| unsafe {
        std::slice::from_raw_parts((base + rva) as *const u8, EXPECT.len()) == EXPECT
    });
    if !valid {
        tracing::warn!("CBV alignment: executable hash matched but one or more instruction signatures differed; no sites patched");
        return;
    }
    // The two sites at 0x248d6ed and 0x248d79d share a 4 KiB page. Protect
    // each page once so restoring protection cannot accidentally leave it RWX.
    let mut pages: Vec<(usize, u32)> = Vec::with_capacity(SITES.len());
    for rva in SITES {
        let page = (base + rva) & !0xfff;
        if pages.iter().any(|(seen, _)| *seen == page) { continue; }
        let mut old = 0;
        // SAFETY: exact image hash and all signatures verified; title code has not run.
        if unsafe { VirtualProtect(page as *const _, 0x1000, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            for (prior, protection) in pages.iter().rev() {
                let mut ignored = 0;
                unsafe { VirtualProtect(*prior as *const _, 0x1000, *protection, &mut ignored); }
            }
            tracing::warn!(rva = format_args!("{rva:#x}"), "CBV alignment: VirtualProtect failed; no sites patched");
            return;
        }
        pages.push((page, old));
    }
    for rva in SITES {
        let at = base + rva;
        // SAFETY: all six exact instructions were verified and their pages made writable.
        unsafe {
            ((at + 2) as *mut u32).write_unaligned(0x100);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, EXPECT.len());
        }
    }
    for (page, old) in pages {
        let mut ignored = 0;
        // SAFETY: this page was made writable above.
        if unsafe { VirtualProtect(page as *const _, 0x1000, old, &mut ignored) } == 0 {
            tracing::warn!(address = format_args!("{page:#x}"), "CBV alignment: could not restore page protection");
        }
    }
    tracing::info!(sites = 6, "title transient constant-buffer allocations aligned to 256 bytes (VICTORY_CBV_ALIGN)");
}
