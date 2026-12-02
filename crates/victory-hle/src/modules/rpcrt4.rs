//! `rpcrt4.dll`: the GUID calls a title loads the RPC runtime for.
//!
//! The runtime itself is not passed through (its own `ws2_32` imports would
//! give a title a network path outside `modules::net`): the handful of calls
//! titles use are implemented here, and everything else stays refused as
//! before.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};

use super::xgameruntime::Guid;

/// `RPC_S_OK`.
const OK: i32 = 0;
/// `RPC_S_INVALID_STRING_UUID`.
const INVALID_STRING_UUID: i32 = 1705;
/// `RPC_S_OUT_OF_MEMORY`.
const OUT_OF_MEMORY: i32 = 14;

/// A version 4 GUID: 16 random bytes, the version nibble and the variant
/// bits set.
extern "system" fn UuidCreate(uuid: *mut Guid) -> i32 {
    create(uuid, false)
}

/// As [`UuidCreate`]: sequential UUIDs carry a MAC address and a clock on
/// Windows, which a title must not learn about this machine.
extern "system" fn UuidCreateSequential(uuid: *mut Guid) -> i32 {
    create(uuid, true)
}

fn create(uuid: *mut Guid, _sequential: bool) -> i32 {
    if uuid.is_null() {
        return INVALID_STRING_UUID;
    }
    let mut bytes = [0u8; 16];
    if !random(&mut bytes) {
        return OUT_OF_MEMORY;
    }
    // The third group's high nibble is the version, the fourth the variant.
    bytes[7] = (bytes[7] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    // SAFETY: the caller passes a GUID to fill.
    unsafe { uuid.write(from_bytes(bytes)) };
    OK
}

/// 16 bytes from the host's CSPRNG.
fn random(bytes: &mut [u8; 16]) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
        };
        // SAFETY: our own buffer, the system's preferred generator.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        status >= 0
    }
    #[cfg(not(windows))]
    {
        // A counter mixed with the time: enough for identifiers in tests.
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed)
            ^ std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (n >> (8 * (i % 8))) as u8 ^ (i as u8).wrapping_mul(31);
        }
        true
    }
}

extern "system" fn UuidFromStringA(text: *const c_char, uuid: *mut Guid) -> i32 {
    if uuid.is_null() {
        return INVALID_STRING_UUID;
    }
    if text.is_null() {
        // The RPC contract defines a null input string as the nil UUID.
        // SAFETY: checked non-null; the caller passes a GUID to fill.
        unsafe { uuid.write(Guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] }) };
        return OK;
    }
    // SAFETY: a NUL-terminated string from the caller.
    let bytes = unsafe { std::ffi::CStr::from_ptr(text.cast()) }.to_bytes();
    match parse(bytes.iter().copied()) {
        // SAFETY: the caller passes a GUID to fill.
        Some(g) => unsafe {
            uuid.write(g);
            OK
        },
        None => INVALID_STRING_UUID,
    }
}

extern "system" fn UuidFromStringW(text: *const u16, uuid: *mut Guid) -> i32 {
    if uuid.is_null() {
        return INVALID_STRING_UUID;
    }
    if text.is_null() {
        // As in the ANSI entry point, null denotes GUID_NULL.
        // SAFETY: checked non-null; the caller passes a GUID to fill.
        unsafe { uuid.write(Guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] }) };
        return OK;
    }
    match parse(wide_chars(text)) {
        // SAFETY: the caller passes a GUID to fill.
        Some(g) => unsafe {
            uuid.write(g);
            OK
        },
        None => INVALID_STRING_UUID,
    }
}

fn uuid_to_string_a_with(
    uuid: *const Guid,
    out: *mut *mut c_char,
    allocator: impl FnOnce(&[u8]) -> Result<*mut u8, i32>,
) -> i32 {
    // SAFETY: the caller passes a GUID to read, as the import declares.
    let Some(g) = (unsafe { uuid.as_ref() }) else {
        return INVALID_STRING_UUID;
    };
    if out.is_null() {
        return INVALID_STRING_UUID;
    }
    let text = format(g);
    let mut bytes = [0u8; 37];
    bytes[..text.len()].copy_from_slice(&text);
    // SAFETY: out is the caller's pointer variable.
    unsafe { out.write(std::ptr::null_mut()) };
    let pointer = match allocator(&bytes) {
        Ok(pointer) => pointer,
        Err(error) => return error,
    };
    // SAFETY: out is the caller's pointer variable.
    unsafe { out.write(pointer.cast()) };
    OK
}

fn uuid_to_string_w_with(
    uuid: *const Guid,
    out: *mut *mut u16,
    allocator: impl FnOnce(&[u8]) -> Result<*mut u8, i32>,
) -> i32 {
    // SAFETY: the caller passes a GUID to read, as the import declares.
    let Some(g) = (unsafe { uuid.as_ref() }) else {
        return INVALID_STRING_UUID;
    };
    if out.is_null() {
        return INVALID_STRING_UUID;
    }
    let text = format(g);
    let mut bytes = [0u8; 74];
    for (index, byte) in text.iter().copied().enumerate() {
        bytes[index * 2] = byte;
    }
    // SAFETY: out is the caller's pointer variable.
    unsafe { out.write(std::ptr::null_mut()) };
    let pointer = match allocator(&bytes) {
        Ok(pointer) => pointer,
        Err(error) => return error,
    };
    // SAFETY: out is the caller's pointer variable.
    unsafe { out.write(pointer.cast()) };
    OK
}

extern "system" fn UuidToStringA(uuid: *const Guid, out: *mut *mut c_char) -> i32 {
    uuid_to_string_a_with(uuid, out, allocate)
}

extern "system" fn UuidToStringW(uuid: *const Guid, out: *mut *mut u16) -> i32 {
    uuid_to_string_w_with(uuid, out, allocate)
}

extern "system" fn RpcStringFreeA(string: *mut *mut c_char) -> i32 {
    free(string.cast());
    OK
}

extern "system" fn RpcStringFreeW(string: *mut *mut u16) -> i32 {
    free(string.cast());
    OK
}

/// `[data1, data2, data3, data4]` as the console lays a GUID out.
fn from_bytes(b: [u8; 16]) -> Guid {
    Guid {
        data1: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        data2: u16::from_le_bytes([b[4], b[5]]),
        data3: u16::from_le_bytes([b[6], b[7]]),
        data4: [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
    }
}

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` in lower case.
fn format(g: &Guid) -> [u8; 36] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = [b'-'; 36];
    let pairs = [
        (0, g.data1 as u64, 8),
        (9, g.data2 as u64, 4),
        (14, g.data3 as u64, 4),
        (19, g.data4[0] as u64, 2),
        (21, g.data4[1] as u64, 2),
        (24, g.data4[2] as u64, 2),
        (26, g.data4[3] as u64, 2),
        (28, g.data4[4] as u64, 2),
        (30, g.data4[5] as u64, 2),
        (32, g.data4[6] as u64, 2),
        (34, g.data4[7] as u64, 2),
    ];
    for (at, value, digits) in pairs {
        for i in 0..digits {
            let shift = 4 * (digits - 1 - i);
            text[at + i] = HEX[((value >> shift) & 0xf) as usize];
        }
    }
    text
}

/// Iterate a title-provided NUL-terminated UTF-16 string without copying it
/// into a temporary Vec before parsing its fixed-size GUID payload.
fn wide_chars(mut text: *const u16) -> impl Iterator<Item = u32> {
    std::iter::from_fn(move || {
        // SAFETY: callers provide a readable NUL-terminated UTF-16 string.
        let unit = unsafe { text.read() };
        if unit == 0 {
            return None;
        }
        // SAFETY: the current code unit is non-NUL within that string.
        text = unsafe { text.add(1) };
        Some(u32::from(unit))
    })
}

/// A GUID in the RPC string form, with optional matching braces.
fn parse(chars: impl Iterator<Item = impl Into<u32>>) -> Option<Guid> {
    let mut chars = chars.map(Into::into).peekable();
    let braced = if chars.peek() == Some(&u32::from(b'{')) {
        chars.next();
        true
    } else {
        false
    };
    let mut digits = [0u8; 32];
    let mut n = 0;
    // RPC UUID strings have fixed field widths and hyphen positions:
    // xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx.
    for position in 0..36 {
        let c = chars.next()?;
        if matches!(position, 8 | 13 | 18 | 23) {
            if c != u32::from(b'-') {
                return None;
            }
            continue;
        }
        let digit = match c {
            0x30..=0x39 => c - 0x30,
            0x61..=0x66 => c - 0x61 + 10,
            0x41..=0x46 => c - 0x41 + 10,
            _ => return None,
        };
        digits[n] = digit as u8;
        n += 1;
    }
    if braced && chars.next() != Some(u32::from(b'}')) {
        return None;
    }
    // Do not accept a valid UUID prefix followed by an arbitrary suffix.
    chars.next().is_none().then(|| assemble(&digits))
}

fn assemble(digits: &[u8; 32]) -> Guid {
    let byte = |i: usize| (digits[2 * i] << 4) | digits[2 * i + 1];
    // The text is the number's big-endian form; the fields are words.
    Guid {
        data1: u32::from_be_bytes([byte(0), byte(1), byte(2), byte(3)]),
        data2: u16::from_be_bytes([byte(4), byte(5)]),
        data3: u16::from_be_bytes([byte(6), byte(7)]),
        data4: [
            byte(8),
            byte(9),
            byte(10),
            byte(11),
            byte(12),
            byte(13),
            byte(14),
            byte(15),
        ],
    }
}

/// An allocation only [`RpcStringFreeA`] and [`RpcStringFreeW`] give back.
///
/// The length is kept in a word before the bytes, so a title that hands the
/// pointer back through either free (A or W) releases the whole thing.
fn allocate(bytes: &[u8]) -> Result<*mut u8, i32> {
    allocate_with(bytes, |layout| {
        // SAFETY: the caller supplies a valid allocation layout.
        unsafe { std::alloc::alloc(layout) }
    })
}

fn allocate_with(
    bytes: &[u8],
    allocator: impl FnOnce(std::alloc::Layout) -> *mut u8,
) -> Result<*mut u8, i32> {
    let len = 8usize.checked_add(bytes.len()).ok_or(OUT_OF_MEMORY)?;
    let layout = std::alloc::Layout::from_size_align(len, 8).map_err(|_| OUT_OF_MEMORY)?;
    let base = allocator(layout);
    if base.is_null() {
        return Err(OUT_OF_MEMORY);
    }
    // SAFETY: the allocator returned a fresh block matching the layout.
    unsafe {
        base.cast::<u64>().write_unaligned(bytes.len() as u64);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(8), bytes.len());
        Ok(base.add(8))
    }
}

fn free(pointer: *mut *mut c_void) {
    if pointer.is_null() {
        return;
    }
    // SAFETY: the caller's pointer variable, holding what `allocate` made
    // (or null, which is a no-op).
    unsafe {
        let at = pointer.read();
        if at.is_null() {
            return;
        }
        let base = at.cast::<u8>().sub(8);
        let len = base.cast::<u64>().read_unaligned() as usize;
        let layout = std::alloc::Layout::from_size_align(8 + len, 8).expect("a small allocation");
        std::alloc::dealloc(base, layout);
        pointer.write(std::ptr::null_mut());
    }
}

pub(crate) fn module() -> crate::HleModule {
    crate::HleModule {
        name: "rpcrt4",
        dlls: &["rpcrt4.dll"],
        exports: vec![
            crate::hle_export!(UuidCreate),
            crate::hle_export!(UuidCreateSequential),
            crate::hle_export!(UuidFromStringA),
            crate::hle_export!(UuidFromStringW),
            crate::hle_export!(UuidToStringA),
            crate::hle_export!(UuidToStringW),
            crate::hle_export!(RpcStringFreeA),
            crate::hle_export!(RpcStringFreeW),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guid_formats_and_parses_back() {
        let g = Guid::new(
            0x1234_abcd,
            0x00ef,
            0x4a5b,
            [0x80, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde],
        );
        let text = format(&g);
        assert_eq!(
            std::str::from_utf8(&text).unwrap(),
            "1234abcd-00ef-4a5b-8012-3456789abcde"
        );
        assert_eq!(parse(text.iter().copied()), Some(g));
        // Upper case and braces are what `UuidFromString` also takes.
        let upper: Vec<u8> = std::iter::once(b'{')
            .chain(text.iter().map(|b| b.to_ascii_uppercase()))
            .chain(std::iter::once(b'}'))
            .collect();
        assert_eq!(parse(upper.iter().copied()), Some(g));
    }

    #[test]
    fn garbage_is_refused() {
        assert_eq!(parse(b"1234".iter().copied()), None);
        assert_eq!(
            parse(b"1234abcd-00ef-4a5b-8012-3456789abcde-".iter().copied()),
            None
        );
        assert_eq!(
            parse(b"1234abcd-00ef-4a5b-8012-3456789abcdeZ".iter().copied()),
            None
        );
        assert_eq!(
            parse(b"{1234abcd-00ef-4a5b-8012-3456789abcde}garbage".iter().copied()),
            None
        );
        assert_eq!(
            parse(b"1234abcd-00ef-4a5b-8012-3456789abcde}".iter().copied()),
            None
        );
        assert_eq!(
            parse(b"1234-abcd00ef-4a5b-8012-3456789abcde".iter().copied()),
            None
        );
        assert_eq!(
            parse(b"1234abcd00ef4a5b80123456789abcde".iter().copied()),
            None
        );
    }

    #[test]
    fn plain_and_braced_rpc_uuid_forms_are_accepted_exactly() {
        let expected = Guid::new(
            0x1234_abcd,
            0x00ef,
            0x4a5b,
            [0x80, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde],
        );
        assert_eq!(
            parse(b"1234abcd-00ef-4a5b-8012-3456789abcde".iter().copied()),
            Some(expected)
        );
        assert_eq!(
            parse(b"{1234ABCD-00EF-4A5B-8012-3456789ABCDE}".iter().copied()),
            Some(expected)
        );
    }

    #[test]
    fn a_created_guid_is_version_four() {
        for _ in 0..64 {
            let mut g = Guid::new(0, 0, 0, [0; 8]);
            assert_eq!(UuidCreate(&mut g), OK);
            assert_eq!((g.data3 >> 12) & 0xf, 4, "{g}");
            assert_eq!(g.data4[0] >> 6, 0b10, "{g}");
            assert_ne!((g.data1, g.data2, g.data3, g.data4), (0, 0, 0, [0; 8]));
        }
    }

    #[test]
    fn uuid_string_allocation_failure_reports_out_of_memory() {
        let guid = Guid::new(1, 2, 3, [4, 5, 6, 7, 8, 9, 10, 11]);
        let fail = |bytes: &[u8]| allocate_with(bytes, |_| std::ptr::null_mut());
        let mut narrow = std::ptr::dangling_mut::<c_char>();
        assert_eq!(
            uuid_to_string_a_with(&guid, &mut narrow, fail),
            OUT_OF_MEMORY
        );
        assert!(narrow.is_null());

        let mut wide = std::ptr::dangling_mut::<u16>();
        let fail = |bytes: &[u8]| allocate_with(bytes, |_| std::ptr::null_mut());
        assert_eq!(
            uuid_to_string_w_with(&guid, &mut wide, fail),
            OUT_OF_MEMORY
        );
        assert!(wide.is_null());
    }

    #[test]
    fn a_string_is_freed_once_through_either_call() {
        let g = Guid::new(1, 2, 3, [4, 5, 6, 7, 8, 9, 10, 11]);
        let mut text: *mut c_char = std::ptr::null_mut();
        assert_eq!(UuidToStringA(&g, &mut text), OK);
        assert_eq!(
            // SAFETY: the string we just made, NUL-terminated.
            unsafe { std::ffi::CStr::from_ptr(text) }.to_str().unwrap(),
            "00000001-0002-0003-0405-060708090a0b"
        );
        assert_eq!(RpcStringFreeA(&mut text), OK);
        assert!(text.is_null());

        let mut wide: *mut u16 = std::ptr::null_mut();
        assert_eq!(UuidToStringW(&g, &mut wide), OK);
        // SAFETY: the wide string we just made, NUL-terminated.
        let units = unsafe {
            let mut n = 0;
            while *wide.add(n) != 0 {
                n += 1;
            }
            std::slice::from_raw_parts(wide, n)
        };
        let text: String = units.iter().map(|&u| u as u8 as char).collect();
        assert_eq!(text, "00000001-0002-0003-0405-060708090a0b");
        assert_eq!(RpcStringFreeW(&mut wide), OK);
        assert!(wide.is_null());

        // Freeing nothing is fine, as the runtime's does.
        let mut none: *mut c_char = std::ptr::null_mut();
        assert_eq!(RpcStringFreeA(&mut none), OK);
        assert_eq!(RpcStringFreeA(std::ptr::null_mut()), OK);
    }

    #[test]
    fn null_uuid_strings_return_the_nil_guid() {
        let mut guid = Guid::new(1, 2, 3, [4; 8]);
        assert_eq!(UuidFromStringA(std::ptr::null(), &mut guid), OK);
        assert_eq!(guid, Guid::new(0, 0, 0, [0; 8]));

        guid = Guid::new(1, 2, 3, [4; 8]);
        assert_eq!(UuidFromStringW(std::ptr::null(), &mut guid), OK);
        assert_eq!(guid, Guid::new(0, 0, 0, [0; 8]));
        assert_eq!(UuidFromStringA(std::ptr::null(), std::ptr::null_mut()), INVALID_STRING_UUID);
    }

    #[test]
    fn uuid_from_string_writes_what_it_reads() {
        let text = c"1234abcd-00ef-4a5b-8012-3456789abcde";
        let mut g = Guid::new(0, 0, 0, [0; 8]);
        assert_eq!(UuidFromStringA(text.as_ptr().cast(), &mut g), OK);
        assert_eq!(
            g,
            Guid::new(
                0x1234_abcd,
                0x00ef,
                0x4a5b,
                [0x80, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde]
            )
        );
        // The wide call takes the same text.
        let wide: Vec<u16> = "1234abcd-00ef-4a5b-8012-3456789abcde\0"
            .chars()
            .map(|c| c as u16)
            .collect();
        let mut w = Guid::new(0, 0, 0, [0; 8]);
        assert_eq!(UuidFromStringW(wide.as_ptr(), &mut w), OK);
        assert_eq!(w, g);
        assert_eq!(
            UuidFromStringA(c"nope".as_ptr().cast(), &mut w),
            INVALID_STRING_UUID
        );
    }
}
