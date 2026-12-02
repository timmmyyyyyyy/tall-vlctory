//! `victory rpf-scan`: every entry stream of one of the title's RPF9
//! archives, inflated, written to a folder of the user's (never inside the
//! repository: docs/asset-policy.md). See `victory_game::rpf9`.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use victory_game::rpf9;

/// Largest stream inflated (the largest entries seen are about 9 MB).
const LIMIT: usize = 64 << 20;

/// A `--find` term: text, or `0x`-prefixed hex for a little-endian u32.
fn needle(term: &str) -> Result<Vec<u8>> {
    Ok(match term.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16)
            .with_context(|| format!("{term}: not a 32-bit hex value"))?
            .to_le_bytes()
            .to_vec(),
        None => term.as_bytes().to_vec(),
    })
}

/// The first eight bytes, printable ones as they are.
fn magic(data: &[u8]) -> String {
    data.iter()
        .take(8)
        .map(|&b| {
            if (0x20..0x7f).contains(&b) {
                b as char
            } else {
                '.'
            }
        })
        .collect()
}

pub fn run(archive: &Path, out: &Path, find: &[String], all: bool, labels: bool) -> Result<()> {
    let mut file = std::fs::File::open(archive).with_context(|| archive.display().to_string())?;
    let mut head = [0u8; 4];
    std::io::Read::read_exact(&mut file, &mut head)?;
    if !rpf9::is_rpf9(&head) {
        bail!("{}: not an RPF9 archive", archive.display());
    }
    let needles: Vec<(String, Vec<u8>)> = find
        .iter()
        .map(|t| Ok((t.clone(), needle(t)?)))
        .collect::<Result<_>>()?;
    std::fs::create_dir_all(out)?;
    let mut index = std::io::BufWriter::new(std::fs::File::create(out.join("index.txt"))?);
    let mut label_file = if labels {
        Some(std::io::BufWriter::new(std::fs::File::create(
            out.join("labels.tsv"),
        )?))
    } else {
        None
    };
    let (mut written, mut failed) = (0usize, None);
    let found = rpf9::streams(&mut file, LIMIT, |at, data| {
        if failed.is_some() {
            return;
        }
        let hits: Vec<&str> = needles
            .iter()
            .filter(|(_, n)| memchr::memmem::find(data, n).is_some())
            .map(|(t, _)| t.as_str())
            .collect();
        let mut step = || -> std::io::Result<()> {
            writeln!(
                index,
                "{at:#012x} {:>9} {:?} {}",
                data.len(),
                magic(data),
                hits.join(" ")
            )?;
            if all || !hits.is_empty() {
                std::fs::write(out.join(format!("{at:010x}.bin")), data)?;
                written += 1;
            }
            if let (Some(file), Some(entries)) = (
                label_file.as_mut(),
                labels.then(|| rpf9::text_labels(data)).flatten(),
            ) {
                for (hash, text) in entries {
                    writeln!(
                        file,
                        "{at:#012x}\t{hash:08x}\t{}",
                        text.replace(['\t', '\n'], " ")
                    )?;
                }
            }
            Ok(())
        };
        if let Err(e) = step() {
            failed = Some(e);
        }
    })?;
    if let Some(e) = failed {
        return Err(e.into());
    }
    index.flush()?;
    if let Some(mut f) = label_file {
        f.flush()?;
    }
    println!(
        "{}: {found} streams, {written} written to {} (index.txt{})",
        archive.display(),
        out.display(),
        if labels { ", labels.tsv" } else { "" }
    );
    Ok(())
}
