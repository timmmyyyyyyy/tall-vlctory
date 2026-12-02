//! Static TLS of an executable mapped as a DLL.
//!
//! An exe always gets TLS index 0, so title code reaches its thread-local
//! block as `mov r64, gs:[0x58]` (the thread's TLS array) followed by
//! `[r64]`, without reading `_tls_index`. Mapped as a DLL, the image gets
//! another index. Every such load is turned into a call to a thunk that
//! yields `&array[index]` instead, and the image's `_tls_index` (which CRT
//! code does read, and adds to the array pointer) is set to 0.

use std::ffi::c_void;

use anyhow::{Result, bail};
use victory_pe::ImageInfo;
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
    MEM_RELEASE, VirtualAlloc, VirtualFree, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
/// `mov r64, gs:[0x58]` is `65 REX 8B ModRM 25 58 00 00 00`.
const LOAD_LEN: usize = 9;
const THUNK_SIZE: usize = 32;

/// Owns the executable page used by TLS thunks. It is intentionally leaked
/// only after every image patch and instruction-cache flush succeeds.
struct ThunkPage(*mut u8);

impl Drop for ThunkPage {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this is the exact base returned by VirtualAlloc.
            if unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) } == 0 {
                tracing::warn!(
                    error = unsafe { windows_sys::Win32::Foundation::GetLastError() },
                    "failed to release an unused TLS thunk page"
                );
            }
        }
    }
}

/// Redirects the image's TLS-array loads if the OS gave it an index other
/// than 0. Returns the number of loads patched.
///
/// # Safety
/// `base` is the image `info` describes, mapped and not yet running.
pub(crate) unsafe fn redirect(base: usize, info: &ImageInfo) -> Result<usize> {
    let Some(tls) = &info.tls else { return Ok(0) };
    // `index_rva` was validated against a writable image section by
    // `victory_pe::ImageInfo::parse`. Windows has already written the
    // assigned TLS index into this slot while mapping the prepared DLL.
    let index_at = base
        .checked_add(tls.index_rva as usize)
        .ok_or_else(|| anyhow::anyhow!("TLS index address overflow"))?
        as *mut u32;
    // SAFETY: the parsed RVA names a writable 4-byte slot in this mapped image.
    let index = unsafe { index_at.read() };
    if index == 0 {
        return Ok(0);
    }
    let thunk_address = near(base, info.size_of_image as usize)?;
    let mut thunk_page = Some(ThunkPage(thunk_address));
    let thunks = thunks(thunk_address, index)?;
    let mut patched = 0;
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        // Match the PE parser's section span. VirtualSize is authoritative when
        // nonzero; a zero value falls back to SizeOfRawData. Without that
        // fallback, VirtualProtect receives a zero length for a valid section.
        let len = mapped_section_len(section.virtual_size, section.file_size);
        if len == 0 {
            continue;
        }
        let mut old = 0;
        // SAFETY: the section is part of the mapped image.
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            bail!(
                "VirtualProtect(code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: writable now, and no title code runs yet.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        patched += patch(code, start, thunks);
        // Keep the allocation guarded until every executable section has
        // been restored and its instruction cache flushed. If a later
        // operation fails, load() unloads this not-yet-run image, so the
        // partially patched call sites disappear and the page can be freed.
        // SAFETY: restoring the protection we changed, then flushing the patched code.
        if unsafe { VirtualProtect(start as _, len, old, &mut old) } == 0 {
            bail!(
                "VirtualProtect(restore code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        if unsafe { FlushInstructionCache(GetCurrentProcess(), start as _, len) } == 0 {
            bail!(
                "FlushInstructionCache(code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    // Only change the image's TLS index when at least one load was
    // redirected to a thunk that already incorporates this index. With no
    // matching call sites, the original index must remain intact.
    if patched != 0 {
        // SAFETY: see `index_at`; `.data` is writable.
        unsafe { index_at.write(0) };
        // Every patched call site is now live, restored, and flushed. Keep
        // the thunk page for the process lifetime, as those calls may run
        // on any title thread from now on.
        if let Some(page) = thunk_page.take() {
            std::mem::forget(page);
        }
    }
    // If no call site matched, or setup failed above, the guard releases
    // the unused thunk page.
    tracing::info!(index, patched, "static TLS redirected");
    Ok(patched)
}

/// Size of the executable section span. Match the PE parser's interpretation:
/// VirtualSize is authoritative when nonzero; zero uses the raw size fallback.
fn mapped_section_len(virtual_size: u32, file_size: u32) -> usize {
    if virtual_size == 0 {
        file_size as usize
    } else {
        virtual_size as usize
    }
}

#[cfg(test)]
mod mapped_section_len_tests {
    use super::mapped_section_len;

    #[test]
    fn falls_back_to_raw_size_only_when_virtual_size_is_zero() {
        assert_eq!(mapped_section_len(0, 4096), 4096);
        assert_eq!(mapped_section_len(1024, 4096), 1024);
    }

    #[test]
    fn preserves_larger_virtual_section_span() {
        assert_eq!(mapped_section_len(8192, 4096), 8192);
        assert_eq!(mapped_section_len(0, 0), 0);
    }
}

/// Rewrites each `mov r64, gs:[0x58]` in `code` (at address `at`) as
/// `call thunks[r]; nop4`. `thunks` must be within 2 GiB of `code`.
fn patch(code: &mut [u8], at: usize, thunks: usize) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i + LOAD_LEN <= code.len() {
        let c = &code[i..i + LOAD_LEN];
        let rex = c[1];
        let reg = usize::from((c[3] >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
        // shortcut: a byte match, not a decode. In the title all
        // 53,246 hits are instruction starts and none is missed (checked
        // against a full disassembly); decode .text if a title shows one.
        if c[0] == 0x65
            && (rex == 0x48 || rex == 0x4C)
            && c[2] == 0x8B
            && c[3] & 0xC7 == 0x04
            && c[4..] == [0x25, 0x58, 0, 0, 0]
            && reg != 4
        {
            let rel = (thunks + reg * THUNK_SIZE) as i64 - (at + i + 5) as i64;
            code[i] = 0xE8;
            code[i + 1..i + 5].copy_from_slice(&(rel as i32).to_le_bytes());
            code[i + 5..i + 9].copy_from_slice(&[0x0F, 0x1F, 0x40, 0x00]);
            count += 1;
            i += LOAD_LEN;
        } else {
            i += 1;
        }
    }
    count
}

/// Fills `block` with one thunk per register: `mov r, gs:[0x58];
/// lea r, [r + index * 8]; ret` (flags untouched, like the load it replaces).
fn thunks(block: *mut u8, index: u32) -> Result<usize> {
    let disp = (index * 8).to_le_bytes();
    for reg in 0..16u8 {
        let (r, low) = (reg >> 3, reg & 7);
        let mut code = vec![0x65, 0x48 | r << 2, 0x8B, low << 3 | 4, 0x25, 0x58, 0, 0, 0];
        code.extend([0x48 | r << 2 | r, 0x8D, 0x80 | low << 3 | low]);
        if low == 4 {
            code.push(0x24); // SIB: [r12 + disp32]
        }
        code.extend(disp);
        code.push(0xC3);
        // SAFETY: `block` holds 16 thunks and is still writable.
        unsafe {
            std::ptr::copy_nonoverlapping(
                code.as_ptr(),
                block.add(usize::from(reg) * THUNK_SIZE),
                code.len(),
            )
        };
    }
    let mut old = 0;
    // SAFETY: `block` is our allocation of one page.
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!(
            "VirtualProtect(TLS thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    if unsafe { FlushInstructionCache(GetCurrentProcess(), block.cast(), 4096) } == 0 {
        bail!(
            "FlushInstructionCache(TLS thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(block as usize)
}

/// One writable page within `rel32` reach of `[base, base + size)`. The caller
/// owns it until every call site is patched, then retains it for the process.
fn near(base: usize, size: usize) -> Result<*mut u8> {
    const GRANULE: usize = 0x1_0000;
    // The search spans 1 GiB each side, so every call site stays in reach.
    if size >= 1 << 30 {
        bail!("image too large for TLS thunks within rel32 reach");
    }
    let above = (base + size).next_multiple_of(GRANULE);
    for k in 0..(1usize << 14) {
        for hint in [
            base.checked_sub((k + 1) * GRANULE),
            Some(above + k * GRANULE),
        ] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address, or null.
            let p = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    4096,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !p.is_null() {
                return Ok(p.cast());
            }
        }
    }
    bail!("no free page near the image for TLS thunks")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the thread's TLS array pointer the way title code does.
    fn tls_array() -> usize {
        let array: usize;
        // SAFETY: reads TEB.ThreadLocalStoragePointer.
        unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array) };
        array
    }

    #[test]
    fn loads_become_calls_that_yield_the_title_slot() {
        let page = ThunkPage(near(tls_array as *const () as usize, 0).unwrap());
        let thunk_page = ThunkPage(near(page.0 as usize, 4096).unwrap());
        let thunks = thunks(thunk_page.0, 3).unwrap();
        // (before the load, REX, ModRM, after the load): each case returns
        // the loaded register in rax; r12 is saved, being callee-saved.
        let cases: [(&[u8], u8, u8, &[u8]); 3] = [
            (&[], 0x48, 0x04, &[0xC3]),                   // rax
            (&[], 0x4C, 0x04, &[0x4C, 0x89, 0xC0, 0xC3]), // r8
            (
                &[0x41, 0x54],
                0x4C,
                0x24,
                &[0x4C, 0x89, 0xE0, 0x41, 0x5C, 0xC3],
            ), // r12
        ];
        for (before, rex, modrm, after) in cases {
            let mut code = before.to_vec();
            code.extend([0x65, rex, 0x8B, modrm, 0x25, 0x58, 0, 0, 0]);
            code.extend(after);
            // SAFETY: the page is ours and writable.
            let bytes = unsafe { std::slice::from_raw_parts_mut(page.0, code.len()) };
            bytes.copy_from_slice(&code);
            assert_eq!(patch(bytes, page.0 as usize, thunks), 1);
            let mut old = 0;
            // SAFETY: our page, made executable to run the patched code.
            unsafe { VirtualProtect(page.0 as _, 4096, PAGE_EXECUTE_READ, &mut old) };
            // SAFETY: the page holds the patched load and a return.
            let f: extern "system" fn() -> usize = unsafe { std::mem::transmute(page.0) };
            assert_eq!(f(), tls_array() + 3 * 8, "REX {rex:#x} ModRM {modrm:#x}");
            // SAFETY: our page again.
            unsafe { VirtualProtect(page.0 as _, 4096, PAGE_READWRITE, &mut old) };
        }
    }
}
