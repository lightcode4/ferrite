//! MFT attribute parsing: resident values, non-resident streams, and their headers.

use crate::error::{Error, Result};
use crate::runlist::{self, DataRun};

pub const ATTR_STANDARD_INFORMATION: u32 = 0x10;
pub const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
pub const ATTR_FILE_NAME: u32 = 0x30;
pub const ATTR_OBJECT_ID: u32 = 0x40;
pub const ATTR_SECURITY_DESCRIPTOR: u32 = 0x50;
pub const ATTR_VOLUME_NAME: u32 = 0x60;
pub const ATTR_VOLUME_INFORMATION: u32 = 0x70;
pub const ATTR_DATA: u32 = 0x80;
pub const ATTR_INDEX_ROOT: u32 = 0x90;
pub const ATTR_INDEX_ALLOCATION: u32 = 0xA0;
pub const ATTR_BITMAP: u32 = 0xB0;
pub const ATTR_REPARSE_POINT: u32 = 0xC0;
pub const ATTR_END: u32 = 0xFFFF_FFFF;

/// Flags in the attribute header.
pub const ATTR_FLAG_COMPRESSED: u16 = 0x0001;
pub const ATTR_FLAG_ENCRYPTED: u16 = 0x4000;
pub const ATTR_FLAG_SPARSE: u16 = 0x8000;

#[derive(Debug, Clone)]
pub struct NonResident {
    pub start_vcn: u64,
    pub last_vcn: u64,
    pub alloc_size: u64,
    pub data_size: u64,
    pub init_size: u64,
    pub compressed: bool,
    pub sparse: bool,
    /// Stored as log2(clusters) on disk; 4 means 16 clusters per compression unit.
    pub compression_unit: u16,
    pub runs: Vec<DataRun>,
}

#[derive(Debug, Clone)]
pub enum Value<'a> {
    Resident(&'a [u8]),
    NonResident(NonResident),
}

#[derive(Debug, Clone)]
pub struct Attribute<'a> {
    pub type_code: u32,
    pub id: u16,
    pub flags: u16,
    pub name: Option<String>,
    pub value: Value<'a>,
}

impl Attribute<'_> {
    pub fn is_compressed(&self) -> bool {
        self.flags & ATTR_FLAG_COMPRESSED != 0
            || matches!(&self.value, Value::NonResident(nr) if nr.compressed)
    }

    /// Byte length of the logical stream.
    pub fn stream_size(&self) -> u64 {
        match &self.value {
            Value::Resident(b) => b.len() as u64,
            Value::NonResident(nr) => nr.data_size,
        }
    }
}

fn u16_at(buf: &[u8], off: usize) -> Result<u16> {
    buf.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or(Error::Corrupt("attribute truncated"))
}

fn u32_at(buf: &[u8], off: usize) -> Result<u32> {
    buf.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or(Error::Corrupt("attribute truncated"))
}

fn u64_at(buf: &[u8], off: usize) -> Result<u64> {
    buf.get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or(Error::Corrupt("attribute truncated"))
}

fn utf16_units(buf: &[u8]) -> Vec<u16> {
    buf.chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// Parse every attribute in a record's attribute area, stopping at `0xFFFFFFFF`.
pub fn parse_all(buf: &[u8]) -> Result<Vec<Attribute<'_>>> {
    let mut out = Vec::new();
    let mut off = 0usize;

    loop {
        let type_code = u32_at(buf, off)?;
        if type_code == ATTR_END {
            break;
        }
        let length = u32_at(buf, off + 4)? as usize;
        if length < 0x18 || off.checked_add(length).is_none_or(|e| e > buf.len()) {
            return Err(Error::Corrupt("attribute length out of bounds"));
        }
        let non_resident = buf[off + 8] != 0;
        let name_len = buf[off + 9] as usize;
        let name_off = u16_at(buf, off + 0x0A)? as usize;
        let flags = u16_at(buf, off + 0x0C)?;
        let id = u16_at(buf, off + 0x0E)?;

        let name = if name_len == 0 {
            None
        } else {
            let start = off
                .checked_add(name_off)
                .ok_or(Error::Corrupt("attr name offset"))?;
            let end = start + name_len * 2;
            let raw = buf
                .get(start..end)
                .ok_or(Error::Corrupt("attr name out of bounds"))?;
            Some(String::from_utf16_lossy(&utf16_units(raw)))
        };

        let value = if non_resident {
            let start_vcn = u64_at(buf, off + 0x10)?;
            let last_vcn = u64_at(buf, off + 0x18)?;
            let run_off = u16_at(buf, off + 0x20)? as usize;
            let compression_unit = u16_at(buf, off + 0x22)?;
            let alloc_size = u64_at(buf, off + 0x28)?;
            let data_size = u64_at(buf, off + 0x30)?;
            let init_size = u64_at(buf, off + 0x38)?;
            let run_start = off + run_off;
            if run_start >= off + length {
                return Err(Error::Corrupt("runlist offset outside attribute"));
            }
            let runs = runlist::parse(&buf[run_start..off + length])?;
            Value::NonResident(NonResident {
                start_vcn,
                last_vcn,
                alloc_size,
                data_size,
                init_size,
                compressed: flags & ATTR_FLAG_COMPRESSED != 0,
                sparse: flags & ATTR_FLAG_SPARSE != 0,
                compression_unit,
                runs,
            })
        } else {
            let value_len = u32_at(buf, off + 0x10)? as usize;
            let value_off = u16_at(buf, off + 0x14)? as usize;
            let start = off + value_off;
            let end = start
                .checked_add(value_len)
                .ok_or(Error::Corrupt("attr value overflow"))?;
            if value_off < 0x18 || end > off + length {
                return Err(Error::Corrupt("resident value out of bounds"));
            }
            Value::Resident(&buf[start..end])
        };

        out.push(Attribute {
            type_code,
            id,
            flags,
            name,
            value,
        });
        off += length;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal resident attribute: header (0x18) + value.
    fn resident(type_code: u32, id: u16, value: &[u8]) -> Vec<u8> {
        let mut a = vec![0u8; 0x18];
        a[0..4].copy_from_slice(&type_code.to_le_bytes());
        a[4..8].copy_from_slice(&((0x18 + value.len()) as u32).to_le_bytes());
        a[8] = 0;
        a[0x0E..0x10].copy_from_slice(&id.to_le_bytes());
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
        a.extend_from_slice(value);
        a
    }

    #[test]
    fn parses_resident_then_end_marker() {
        let mut area = resident(ATTR_DATA, 0, b"hello");
        area.extend_from_slice(&ATTR_END.to_le_bytes());
        let attrs = parse_all(&area).expect("parse");
        assert_eq!(attrs.len(), 1);
        match &attrs[0].value {
            Value::Resident(v) => assert_eq!(*v, b"hello"),
            _ => panic!("expected resident"),
        }
    }

    #[test]
    fn rejects_attribute_length_past_buffer() {
        let mut area = resident(ATTR_DATA, 0, b"x");
        area[4..8].copy_from_slice(&0xFFFFu32.to_le_bytes());
        assert!(matches!(parse_all(&area), Err(Error::Corrupt(_))));
    }

    #[test]
    fn rejects_resident_value_out_of_bounds() {
        let mut area = resident(ATTR_DATA, 0, b"x");
        area[0x10..0x14].copy_from_slice(&100u32.to_le_bytes());
        assert!(matches!(parse_all(&area), Err(Error::Corrupt(_))));
    }
}
