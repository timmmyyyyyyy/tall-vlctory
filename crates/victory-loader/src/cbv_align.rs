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
// The title's shared constant ring defaults to 32 x 256 KiB pages (8 MiB).
// ReVIctory measured page starvation while the title waited in 1 ms sleeps.
const RING_PAGES_SITE: usize = 0x5c5ff43;
const RING_PAGES_IMM: usize = 9;
const RING_PAGES_EXPECT: [u8; 19] = [
    0x48, 0xc7, 0xc1, 0x00, 0x00, 0xff, 0xff, 0x41, 0xbe, 0x20,
    0x00, 0x00, 0x00, 0x41, 0xbf, 0x00, 0x00, 0x04, 0x00,
];
fn parse_ring_pages(spec: &str) -> Option<u32> {
    spec.trim().parse::<u32>().ok().filter(|pages| (32..=256).contains(pages))
}
/// 0 disables the patch; 1 (default) aligns transient title CBVs to 256 bytes.
pub fn level() -> u32 {
    static LEVEL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("VICTORY_CBV_ALIGN").ok()
        .and_then(|v| v.trim().parse::<u32>().ok()).filter(|v| *v <= 1).unwrap_or(1))
}
/// Called after mapping and TLS redirection, before any title code executes.
pub(super) fn install(base: usize, hash: &blake3::Hash) {
    if hash.to_hex().as_str() != BUILD { return; }

    if level() != 0 {
        let valid = SITES.iter().all(|rva| unsafe {
            std::slice::from_raw_parts((base + rva) as *const u8, EXPECT.len()) == EXPECT
        });
        if !valid {
            tracing::warn!("CBV alignment: executable hash matched but one or more instruction signatures differed; no sites patched");
        } else {
            // The two sites at 0x248d6ed and 0x248d79d share a 4 KiB page.
            // Protect each page once so restoring protection cannot leave it RWX.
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
                    break;
                }
                pages.push((page, old));
            }
            if pages.len() == SITES.iter().map(|rva| (base + rva) & !0xfff).collect::<std::collections::HashSet<_>>().len() {
                for rva in SITES {
                    let at = base + rva;
                    // SAFETY: all six exact instructions were verified and their pages made writable.
                    unsafe {
                        ((at + 2) as *mut u32).write_unaligned(0x100);
                        FlushInstructionCache(GetCurrentProcess(), at as *const _, EXPECT.len());
                    }
                }
                tracing::info!(sites = 6, "title transient constant-buffer allocations aligned to 256 bytes (VICTORY_CBV_ALIGN)");
            }
            for (page, old) in pages {
                let mut ignored = 0;
                // SAFETY: this page was made writable above.
                if unsafe { VirtualProtect(page as *const _, 0x1000, old, &mut ignored) } == 0 {
                    tracing::warn!(address = format_args!("{page:#x}"), "CBV alignment: could not restore page protection");
                }
            }
        }
    }

    // Independent of CBV alignment: enlarge the title's page pool so more
    // in-flight frames can allocate constants/descriptors without sleeping
    // for a retired page. The executable hash and the full instruction window
    // are both checked before the immediate is changed.
    if let Ok(spec) = std::env::var("VICTORY_TITLE_RING_PAGES") {
        let Some(pages) = parse_ring_pages(&spec) else {
            tracing::warn!(value = %spec, "constant ring: VICTORY_TITLE_RING_PAGES must be between 32 and 256");
            return;
        };
        let at = base + RING_PAGES_SITE;
        // SAFETY: the exact executable hash identifies this build and the site
        // lies in its mapped image; the complete instruction window is checked.
        let matches = unsafe {
            std::slice::from_raw_parts(at as *const u8, RING_PAGES_EXPECT.len()) == RING_PAGES_EXPECT
        };
        if !matches {
            tracing::warn!("constant ring: page-count instruction signature differed; ring left unchanged");
            return;
        }
        let page = at & !0xfff;
        let mut old = 0;
        // SAFETY: exact image hash and instruction signature verified; title code has not run.
        if unsafe { VirtualProtect(page as *const _, 0x1000, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            tracing::warn!("constant ring: VirtualProtect failed; page count left unchanged");
            return;
        }
        // SAFETY: the four-byte immediate is inside the verified window and its page is writable.
        unsafe {
            ((at + RING_PAGES_IMM) as *mut u32).write_unaligned(pages);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, RING_PAGES_EXPECT.len());
        }
        let mut ignored = 0;
        // SAFETY: this page was made writable above.
        if unsafe { VirtualProtect(page as *const _, 0x1000, old, &mut ignored) } == 0 {
            tracing::warn!("constant ring: could not restore page protection");
        }
        tracing::info!(pages, mib = pages / 4, "title constant ring page pool enlarged (VICTORY_TITLE_RING_PAGES)");
    }
}

#[cfg(test)]
mod ring_tests {
    use super::*;

    #[test]
    fn ring_page_count_switch_is_bounded() {
        assert_eq!(parse_ring_pages("32"), Some(32));
        assert_eq!(parse_ring_pages(" 64 "), Some(64));
        assert_eq!(parse_ring_pages("256"), Some(256));
        assert_eq!(parse_ring_pages("31"), None);
        assert_eq!(parse_ring_pages("257"), None);
        assert_eq!(parse_ring_pages("lots"), None);
    }

    #[test]
    fn ring_page_count_patch_targets_the_verified_immediate() {
        assert_eq!(RING_PAGES_EXPECT[RING_PAGES_IMM], 0x20);
        assert_eq!(&RING_PAGES_EXPECT[RING_PAGES_IMM..RING_PAGES_IMM + 4], &[0x20, 0, 0, 0]);
        assert_eq!(RING_PAGES_SITE, 0x5c5ff43);
    }
}
