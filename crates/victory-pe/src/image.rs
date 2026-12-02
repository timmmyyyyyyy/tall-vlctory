use object::LittleEndian as LE;
use object::Object;
use object::pe::{self, ImageNtHeaders64};
use object::read::pe::{
    ImageNtHeaders, ImageOptionalHeader, Import, ImportTable, ImportThunkList, PeFile64,
};

use crate::layout::{self, dir};
use crate::{MACHINE_AMD64, PeError};

/// Everything we need to know about a PE32+ image, extracted in one pass.
#[derive(Debug, Clone)]
pub struct ImageInfo {
    pub machine: u16,
    /// `IMAGE_FILE_HEADER::Characteristics`.
    pub characteristics: u16,
    pub timestamp: u32,
    pub subsystem: u16,
    /// `IMAGE_OPTIONAL_HEADER64::DllCharacteristics`.
    pub dll_characteristics: u16,
    pub image_base: u64,
    pub size_of_image: u32,
    pub entry_rva: u32,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub sections: Vec<SectionInfo>,
    pub imports: Vec<ImportModule>,
    pub delay_imports: Vec<ImportModule>,
    pub exports: Vec<ExportInfo>,
    pub tls: Option<TlsInfo>,
    pub has_relocations: bool,
    pub has_exception_table: bool,
    pub has_load_config: bool,
    pub codeview: Option<CodeViewInfo>,
}

#[derive(Debug, Clone)]
pub struct SectionInfo {
    pub name: String,
    pub rva: u32,
    pub virtual_size: u32,
    pub file_offset: u32,
    pub file_size: u32,
    pub characteristics: u32,
}

/// One imported DLL and the functions taken from it.
#[derive(Debug, Clone)]
pub struct ImportModule {
    /// DLL name exactly as written in the image (case preserved).
    pub dll: String,
    pub entries: Vec<ImportEntry>,
}

#[derive(Debug, Clone)]
pub struct ImportEntry {
    pub symbol: ImportSymbol,
    /// RVA of the 8-byte IAT slot the loader must fill in.
    pub iat_slot_rva: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ImportSymbol {
    Name { hint: u16, name: String },
    Ordinal(u16),
}

impl std::fmt::Display for ImportSymbol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportSymbol::Name { name, .. } => f.write_str(name),
            ImportSymbol::Ordinal(o) => write!(f, "#{o}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportInfo {
    pub name: Option<String>,
    pub ordinal: u16,
    /// `None` for forwarded exports.
    pub rva: Option<u32>,
    /// `"dll.name"` or `"dll.#ordinal"` for forwarded exports.
    pub forward: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TlsInfo {
    /// RVA of `IMAGE_TLS_DIRECTORY64`.
    pub directory_rva: u32,
    /// RVA of the writable 4-byte slot where Windows stores the TLS index.
    pub index_rva: u32,
    /// VA (at the preferred base) of the callback array, 0 if none.
    pub callbacks_va: u64,
    /// Callback RVAs, in call order.
    pub callback_rvas: Vec<u32>,
}

/// CodeView (RSDS) record: identifies the exact build that produced an image.
#[derive(Debug, Clone)]
pub struct CodeViewInfo {
    pub pdb_path: String,
    pub guid: [u8; 16],
    pub age: u32,
}

impl CodeViewInfo {
    /// The key symbol servers use: GUID (Windows byte order) + age.
    pub fn symbol_key(&self) -> String {
        let g = &self.guid;
        let d1 = u32::from_le_bytes([g[0], g[1], g[2], g[3]]);
        let d2 = u16::from_le_bytes([g[4], g[5]]);
        let d3 = u16::from_le_bytes([g[6], g[7]]);
        let mut s = format!("{d1:08X}{d2:04X}{d3:04X}");
        for b in &g[8..] {
            s.push_str(&format!("{b:02X}"));
        }
        s.push_str(&format!("{:X}", self.age));
        s
    }
}

/// Upper bound on TLS callbacks we are willing to walk (defends against garbage).
const MAX_TLS_CALLBACKS: usize = 1024;

/// Reserve vector capacity before accepting entries derived from an untrusted
/// PE table. A malformed or unusually large image must return an error rather
/// than aborting the process on allocation failure.
fn reserve<T>(values: &mut Vec<T>, additional: usize) -> Result<(), PeError> {
    values.try_reserve(additional).map_err(|_| PeError::OutOfMemory)
}

impl ImageInfo {
    /// Parses a complete PE32+ x86-64 image from its file bytes.
    pub fn parse(data: &[u8]) -> Result<Self, PeError> {
        let kind = object::FileKind::parse(data)?;
        if kind != object::FileKind::Pe64 {
            return Err(PeError::Unsupported(format!(
                "expected PE32+, found {kind:?}"
            )));
        }
        let file = PeFile64::parse(data)?;
        let nt = file.nt_headers();
        let fh = nt.file_header();
        let opt = nt.optional_header();

        let machine = fh.machine.get(LE).0;
        if machine != MACHINE_AMD64 {
            return Err(PeError::Unsupported(format!(
                "machine 0x{machine:04x} is not AMD64"
            )));
        }

        let section_table = file.section_table();
        let mut sections = Vec::new();
        reserve(&mut sections, section_table.len())?;
        for s in section_table.iter() {
            sections.push(SectionInfo {
                name: String::from_utf8_lossy(s.raw_name()).into_owned(),
                rva: s.virtual_address.get(LE),
                virtual_size: s.virtual_size.get(LE),
                file_offset: s.pointer_to_raw_data.get(LE),
                file_size: s.size_of_raw_data.get(LE),
                characteristics: s.characteristics.get(LE).0,
            });
        }

        // Validate both the mapped image ranges and their raw file backing
        // before any loader code forms pointers from section RVAs.
        for section in &sections {
            let image_span = section.virtual_size.max(section.file_size);
            if image_span != 0
                && section
                    .rva
                    .checked_add(image_span)
                    .is_none_or(|end| end > opt.size_of_image())
            {
                return Err(PeError::Malformed(format!(
                    "section '{}' extends beyond SizeOfImage",
                    section.name
                )));
            }
            if section.file_size == 0 {
                continue;
            }

            let start = u64::from(section.file_offset);
            let size = u64::from(section.file_size);

            let Some(end) = start.checked_add(size) else {
                return Err(PeError::Malformed(format!(
                    "section '{}' has invalid raw-data bounds",
                    section.name
                )));
            };

            if end > data.len() as u64 {
                return Err(PeError::Malformed(format!(
                    "section '{}' extends beyond file bounds",
                    section.name
                )));
            }
        }

        let dir_present = |index: usize| {
            file.data_directory(index)
                .is_some_and(|d| d.virtual_address.get(LE) != 0 && d.size.get(LE) != 0)
        };

        let entry_rva = opt.address_of_entry_point();
        if entry_rva != 0 {
            if entry_rva >= opt.size_of_image() {
                return Err(PeError::Malformed(format!(
                    "entry point RVA {entry_rva:#x} is outside the image"
                )));
            }
            const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
            let executable = sections.iter().any(|section| {
                let span = if section.virtual_size == 0 {
                    section.file_size
                } else {
                    section.virtual_size
                };
                section.characteristics & SCN_MEM_EXECUTE != 0
                    && entry_rva
                        .checked_sub(section.rva)
                        .is_some_and(|offset| offset < span)
            });
            if !executable {
                return Err(PeError::Malformed(format!(
                    "entry point RVA {entry_rva:#x} is not in an executable section"
                )));
            }
        }

        let imports = match file.import_table()? {
            Some(table) => parse_imports(&table, opt.size_of_image(), &sections)?,
            None => Vec::new(),
        };
        let delay_imports = parse_delay_imports(&file, opt.size_of_image(), &sections)?;
        let exports = parse_exports(&file, opt.image_base(), opt.size_of_image())?;
        let tls = parse_tls(&file, data, opt.image_base(), opt.size_of_image(), &sections)?;
        let codeview = file
            .pdb_info()?
            .map(|cv| -> Result<CodeViewInfo, PeError> {
                Ok(CodeViewInfo {
                    pdb_path: utf8(cv.path())?,
                    guid: cv.guid(),
                    age: cv.age(),
                })
            })
            .transpose()?;

        Ok(ImageInfo {
            machine,
            characteristics: fh.characteristics.get(LE).0,
            timestamp: fh.time_date_stamp.get(LE),
            subsystem: opt.subsystem().0,
            dll_characteristics: opt.dll_characteristics().0,
            image_base: opt.image_base(),
            size_of_image: opt.size_of_image(),
            entry_rva,
            stack_reserve: opt.size_of_stack_reserve(),
            stack_commit: opt.size_of_stack_commit(),
            sections,
            imports,
            delay_imports,
            exports,
            tls,
            has_relocations: dir_present(dir::BASERELOC)
                && !has_flag(
                    fh.characteristics.get(LE).0,
                    layout::file_flags::RELOCS_STRIPPED,
                ),
            has_exception_table: dir_present(dir::EXCEPTION),
            has_load_config: dir_present(dir::LOAD_CONFIG),
            codeview,
        })
    }

    pub fn is_dll(&self) -> bool {
        has_flag(self.characteristics, layout::file_flags::DLL)
    }

    /// Maps an RVA to an offset in the file, if it is backed by file data.
    pub fn rva_to_file_offset(&self, rva: u32) -> Option<u32> {
        self.sections.iter().find_map(|s| {
            let delta = rva.checked_sub(s.rva)?;
            // Raw data may be padded past the virtual size; that padding is
            // not part of the section in memory.
            let backed = match s.virtual_size {
                0 => s.file_size,
                vs => vs.min(s.file_size),
            };
            // Header values are untrusted: an offset near 4 GiB overflows.
            (delta < backed).then(|| s.file_offset.checked_add(delta))?
        })
    }

    pub fn import_count(&self) -> usize {
        self.imports.iter().map(|m| m.entries.len()).sum()
    }

    pub fn subsystem_name(&self) -> &'static str {
        use layout::subsystem::*;
        match self.subsystem {
            WINDOWS_GUI => "windows-gui",
            WINDOWS_CUI => "windows-cui",
            XBOX => "xbox",
            XBOX_CODE_CATALOG => "xbox-code-catalog",
            _ => "other",
        }
    }
}

fn has_flag(value: u16, flag: u16) -> bool {
    value & flag != 0
}

pub(crate) fn utf8(bytes: &[u8]) -> Result<String, PeError> {
    // Match String::from_utf8_lossy, but make each growth fallible so a PE
    // containing large names cannot abort the host on allocation failure.
    let mut output = String::new();
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                output.try_reserve(valid.len()).map_err(|_| PeError::OutOfMemory)?;
                output.push_str(valid);
                break;
            }
            Err(error) => {
                let valid_len = error.valid_up_to();
                let valid = std::str::from_utf8(&remaining[..valid_len])
                    .expect("UTF-8 validator returned a valid prefix");
                output.try_reserve(valid.len()).map_err(|_| PeError::OutOfMemory)?;
                output.push_str(valid);
                output.try_reserve('\u{FFFD}'.len_utf8()).map_err(|_| PeError::OutOfMemory)?;
                output.push('\u{FFFD}');
                let invalid_len = error
                    .error_len()
                    .unwrap_or(remaining.len() - valid_len);
                remaining = &remaining[valid_len + invalid_len..];
            }
        }
    }
    Ok(output)
}

fn convert_import(import: Import<'_>) -> Result<ImportSymbol, PeError> {
    Ok(match import {
        Import::Ordinal(o) => ImportSymbol::Ordinal(o),
        Import::Name(hint, name) => ImportSymbol::Name {
            hint,
            name: utf8(name)?,
        },
    })
}

fn forwarder(library: &[u8], symbol: String) -> Result<String, PeError> {
    let library = utf8(library)?;
    let mut result = String::new();
    let capacity = library
        .len()
        .checked_add(1)
        .and_then(|len| len.checked_add(symbol.len()))
        .ok_or(PeError::OutOfMemory)?;
    result.try_reserve_exact(capacity).map_err(|_| PeError::OutOfMemory)?;
    result.push_str(&library);
    result.push('.');
    result.push_str(&symbol);
    Ok(result)
}

fn parse_imports(
    table: &ImportTable<'_>,
    size_of_image: u32,
    sections: &[SectionInfo],
) -> Result<Vec<ImportModule>, PeError> {
    let mut modules = Vec::new();
    let mut descriptors = table.descriptors()?;
    while let Some(desc) = descriptors.next()? {
        let iat_rva = desc.first_thunk.get(LE);
        // Prefer the unbound name table; fall back to the IAT for old linkers.
        let int_rva = match desc.original_first_thunk.get(LE) {
            0 => iat_rva,
            rva => rva,
        };
        let module = ImportModule {
            dll: utf8(table.name(desc.name.get(LE))?)?,
            entries: entries(
                table.thunks(int_rva)?,
                iat_rva,
                size_of_image,
                sections,
                |t| table.import::<ImageNtHeaders64>(t),
            )?,
        };
        reserve(&mut modules, 1)?;
        modules.push(module);
    }
    Ok(modules)
}

fn parse_delay_imports(
    file: &PeFile64<'_>,
    size_of_image: u32,
    sections: &[SectionInfo],
) -> Result<Vec<ImportModule>, PeError> {
    let Some(table) = file.delay_load_import_table()? else {
        return Ok(Vec::new());
    };
    let mut modules = Vec::new();
    let mut descriptors = table.descriptors()?;
    while let Some(desc) = descriptors.next()? {
        let module = ImportModule {
            dll: utf8(table.name(desc.dll_name_rva.get(LE))?)?,
            entries: entries(
                table.thunks(desc.import_name_table_rva.get(LE))?,
                desc.import_address_table_rva.get(LE),
                size_of_image,
                sections,
                |t| table.import::<ImageNtHeaders64>(t),
            )?,
        };
        reserve(&mut modules, 1)?;
        modules.push(module);
    }
    Ok(modules)
}

/// Checks that one 8-byte IAT slot is aligned and wholly backed by a
/// mapped section. The loader later writes a `u64` through this address;
/// checking only SizeOfImage would also accept DOS/NT headers and gaps.
fn checked_iat_slot_rva(
    iat_rva: u32,
    index: usize,
    size_of_image: u32,
    sections: &[SectionInfo],
) -> Option<u32> {
    if iat_rva == 0 || !iat_rva.is_multiple_of(8) {
        return None;
    }
    let offset = u32::try_from(index).ok()?.checked_mul(8)?;
    let rva = iat_rva.checked_add(offset)?;
    if !image_range_fits(rva, 8, size_of_image) {
        return None;
    }
    sections.iter().any(|section| {
        let span = section.virtual_size.max(section.file_size);
        rva.checked_sub(section.rva)
            .and_then(|within| within.checked_add(8))
            .is_some_and(|end| end <= span)
    }).then_some(rva)
}

/// Pairs each name-table entry with its IAT slot. The IAT RVA is not checked
/// by `object`, so every slot is checked to be an aligned, mapped 8-byte range.
fn entries<'data>(
    mut thunks: ImportThunkList<'data>,
    iat_rva: u32,
    size_of_image: u32,
    sections: &[SectionInfo],
    import: impl Fn(pe::ImageThunkData64) -> object::read::Result<Import<'data>>,
) -> Result<Vec<ImportEntry>, PeError> {
    let mut entries = Vec::new();
    while let Some(thunk) = thunks.next::<ImageNtHeaders64>()? {
        let iat_slot_rva = checked_iat_slot_rva(
            iat_rva,
            entries.len(),
            size_of_image,
            sections,
        )
        .ok_or_else(|| {
            PeError::Malformed(format!(
                "IAT at {iat_rva:#x} has an unaligned or unmapped slot"
            ))
        })?;
        let symbol = convert_import(import(thunk)?)?;
        reserve(&mut entries, 1)?;
        entries.push(ImportEntry { symbol, iat_slot_rva });
    }
    Ok(entries)
}

fn export_address_to_rva(
    address: u64,
    image_base: u64,
    size_of_image: u32,
) -> Result<u32, PeError> {
    address
        .checked_sub(image_base)
        .and_then(|rva| u32::try_from(rva).ok())
        .filter(|&rva| rva < size_of_image)
        .ok_or_else(|| {
            PeError::Malformed(format!(
                "export target {address:#x} is outside the image"
            ))
        })
}

fn parse_exports(
    file: &PeFile64<'_>,
    image_base: u64,
    size_of_image: u32,
) -> Result<Vec<ExportInfo>, PeError> {
    use object::read::{ExportFlags, ExportTarget as ReadTarget, NameOrOrdinal};

    // The PE-specific table keeps one name per address-table slot, so two
    // names sharing an ordinal lose all but the last one. The generic
    // iterator yields every name, then the ordinal-only entries.
    let mut exports = Vec::new();
    for entry in file
        .exports()
        .map_err(|e| PeError::Malformed(format!("export table: {e}")))?
    {
        let e = entry.map_err(|e| PeError::Malformed(format!("export: {e}")))?;
        let ordinal = match e.flags() {
            ExportFlags::Pe { ordinal } => ordinal.0,
            _ => 0,
        };
        let name = match e.name() {
            NameOrOrdinal::Name(name) => Some(utf8(name)?),
            NameOrOrdinal::Ordinal(_) => None,
        };
        let (rva, forward) = match e.target() {
            // The generic iterator adds the image base to an address.
            ReadTarget::Address { address } => {
                let rva = export_address_to_rva(address, image_base, size_of_image)?;
                (Some(rva), None)
            }
            ReadTarget::Reexport { library, name } => {
                let symbol = match name {
                    NameOrOrdinal::Name(name) => utf8(name)?,
                    NameOrOrdinal::Ordinal(ordinal) => format!("#{ordinal}"),
                };
                (None, Some(forwarder(library, symbol)?))
            }
            _ => (None, None),
        };
        reserve(&mut exports, 1)?;
        exports.push(ExportInfo { name, ordinal, rva, forward });
    }
    Ok(exports)
}

fn image_range_fits(rva: u32, len: u32, size_of_image: u32) -> bool {
    rva.checked_add(len).is_some_and(|end| end <= size_of_image)
}

fn tls_directory_fits(rva: u32, directory_size: u32, size_of_image: u32) -> bool {
    directory_size >= 40 && image_range_fits(rva, 40, size_of_image)
}

fn parse_tls(
    file: &PeFile64<'_>,
    data: &[u8],
    image_base: u64,
    size_of_image: u32,
    section_infos: &[SectionInfo],
) -> Result<Option<TlsInfo>, PeError> {
    let Some(dd) = file.data_directory(pe::IMAGE_DIRECTORY_ENTRY_TLS) else {
        return Ok(None);
    };
    let directory_rva = dd.virtual_address.get(LE);
    if directory_rva == 0 {
        return Ok(None);
    }
    // IMAGE_TLS_DIRECTORY64 is 40 bytes. Keep every field, including the
    // callback pointer and index, inside SizeOfImage before the loader patches it.
    if !tls_directory_fits(directory_rva, dd.size.get(LE), size_of_image) {
        return Err(PeError::Malformed(
            "TLS directory is truncated or extends beyond the image".into(),
        ));
    }
    let section_table = file.section_table();
    let tls = section_table
        .pe_data_at(data, directory_rva)
        .ok_or_else(|| PeError::Malformed("TLS directory outside of sections".into()))?;
    let raw_start_va = layout::read_u64(tls, 0)
        .ok_or_else(|| PeError::Malformed("truncated TLS directory".into()))?;
    let raw_end_va = layout::read_u64(tls, 8)
        .ok_or_else(|| PeError::Malformed("truncated TLS directory".into()))?;
    let index_va = layout::read_u64(tls, 16)
        .ok_or_else(|| PeError::Malformed("truncated TLS directory".into()))?;
    let callbacks_va = layout::read_u64(tls, layout::TLS64_ADDRESS_OF_CALLBACKS)
        .ok_or_else(|| PeError::Malformed("truncated TLS directory".into()))?;

    validate_tls_template(raw_start_va, raw_end_va, image_base, size_of_image, section_infos)?;
    let index_rva = va_to_rva(index_va, image_base, size_of_image)?;
    if !image_range_fits(index_rva, 4, size_of_image)
        || !is_writable_range(index_rva, 4, section_infos)
    {
        return Err(PeError::Malformed(
            "TLS index slot is not inside a writable image section".into(),
        ));
    }

    let mut callback_rvas = Vec::new();
    if callbacks_va != 0 {
        let array_rva = va_to_rva(callbacks_va, image_base, size_of_image)?;
        if !image_range_fits(array_rva, 8, size_of_image) {
            return Err(PeError::Malformed("TLS callback array starts outside the image".into()));
        }
        let array = section_table
            .pe_data_at(data, array_rva)
            .ok_or_else(|| PeError::Malformed("TLS callback array outside of sections".into()))?;
        callback_rvas = parse_tls_callbacks(
            array,
            array_rva,
            image_base,
            size_of_image,
            section_infos,
        )?;
    }
    Ok(Some(TlsInfo {
        directory_rva,
        index_rva,
        callbacks_va,
        callback_rvas,
    }))
}

/// Validate the TLS template VAs before Windows uses them to initialise
/// each thread. The end is exclusive; an empty template may use two null VAs.
fn validate_tls_template(
    start_va: u64,
    end_va: u64,
    image_base: u64,
    size_of_image: u32,
    sections: &[SectionInfo],
) -> Result<(), PeError> {
    if start_va == 0 && end_va == 0 {
        return Ok(());
    }
    let start = va_to_rva(start_va, image_base, size_of_image)?;
    let end = end_va
        .checked_sub(image_base)
        .and_then(|rva| u32::try_from(rva).ok())
        .filter(|&rva| rva <= size_of_image)
        .ok_or_else(|| PeError::Malformed("TLS template end is outside the image".into()))?;
    if end < start
        || (end > start && !sections.iter().any(|section| section_contains_range(start, end - start, section)))
    {
        return Err(PeError::Malformed(
            "TLS template range is not contained in one mapped image section".into(),
        ));
    }
    Ok(())
}

/// Whether an RVA range is wholly contained in a section's mapped span.
fn section_contains_range(rva: u32, len: u32, section: &SectionInfo) -> bool {
    let span = section.virtual_size.max(section.file_size);
    rva.checked_sub(section.rva)
        .and_then(|offset| offset.checked_add(len))
        .is_some_and(|end| end <= span)
}

/// Whether the TLS index slot is covered by a writable mapped section.
fn is_writable_range(rva: u32, len: u32, sections: &[SectionInfo]) -> bool {
    const SCN_MEM_WRITE: u32 = 0x8000_0000;
    sections.iter().any(|section| {
        section.characteristics & SCN_MEM_WRITE != 0
            && section_contains_range(rva, len, section)
    })
}

fn parse_tls_callbacks(
    array: &[u8],
    array_rva: u32,
    image_base: u64,
    size_of_image: u32,
    sections: &[SectionInfo],
) -> Result<Vec<u32>, PeError> {
    let mut callbacks = Vec::new();
    for (index, slot) in array
        .as_chunks::<8>()
        .0
        .iter()
        .take(MAX_TLS_CALLBACKS + 1)
        .enumerate()
    {
        let offset = u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(8))
            .ok_or_else(|| PeError::Malformed("TLS callback array offset overflow".into()))?;
        let slot_rva = array_rva
            .checked_add(offset)
            .filter(|&rva| image_range_fits(rva, 8, size_of_image))
            .ok_or_else(|| PeError::Malformed("TLS callback array extends beyond the image".into()))?;
        let _ = slot_rva;
        let va = u64::from_le_bytes(*slot);
        if va == 0 {
            return Ok(callbacks);
        }
        if callbacks.len() == MAX_TLS_CALLBACKS {
            return Err(PeError::Malformed(format!(
                "TLS callback array exceeds the limit of {MAX_TLS_CALLBACKS}"
            )));
        }
        let callback_rva = va_to_rva(va, image_base, size_of_image)?;
        if !is_executable_rva(callback_rva, sections) {
            return Err(PeError::Malformed(format!(
                "TLS callback RVA {callback_rva:#x} is not in an executable section"
            )));
        }
        reserve(&mut callbacks, 1)?;
        callbacks.push(callback_rva);
    }
    Err(PeError::Malformed(
        "TLS callback array is not terminated within the supported limit".into(),
    ))
}

fn is_executable_rva(rva: u32, sections: &[SectionInfo]) -> bool {
    const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
    sections.iter().any(|section| {
        let span = if section.virtual_size == 0 {
            section.file_size
        } else {
            section.virtual_size
        };
        section.characteristics & SCN_MEM_EXECUTE != 0
            && rva
                .checked_sub(section.rva)
                .is_some_and(|offset| offset < span)
    })
}

fn va_to_rva(va: u64, image_base: u64, size_of_image: u32) -> Result<u32, PeError> {
    va.checked_sub(image_base)
        .and_then(|rva| u32::try_from(rva).ok())
        .filter(|&rva| rva < size_of_image)
        .ok_or_else(|| PeError::Malformed(format!("VA 0x{va:x} is outside the image")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_conversion_preserves_lossy_replacement_without_infallible_growth() {
        assert_eq!(utf8(b"ascii").unwrap(), "ascii");
        assert_eq!(utf8("héllo".as_bytes()).unwrap(), "héllo");
        assert_eq!(utf8(&[b'a', 0xff, b'b']).unwrap(), "a\u{FFFD}b");
        assert_eq!(utf8(&[0xf0, 0x9f]).unwrap(), "\u{FFFD}");
    }

    #[test]
    fn vector_reservations_fail_gracefully_for_unrepresentable_capacity() {
        let mut values = Vec::<u8>::new();
        assert!(matches!(reserve(&mut values, usize::MAX), Err(PeError::OutOfMemory)));
        assert!(values.is_empty());
    }

    /// The test binary itself is a real MSVC-linked PE32+ image.
    fn own_image() -> Vec<u8> {
        std::fs::read(std::env::current_exe().unwrap()).unwrap()
    }

    #[test]
    fn export_address_must_be_inside_the_image_and_above_its_base() {
        assert_eq!(
            export_address_to_rva(0x1_8000_1200, 0x1_8000_0000, 0x2000).unwrap(),
            0x1200
        );
        assert!(export_address_to_rva(0x17ff_ffff_ffff, 0x1_8000_0000, 0x2000).is_err());
        assert!(export_address_to_rva(0x1_8000_2000, 0x1_8000_0000, 0x2000).is_err());
        assert!(export_address_to_rva(0x2_8000_0000, 0x1_8000_0000, 0x2000).is_err());
    }

    #[test]
    fn tls_template_and_index_ranges_must_be_mapped_and_writable() {
        let base = 0x1_8000_0000;
        let sections = [
            SectionInfo {
                name: ".tls".into(),
                rva: 0x1000,
                virtual_size: 0x200,
                file_offset: 0,
                file_size: 0x100,
                characteristics: 0xC000_0000,
            },
            SectionInfo {
                name: ".rdata".into(),
                rva: 0x2000,
                virtual_size: 0x200,
                file_offset: 0x100,
                file_size: 0x100,
                characteristics: 0x4000_0000,
            },
        ];
        assert!(validate_tls_template(base + 0x1000, base + 0x1080, base, 0x3000, &sections).is_ok());
        assert!(validate_tls_template(0, 0, base, 0x3000, &sections).is_ok());
        assert!(validate_tls_template(base + 0x1080, base + 0x1000, base, 0x3000, &sections).is_err());
        assert!(validate_tls_template(base + 0x1ff0, base + 0x2010, base, 0x3000, &sections).is_err());
        assert!(validate_tls_template(base + 0x1000, base + 0x1080, base, 0x3000, &sections).is_ok());
        assert!(is_writable_range(0x1010, 4, &sections));
        assert!(!is_writable_range(0x2010, 4, &sections));
        assert!(!is_writable_range(0x11ff, 4, &sections));
    }

    #[test]
    fn tls_va_must_resolve_inside_the_image() {
        assert_eq!(va_to_rva(0x1_8000_1200, 0x1_8000_0000, 0x2000).unwrap(), 0x1200);
        assert!(va_to_rva(0x17ff_ffff_ffff, 0x1_8000_0000, 0x2000).is_err());
        assert!(va_to_rva(0x1_8000_2000, 0x1_8000_0000, 0x2000).is_err());
        assert!(va_to_rva(0x2_8000_0000, 0x1_8000_0000, 0x2000).is_err());
    }

    #[test]
    fn tls_callback_array_requires_a_terminator_and_preserves_all_entries() {
        let base: u64 = 0x1_8000_0000;
        let executable_sections = [SectionInfo {
            name: ".text".into(),
            rva: 0x1000,
            virtual_size: 0x1000,
            file_offset: 0,
            file_size: 0,
            characteristics: 0x2000_0000,
        }];
        let mut array = Vec::new();
        array.extend_from_slice(&(base + 0x1000).to_le_bytes());
        array.extend_from_slice(&(base + 0x1200).to_le_bytes());
        array.extend_from_slice(&0u64.to_le_bytes());
        assert_eq!(
            parse_tls_callbacks(&array, 0x1000, base, 0x2000, &executable_sections).unwrap(),
            [0x1000, 0x1200]
        );

        let unterminated = array[..16].to_vec();
        assert!(parse_tls_callbacks(&unterminated, 0x1000, base, 0x2000, &executable_sections).is_err());

        let mut too_many = vec![0u8; (MAX_TLS_CALLBACKS + 1) * 8];
        for slot in too_many.chunks_exact_mut(8) {
            slot.copy_from_slice(&(base + 0x1000).to_le_bytes());
        }
        let image_size = u32::try_from(0x1000 + too_many.len()).unwrap();
        assert!(parse_tls_callbacks(&too_many, 0x1000, base, image_size, &executable_sections).is_err());
    }

    #[test]
    fn tls_callbacks_must_point_into_executable_sections() {
        let sections = [SectionInfo {
            name: ".data".into(),
            rva: 0x1000,
            virtual_size: 0x1000,
            file_offset: 0,
            file_size: 0,
            characteristics: 0x4000_0000,
        }];
        assert!(!is_executable_rva(0x1100, &sections));
        assert!(is_executable_rva(
            0x1100,
            &[SectionInfo {
                characteristics: 0x2000_0000,
                ..sections[0].clone()
            }]
        ));
    }

    #[test]
    fn tls_directory_and_callback_array_ranges_must_fit_the_image() {
        assert!(image_range_fits(0x1000, 40, 0x2000));
        assert!(!image_range_fits(0x1ff0, 40, 0x2000));
        assert!(tls_directory_fits(0x1000, 40, 0x2000));
        assert!(!tls_directory_fits(0x1000, 32, 0x2000));
        assert!(!tls_directory_fits(0x1ff0, 40, 0x2000));
        assert!(!image_range_fits(u32::MAX - 3, 8, u32::MAX));
        let bytes = 0u64.to_le_bytes();
        assert!(parse_tls_callbacks(&bytes, 0x1ff9, 0x1_8000_0000, 0x2000, &[]).is_err());
    }

    #[test]
    fn parses_own_test_binary() {
        let info = ImageInfo::parse(&own_image()).unwrap();
        assert_eq!(info.machine, MACHINE_AMD64);
        assert!(!info.is_dll());
        assert!(info.entry_rva != 0);
        assert!(info.has_exception_table, "x64 images always carry .pdata");
        assert!(info.sections.iter().any(|s| s.name.starts_with(".text")));
        let kernel32 = info
            .imports
            .iter()
            .find(|m| m.dll.eq_ignore_ascii_case("kernel32.dll"))
            .expect("Rust std imports kernel32");
        assert!(kernel32.entries.iter().all(|e| e.iat_slot_rva != 0));
        // Rust std uses static TLS, so a TLS directory must be present (its
        // callback array may legitimately be empty).
        assert!(info.tls.is_some());
    }

    #[test]
    fn rva_to_file_offset_maps_entry_point() {
        let data = own_image();
        let info = ImageInfo::parse(&data).unwrap();
        let off = info.rva_to_file_offset(info.entry_rva).unwrap() as usize;
        assert!(off < data.len());
    }

    #[test]
    fn rva_to_file_offset_rejects_offsets_past_4_gib() {
        let mut info = ImageInfo::parse(&own_image()).unwrap();
        let rva = info.sections[0].rva + 0x20;
        assert!(info.rva_to_file_offset(rva).is_some());
        // Used to overflow (a panic in debug builds, a wrong offset in
        // release ones).
        info.sections[0].file_offset = u32::MAX - 0x10;
        assert_eq!(info.rva_to_file_offset(rva), None);
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        assert!(ImageInfo::parse(b"").is_err());
        assert!(ImageInfo::parse(b"MZ not really").is_err());
        let mut truncated = own_image();
        truncated.truncate(0x200);
        assert!(ImageInfo::parse(&truncated).is_err());
    }

    #[test]
    fn iat_slots_must_be_aligned_and_backed_by_a_mapped_section() {
        let sections = [
            SectionInfo {
                name: ".text".into(),
                rva: 0x1000,
                virtual_size: 0x200,
                file_offset: 0x200,
                file_size: 0x800,
                characteristics: 0x6000_0020,
            },
        ];
        assert_eq!(checked_iat_slot_rva(0x1010, 0, 0x3000, &sections), Some(0x1010));
        assert_eq!(checked_iat_slot_rva(0x1010, 1, 0x3000, &sections), Some(0x1018));
        assert_eq!(checked_iat_slot_rva(0, 0, 0x3000, &sections), None);
        assert_eq!(checked_iat_slot_rva(0x1011, 0, 0x3000, &sections), None);
        assert_eq!(checked_iat_slot_rva(0x0800, 0, 0x3000, &sections), None);
        assert_eq!(checked_iat_slot_rva(0x1ff8, 0, 0x3000, &sections), None);
        assert_eq!(checked_iat_slot_rva(0x1010, usize::MAX, 0x3000, &sections), None);
    }

    #[test]
    fn rejects_iat_outside_image_headers_and_unaligned_ranges() {
        let original = own_image();
        let dd = layout::data_directory_offset(&original, dir::IMPORT).unwrap();
        let import_rva = layout::read_u32(&original, dd).unwrap();
        let desc = ImageInfo::parse(&original)
            .unwrap()
            .rva_to_file_offset(import_rva)
            .unwrap() as usize;
        let first_thunk = layout::read_u32(&original, desc + 16).unwrap();

        // The IAT cannot be placed in the DOS/NT headers, outside the image,
        // or at a byte address where write_volatile::<u64> would be unaligned.
        for invalid in [0, 0x800, 0xFFFF_FFF8, first_thunk + 1] {
            let mut data = original.clone();
            data[desc + 16..desc + 20].copy_from_slice(&invalid.to_le_bytes());
            assert!(
                matches!(ImageInfo::parse(&data), Err(PeError::Malformed(_))),
                "IAT RVA {invalid:#x} was accepted"
            );
        }
    }
    /// A minimal PE32+ image: one section at RVA 0x1000 holding `body`, with
    /// the export directory (RVA 0x1000, 0x80 bytes) pointing at it.
    fn synthetic_image(body: &[u8]) -> Vec<u8> {
        let mut d = vec![0u8; 0x200];
        d[0..2].copy_from_slice(b"MZ");
        d[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        d[0x40..0x44].copy_from_slice(b"PE\0\0");
        d[0x44..0x46].copy_from_slice(&MACHINE_AMD64.to_le_bytes());
        d[0x46..0x48].copy_from_slice(&1u16.to_le_bytes()); // sections
        d[0x54..0x56].copy_from_slice(&240u16.to_le_bytes()); // optional header size
        d[0x56..0x58].copy_from_slice(&0x2022u16.to_le_bytes()); // DLL, large address aware
        let opt = 0x58;
        d[opt..opt + 2].copy_from_slice(&0x20Bu16.to_le_bytes());
        d[opt + 24..opt + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
        d[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        d[opt + 36..opt + 40].copy_from_slice(&0x200u32.to_le_bytes());
        d[opt + 56..opt + 60].copy_from_slice(&0x2000u32.to_le_bytes());
        d[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes());
        d[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        d[opt + 112..opt + 116].copy_from_slice(&0x1000u32.to_le_bytes());
        d[opt + 116..opt + 120].copy_from_slice(&0x80u32.to_le_bytes());
        let sec = opt + 240;
        d[sec..sec + 6].copy_from_slice(b".edata");
        d[sec + 8..sec + 12].copy_from_slice(&0x200u32.to_le_bytes()); // virtual size
        d[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        d[sec + 16..sec + 20].copy_from_slice(&0x200u32.to_le_bytes()); // raw size
        d[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes()); // raw offset
        d.extend_from_slice(body);
        d.resize(0x400, 0);
        d
    }

    #[test]
    fn rejects_sections_whose_virtual_ranges_escape_the_image() {
        let mut data = synthetic_image(&vec![0u8; 0x200]);
        let opt = 0x58;
        data[opt + layout::OPT_DATA_DIRECTORY..opt + layout::OPT_DATA_DIRECTORY + 8]
            .fill(0);
        let section = opt + 240;
        data[section + 12..section + 16].copy_from_slice(&0x1fffu32.to_le_bytes());
        assert!(matches!(
            ImageInfo::parse(&data),
            Err(PeError::Malformed(_))
        ));
    }

    #[test]
    fn rejects_entry_points_in_non_executable_sections() {
        let mut data = synthetic_image(&vec![0u8; 0x200]);
        let opt = 0x58;
        data[opt + layout::OPT_ADDRESS_OF_ENTRY_POINT
            ..opt + layout::OPT_ADDRESS_OF_ENTRY_POINT + 4]
            .copy_from_slice(&0x1000u32.to_le_bytes());
        assert!(matches!(
            ImageInfo::parse(&data),
            Err(PeError::Malformed(_))
        ));
    }

    #[test]
    fn rejects_entry_points_outside_the_image() {
        let mut data = synthetic_image(&vec![0u8; 0x200]);
        let opt = 0x58;
        data[opt + layout::OPT_ADDRESS_OF_ENTRY_POINT
            ..opt + layout::OPT_ADDRESS_OF_ENTRY_POINT + 4]
            .copy_from_slice(&0x2000u32.to_le_bytes());
        assert!(matches!(
            ImageInfo::parse(&data),
            Err(PeError::Malformed(_))
        ));
    }

    #[test]
    fn rejects_section_extending_beyond_file() {
        // Create a synthetic PE image.
        let mut data = synthetic_image(&vec![0u8; 0x200]);

        // Remove the export directory to isolate section validation.
        let opt = 0x58;
        data[opt + 112..opt + 120].fill(0);

        // Verify the baseline PE is accepted.
        assert!(
            ImageInfo::parse(&data).is_ok(),
            "baseline synthetic image must be valid"
        );

        // The section header starts after the 240-byte optional header.
        let sec = opt + 240;

        // Declare 4096 bytes of raw section data.
        // The actual file contains only 1024 bytes.
        data[sec + 16..sec + 20].copy_from_slice(&0x1000u32.to_le_bytes());

        // Investigate whether the parser rejects this malformed image.
        assert!(
            ImageInfo::parse(&data).is_err(),
            "section extends beyond physical file bounds"
        );
    }

    #[test]
    fn accepts_section_ending_at_file_boundary() {
        let mut data = synthetic_image(&vec![0u8; 0x200]);

        // Disable the export directory to isolate section validation.
        let opt = 0x58;
        data[opt + 112..opt + 120].fill(0);

        // Raw section: offset 0x200 + size 0x200 = file length 0x400.
        let info = ImageInfo::parse(&data);

        assert!(
            info.is_ok(),
            "section ending exactly at EOF should be accepted"
        );
    }

    #[test]
    fn accepts_section_with_zero_raw_size() {
        let mut data = synthetic_image(&vec![0u8; 0x200]);

        // Disable the export directory.
        let opt = 0x58;
        data[opt + 112..opt + 120].fill(0);

        // Section header begins after the optional header.
        let sec = opt + 240;

        // A section may occupy virtual memory without having raw data.
        data[sec + 16..sec + 20].copy_from_slice(&0u32.to_le_bytes());

        let info = ImageInfo::parse(&data);

        assert!(
            info.is_ok(),
            "section with zero raw size should be accepted"
        );
    }

    #[test]
    fn unused_export_slots_are_not_exports() {
        // Ordinal base 1; three address slots: "alpha", an unused hole (0),
        // and "gamma". The Windows loader treats address 0 as "not exported".
        let mut body = vec![0u8; 0x100];
        let put32 =
            |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put32(&mut body, 12, 0x1040); // name of the DLL
        put32(&mut body, 16, 1); // ordinal base
        put32(&mut body, 20, 3); // number of functions
        put32(&mut body, 24, 2); // number of names
        put32(&mut body, 28, 0x1028); // address table
        put32(&mut body, 32, 0x1034); // name pointer table
        put32(&mut body, 36, 0x103C); // name ordinal table
        put32(&mut body, 0x28, 0x1200);
        put32(&mut body, 0x2C, 0);
        put32(&mut body, 0x30, 0x1204);
        put32(&mut body, 0x34, 0x1044);
        put32(&mut body, 0x38, 0x104A);
        body[0x3C..0x3E].copy_from_slice(&0u16.to_le_bytes());
        body[0x3E..0x40].copy_from_slice(&2u16.to_le_bytes());
        body[0x40..0x44].copy_from_slice(b"t.dl");
        body[0x44..0x4A].copy_from_slice(b"alpha\0");
        body[0x4A..0x50].copy_from_slice(b"gamma\0");

        let info = ImageInfo::parse(&synthetic_image(&body)).unwrap();
        let exports: Vec<_> = info
            .exports
            .iter()
            .map(|e| (e.name.as_deref(), e.ordinal, e.rva))
            .collect();
        assert_eq!(
            exports,
            [
                (Some("alpha"), 1, Some(0x1200)),
                (Some("gamma"), 3, Some(0x1204))
            ]
        );
    }

    #[test]
    fn every_name_of_a_shared_ordinal_survives() {
        // Two names for address slot 0, one for slot 1. The PE-specific
        // export table keeps only one name per slot, so "alpha" would be
        // lost; the generic iterator keeps both.
        let mut body = vec![0u8; 0x100];
        let put32 =
            |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put32(&mut body, 12, 0x1040); // name of the DLL
        put32(&mut body, 16, 1); // ordinal base
        put32(&mut body, 20, 2); // number of functions
        put32(&mut body, 24, 3); // number of names
        put32(&mut body, 28, 0x1028); // address table
        put32(&mut body, 32, 0x1034); // name pointer table
        put32(&mut body, 36, 0x1044); // name ordinal table
        put32(&mut body, 0x28, 0x1200);
        put32(&mut body, 0x2C, 0x1204);
        put32(&mut body, 0x34, 0x1050);
        put32(&mut body, 0x38, 0x1056);
        put32(&mut body, 0x3C, 0x105C);
        body[0x40..0x46].copy_from_slice(b"t.dll\0");
        body[0x44..0x46].copy_from_slice(&0u16.to_le_bytes());
        body[0x46..0x48].copy_from_slice(&0u16.to_le_bytes());
        body[0x48..0x4A].copy_from_slice(&1u16.to_le_bytes());
        body[0x50..0x56].copy_from_slice(b"alpha\0");
        body[0x56..0x5B].copy_from_slice(b"beta\0");
        body[0x5C..0x62].copy_from_slice(b"gamma\0");

        let info = ImageInfo::parse(&synthetic_image(&body)).unwrap();
        let exports: Vec<_> = info
            .exports
            .iter()
            .map(|e| (e.name.as_deref(), e.ordinal, e.rva))
            .collect();
        assert_eq!(
            exports,
            [
                (Some("alpha"), 1, Some(0x1200)),
                (Some("beta"), 1, Some(0x1200)),
                (Some("gamma"), 2, Some(0x1204)),
            ]
        );
    }
}
