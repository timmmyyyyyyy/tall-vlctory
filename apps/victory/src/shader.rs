//! Survey shader containers: bitcode, console additions and native code.

pub(crate) mod scan;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use victory_game::sgd5;
use victory_shader::gfx10::{self, Instruction};
use victory_shader::{Container, DxilProgram, FourCC, HwStage, ShaderError, native_programs};

/// Files above this size are skipped (read whole into memory for now).
pub(crate) const MAX_FILE: u64 = 2 << 30;

/// A shader container in a file: as is, or packed in an SGD5 record.
pub(crate) enum Source<'a> {
    Raw { offset: usize, data: &'a [u8] },
    Packed(sgd5::Record<'a>),
}

impl Source<'_> {
    /// The container bytes; `None` if a packed record is corrupt.
    pub(crate) fn bytes(&self) -> Option<Cow<'_, [u8]>> {
        match self {
            Source::Raw { data, .. } => Some(Cow::Borrowed(data)),
            Source::Packed(r) => r.unpack().map(Cow::Owned),
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Source::Raw { offset, .. } => format!("@{offset:#x}"),
            Source::Packed(r) => format!("@{:#x} {}", r.offset, r.name.unwrap_or("?")),
        }
    }
}

/// The packed records of SGD5 data, and every container stored as is (the
/// executable keeps some records uncompressed), found by its magic.
pub(crate) fn sources(
    data: &[u8],
) -> Result<Vec<Source<'_>>, std::collections::TryReserveError> {
    let mut out: Vec<Source<'_>> = Vec::new();
    if sgd5::is_sgd5(data) {
        for record in sgd5::records(data) {
            out.try_reserve(1)?;
            out.push(Source::Packed(record));
        }
    }
    for offset in memchr::memmem::find_iter(data, b"DXBC") {
        if Container::parse(&data[offset..]).is_ok() {
            out.try_reserve(1)?;
            out.push(Source::Raw {
                offset,
                data: &data[offset..],
            });
        }
    }
    Ok(out)
}

#[derive(Default)]
struct Totals {
    containers: usize,
    with_dxil_part: usize,
    with_bitcode: usize,
    standard_layout: usize,
    xdat: usize,
    xbop: usize,
    kinds: BTreeMap<String, usize>,
    with_native: usize,
    native_stages: BTreeMap<HwStage, usize>,
    native_errors: BTreeMap<String, usize>,
    decoded: usize,
    instructions: usize,
    unnamed: BTreeMap<String, usize>,
    decode_errors: BTreeMap<&'static str, usize>,
    files_with_shaders: usize,
}

pub fn run(paths: Vec<PathBuf>, verbose: bool, disasm: bool, ops: Option<PathBuf>) -> Result<()> {
    let paths = crate::default_paths(paths)?;
    let mut t = Totals::default();
    let mut census = ops.as_ref().map(|_| OpCensus::default());
    let mut scan = scan::FileScan::new(MAX_FILE, verbose);
    for root in &paths {
        for (path, data) in scan.files(root) {
            let mut found_here = 0;
            for source in sources(&data)? {
                let Some(bytes) = source.bytes() else {
                    eprintln!("corrupt record {}{}", path.display(), source.label());
                    continue;
                };
                let Ok(container) = Container::parse(&bytes) else {
                    continue;
                };
                found_here += 1;
                t.containers += 1;
                let dxil = container.part(FourCC::DXIL).or(container.part(FourCC::ACCC));
                t.with_dxil_part += usize::from(dxil.is_some());
                let program = dxil.and_then(|p| DxilProgram::parse(p.data).ok());
                let mut listing = Vec::new();
                // Independent of the bitcode: titles may strip it.
                let native = match dxil.map(|p| native_programs(p.data)) {
                    Some(Ok(programs)) if !programs.is_empty() => {
                        t.with_native += 1;
                        let mut list = Vec::new();
                        let notes = if disasm {
                            dxil.and_then(|p| victory_shader::program_notes(p.data).ok())
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        for (k, n) in programs.iter().enumerate() {
                            *t.native_stages.entry(n.stage).or_default() += 1;
                            list.push(format!("{:?} {} B", n.stage, n.code.len()));
                            if disasm {
                                if let Some(note) = notes.get(k).filter(|note| note.stage == n.stage) {
                                    listing.push(format!(
                                        "    {:?} float mode {:#x}, dx10 clamp {}, ieee {}",
                                        note.stage, note.float_mode, note.dx10_clamp, note.ieee_mode
                                    ));
                                    listing.extend(
                                        note.descriptor_loads.iter().map(|d| format!("    {d:?}")),
                                    );
                                }
                                listing.push(format!("    {:?} stage I/O: {:?}", n.stage, n.io));
                                listing.extend(n.layout.iter().map(|p| format!("    {p:?}")));
                                listing.extend(n.used.iter().map(|u| format!("    {u:?}")));
                            }
                            match gfx10::decode(&n.code) {
                                Ok(insts) => {
                                    t.decoded += 1;
                                    t.instructions += insts.len();
                                    if let Some(census) = census.as_mut() {
                                        let hash = blake3::hash(&bytes).to_hex();
                                        let example = format!("{} {:?}", &hash[..16], n.stage);
                                        census.add(&insts, n.wave64, &example);
                                    }
                                    for i in insts.iter().filter(|i| i.name().is_none()) {
                                        let key = format!("{:?} {:#x}", i.encoding, i.opcode);
                                        *t.unnamed.entry(key).or_default() += 1;
                                    }
                                    if disasm {
                                        listing.extend(
                                            insts.iter().map(|i| format_instruction(i, n.wave64)),
                                        );
                                    }
                                }
                                Err(e) => {
                                    let reason = match e {
                                        ShaderError::Isa { reason, .. } => reason,
                                        _ => "other",
                                    };
                                    *t.decode_errors.entry(reason).or_default() += 1;
                                    list.push(format!("({e})"));
                                }
                            }
                        }
                        format!(", native {}", list.join(" "))
                    }
                    Some(Err(e)) => {
                        *t.native_errors.entry(e.to_string()).or_default() += 1;
                        format!(", native: {e}")
                    }
                    _ => String::new(),
                };
                let line = match &program {
                    Some(p) => {
                        t.with_bitcode += 1;
                        let x = p.xbox_extras();
                        t.standard_layout += usize::from(p.is_standard_layout());
                        t.xdat += usize::from(x.xdat);
                        t.xbop += usize::from(x.xbop);
                        *t.kinds.entry(format!("{:?}", p.kind)).or_default() += 1;
                        format!(
                            "{:?} sm{}.{} bitcode {} B, xdat {}, xbop {}",
                            p.kind,
                            p.shader_model.0,
                            p.shader_model.1,
                            p.bitcode.len(),
                            x.xdat,
                            x.xbop
                        )
                    }
                    None => "no parsable DXIL program".to_owned(),
                } + &native;
                if verbose {
                    // As a run's log and a replay name it (`hash=`).
                    let hash = blake3::hash(&bytes).to_hex();
                    println!("{}{} #{}: {line}", path.display(), source.label(), &hash[..16]);
                    for l in &listing {
                        println!("{l}");
                    }
                }
            }
            t.files_with_shaders += usize::from(found_here > 0);
        }
    }
    println!(
        "containers found       {} (in {} files)",
        t.containers, t.files_with_shaders
    );
    println!("  with DXIL part       {}", t.with_dxil_part);
    println!("  with LLVM bitcode    {}", t.with_bitcode);
    println!("  PC-standard layout   {}", t.standard_layout);
    println!("  XDAT prefix          {}", t.xdat);
    println!("  xbop trailer         {}", t.xbop);
    for (k, n) in &t.kinds {
        println!("  {k:<20} {n}");
    }
    println!("  with native code     {}", t.with_native);
    for (stage, n) in &t.native_stages {
        println!("    {:<18} {n}", format!("{stage:?}"));
    }
    for (e, n) in &t.native_errors {
        println!("  native unreadable    {n}: {e}");
    }
    if t.with_native > 0 {
        println!(
            "  decoded programs     {} ({} instructions)",
            t.decoded, t.instructions
        );
        for (e, n) in &t.decode_errors {
            println!("  decode failed        {n}: {e}");
        }
        let mut unnamed: Vec<_> = t.unnamed.iter().collect();
        unnamed.sort_by_key(|&(_, n)| std::cmp::Reverse(*n));
        for (op, n) in unnamed.iter().take(10) {
            println!("  opcode not in table  {op} x{n}");
        }
    }
    if t.containers == 0 {
        println!("(none found: shaders may sit in compressed or encrypted archives)");
    }
    println!("{scan}");
    if let (Some(census), Some(path)) = (census, ops) {
        let n = census.write(&path)?;
        println!("{n} opcode signatures written to {}", path.display());
    }
    Ok(())
}

/// Opcode uses by signature: encoding form, operand kinds and modifiers.
#[derive(Default)]
struct OpCensus {
    /// Uses, programs, and an example program.
    by: std::collections::HashMap<String, (u64, u64, String)>,
}

impl OpCensus {
    fn add(&mut self, insts: &[Instruction], wave64: bool, example: &str) {
        let mut here = std::collections::HashSet::new();
        for instruction in insts {
            let sig = gfx10::signature::signature(instruction, wave64);
            let entry = self
                .by
                .entry(sig.clone())
                .or_insert_with(|| (0, 0, example.to_owned()));
            entry.0 += 1;
            if here.insert(sig) {
                entry.1 += 1;
            }
        }
    }

    fn write(&self, path: &std::path::Path) -> Result<usize> {
        use std::io::Write as _;
        let mut rows: Vec<_> = self.by.iter().collect();
        rows.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(b.0)));
        let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
        writeln!(out, "uses\tprograms\texample\tsignature")?;
        for (sig, (uses, programs, example)) in &rows {
            writeln!(out, "{uses}\t{programs}\t{example}\t{sig}")?;
        }
        out.flush()?;
        Ok(rows.len())
    }
}

fn format_instruction(i: &Instruction, wave64: bool) -> String {
    let words: Vec<_> = i.words.iter().map(|w| format!("{w:08X}")).collect();
    let text = match i.name() {
        Some(_) => i.text(wave64),
        None => format!("<{:?} {:#x}>", i.encoding, i.opcode),
    };
    format!("    {:06x}: {:<44} {text}", i.offset, words.join(" "))
}
