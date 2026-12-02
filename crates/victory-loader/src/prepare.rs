//! Turns a title's image into something the Windows loader maps but does
//! not run. Pure byte manipulation, so it is testable on any host.

use victory_pe::layout::{self, dir, dll_flags, file_flags};
use victory_pe::{ImageInfo, PeError};

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error(transparent)]
    Pe(#[from] PeError),
    #[error("cannot patch image: {0}")]
    Patch(&'static str),
    #[error("out of memory while preparing image")]
    OutOfMemory,
}

/// A patched copy of an image plus everything we need from the original.
#[derive(Debug, Clone)]
pub struct PreparedImage {
    /// Parsed from the *original* bytes: imports, TLS callbacks and entry
    /// point as the title expects them.
    pub info: ImageInfo,
    /// The patched bytes to hand to the Windows loader.
    pub bytes: Vec<u8>,
    /// BLAKE3 of the original bytes: identifies the exact build.
    pub original_hash: blake3::Hash,
}

impl PreparedImage {
    /// File name for the patched copy, unique per original build.
    pub fn file_name(&self) -> String {
        format!("victory-image-{}.dll", &self.original_hash.to_hex()[..16])
    }
}

/// Produces the patched copy. The changes are:
///
/// * `IMAGE_FILE_DLL` set, entry point cleared: the OS maps it like a DLL
///   and calls nothing;
/// * import directory points to its empty terminator and the bound-import
///   directory is cleared: we bind the original slots using `info.imports`;
/// * TLS callback pointer cleared: the OS still allocates static TLS for
///   the image, but callbacks only run when we call them (after binding);
///   its base relocation is made a no-op so the 0 survives a rebase;
/// * `FORCE_INTEGRITY` cleared, checksum zeroed: the copy is unsigned.
pub fn prepare(original: &[u8]) -> Result<PreparedImage, PrepareError> {
    let info = ImageInfo::parse(original)?;
    let mut bytes = copy_image_bytes(original)?;

    let fh = layout::file_header_offset(&bytes).ok_or(PrepareError::Patch("no file header"))?;
    let opt =
        layout::optional_header_offset(&bytes).ok_or(PrepareError::Patch("no optional header"))?;

    let characteristics = info.characteristics | file_flags::DLL;
    write_u16(
        &mut bytes,
        fh + layout::FILE_HEADER_CHARACTERISTICS,
        characteristics,
    )?;
    write_u32(&mut bytes, opt + layout::OPT_ADDRESS_OF_ENTRY_POINT, 0)?;
    write_u32(&mut bytes, opt + layout::OPT_CHECKSUM, 0)?;
    let dll_characteristics = info.dll_characteristics & !dll_flags::FORCE_INTEGRITY;
    write_u16(
        &mut bytes,
        opt + layout::OPT_DLL_CHARACTERISTICS,
        dll_characteristics,
    )?;

    // Windows 10 assigns static TLS to the prepared DLL when its empty
    // import table is present. The parser has already walked one descriptor
    // per module up to the null terminator, regardless of the recorded Size.
    if let Some(at) = layout::data_directory_offset(&bytes, dir::IMPORT) {
        let rva = layout::read_u32(&bytes, at).ok_or(PrepareError::Patch("no import RVA"))?;
        if rva != 0 {
            let terminator = u32::try_from(info.imports.len())
                .ok()
                .and_then(|count| count.checked_mul(IMPORT_DESCRIPTOR_SIZE))
                .and_then(|offset| rva.checked_add(offset))
                .ok_or(PrepareError::Patch("import terminator RVA overflow"))?;
            write_u32(&mut bytes, at, terminator)?;
            write_u32(&mut bytes, at + 4, IMPORT_DESCRIPTOR_SIZE)?;
        }
    }
    if let Some(at) = layout::data_directory_offset(&bytes, dir::BOUND_IMPORT) {
        write(&mut bytes, at, &[0; layout::DATA_DIRECTORY_SIZE])?;
    }

    if let Some(tls) = &info.tls
        && tls.callbacks_va != 0
    {
        let at = info
            .rva_to_file_offset(tls.directory_rva)
            .ok_or(PrepareError::Patch("TLS directory is not file-backed"))?;
        write_u64(
            &mut bytes,
            at as usize + layout::TLS64_ADDRESS_OF_CALLBACKS,
            0,
        )?;
        // The field's base relocation would turn the 0 into `delta` whenever
        // the loader maps the copy away from its preferred base (Wine always
        // does for DYNAMIC_BASE images), and the loader then reads callbacks
        // from there. Make that entry a no-op.
        let field_rva = tls
            .directory_rva
            .checked_add(layout::TLS64_ADDRESS_OF_CALLBACKS as u32)
            .ok_or(PrepareError::Patch("TLS callback field RVA overflow"))?;
        clear_dir64_relocations(&mut bytes, &info, field_rva)?;
    }

    Ok(PreparedImage {
        info,
        bytes,
        original_hash: blake3::hash(original),
    })
}

/// Reserve output bytes fallibly before copying untrusted image data.
fn reserve_image_bytes(bytes: &mut Vec<u8>, len: usize) -> Result<(), PrepareError> {
    bytes.try_reserve_exact(len).map_err(|_| PrepareError::OutOfMemory)
}

/// Copy the caller-supplied image only after reserving its full size.
fn copy_image_bytes(original: &[u8]) -> Result<Vec<u8>, PrepareError> {
    let mut bytes = Vec::new();
    reserve_image_bytes(&mut bytes, original.len())?;
    bytes.extend_from_slice(original);
    Ok(bytes)
}

#[cfg(test)]
mod image_copy_tests {
    use super::{PrepareError, copy_image_bytes, reserve_image_bytes};

    #[test]
    fn copied_image_bytes_are_identical() {
        let original = b"MZ\0\0image bytes";
        assert_eq!(copy_image_bytes(original).unwrap(), original);
    }

    #[test]
    fn impossible_image_copy_reservation_returns_out_of_memory() {
        let mut bytes = Vec::<u8>::new();
        assert!(matches!(
            reserve_image_bytes(&mut bytes, usize::MAX),
            Err(PrepareError::OutOfMemory)
        ));
        assert!(bytes.is_empty());
    }
}

/// Size of an IMAGE_IMPORT_DESCRIPTOR in the PE file.
const IMPORT_DESCRIPTOR_SIZE: u32 = 20;

/// A relocation target must fit in the PE's 32-bit RVA space.
fn relocation_target(page_rva: u32, within_page: u16) -> Option<u32> {
    page_rva.checked_add(u32::from(within_page))
}

/// The file-backed range for an RVA directory contained in one section.
/// The directory size is part of the untrusted PE header; checking only its
/// first RVA lets a malformed table run into unrelated bytes after the
/// section's raw data.
fn section_file_range(
    section: &victory_pe::SectionInfo,
    file_len: usize,
    rva: u32,
    size: u32,
) -> Option<std::ops::Range<usize>> {
    let delta = rva.checked_sub(section.rva)?;
    let backed = if section.virtual_size == 0 {
        section.file_size
    } else {
        section.virtual_size.min(section.file_size)
    };
    if size == 0 || delta >= backed || size > backed.checked_sub(delta)? {
        return None;
    }
    let start = u64::from(section.file_offset).checked_add(u64::from(delta))?;
    let end = start.checked_add(u64::from(size))?;
    if end > file_len as u64 {
        return None;
    }
    Some(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
}

fn file_backed_range(
    info: &ImageInfo,
    file_len: usize,
    rva: u32,
    size: u32,
) -> Option<std::ops::Range<usize>> {
    info.sections
        .iter()
        .find_map(|section| section_file_range(section, file_len, rva, size))
}

/// Every `IMAGE_REL_BASED_DIR64` base relocation: (file offset of its entry,
/// RVA it patches). Kept for relocation-parser regression tests; production
/// TLS preparation uses the allocation-free in-place validator below.
#[cfg(test)]
fn parse_dir64_relocations(
    bytes: &[u8],
    range: std::ops::Range<usize>,
    image_size: u32,
) -> Result<Vec<(usize, u32)>, PrepareError> {
    const DIR64: u16 = 10;
    if range.start > range.end || range.end > bytes.len() {
        return Err(PrepareError::Patch("base relocation range is outside the file"));
    }
    if !range.start.is_multiple_of(4) || !(range.end - range.start).is_multiple_of(4) {
        return Err(PrepareError::Patch("base relocation table is not DWORD-aligned"));
    }
    let mut out = Vec::new();
    let mut at = range.start;
    while at < range.end {
        let remaining = range.end - at;
        if remaining < 8 {
            return Err(PrepareError::Patch("truncated base relocation block"));
        }
        let page = layout::read_u32(bytes, at)
            .ok_or(PrepareError::Patch("truncated base relocation page RVA"))?;
        let block_size = layout::read_u32(bytes, at + 4)
            .ok_or(PrepareError::Patch("truncated base relocation block size"))?;
        let block = usize::try_from(block_size)
            .map_err(|_| PrepareError::Patch("base relocation block size overflow"))?;
        // Each block starts on a DWORD boundary. Since every block follows
        // the previous one immediately, its size must preserve that alignment;
        // IMAGE_REL_BASED_ABSOLUTE entries provide the required padding.
        if page & 0xFFF != 0 || block < 8 || block % 4 != 0 || block > remaining {
            return Err(PrepareError::Patch("invalid base relocation block"));
        }
        for entry in (at + 8..at + block).step_by(2) {
            let e = read_u16(bytes, entry)
                .ok_or(PrepareError::Patch("truncated base relocation entry"))?;
            if e >> 12 == DIR64 {
                let target = relocation_target(page, e & 0xFFF)
                    .ok_or(PrepareError::Patch("base relocation target RVA overflow"))?;
                if target.checked_add(8).is_none_or(|end| end > image_size) {
                    return Err(PrepareError::Patch("base relocation target lies outside the image"));
                }
                out.try_reserve(1)
                    .map_err(|_| PrepareError::Patch("cannot allocate base relocation entries"))?;
                out.push((entry, target));
            }
        }
        at += block;
    }
    Ok(out)
}

/// Clears DIR64 entries targeting one field while validating the full
/// relocation table in place. This avoids a temporary vector proportional
/// to the image's relocation count during TLS preparation.
fn clear_dir64_relocations(
    bytes: &mut [u8],
    info: &ImageInfo,
    target_rva: u32,
) -> Result<(), PrepareError> {
    const DIR64: u16 = 10;
    let Some(directory) = layout::data_directory_offset(bytes, dir::BASERELOC) else {
        return Ok(());
    };
    let rva = layout::read_u32(bytes, directory)
        .ok_or(PrepareError::Patch("no base relocation RVA"))?;
    let size = layout::read_u32(
        bytes,
        directory
            .checked_add(4)
            .ok_or(PrepareError::Patch("base relocation directory offset overflow"))?,
    )
    .ok_or(PrepareError::Patch("no base relocation size"))?;
    if size == 0 {
        return Ok(());
    }
    if !rva.is_multiple_of(4) {
        return Err(PrepareError::Patch("base relocation directory RVA is not DWORD-aligned"));
    }
    let range = file_backed_range(info, bytes.len(), rva, size)
        .ok_or(PrepareError::Patch("base relocation directory is not wholly file-backed"))?;
    if range.start > range.end
        || range.end > bytes.len()
        || !range.start.is_multiple_of(4)
        || !(range.end - range.start).is_multiple_of(4)
    {
        return Err(PrepareError::Patch("base relocation table is not DWORD-aligned"));
    }
    let mut at = range.start;
    while at < range.end {
        let remaining = range.end - at;
        if remaining < 8 {
            return Err(PrepareError::Patch("truncated base relocation block"));
        }
        let page = layout::read_u32(bytes, at)
            .ok_or(PrepareError::Patch("truncated base relocation page RVA"))?;
        let block_size = layout::read_u32(bytes, at + 4)
            .ok_or(PrepareError::Patch("truncated base relocation block size"))?;
        let block = usize::try_from(block_size)
            .map_err(|_| PrepareError::Patch("base relocation block size overflow"))?;
        if page & 0xFFF != 0 || block < 8 || block % 4 != 0 || block > remaining {
            return Err(PrepareError::Patch("invalid base relocation block"));
        }
        for entry in (at + 8..at + block).step_by(2) {
            let value = read_u16(bytes, entry)
                .ok_or(PrepareError::Patch("truncated base relocation entry"))?;
            if value >> 12 == DIR64 {
                let target = relocation_target(page, value & 0x0FFF)
                    .ok_or(PrepareError::Patch("base relocation target RVA overflow"))?;
                if target.checked_add(8).is_none_or(|end| end > info.size_of_image) {
                    return Err(PrepareError::Patch("base relocation target lies outside the image"));
                }
                if target == target_rva {
                    write_u16(bytes, entry, 0)?;
                }
            }
        }
        at += block;
    }
    Ok(())
}

#[cfg(test)]
fn dir64_relocations(bytes: &[u8], info: &ImageInfo) -> Result<Vec<(usize, u32)>, PrepareError> {
    let Some(d) = layout::data_directory_offset(bytes, dir::BASERELOC) else {
        return Ok(Vec::new());
    };
    let rva = layout::read_u32(bytes, d)
        .ok_or(PrepareError::Patch("no base relocation RVA"))?;
    let size = layout::read_u32(
        bytes,
        d.checked_add(4)
            .ok_or(PrepareError::Patch("base relocation directory offset overflow"))?,
    )
    .ok_or(PrepareError::Patch("no base relocation size"))?;
    if size == 0 {
        return Ok(Vec::new());
    }
    if !rva.is_multiple_of(4) {
        return Err(PrepareError::Patch("base relocation directory RVA is not DWORD-aligned"));
    }
    let range = file_backed_range(info, bytes.len(), rva, size)
        .ok_or(PrepareError::Patch("base relocation directory is not wholly file-backed"))?;
    parse_dir64_relocations(bytes, range, info.size_of_image)
}

/// Read one little-endian word from untrusted image bytes without
/// allowing the end offset to wrap.
fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    Some(u16::from_le_bytes(bytes.get(at..end)?.try_into().ok()?))
}

#[cfg(test)]
mod read_u16_tests {
    use super::read_u16;

    #[test]
    fn reads_words_and_rejects_truncated_or_overflowing_offsets() {
        assert_eq!(read_u16(&[0x34, 0x12], 0), Some(0x1234));
        assert_eq!(read_u16(&[0x34], 0), None);
        assert_eq!(read_u16(&[0; 2], usize::MAX), None);
    }
}

fn write_u16(bytes: &mut [u8], at: usize, v: u16) -> Result<(), PrepareError> {
    write(bytes, at, &v.to_le_bytes())
}
fn write_u32(bytes: &mut [u8], at: usize, v: u32) -> Result<(), PrepareError> {
    write(bytes, at, &v.to_le_bytes())
}
fn write_u64(bytes: &mut [u8], at: usize, v: u64) -> Result<(), PrepareError> {
    write(bytes, at, &v.to_le_bytes())
}
fn write(bytes: &mut [u8], at: usize, v: &[u8]) -> Result<(), PrepareError> {
    bytes
        .get_mut(at..at + v.len())
        .ok_or(PrepareError::Patch("header field outside of file"))?
        .copy_from_slice(v);
    Ok(())
}

#[cfg(test)]
mod relocation_block_tests {
    use super::{PrepareError, parse_dir64_relocations};

    fn block(page: u32, entries: &[u16]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&page.to_le_bytes());
        bytes.extend_from_slice(&(8u32 + (entries.len() as u32) * 2).to_le_bytes());
        for entry in entries {
            bytes.extend_from_slice(&entry.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn parses_valid_dword_padded_dir64_entries() {
        let bytes = block(0x1000, &[0xA020, 0x0000]);
        assert_eq!(
            parse_dir64_relocations(&bytes, 0..bytes.len(), 0x4000).unwrap(),
            [(8, 0x1020)]
        );
    }

    #[test]
    fn rejects_unaligned_table_starts_and_non_dword_block_sizes() {
        let bytes = block(0x1000, &[0xA020]);
        assert!(matches!(
            parse_dir64_relocations(&bytes, 0..bytes.len(), 0x4000),
            Err(PrepareError::Patch("base relocation table is not DWORD-aligned"))
        ));

        let mut unaligned = vec![0];
        unaligned.extend_from_slice(&block(0x1000, &[0xA020, 0]));
        assert!(parse_dir64_relocations(&unaligned, 1..unaligned.len(), 0x4000).is_err());
    }

    #[test]
    fn rejects_bad_page_rvas_truncated_blocks_and_out_of_image_targets() {
        let bad_page = block(0x1001, &[0xA020, 0]);
        assert!(parse_dir64_relocations(&bad_page, 0..bad_page.len(), 0x4000).is_err());

        let mut truncated = block(0x1000, &[0xA020, 0]);
        truncated[4..8].copy_from_slice(&20u32.to_le_bytes());
        assert!(parse_dir64_relocations(&truncated, 0..truncated.len(), 0x4000).is_err());

        let outside = block(0x3000, &[0xAFFC, 0]);
        assert!(parse_dir64_relocations(&outside, 0..outside.len(), 0x4000).is_err());
    }
}

#[cfg(test)]
mod relocation_range_tests {
    use super::{file_backed_range, section_file_range};
    use victory_pe::SectionInfo;

    fn section(virtual_size: u32, file_size: u32) -> SectionInfo {
        SectionInfo {
            name: ".reloc".into(),
            rva: 0x1000,
            virtual_size,
            file_offset: 0x200,
            file_size,
            characteristics: 0,
        }
    }

    #[test]
    fn accepts_only_directories_wholly_inside_raw_backed_section_bytes() {
        let section = section(0x200, 0x300);
        assert_eq!(section_file_range(&section, 0x800, 0x1010, 0x20), Some(0x210..0x230));
        assert_eq!(section_file_range(&section, 0x800, 0x11f0, 0x10), Some(0x3f0..0x400));
        assert_eq!(section_file_range(&section, 0x800, 0x11f0, 0x11), None);
        assert_eq!(section_file_range(&section, 0x800, 0x1200, 1), None);
    }

    #[test]
    fn rejects_directories_that_run_past_the_file_even_when_rvas_fit() {
        let section = section(0x200, 0x300);
        assert_eq!(section_file_range(&section, 0x3ff, 0x11f0, 0x10), None);
    }

    #[test]
    fn zero_virtual_size_uses_the_raw_size_as_the_mapped_span() {
        let section = section(0, 0x300);
        assert_eq!(section_file_range(&section, 0x800, 0x1200, 0x10), Some(0x400..0x410));
    }

    #[test]
    fn file_backed_range_uses_the_first_section_that_contains_the_entire_range() {
        let first = section(0x100, 0x300);
        let second = SectionInfo {
            name: ".reloc2".into(),
            rva: 0x1100,
            virtual_size: 0x100,
            file_offset: 0x600,
            file_size: 0x100,
            characteristics: 0,
        };
        let info = victory_pe::ImageInfo {
            machine: 0,
            characteristics: 0,
            timestamp: 0,
            subsystem: 0,
            dll_characteristics: 0,
            image_base: 0,
            size_of_image: 0,
            entry_rva: 0,
            stack_reserve: 0,
            stack_commit: 0,
            sections: vec![first, second],
            imports: Vec::new(),
            delay_imports: Vec::new(),
            exports: Vec::new(),
            tls: None,
            has_relocations: false,
            has_exception_table: false,
            has_load_config: false,
            codeview: None,
        };
        assert_eq!(file_backed_range(&info, 0x800, 0x1100, 0x20), Some(0x600..0x620));
    }
}

#[cfg(test)]
mod relocation_target_tests {
    use super::relocation_target;

    #[test]
    fn rejects_relocation_rvas_that_overflow() {
        assert_eq!(relocation_target(0x1000, 0xfff), Some(0x1fff));
        assert_eq!(relocation_target(u32::MAX - 0xfff, 0xfff), Some(u32::MAX));
        assert_eq!(relocation_target(u32::MAX - 0xffe, 0xfff), None);
        assert_eq!(relocation_target(u32::MAX, 1), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_own_test_binary() {
        let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let prepared = prepare(&original).unwrap();
        assert!(!prepared.info.is_dll(), "info describes the original");
        assert!(prepared.info.import_count() > 0);

        let patched = ImageInfo::parse(&prepared.bytes).unwrap();
        assert!(patched.is_dll());
        assert_eq!(patched.entry_rva, 0);
        assert!(patched.imports.is_empty());
        assert_eq!(patched.dll_characteristics & dll_flags::FORCE_INTEGRITY, 0);
        if let Some(tls) = &patched.tls {
            assert_eq!(tls.callbacks_va, 0);
            let field = tls.directory_rva + layout::TLS64_ADDRESS_OF_CALLBACKS as u32;
            assert!(
                dir64_relocations(&prepared.bytes, &patched)
                    .unwrap()
                    .iter()
                    .all(|&(_, target)| target != field),
                "the cleared callback pointer must not be relocated"
            );
        }
        // Nothing else moved: same sections, same size.
        assert_eq!(patched.sections.len(), prepared.info.sections.len());
        assert_eq!(prepared.bytes.len(), original.len());
    }

    #[test]
    fn keeps_iat_slots_when_import_size_excludes_the_terminator() {
        let mut original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let info = ImageInfo::parse(&original).unwrap();
        let directory = layout::data_directory_offset(&original, dir::IMPORT).unwrap();
        // This linker layout counts the descriptors for real modules only.
        let descriptor_bytes = u32::try_from(info.imports.len()).unwrap() * IMPORT_DESCRIPTOR_SIZE;
        write_u32(&mut original, directory + 4, descriptor_bytes).unwrap();
        let prepared = prepare(&original).unwrap();
        let empty = layout::read_u32(&prepared.bytes, directory).unwrap();
        assert_eq!(
            empty,
            layout::read_u32(&original, directory).unwrap() + descriptor_bytes
        );
        assert_eq!(
            layout::read_u32(&prepared.bytes, directory + 4),
            Some(IMPORT_DESCRIPTOR_SIZE)
        );
        let at = info.rva_to_file_offset(empty).unwrap() as usize;
        assert_eq!(
            &prepared.bytes[at..at + IMPORT_DESCRIPTOR_SIZE as usize],
            &[0; 20]
        );
        let iat = layout::data_directory_offset(&original, dir::IAT).unwrap();
        assert_eq!(
            &prepared.bytes[iat..iat + layout::DATA_DIRECTORY_SIZE],
            &original[iat..iat + layout::DATA_DIRECTORY_SIZE]
        );
        assert_eq!(prepared.info.import_count(), info.import_count());
        for module in &prepared.info.imports {
            for entry in &module.entries {
                let at = info.rva_to_file_offset(entry.iat_slot_rva).unwrap() as usize;
                assert_eq!(&prepared.bytes[at..at + 8], &original[at..at + 8]);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_assigns_static_tls_to_a_prepared_dll() {
        // Model a title DLL using our own linked image. Loading a DLL leaves
        // its assigned index intact; the executable-specific redirect resets it.
        let mut original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let flags =
            layout::file_header_offset(&original).unwrap() + layout::FILE_HEADER_CHARACTERISTICS;
        let characteristics =
            ImageInfo::parse(&original).unwrap().characteristics | file_flags::DLL;
        write_u16(&mut original, flags, characteristics).unwrap();
        let prepared = prepare(&original).unwrap();
        let info = &prepared.info;
        let tls = info.tls.as_ref().expect("the test binary uses static TLS");
        let directory = info.rva_to_file_offset(tls.directory_rva).unwrap() as usize;
        let index_va = layout::read_u64(&original, directory + 16).unwrap();
        let index_rva = index_va.checked_sub(info.image_base).unwrap();
        assert!(index_rva + 4 <= u64::from(info.size_of_image));

        let folder = tempfile::tempdir().unwrap();
        let image = crate::load(&prepared, folder.path()).unwrap();
        // SAFETY: the mapped test image contains the checked DWORD above.
        let assigned =
            unsafe { ((image.base() + index_rva as usize) as *const u32).read_unaligned() };
        // SAFETY: the prepared DLL has never been attached or given to a caller.
        unsafe { image.unload() };
        assert_ne!(
            assigned, 0,
            "the process executable already owns TLS slot zero"
        );
    }

    #[test]
    fn file_name_is_stable_per_build() {
        let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let a = prepare(&original).unwrap();
        let b = prepare(&original).unwrap();
        assert_eq!(a.file_name(), b.file_name());
    }
}
