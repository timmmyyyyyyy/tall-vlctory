//! The title's RPF9 archives (`9FPR` at the start), read without their
//! table of contents.
//!
//! The table of contents (from +0x40, sized by the header's words at +4 and
//! +8) is not plain, but the entries are: each is one or more zlib streams
//! (a two-byte zlib header, 16-byte aligned), the same streams the title
//! hands DirectStorage with its zlib option. So every entry can be read by
//! trying a zlib stream at each aligned offset; names are lost, offsets are
//! kept. Most entries are RAGE resources (`PRD0` at +0x10, pointers based at
//! 0x5000_0000), PSO data (`PSIN`) or RBF files (`RBF0`, readable names).
//!
//! [`text_labels`] reads a text database resource (label hash -> string), so
//! the label hashes the title's code and data use can be named.

use std::io::{Read, Seek, SeekFrom};

/// The archive's first four bytes.
pub const MAGIC: &[u8; 4] = b"9FPR";

/// Whether `head` starts an RPF9 archive.
pub fn is_rpf9(head: &[u8]) -> bool {
    head.starts_with(MAGIC)
}

/// Whether the two bytes are a zlib header with a 32 KiB window and no
/// preset dictionary.
fn zlib_header(cmf: u8, flg: u8) -> bool {
    cmf == 0x78 && flg & 0x20 == 0 && (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0
}

/// The zlib stream at the start of `packed`, inflated, if it ends cleanly
/// within `limit` output bytes.
pub fn inflate(packed: &[u8], limit: usize) -> Option<Vec<u8>> {
    if packed.len() < 2 || !zlib_header(packed[0], packed[1]) {
        return None;
    }
    let mut state = zlib_rs::Inflate::new(true, 15);
    let mut out = vec![0u8; packed.len().saturating_mul(4).max(4096).min(limit.max(1))];
    loop {
        let (done_in, done_out) = (state.total_in() as usize, state.total_out() as usize);
        let status = state
            .decompress(
                &packed[done_in..],
                &mut out[done_out..],
                zlib_rs::InflateFlush::NoFlush,
            )
            .ok()?;
        let (now_in, now_out) = (state.total_in() as usize, state.total_out() as usize);
        match status {
            zlib_rs::Status::StreamEnd => {
                out.truncate(now_out);
                return Some(out);
            }
            _ if now_out == out.len() => {
                if out.len() >= limit {
                    return None;
                }
                out.resize(out.len().saturating_mul(2).min(limit), 0);
            }
            zlib_rs::Status::Ok if now_in != done_in || now_out != done_out => {}
            _ => return None,
        }
    }
}

/// Every zlib stream at a 16-byte aligned offset of `archive`, in order:
/// `found(offset, inflated)`. A stream must inflate to at most `limit`
/// bytes and start within `limit` bytes of the end of its read window.
/// Returns how many were found.
pub fn streams<R: Read + Seek>(
    archive: &mut R,
    limit: usize,
    mut found: impl FnMut(u64, &[u8]),
) -> std::io::Result<usize> {
    const WINDOW: usize = 256 << 20;
    let len = archive.seek(SeekFrom::End(0))?;
    let mut buf = Vec::new();
    let (mut start, mut count) = (0u64, 0usize);
    while start < len {
        let want = (WINDOW + limit).min((len - start) as usize);
        buf.resize(want, 0);
        archive.seek(SeekFrom::Start(start))?;
        archive.read_exact(&mut buf)?;
        let mut at = 0;
        while at < WINDOW.min(want) && at + 2 <= want {
            if zlib_header(buf[at], buf[at + 1])
                && let Some(data) = inflate(&buf[at..], limit)
                && !data.is_empty()
            {
                found(start + at as u64, &data);
                count += 1;
            }
            at += 16;
        }
        start += WINDOW as u64;
    }
    Ok(count)
}

fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    d.get(o..o + 4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
}

/// A resource pointer (based at 0x5000_0000) as an offset into `d`.
fn pointer(d: &[u8], at: usize) -> Option<usize> {
    let p = u32_at(d, at)?.checked_sub(0x5000_0000)? as usize;
    (p < d.len()).then_some(p)
}

/// The labels of a text database resource: `(label hash, string)` in table
/// order, or `None` if `res` is not one.
///
/// Layout: `PRD0` at +0x10, a pointer at +0x38 to a block whose +0x24/+0x28
/// are the label table's size and pointer and +0x34/+0x38 the string pool's.
/// The table is an open-addressing map in groups of 16 control bytes (top bit
/// set: empty) followed by 16 slots of 16 bytes: label hash, 0, then a word
/// whose low byte is 1 for a string and whose top byte with the next word
/// shifted left by 8 is the string's index in the pool (NUL-separated).
pub fn text_labels(res: &[u8]) -> Option<Vec<(u32, String)>> {
    if u32_at(res, 0x10)? != u32::from_le_bytes(*b"0DRP") {
        return None;
    }
    let info = pointer(res, 0x38)?;
    let table_len = u32_at(res, info + 0x24)? as usize;
    let table = pointer(res, info + 0x28)?;
    let pool_len = u32_at(res, info + 0x34)? as usize;
    let pool = pointer(res, info + 0x38)?;
    let pool = res.get(pool..pool.checked_add(pool_len)?)?;
    let strings: Vec<&[u8]> = pool.split(|&b| b == 0).collect();
    let table = res.get(table..table.checked_add(table_len)?)?;
    let mut labels = Vec::new();
    for group in table.chunks_exact(16 + 16 * 16) {
        let (control, slots) = group.split_at(16);
        for (i, slot) in slots.chunks_exact(16).enumerate() {
            if control[i] & 0x80 != 0 {
                continue;
            }
            let hash = u32_at(slot, 0)?;
            let (kind, high) = (u32_at(slot, 8)?, u32_at(slot, 12)?);
            if kind & 0xff != 1 {
                continue;
            }
            let index = (high << 8 | kind >> 24) as usize;
            let text = strings.get(index)?;
            labels.push((hash, String::from_utf8_lossy(text).into_owned()));
        }
    }
    Some(labels)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; zlib_rs::compress_bound(data.len())];
        let (packed, rc) = zlib_rs::compress_slice(&mut buf, data, zlib_rs::DeflateConfig::new(9));
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        packed.to_vec()
    }

    fn fake_archive() -> (Vec<u8>, Vec<(u64, Vec<u8>)>) {
        let mut file = b"9FPR".to_vec();
        // Noise holding a bad and a good-looking but truncated header.
        file.resize(0x40, 0x5a);
        file.extend_from_slice(&[0x78, 0x00, 0x78, 0xda, 1, 2, 3]);
        file.resize(0x100, 0);
        let mut want = Vec::new();
        for (at, n) in [(0x100u64, 300usize), (0x2000, 70_000)] {
            file.resize(at as usize, 0x11);
            let data: Vec<u8> = (0..n).map(|i| (i * 7 % 251) as u8).collect();
            file.extend_from_slice(&deflate(&data));
            want.push((at, data));
        }
        file.resize(file.len() + 37, 0x22);
        (file, want)
    }

    #[test]
    fn finds_every_aligned_stream() {
        let (file, want) = fake_archive();
        assert!(is_rpf9(&file));
        let mut got = Vec::new();
        let n = streams(&mut std::io::Cursor::new(&file), 1 << 20, |at, data| {
            got.push((at, data.to_vec()))
        })
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(got, want);
    }

    #[test]
    fn refuses_streams_over_the_limit() {
        let (file, _) = fake_archive();
        let mut got = Vec::new();
        streams(&mut std::io::Cursor::new(&file), 1000, |at, _| got.push(at)).unwrap();
        assert_eq!(got, [0x100]);
        assert_eq!(inflate(&[0x78, 0xda], 100), None);
        assert_eq!(inflate(&[0x12, 0x34], 100), None);
    }

    /// A text resource laid out as described on [`text_labels`], made of
    /// our own strings.
    fn fake_text(entries: &[(u32, &str)]) -> Vec<u8> {
        let mut res = vec![0u8; 0x60];
        res[0x10..0x14].copy_from_slice(b"0DRP");
        let pool_at = res.len();
        for (_, s) in entries {
            res.extend_from_slice(s.as_bytes());
            res.push(0);
        }
        let pool_len = res.len() - pool_at;
        res.resize(res.len().next_multiple_of(16), 0);
        let table_at = res.len();
        let mut group = vec![0x80u8; 16];
        let mut slots = vec![0u8; 16 * 16];
        for (i, (hash, _)) in entries.iter().enumerate() {
            let slot = i * 2; // every other slot, the rest empty
            group[slot] = (*hash & 0x7f) as u8;
            let s = &mut slots[slot * 16..slot * 16 + 16];
            s[0..4].copy_from_slice(&hash.to_le_bytes());
            s[8..12].copy_from_slice(&(((i as u32) & 0xff) << 24 | 1).to_le_bytes());
            s[12..16].copy_from_slice(&((i as u32) >> 8).to_le_bytes());
        }
        res.extend_from_slice(&group);
        res.extend_from_slice(&slots);
        let table_len = res.len() - table_at;
        let info = res.len();
        res.resize(info + 0x40, 0);
        let put = |res: &mut Vec<u8>, at: usize, v: u32| {
            res[at..at + 4].copy_from_slice(&v.to_le_bytes())
        };
        put(&mut res, info + 0x24, table_len as u32);
        put(&mut res, info + 0x28, 0x5000_0000 + table_at as u32);
        put(&mut res, info + 0x34, pool_len as u32);
        put(&mut res, info + 0x38, 0x5000_0000 + pool_at as u32);
        put(&mut res, 0x38, 0x5000_0000 + info as u32);
        res
    }

    #[test]
    fn reads_text_labels() {
        let entries = [
            (0x1234_5601, "first"),
            (0xdead_be02, "second one"),
            (0x0000_0003, ""),
        ];
        let res = fake_text(&entries);
        let labels = text_labels(&res).unwrap();
        let want: Vec<(u32, String)> = entries.iter().map(|(h, s)| (*h, s.to_string())).collect();
        assert_eq!(labels, want);
        assert_eq!(text_labels(&res[..0x20]), None);
        assert_eq!(text_labels(b"not a resource at all, not at all"), None);
    }
}
