//! Directory indexes: `$INDEX_ROOT` (resident) and `$INDEX_ALLOCATION` (INDX blocks).
//!
//! Entries are `$FILE_NAME` keys in NTFS collation order, chained into a B-tree by child VCNs.
//! We never load a whole directory: `walk` follows the tree block by block (F-210 groundwork).

use crate::error::{Error, Result};
use crate::mft::FileName;

pub const ROOT_HEADER_OFF: usize = 0x10;
pub const INDX_HEADER_OFF: usize = 0x18;
pub const INDX_MAGIC: &[u8; 4] = b"INDX";

#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub file_ref: u64,
    pub name: FileName,
    pub child_vcn: Option<u64>,
    pub is_last: bool,
}

/// Parse the entries of one index block/root.
///
/// `block` is the whole value (resident `$INDEX_ROOT` value or a fixed-up INDX record) and
/// `header_off` is where the index header starts (0x10 for root, 0x18 for INDX).
///
/// `index_length` is an offset from the header to the end of the entries, not a byte count: it
/// includes the header itself, which is what Windows and ntfs-3g both write. Reading it as a count
/// (F-632) made a pointer walk that agreed with itself and with nothing else — every directory this
/// crate wrote was one entry short when read by an outsider, and every Windows directory read short
/// here.
pub fn parse_block(block: &[u8], header_off: usize) -> Result<Vec<IndexEntry>> {
    let get_u16 = |o: usize| -> Result<u16> {
        block
            .get(o..o + 2)
            .map(|s| u16::from_le_bytes([s[0], s[1]]))
            .ok_or(Error::Corrupt("index header truncated"))
    };
    let get_u32 = |o: usize| -> Result<u32> {
        block
            .get(o..o + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .ok_or(Error::Corrupt("index header truncated"))
    };

    let entries_off = get_u32(header_off)? as usize;
    let index_len = get_u32(header_off + 4)? as usize;
    let start = header_off
        .checked_add(entries_off)
        .ok_or(Error::Corrupt("index entry offset overflow"))?;
    // `index_length` already counts the header, so it is measured from the header's own start.
    let end = header_off.saturating_add(index_len).min(block.len());
    if start >= end {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    let mut pos = start;
    loop {
        if pos + 16 > end {
            return Err(Error::Corrupt("index entry truncated"));
        }
        let file_ref = u64::from_le_bytes(
            block[pos..pos + 8]
                .try_into()
                .map_err(|_| Error::Corrupt("index entry"))?,
        ) & 0x0000_FFFF_FFFF_FFFF;
        let entry_len = get_u16(pos + 8)? as usize;
        let key_len = get_u16(pos + 10)? as usize;
        let flags = get_u16(pos + 12)?;
        let is_last = flags & 0x0002 != 0;
        let has_child = flags & 0x0001 != 0;

        if entry_len < 16 || entry_len % 8 != 0 || pos + entry_len > end {
            return Err(Error::Corrupt("index entry length invalid"));
        }
        if pos + 16 + key_len > end {
            return Err(Error::Corrupt("index key out of bounds"));
        }

        if is_last {
            let child_vcn = if has_child && pos + 16 + 8 <= end {
                Some(u64::from_le_bytes(
                    block[pos + 16..pos + 24]
                        .try_into()
                        .map_err(|_| Error::Corrupt("child vcn"))?,
                ))
            } else {
                None
            };
            out.push(IndexEntry {
                file_ref,
                name: zero_name(),
                child_vcn,
                is_last: true,
            });
            break;
        }

        let key = &block[pos + 16..pos + 16 + key_len];
        let name = FileName::parse(key)?;
        let child_vcn = if has_child {
            let at = pos + 16 + key_len;
            if at + 8 > end {
                return Err(Error::Corrupt("child vcn out of bounds"));
            }
            Some(u64::from_le_bytes(
                block[at..at + 8]
                    .try_into()
                    .map_err(|_| Error::Corrupt("child vcn"))?,
            ))
        } else {
            None
        };
        out.push(IndexEntry {
            file_ref,
            name,
            child_vcn,
            is_last: false,
        });
        pos += entry_len;
    }

    Ok(out)
}

fn zero_name() -> FileName {
    FileName {
        parent: 0,
        name: Vec::new(),
        name_string: String::new(),
        namespace: 0,
        flags: 0,
        alloc_size: 0,
        size: 0,
        created: 0,
        modified: 0,
        mft_modified: 0,
        accessed: 0,
    }
}

/// Where the entries of an INDX block begin: after the update-sequence array, 8-byte aligned.
///
/// The array is two bytes per sector, so at a 4 KiB block it ends at 0x3A and 0x40 is clear, but at
/// an 8 KiB block (17 entries) it ends at 0x4A — a fixed 0x40 would write the entries straight
/// through the array and every reader would see a mangled first entry.
pub fn indx_entries_start(block_len: usize, sector_size: usize) -> usize {
    const USA_OFF: usize = 0x28;
    let usa_count = 1 + block_len / sector_size.max(1);
    let after_usa = USA_OFF + usa_count * 2;
    let start = after_usa.max(0x40);
    (start + 7) & !7
}

/// Apply the update-sequence fixup to an INDX block in place.
pub fn fixup_indx(block: &mut [u8], sector_size: usize) -> Result<()> {
    if block.len() < 0x40 {
        return Err(Error::Corrupt("INDX too small"));
    }
    if &block[0..4] != INDX_MAGIC {
        return Err(Error::Corrupt("INDX magic missing"));
    }
    let usa_off = u16::from_le_bytes([block[4], block[5]]) as usize;
    let usa_count = u16::from_le_bytes([block[6], block[7]]) as usize;
    let expected = 1 + block.len() / sector_size;
    if usa_count != expected {
        return Err(Error::Corrupt("INDX update sequence count mismatch"));
    }
    if usa_off + usa_count * 2 > block.len() {
        return Err(Error::Corrupt("INDX update sequence out of bounds"));
    }
    let usn = [block[usa_off], block[usa_off + 1]];
    for i in 1..usa_count {
        let sector_end = i * sector_size;
        if sector_end > block.len() {
            return Err(Error::Corrupt("INDX sector end past block"));
        }
        if block[sector_end - 2] != usn[0] || block[sector_end - 1] != usn[1] {
            return Err(Error::Corrupt("INDX update sequence mismatch"));
        }
        block[sector_end - 2] = block[usa_off + i * 2];
        block[sector_end - 1] = block[usa_off + i * 2 + 1];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bogus_indx_magic() {
        let mut block = vec![0u8; 4096];
        assert!(matches!(
            fixup_indx(&mut block, 512),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn empty_index_root_yields_no_entries() {
        // $INDEX_ROOT value: header at 0x10, entries_offset=0x10 (right after header), and
        // `index_length` is that offset plus zero entries of data.
        let mut v = vec![0u8; 0x20];
        v[0x10..0x14].copy_from_slice(&0x10u32.to_le_bytes());
        v[0x14..0x18].copy_from_slice(&0x10u32.to_le_bytes());
        let entries = parse_block(&v, ROOT_HEADER_OFF).expect("parse");
        assert!(entries.is_empty());
    }

    /// The header's own convention, pinned: a length that counts the header, not the data (F-632).
    #[test]
    fn index_length_counts_the_header() {
        let mut v = vec![0u8; 0x30];
        v[0x10..0x14].copy_from_slice(&0x10u32.to_le_bytes()); // entries at 0x20
        v[0x14..0x18].copy_from_slice(&0x20u32.to_le_bytes()); // 0x10 header + 0x10 entry
        // one 16-byte end entry at 0x14, no key, no child
        v[0x20..0x28].copy_from_slice(&0u64.to_le_bytes());
        v[0x28..0x2A].copy_from_slice(&0x10u16.to_le_bytes());
        v[0x2A..0x2C].copy_from_slice(&0u16.to_le_bytes());
        v[0x2C..0x2E].copy_from_slice(&0x0002u16.to_le_bytes());
        let entries = parse_block(&v, ROOT_HEADER_OFF).expect("parse");
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_last);
        // Read the same bytes the old way (a count) and the entry is outside the window.
        v[0x14..0x18].copy_from_slice(&0x10u32.to_le_bytes());
        assert!(parse_block(&v, ROOT_HEADER_OFF).expect("parse").is_empty());
    }
}
