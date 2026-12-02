//! The DXBC container: a header, then a table of FourCC-tagged parts.
//!
//! ```text
//! 0x00  "DXBC"
//! 0x04  digest[16]
//! 0x14  version major u16, minor u16
//! 0x18  total size u32
//! 0x1C  part count u32
//! 0x20  part offsets u32[count]
//! part: fourcc[4], size u32, data[size]
//! ```

use crate::ShaderError;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FourCC(pub [u8; 4]);

impl FourCC {
    pub const DXIL: FourCC = FourCC(*b"DXIL");
    /// Native code another compiler made, in place of `DXIL` (VIctory upstream 0b35b7f).
    pub const ACCC: FourCC = FourCC(*b"ACCC");
    pub const STAT: FourCC = FourCC(*b"STAT");
    pub const RTS0: FourCC = FourCC(*b"RTS0");
    pub const PSV0: FourCC = FourCC(*b"PSV0");
    pub const ISG1: FourCC = FourCC(*b"ISG1");
    pub const OSG1: FourCC = FourCC(*b"OSG1");
    /// Per-primitive outputs of a mesh shader.
    pub const PSG1: FourCC = FourCC(*b"PSG1");
    pub const SFI0: FourCC = FourCC(*b"SFI0");
    pub const HASH: FourCC = FourCC(*b"HASH");
    pub const ILDB: FourCC = FourCC(*b"ILDB");
    pub const ILDN: FourCC = FourCC(*b"ILDN");
}

impl std::fmt::Debug for FourCC {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self)
    }
}

impl std::fmt::Display for FourCC {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for &b in &self.0 {
            let c = if b.is_ascii_graphic() { b as char } else { '.' };
            write!(f, "{c}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Part<'a> {
    pub fourcc: FourCC,
    /// Offset of the part header within the container.
    pub offset: usize,
    pub data: &'a [u8],
}

#[derive(Debug, Clone)]
pub struct Container<'a> {
    pub digest: [u8; 16],
    pub version: (u16, u16),
    pub parts: Vec<Part<'a>>,
}

const HEADER_SIZE: usize = 0x20;
const MAX_PARTS: usize = 256;

impl<'a> Container<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, ShaderError> {
        if data.len() < HEADER_SIZE || &data[0..4] != b"DXBC" {
            return Err(ShaderError::NotDxbc);
        }
        let digest = data[4..20].try_into().expect("16 bytes");
        let version = (u16_at(data, 0x14)?, u16_at(data, 0x16)?);
        let total = u32_at(data, 0x18)? as usize;
        if total > data.len() || total < HEADER_SIZE {
            return Err(ShaderError::Malformed("container size disagrees with data"));
        }
        let data = &data[..total];
        let count = u32_at(data, 0x1C)? as usize;
        if count > MAX_PARTS {
            return Err(ShaderError::Malformed("implausible part count"));
        }
        // The offset table is part of the fixed container header. A part
        // must not alias its own or another part's offset entry.
        let table_end = HEADER_SIZE
            .checked_add(
                count
                    .checked_mul(4)
                    .ok_or(ShaderError::Malformed("part offset table size overflow"))?,
            )
            .filter(|&end| end <= data.len())
            .ok_or(ShaderError::Malformed("part offset table out of bounds"))?;

        let mut parts = Vec::with_capacity(count);
        // The offset table describes parts in file order. Keep the end of
        // the previous part so duplicate, overlapping, or backwards offsets
        // cannot reinterpret bytes from an earlier part as another header.
        let mut previous_part_end = table_end;
        for i in 0..count {
            let offset = u32_at(data, HEADER_SIZE + 4 * i)? as usize;
            if offset < table_end {
                return Err(ShaderError::Malformed(
                    "part overlaps the header or offset table",
                ));
            }
            if offset < previous_part_end {
                return Err(ShaderError::Malformed(
                    "part overlaps or precedes a previous part",
                ));
            }
            let fourcc_end = offset
                .checked_add(4)
                .ok_or(ShaderError::Malformed("part header offset overflow"))?;
            let header_end = offset
                .checked_add(8)
                .ok_or(ShaderError::Malformed("part header offset overflow"))?;
            let fourcc = FourCC(
                data.get(offset..fourcc_end)
                    .ok_or(ShaderError::Malformed("part header out of bounds"))?
                    .try_into()
                    .expect("4 bytes"),
            );
            let size = u32_at(data, fourcc_end)? as usize;
            let body_end = header_end
                .checked_add(size)
                .ok_or(ShaderError::Malformed("part data offset overflow"))?;
            let body = data
                .get(header_end..body_end)
                .ok_or(ShaderError::Malformed("part data out of bounds"))?;
            previous_part_end = body_end;
            parts.push(Part {
                fourcc,
                offset,
                data: body,
            });
        }
        Ok(Container {
            digest,
            version,
            parts,
        })
    }

    pub fn part(&self, fourcc: FourCC) -> Option<&Part<'a>> {
        self.parts.iter().find(|p| p.fourcc == fourcc)
    }
}

pub(crate) fn u16_at(data: &[u8], at: usize) -> Result<u16, ShaderError> {
    let end = at.checked_add(2).ok_or(ShaderError::Malformed("truncated"))?;
    data.get(at..end)
        .map(|b| u16::from_le_bytes(b.try_into().expect("2 bytes")))
        .ok_or(ShaderError::Malformed("truncated"))
}

pub(crate) fn u32_at(data: &[u8], at: usize) -> Result<u32, ShaderError> {
    let end = at.checked_add(4).ok_or(ShaderError::Malformed("truncated"))?;
    data.get(at..end)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
        .ok_or(ShaderError::Malformed("truncated"))
}

pub(crate) fn u64_at(data: &[u8], at: usize) -> Result<u64, ShaderError> {
    let end = at.checked_add(8).ok_or(ShaderError::Malformed("truncated"))?;
    data.get(at..end)
        .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
        .ok_or(ShaderError::Malformed("truncated"))
}

/// Builds a DXBC container without allowing untrusted section sizes to
/// overflow the header or trigger an infallible allocation.
pub fn build_checked(parts: &[(FourCC, &[u8])]) -> Result<Vec<u8>, ShaderError> {
    if parts.len() > MAX_PARTS {
        return Err(ShaderError::Malformed("implausible part count"));
    }
    let table = HEADER_SIZE
        .checked_add(
            parts
                .len()
                .checked_mul(4)
                .ok_or(ShaderError::Malformed("part offset table size overflow"))?,
        )
        .ok_or(ShaderError::Malformed("container size overflow"))?;
    let total = parts.iter().try_fold(table, |total, (_, data)| {
        u32::try_from(data.len()).map_err(|_| ShaderError::Malformed("part exceeds DXBC size"))?;
        total
            .checked_add(8)
            .and_then(|size| size.checked_add(data.len()))
            .ok_or(ShaderError::Malformed("container size overflow"))
    })?;
    let total_u32 =
        u32::try_from(total).map_err(|_| ShaderError::Malformed("container exceeds DXBC size"))?;
    let count_u32 =
        u32::try_from(parts.len()).map_err(|_| ShaderError::Malformed("implausible part count"))?;

    let mut out = Vec::new();
    out.try_reserve_exact(total)
        .map_err(|_| ShaderError::Allocation("DXBC container"))?;
    out.extend_from_slice(b"DXBC");
    out.extend_from_slice(&[0; 16]);
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&total_u32.to_le_bytes());
    out.extend_from_slice(&count_u32.to_le_bytes());

    let mut offset = table;
    for (_, data) in parts {
        let offset_u32 =
            u32::try_from(offset).map_err(|_| ShaderError::Malformed("part offset exceeds DXBC"))?;
        out.extend_from_slice(&offset_u32.to_le_bytes());
        offset = offset
            .checked_add(8)
            .and_then(|size| size.checked_add(data.len()))
            .ok_or(ShaderError::Malformed("container size overflow"))?;
    }
    for (fourcc, data) in parts {
        let size =
            u32::try_from(data.len()).map_err(|_| ShaderError::Malformed("part exceeds DXBC size"))?;
        out.extend_from_slice(&fourcc.0);
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(data);
    }
    debug_assert_eq!(out.len(), total);
    Ok(out)
}

/// Builds a container from parts (test helper).
#[cfg(test)]
pub fn build(parts: &[(FourCC, &[u8])]) -> Vec<u8> {
    build_checked(parts).expect("valid test container")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_parts() {
        let bytes = build(&[(FourCC::SFI0, &[1, 2, 3, 4]), (FourCC::HASH, &[9; 20])]);
        let c = Container::parse(&bytes).unwrap();
        assert_eq!(c.parts.len(), 2);
        assert_eq!(c.part(FourCC::SFI0).unwrap().data, &[1, 2, 3, 4]);
        assert_eq!(c.part(FourCC::HASH).unwrap().data.len(), 20);
        assert!(c.part(FourCC::DXIL).is_none());
    }

    #[test]
    fn rejects_chunks_that_overlap_the_offset_table() {
        // A zero FourCC and empty payload otherwise makes the offset-table
        // bytes themselves appear to be a valid empty chunk header.
        let mut bytes = build(&[(FourCC([0; 4]), &[])]);
        bytes[HEADER_SIZE..HEADER_SIZE + 4]
            .copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());

        assert!(matches!(
            Container::parse(&bytes),
            Err(ShaderError::Malformed("part overlaps the header or offset table"))
        ));
    }

    #[test]
    fn rejects_parts_that_alias_or_overlap_a_previous_part() {
        let mut bytes = build(&[
            (FourCC::SFI0, &[0; 12]),
            (FourCC::HASH, &[]),
        ]);
        let first = u32::from_le_bytes(bytes[HEADER_SIZE..HEADER_SIZE + 4].try_into().unwrap());
        // A second, otherwise valid empty part header can be fabricated from
        // the first part's size and first four payload bytes.
        bytes[HEADER_SIZE + 4..HEADER_SIZE + 8]
            .copy_from_slice(&(first + 4).to_le_bytes());
        assert!(matches!(
            Container::parse(&bytes),
            Err(ShaderError::Malformed("part overlaps or precedes a previous part"))
        ));

        // An exact duplicate offset is also an overlapping part range.
        bytes[HEADER_SIZE + 4..HEADER_SIZE + 8]
            .copy_from_slice(&first.to_le_bytes());
        assert!(matches!(
            Container::parse(&bytes),
            Err(ShaderError::Malformed("part overlaps or precedes a previous part"))
        ));
    }

    #[test]
    fn rejects_part_offsets_out_of_file_order() {
        let mut bytes = build(&[
            (FourCC::SFI0, &[1, 2, 3]),
            (FourCC::HASH, &[4, 5]),
        ]);
        let first = bytes[HEADER_SIZE..HEADER_SIZE + 4].to_vec();
        let second = bytes[HEADER_SIZE + 4..HEADER_SIZE + 8].to_vec();
        bytes[HEADER_SIZE..HEADER_SIZE + 4].copy_from_slice(&second);
        bytes[HEADER_SIZE + 4..HEADER_SIZE + 8].copy_from_slice(&first);
        assert!(matches!(
            Container::parse(&bytes),
            Err(ShaderError::Malformed("part overlaps or precedes a previous part"))
        ));
    }

    #[test]
    fn rejects_a_truncated_offset_table_before_reading_entries() {
        let mut bytes = build(&[(FourCC::SFI0, &[])]);
        bytes.truncate(HEADER_SIZE);
        bytes[0x18..0x1C].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());

        assert!(matches!(
            Container::parse(&bytes),
            Err(ShaderError::Malformed("part offset table out of bounds"))
        ));
    }

    #[test]
    fn integer_reads_reject_offsets_that_overflow_usize() {
        let data = [0u8; 8];
        assert_eq!(u16_at(&data, usize::MAX), Err(ShaderError::Malformed("truncated")));
        assert_eq!(u32_at(&data, usize::MAX - 2), Err(ShaderError::Malformed("truncated")));
        assert_eq!(u64_at(&data, usize::MAX - 4), Err(ShaderError::Malformed("truncated")));
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(Container::parse(b"nope").unwrap_err(), ShaderError::NotDxbc);
        let mut bytes = build(&[(FourCC::SFI0, &[0; 8])]);
        let last = bytes.len() - 1;
        bytes[0x20] = 0xFF; // corrupt the first part offset
        assert!(Container::parse(&bytes).is_err());
        bytes.truncate(last);
        assert!(Container::parse(&bytes).is_err());
    }
}
