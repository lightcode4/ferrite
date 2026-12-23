//! FILE records: header, update-sequence (fixup) array, and the `$FILE_NAME` key.

use std::sync::Arc;

use crate::attr::{self, ATTR_DATA, ATTR_FILE_NAME, Attribute, Value};
use crate::blockdev::{BlockDevice, read_runs};
use crate::error::{Error, Result};
use crate::runlist::DataRun;

pub const MAGIC: &[u8; 4] = b"FILE";
pub const ROOT_RECORD: u64 = 5;
pub const UPCASE_RECORD: u64 = 10;
pub const BITMAP_RECORD: u64 = 6;

/// `$FILE_NAME` flags (the subset we expose).
pub const FILE_ATTR_READONLY: u32 = 0x0000_0001;
pub const FILE_ATTR_HIDDEN: u32 = 0x0000_0002;
pub const FILE_ATTR_SYSTEM: u32 = 0x0000_0004;
pub const FILE_ATTR_DIRECTORY: u32 = 0x1000_0000;

/// Record-header `$MFT` flags (`mft_record.flags`, offset 0x16). Note the two vocabularies: the
/// *header* says "in use" with bit 0 and "directory" with bit 1, while the `$STANDARD_INFORMATION`
/// and `$FILE_NAME` attributes say "directory" with `FILE_ATTR_DIRECTORY` (0x1000_0000). A record
/// written with attribute bits but without the header bit is a directory to us and a file to
/// everyone else (F-633).
pub const RECORD_FLAG_IN_USE: u16 = 0x0001;
pub const RECORD_FLAG_DIRECTORY: u16 = 0x0002;
pub const FILE_ATTR_ARCHIVE: u32 = 0x0000_0020;

#[derive(Debug, Clone)]
pub struct FileName {
    pub parent: u64,
    pub name: Vec<u16>,
    pub name_string: String,
    pub namespace: u8,
    pub flags: u32,
    pub alloc_size: u64,
    pub size: u64,
    pub created: u64,
    pub modified: u64,
    pub mft_modified: u64,
    pub accessed: u64,
}

impl FileName {
    pub fn is_dir(&self) -> bool {
        self.flags & FILE_ATTR_DIRECTORY != 0
    }

    pub fn parse(v: &[u8]) -> Result<Self> {
        if v.len() < 0x42 {
            return Err(Error::Corrupt("$FILE_NAME too short"));
        }
        let g = |o: usize| -> u64 {
            let mut b = [0u8; 8];
            b.copy_from_slice(&v[o..o + 8]);
            u64::from_le_bytes(b)
        };
        let name_len = v[0x40] as usize;
        if name_len == 0 {
            return Err(Error::Corrupt("empty file name"));
        }
        let end = 0x42 + name_len * 2;
        let raw = v
            .get(0x42..end)
            .ok_or(Error::Corrupt("file name truncated"))?;
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(Self {
            parent: g(0x00) & 0x0000_FFFF_FFFF_FFFF,
            created: g(0x08),
            modified: g(0x10),
            mft_modified: g(0x18),
            accessed: g(0x20),
            alloc_size: g(0x28),
            size: g(0x30),
            flags: u32::from_le_bytes([v[0x38], v[0x39], v[0x3A], v[0x3B]]),
            namespace: v[0x41],
            name_string: String::from_utf16_lossy(&units),
            name: units,
        })
    }
}

/// A fixed-up MFT record. Owns its bytes so it can outlive the read buffer.
#[derive(Clone)]
pub struct Record {
    pub number: u64,
    pub sequence: u16,
    pub flags: u16,
    pub link_count: u16,
    pub base_record: u64,
    pub used_size: u32,
    data: Vec<u8>,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("number", &self.number)
            .field("flags", &self.flags)
            .field("used_size", &self.used_size)
            .finish()
    }
}

impl Record {
    pub fn parse(mut buf: Vec<u8>, number: u64, sector_size: u32) -> Result<Self> {
        if buf.len() < 0x30 {
            return Err(Error::Corrupt("record smaller than header"));
        }
        if &buf[0..4] != MAGIC {
            return Err(Error::Corrupt("record magic is not FILE"));
        }
        let usa_off = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        let usa_count = u16::from_le_bytes([buf[6], buf[7]]) as usize;
        Self::unfix(&mut buf, sector_size)?;
        if usa_off + usa_count * 2 > buf.len() {
            return Err(Error::Corrupt("update sequence array out of bounds"));
        }

        Ok(Self {
            number,
            sequence: u16::from_le_bytes([buf[0x10], buf[0x11]]),
            link_count: u16::from_le_bytes([buf[0x12], buf[0x13]]),
            flags: u16::from_le_bytes([buf[0x16], buf[0x17]]),
            used_size: u32::from_le_bytes([buf[0x18], buf[0x19], buf[0x1A], buf[0x1B]]),
            base_record: u64::from_le_bytes(
                buf[0x20..0x28]
                    .try_into()
                    .map_err(|_| Error::Corrupt("base record"))?,
            ) & 0x0000_FFFF_FFFF_FFFF,
            data: buf,
        })
    }

    pub fn in_use(&self) -> bool {
        self.flags & 0x0001 != 0
    }

    /// True when this record only holds attributes for another record (F-229).
    pub fn is_extension(&self) -> bool {
        self.in_use() && self.base_record != 0 && self.base_record != self.number
    }

    /// Undo the update-sequence protection in place, verifying every sector marker.
    ///
    /// Write paths call this to obtain the record's true bytes, patch a field, then `refix`.
    pub fn unfix(buf: &mut [u8], sector_size: u32) -> Result<()> {
        if buf.len() < 0x30 || &buf[0..4] != MAGIC {
            return Err(Error::Corrupt("record magic is not FILE"));
        }
        let usa_off = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        let usa_count = u16::from_le_bytes([buf[6], buf[7]]) as usize;
        let expected = 1 + buf.len() / sector_size as usize;
        if usa_count != expected {
            return Err(Error::Corrupt(
                "update sequence count does not match record size",
            ));
        }
        if usa_off + usa_count * 2 > buf.len() {
            return Err(Error::Corrupt("update sequence array out of bounds"));
        }
        let usn = [buf[usa_off], buf[usa_off + 1]];
        for i in 1..usa_count {
            let sector_end = i * sector_size as usize;
            if sector_end > buf.len() {
                return Err(Error::Corrupt("sector end past record"));
            }
            let marker = [buf[sector_end - 2], buf[sector_end - 1]];
            if marker != usn {
                return Err(Error::Corrupt("update sequence mismatch"));
            }
            let saved = [buf[usa_off + i * 2], buf[usa_off + i * 2 + 1]];
            buf[sector_end - 2] = saved[0];
            buf[sector_end - 1] = saved[1];
        }
        Ok(())
    }

    /// Protect a freshly built record: choose a USN, save each sector's last two bytes into the
    /// update-sequence array, then write the USN in their place.
    ///
    /// `refix` cannot do this — it assumes the array already holds the saved bytes, which is only
    /// true for a buffer that came out of `unfix`. Running `refix` on a new record silently
    /// replaced real bytes with zeros at every sector boundary.
    pub fn protect(buf: &mut [u8], sector_size: u32, usn: u16) -> Result<()> {
        let usa_off = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        let usa_count = u16::from_le_bytes([buf[6], buf[7]]) as usize;
        let expected = 1 + buf.len() / sector_size as usize;
        if usa_count != expected || usa_off + usa_count * 2 > buf.len() {
            return Err(Error::Corrupt(
                "update sequence array is not usable for writing",
            ));
        }
        let marker = usn.to_le_bytes();
        buf[usa_off..usa_off + 2].copy_from_slice(&marker);
        for i in 1..usa_count {
            let end = i * sector_size as usize;
            if end > buf.len() {
                return Err(Error::Corrupt("sector end past record"));
            }
            let saved = [buf[end - 2], buf[end - 1]];
            buf[usa_off + i * 2] = saved[0];
            buf[usa_off + i * 2 + 1] = saved[1];
            buf[end - 2] = marker[0];
            buf[end - 1] = marker[1];
        }
        Ok(())
    }

    /// Re-apply the update-sequence protection after patching. The USN itself is unchanged,
    /// so re-protection restores exactly the bytes `unfix` removed.
    pub fn refix(buf: &mut [u8], sector_size: u32) -> Result<()> {
        let usa_off = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        let usa_count = u16::from_le_bytes([buf[6], buf[7]]) as usize;
        let expected = 1 + buf.len() / sector_size as usize;
        if usa_count != expected || usa_off + usa_count * 2 > buf.len() {
            return Err(Error::Corrupt(
                "update sequence array is not usable for writing",
            ));
        }
        let usn = [buf[usa_off], buf[usa_off + 1]];
        for i in 1..usa_count {
            let sector_end = i * sector_size as usize;
            if sector_end > buf.len() {
                return Err(Error::Corrupt("sector end past record"));
            }
            buf[sector_end - 2] = usn[0];
            buf[sector_end - 1] = usn[1];
        }
        Ok(())
    }

    pub fn is_dir(&self) -> bool {
        self.flags & 0x0002 != 0
    }

    pub fn attributes(&self) -> Result<Vec<Attribute<'_>>> {
        let off = u16::from_le_bytes([self.data[0x14], self.data[0x15]]) as usize;
        let end = (self.used_size as usize).min(self.data.len());
        if off < 0x30 || off >= end {
            return Err(Error::Corrupt("attribute area offset invalid"));
        }
        attr::parse_all(&self.data[off..end])
    }

    /// First unnamed attribute of `type_code` (NTFS semantics: unnamed is the default stream).
    pub fn attr(&self, type_code: u32) -> Result<Option<Attribute<'_>>> {
        Ok(self
            .attributes()?
            .into_iter()
            .find(|a| a.type_code == type_code && a.name.is_none()))
    }

    pub fn attrs(&self, type_code: u32) -> Result<Vec<Attribute<'_>>> {
        Ok(self
            .attributes()?
            .into_iter()
            .filter(|a| a.type_code == type_code)
            .collect())
    }

    /// The name Windows gives every directory index attribute (F-609).
    pub const INDEX_NAME: &'static str = "$I30";

    /// One directory index attribute: `$INDEX_ROOT`, `$INDEX_ALLOCATION`, or the index `$BITMAP`.
    ///
    /// Windows always names these `$I30`, and a real volume it formatted carries the name. Nothing
    /// in the format requires it — a name-less index attribute is legal and is what this crate's
    /// own writer used to emit — so both spellings resolve, named first. Looking only for the
    /// unnamed form made every real Windows volume look like a directory with no index (F-609).
    pub fn index_attr(&self, type_code: u32) -> Result<Option<Attribute<'_>>> {
        let all = self.attributes()?;
        let mut fallback = None;
        for a in all.into_iter().filter(|a| a.type_code == type_code) {
            match a.name.as_deref() {
                Some(Self::INDEX_NAME) => return Ok(Some(a)),
                None => fallback = Some(a),
                Some(_) => {}
            }
        }
        Ok(fallback)
    }

    /// The Win32 (or best available) file name for this record.
    pub fn file_name(&self) -> Result<Option<FileName>> {
        let mut fallback = None;
        for a in self.attrs(ATTR_FILE_NAME)? {
            if let Value::Resident(v) = a.value {
                let name = FileName::parse(v)?;
                // namespace: 0 POSIX, 1 Win32, 2 DOS, 3 Win32+DOS
                if name.namespace == 1 || name.namespace == 3 {
                    return Ok(Some(name));
                }
                fallback.get_or_insert(name);
            }
        }
        Ok(fallback)
    }

    /// Unnamed `$DATA` stream, if any.
    pub fn data_attr(&self) -> Result<Option<Attribute<'_>>> {
        self.attr(ATTR_DATA)
    }
}

/// Reads records out of the volume's `$MFT` stream.
pub struct Mft {
    dev: Arc<dyn BlockDevice>,
    runs: Vec<DataRun>,
    record_size: u32,
    sector_size: u32,
    cluster_size: u32,
}

impl Mft {
    pub fn new(
        dev: Arc<dyn BlockDevice>,
        runs: Vec<DataRun>,
        record_size: u32,
        sector_size: u32,
        cluster_size: u32,
    ) -> Self {
        Self {
            dev,
            runs,
            record_size,
            sector_size,
            cluster_size,
        }
    }

    pub fn record_size(&self) -> u32 {
        self.record_size
    }

    pub fn runs(&self) -> &[DataRun] {
        &self.runs
    }

    /// Bytes covered by the `$MFT` data runs.
    fn stream_bytes(&self) -> u64 {
        crate::runlist::total_clusters(&self.runs) * self.cluster_size as u64
    }

    /// Records the `$MFT` stream can hold (records past the end are not created records).
    pub fn record_capacity(&self) -> u64 {
        self.stream_bytes() / self.record_size as u64
    }

    /// Device byte offset of a record, for the write path.
    pub fn record_offset(&self, number: u64) -> Result<u64> {
        let off = number
            .checked_mul(self.record_size as u64)
            .ok_or(Error::Corrupt("record offset overflow"))?;
        if off + self.record_size as u64 > self.stream_bytes() {
            return Err(Error::NotFound);
        }
        crate::runlist::map_offset(&self.runs, self.cluster_size, off)
            .ok_or(Error::Corrupt("$MFT record sits in an unmapped run"))
    }

    /// Raw (still fixup-protected) record bytes plus their device offset.
    ///
    /// Mutations patch a copy of this buffer and stage it through the WAL (F-401); nothing
    /// writes a record that did not come from here.
    pub fn read_record_raw(&self, number: u64) -> Result<(u64, Vec<u8>)> {
        let off = number
            .checked_mul(self.record_size as u64)
            .ok_or(Error::Corrupt("record offset overflow"))?;
        let dev_off = self.record_offset(number)?;
        let mut buf = vec![0u8; self.record_size as usize];
        read_runs(&*self.dev, &self.runs, self.cluster_size, off, &mut buf)?;
        Ok((dev_off, buf))
    }

    pub fn record(&self, number: u64) -> Result<Record> {
        let off = number
            .checked_mul(self.record_size as u64)
            .ok_or(Error::Corrupt("record offset overflow"))?;
        if off + self.record_size as u64 > self.stream_bytes() {
            return Err(Error::NotFound);
        }
        let mut buf = vec![0u8; self.record_size as usize];
        read_runs(&*self.dev, &self.runs, self.cluster_size, off, &mut buf)?;
        Record::parse(buf, number, self.sector_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attr::{ATTR_INDEX_ALLOCATION, ATTR_INDEX_ROOT};

    /// A resident attribute carrying a UTF-16 name, the shape Windows writes for `$I30`.
    fn named_resident(type_code: u32, name: &str, value: &[u8]) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut a = vec![0u8; 0x18];
        a[0..4].copy_from_slice(&type_code.to_le_bytes());
        a[9] = units.len() as u8;
        a[0x0A..0x0C].copy_from_slice(&0x18u16.to_le_bytes());
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&(0x18u16 + (units.len() as u16) * 2).to_le_bytes());
        for u in &units {
            a.extend_from_slice(&u.to_le_bytes());
        }
        a.extend_from_slice(value);
        a.resize((a.len() + 7) & !7, 0);
        let len = a.len() as u32;
        a[4..8].copy_from_slice(&len.to_le_bytes());
        a
    }

    fn unnamed_resident(type_code: u32, value: &[u8]) -> Vec<u8> {
        let mut a = vec![0u8; 0x18];
        a[0..4].copy_from_slice(&type_code.to_le_bytes());
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
        a.extend_from_slice(value);
        a.resize((a.len() + 7) & !7, 0);
        let len = a.len() as u32;
        a[4..8].copy_from_slice(&len.to_le_bytes());
        a
    }

    /// One directory record whose index attributes carry the name Windows gives them (F-609).
    fn dir_record(named: bool) -> Record {
        let size = 1024usize;
        let sector = 512usize;
        let mut buf = vec![0u8; size];
        buf[0..4].copy_from_slice(b"FILE");
        buf[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        buf[6..8].copy_from_slice(&3u16.to_le_bytes());
        buf[0x10..0x12].copy_from_slice(&1u16.to_le_bytes());
        buf[0x12..0x14].copy_from_slice(&1u16.to_le_bytes());
        buf[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        buf[0x16..0x18].copy_from_slice(&3u16.to_le_bytes()); // in use | directory
        buf[0x18..0x1C].copy_from_slice(&(size as u32).to_le_bytes());
        buf[0x1C..0x20].copy_from_slice(&(size as u32).to_le_bytes());
        buf[0x28..0x2A].copy_from_slice(&3u16.to_le_bytes());

        // An index root naming the tree `$I30`, exactly as a Windows volume stores it.
        let root = if named {
            named_resident(ATTR_INDEX_ROOT, "$I30", &[0u8; 16])
        } else {
            unnamed_resident(ATTR_INDEX_ROOT, &[0u8; 16])
        };
        let mut o = 0x38;
        for attr in [root, unnamed_resident(ATTR_INDEX_ALLOCATION, &[0u8; 8])] {
            buf[o..o + attr.len()].copy_from_slice(&attr);
            o += attr.len();
        }
        buf[o..o + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

        // Update-sequence fixups: the last two bytes of each sector hold the sequence number.
        let sectors = size / sector;
        for i in 0..sectors {
            let end = (i + 1) * sector;
            buf[end - 2..end].copy_from_slice(&1u16.to_le_bytes());
            buf[0x30 + i * 2..0x30 + i * 2 + 2].copy_from_slice(&1u16.to_le_bytes());
        }
        let used = (o + 8) as u32;
        buf[0x18..0x1C].copy_from_slice(&used.to_le_bytes());
        let _ = sector;
        Record::parse(buf, 5, 512).expect("the record parses")
    }

    /// Real volumes name every index attribute `$I30`; ours used to leave them unnamed. Both
    /// spellings have to resolve, or a disk Windows formatted reads as "no $INDEX_ROOT".
    #[test]
    fn t_609_an_index_attribute_is_found_by_its_windows_name_or_its_absence() {
        let named = dir_record(true);
        assert!(
            named.index_attr(ATTR_INDEX_ROOT).unwrap().is_some(),
            "a named $INDEX_ROOT is the usual case and must resolve"
        );
        assert!(
            named.attr(ATTR_INDEX_ROOT).unwrap().is_none(),
            "the unnamed lookup is exactly what failed on a real volume"
        );
        let named_attr = named.index_attr(ATTR_INDEX_ROOT).unwrap().unwrap();
        assert_eq!(named_attr.name.as_deref(), Some("$I30"));

        let bare = dir_record(false);
        assert!(
            bare.index_attr(ATTR_INDEX_ROOT).unwrap().is_some(),
            "a name-less index attribute is legal and still resolves"
        );
        assert!(bare.index_attr(ATTR_INDEX_ALLOCATION).unwrap().is_some());
    }
}
