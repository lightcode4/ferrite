//! The write path for Part 2: allocation, record rebuilds, namespace mutations.
//!
//! Every mutation here is one transaction: the bytes it changes are staged, the log records their
//! before-images, and the commit applies them in order. A crash therefore lands on the old state
//! or the new one, never in between (F-404).
//!
//! Deliberate v1 limits, so the code stays honest instead of pretending:
//! - a file's content is rebuilt rather than extended in place (correct, simple; F-302's
//!   in-place extent growth replaces this);
//! - an insert into a directory whose `$INDEX_ROOT` has spilled to INDX blocks is refused, since
//!   the B-tree split is not implemented yet;
//! - `$MFT` record allocation scans record headers for a free slot; the `$MFT::$BITMAP` stream is
//!   not maintained yet (noted in AGENTS.md as a Part 2 gap).

use crate::attr::{ATTR_DATA, ATTR_FILE_NAME, ATTR_INDEX_ROOT, ATTR_STANDARD_INFORMATION};
use crate::blockdev::{read_runs, BlockDevice};
use crate::error::{Error, Result};
use crate::index::{self, IndexEntry, ROOT_HEADER_OFF};
use crate::mft::{FILE_ATTR_ARCHIVE, Record};
use crate::name;
use crate::runlist::{self, DataRun};
use crate::volume::Volume;

/// Resident data above this size goes to clusters. A record is 1 KiB and the other attributes
/// need room, so anything close to a full record must be non-resident.
const RESIDENT_LIMIT: usize = 600;

const MASK48: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Cluster allocator over the volume's `$Bitmap`, plus the staged bitmap image.
pub struct Allocator {
    bits: Vec<u8>,
    cluster_size: u32,
    cluster_count: u64,
    dirty: bool,
}

impl Allocator {
    pub fn load(vol: &Volume) -> Result<Self> {
        let info = vol.info()?;
        Ok(Self {
            bits: vol.bitmap_stream()?,
            cluster_size: info.cluster_size,
            cluster_count: info.cluster_count,
            dirty: false,
        })
    }

    fn used(&self, lcn: u64) -> bool {
        let byte = (lcn / 8) as usize;
        self.bits.get(byte).is_some_and(|b| b & (1 << (lcn % 8)) != 0)
    }

    fn set(&mut self, lcn: u64, used: bool) {
        let byte = (lcn / 8) as usize;
        if let Some(b) = self.bits.get_mut(byte) {
            if used {
                *b |= 1 << (lcn % 8);
            } else {
                *b &= !(1 << (lcn % 8));
            }
            self.dirty = true;
        }
    }

    /// Allocate `clusters` contiguous-enough free clusters, returning runs (never sparse).
    pub fn alloc(&mut self, clusters: u64) -> Result<Vec<DataRun>> {
        if clusters == 0 {
            return Ok(Vec::new());
        }
        let mut runs: Vec<DataRun> = Vec::new();
        let mut done = 0u64;
        let mut vcn = 0u64;
        let mut lcn_cursor = 0u64;
        while done < clusters {
            let Some(start) = (lcn_cursor..self.cluster_count).find(|l| !self.used(*l)) else {
                return Err(Error::InvalidArg("volume is full".into()));
            };
            let mut len = 1u64;
            while start + len < self.cluster_count && !self.used(start + len) {
                len += 1;
            }
            let take = len.min(clusters - done);
            for l in start..start + take {
                self.set(l, true);
            }
            runs.push(DataRun { vcn, lcn: Some(start), length: take });
            vcn += take;
            done += take;
            lcn_cursor = start + take;
        }
        Ok(runs)
    }

    /// Mark an extents list free again.
    pub fn free(&mut self, runs: &[DataRun]) {
        for r in runs {
            if let Some(lcn) = r.lcn {
                for l in lcn..lcn + r.length {
                    self.set(l, false);
                }
            }
        }
    }

    pub fn took_changes(&self) -> bool {
        self.dirty
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bits
    }

    pub fn cluster_size(&self) -> u32 {
        self.cluster_size
    }
}

/// The namespace mutations Part 2 needs, each one transaction.
pub struct Writer<'a> {
    vol: &'a Volume,
}

/// What a staged write will do to the disk.
struct Plan {
    writes: Vec<(u64, Vec<u8>)>,
    freed: Vec<DataRun>,
}

impl<'a> Writer<'a> {
    pub fn new(vol: &'a Volume) -> Self {
        Self { vol }
    }

    /// Create a file in `dir_path`. Returns its record number.
    pub fn create_file(&self, dir_path: &str, file_name: &str, data: &[u8]) -> Result<u64> {
        let parent = self.vol.lookup(dir_path)?;
        if !parent.is_dir {
            return Err(Error::NotDir);
        }
        let child_path = join(dir_path, file_name);
        if self.vol.lookup(&child_path).is_ok() {
            return Err(Error::InvalidArg(format!("{file_name} already exists")));
        }

        let number = self.free_record()?;
        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan { writes: Vec::new(), freed: Vec::new() };
        let data_attr = self.build_data_attr(data, &mut alloc, &mut plan)?;
        let alloc_size = if data.len() <= RESIDENT_LIMIT { 0 } else { alloc_bytes(data.len(), alloc.cluster_size()) };

        let units = name::to_storage(file_name).map_err(|_| Error::InvalidArg("invalid file name".into()))?;
        let times = now_filetime();
        let rec = assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            number,
            1,
            1,
            &[
                std_info_attr(times, FILE_ATTR_ARCHIVE),
                file_name_attr(parent.record, &units, alloc_size, data.len() as u64, FILE_ATTR_ARCHIVE, times),
                data_attr,
            ],
        )?;

        let parent_raw = self.parent_with_entry(
            parent.record,
            IndexEntry {
                file_ref: number,
                name: crate::mft::FileName {
                    parent: parent.record,
                    name: units,
                    name_string: String::new(),
                    namespace: 3,
                    flags: FILE_ATTR_ARCHIVE,
                    alloc_size,
                    size: data.len() as u64,
                    created: times,
                    modified: times,
                    mft_modified: times,
                    accessed: times,
                },
                child_vcn: None,
                is_last: false,
            },
            true,
        )?;

        self.commit(number, &rec, Some((parent.record, &parent_raw)), &alloc, plan)?;
        Ok(number)
    }

    /// Remove a file (or empty directory) and free what it owned.
    pub fn unlink(&self, path: &str) -> Result<()> {
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() && !self.vol.list(path)?.is_empty() {
            return Err(Error::InvalidArg("directory is not empty".into()));
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut freed = Vec::new();
        if let Some(data) = rec.data_attr()? {
            if let crate::attr::Value::NonResident(nr) = &data.value {
                alloc.free(&nr.runs);
                freed.extend(nr.runs.clone());
            }
        }

        // Clear the record in place: same slot, no attributes, not in use.
        let cleared = assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            entry.record,
            rec.sequence,
            0,
            &[],
        )?;

        let parent_raw = self.parent_with_entry(
            entry.parent,
            IndexEntry {
                file_ref: entry.record,
                name: self.file_name_of(&rec)?,
                child_vcn: None,
                is_last: false,
            },
            false,
        )?;

        let plan = Plan { writes: Vec::new(), freed };
        self.commit(entry.record, &cleared, Some((entry.parent, &parent_raw)), &alloc, plan)
    }

    /// Append bytes to a file.
    pub fn append(&self, path: &str, data: &[u8]) -> Result<()> {
        let mut content = self.vol.read_file(path)?;
        content.extend_from_slice(data);
        self.rewrite(path, &content)
    }

    /// Resize a file. Growing writes zeros (sparse growth arrives with F-305).
    pub fn truncate(&self, path: &str, size: u64) -> Result<()> {
        let mut content = self.vol.read_file(path)?;
        content.resize(size as usize, 0);
        self.rewrite(path, &content)
    }

    fn rewrite(&self, path: &str, content: &[u8]) -> Result<()> {
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() {
            return Err(Error::InvalidArg("path is a directory".into()));
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan { writes: Vec::new(), freed: Vec::new() };
        if let Some(data) = rec.data_attr()? {
            if let crate::attr::Value::NonResident(nr) = &data.value {
                alloc.free(&nr.runs);
                plan.freed = nr.runs.clone();
            }
        }

        let data_attr = self.build_data_attr(content, &mut alloc, &mut plan)?;
        let alloc_size = if content.len() <= RESIDENT_LIMIT {
            0
        } else {
            alloc_bytes(content.len(), alloc.cluster_size())
        };
        let fn_attr = self.file_name_of(&rec)?;
        let updated_key = IndexEntry {
            file_ref: entry.record,
            name: crate::mft::FileName {
                alloc_size,
                size: content.len() as u64,
                ..fn_attr
            },
            child_vcn: None,
            is_last: false,
        };

        let times = now_filetime();
        let rebuilt = assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            entry.record,
            rec.sequence,
            rec.flags,
            &[
                std_info_attr(times, FILE_ATTR_ARCHIVE),
                file_name_attr(
                    entry.parent,
                    &self.file_name_units(&rec)?,
                    alloc_size,
                    content.len() as u64,
                    rec.flags as u32,
                    times,
                ),
                data_attr,
            ],
        )?;

        let parent_raw = self.parent_with_entry(entry.parent, updated_key, true)?;
        self.commit(entry.record, &rebuilt, Some((entry.parent, &parent_raw)), &alloc, plan)
    }

    /// Stage everything and commit as one transaction.
    fn commit(
        &self,
        record_no: u64,
        record_bytes: &[u8],
        parent: Option<(u64, &[u8])>,
        alloc: &Allocator,
        plan: Plan,
    ) -> Result<()> {
        let mut txn = self.vol.txn()?;

        // 1. Clusters for the new content, then the bitmap that blesses them.
        for (off, bytes) in &plan.writes {
            txn.write(*off, bytes)?;
        }
        if alloc.took_changes() {
            let runs = self.vol.bitmap_runs()?;
            let mut buf = alloc.bytes().to_vec();
            if let Some(super_block) = split_bitmap(&mut buf, self.vol, &runs)? {
                txn.write(super_block.0, &super_block.1)?;
            }
        }

        // 2. The record itself.
        let off = self.vol.mft_record_offset(record_no)?;
        txn.write(off, record_bytes)?;

        // 3. The parent's index, so the name resolves.
        if let Some((parent_no, parent_bytes)) = parent {
            let poff = self.vol.mft_record_offset(parent_no)?;
            txn.write(poff, parent_bytes)?;
        }

        txn.commit()
    }

    fn build_data_attr(
        &self,
        content: &[u8],
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<Vec<u8>> {
        if content.is_empty() {
            return Ok(resident_attr(ATTR_DATA, &[]));
        }
        if content.len() <= RESIDENT_LIMIT {
            return Ok(resident_attr(ATTR_DATA, content));
        }

        let cs = alloc.cluster_size() as u64;
        let clusters = (content.len() as u64).div_ceil(cs);
        let runs = alloc.alloc(clusters)?;
        // Stage the bytes cluster by cluster so the content is durable in the same transaction.
        for run in &runs {
            let lcn = run.lcn.expect("allocator never returns sparse runs");
            let start = run.vcn * cs;
            let end = ((run.vcn + run.length) * cs).min(content.len() as u64);
            let mut chunk = vec![0u8; (run.length * cs) as usize];
            if start < content.len() as u64 {
                chunk[..(end - start) as usize]
                    .copy_from_slice(&content[start as usize..end as usize]);
            }
            plan.writes.push((lcn * cs, chunk));
        }
        let alloc_size = clusters * cs;
        Ok(nonresident_attr(&runs, alloc_size, content.len() as u64, content.len() as u64))
    }

    /// Rebuild the parent's `$INDEX_ROOT` with `entry` inserted (or removed).
    fn parent_with_entry(&self, parent: u64, entry: IndexEntry, insert: bool) -> Result<Vec<u8>> {
        let raw = self.vol.mft_record_raw(parent)?;
        let rec = self.vol.record(parent)?;
        let root = rec
            .attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?;
        let value = match &root.value {
            crate::attr::Value::Resident(v) => *v,
            crate::attr::Value::NonResident(_) => {
                return Err(Error::Corrupt("$INDEX_ROOT must be resident"))
            }
        };
        let flags = u8::from(value.len() > 0x1C && value[0x1C] & 1 != 0);
        if flags == 1 {
            return Err(Error::Unsupported(
                "directory index has spilled to INDX blocks; split is not implemented",
            ));
        }

        let mut entries = index::parse_block(value, ROOT_HEADER_OFF)?;
        let target_units = &entry.name.name;
        // A rewrite of an existing file replaces its own key, so drop same-name/same-record
        // entries first; anything else with this name is a genuine conflict.
        entries.retain(|e| {
            e.is_last
                || !(self.vol.upcase().cmp_name(&e.name.name, target_units).is_eq()
                    && e.file_ref == entry.file_ref)
        });
        if insert {
            if entries.iter().any(|e| {
                !e.is_last && self.vol.upcase().cmp_name(&e.name.name, target_units).is_eq()
            }) {
                return Err(Error::InvalidArg("name already exists in this directory".into()));
            }
            let pos = entries
                .iter()
                .position(|e| {
                    e.is_last || self.vol.upcase().cmp_name(&e.name.name, target_units).is_gt()
                })
                .unwrap_or(entries.len());
            entries.insert(pos, entry);
        }

        let rebuilt = rebuild_index_root(value, &entries)?;
        let attrs = replace_resident(raw, ATTR_INDEX_ROOT, rebuilt)?;
        assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            parent,
            rec.sequence,
            rec.flags,
            &attrs,
        )
    }

    fn file_name_of(&self, rec: &Record) -> Result<crate::mft::FileName> {
        rec.file_name()?
            .ok_or(Error::Corrupt("record has no $FILE_NAME"))
    }

    fn file_name_units(&self, rec: &Record) -> Result<Vec<u16>> {
        Ok(self.file_name_of(rec)?.name)
    }

    /// First record slot from 16 upward that is not in use.
    fn free_record(&self) -> Result<u64> {
        let capacity = self.vol.info()?.record_capacity;
        for n in 16..capacity {
            let raw = self.vol.mft_record_raw(n)?;
            if &raw[0..4] != b"FILE" {
                return Ok(n);
            }
            let rec = Record::parse(raw, n, self.vol.sector_size())?;
            if !rec.in_use() {
                return Ok(n);
            }
        }
        Err(Error::InvalidArg("$MFT is full".into()))
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn alloc_bytes(len: usize, cluster: u32) -> u64 {
    (len as u64).div_ceil(cluster as u64) * cluster as u64
}

/// Truncate/extend the bitmap buffer to the volume's real length and return the run that holds
/// the changed prefix, as `(device offset, bytes)` for the whole stream.
fn split_bitmap(
    buf: &mut Vec<u8>,
    vol: &Volume,
    runs: &[DataRun],
) -> Result<Option<(u64, Vec<u8>)>> {
    let info = vol.info()?;
    let needed = (info.cluster_count as usize).div_ceil(8);
    buf.resize(needed, 0);
    let first = runs.first().ok_or(Error::Corrupt("$Bitmap has no runs"))?;
    let lcn = first.lcn.ok_or(Error::Corrupt("$Bitmap starts with a hole"))?;
    let _ = runs;
    Ok(Some((lcn * info.cluster_size as u64, buf.clone())))
}

/// Time in FILETIME units (100 ns since 1601), taken from the system clock.
fn now_filetime() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 / 100)
        .unwrap_or(0);
    unix + 116_444_736_000_000_000
}

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

fn resident_attr(type_code: u32, value: &[u8]) -> Vec<u8> {
    let mut a = vec![0u8; 0x18];
    a[0..4].copy_from_slice(&type_code.to_le_bytes());
    a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
    a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
    a.extend_from_slice(value);
    a.resize(align8(a.len()), 0);
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

fn nonresident_attr(runs: &[DataRun], alloc: u64, size: u64, init: u64) -> Vec<u8> {
    let segments: Vec<(Option<u64>, u64)> = runs.iter().map(|r| (r.lcn, r.length)).collect();
    let encoded = runlist::encode(&segments);
    let mut a = vec![0u8; 0x40];
    a[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
    a[8] = 1;
    a[0x0A..0x0C].copy_from_slice(&0x40u16.to_le_bytes());
    let last_vcn = runlist::total_clusters(runs).saturating_sub(1);
    a[0x18..0x20].copy_from_slice(&last_vcn.to_le_bytes());
    a[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
    a[0x28..0x30].copy_from_slice(&alloc.to_le_bytes());
    a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    a[0x38..0x40].copy_from_slice(&init.to_le_bytes());
    a.extend_from_slice(&encoded);
    a.resize(align8(a.len()), 0);
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

fn std_info_attr(times: u64, flags: u32) -> Vec<u8> {
    let mut v = vec![0u8; 0x48];
    for i in 0..4 {
        v[i * 8..i * 8 + 8].copy_from_slice(&times.to_le_bytes());
    }
    v[0x20..0x24].copy_from_slice(&flags.to_le_bytes());
    resident_attr(ATTR_STANDARD_INFORMATION, &v)
}

fn file_name_attr(
    parent: u64,
    units: &[u16],
    alloc: u64,
    size: u64,
    flags: u32,
    times: u64,
) -> Vec<u8> {
    let mut v = vec![0u8; 0x42];
    let parent_ref = (parent & MASK48) | (1u64 << 48);
    v[0..8].copy_from_slice(&parent_ref.to_le_bytes());
    for i in 0..4 {
        v[8 + i * 8..8 + i * 8 + 8].copy_from_slice(&times.to_le_bytes());
    }
    v[0x28..0x30].copy_from_slice(&alloc.to_le_bytes());
    v[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    v[0x38..0x3C].copy_from_slice(&flags.to_le_bytes());
    v[0x40] = units.len() as u8;
    v[0x41] = 3;
    for u in units {
        v.extend_from_slice(&u.to_le_bytes());
    }
    resident_attr(ATTR_FILE_NAME, &v)
}

/// Build a FILE record from raw attribute blobs.
fn assemble(
    record_size: u32,
    sector_size: u32,
    number: u64,
    sequence: u16,
    flags: u16,
    attrs: &[Vec<u8>],
) -> Result<Vec<u8>> {
    let size = record_size as usize;
    let mut buf = vec![0u8; size];
    buf[0..4].copy_from_slice(b"FILE");
    let usa_off = 0x30usize;
    let usa_count = 1 + size / sector_size as usize;
    buf[4..6].copy_from_slice(&(usa_off as u16).to_le_bytes());
    buf[6..8].copy_from_slice(&(usa_count as u16).to_le_bytes());
    buf[0x10..0x12].copy_from_slice(&sequence.to_le_bytes());
    buf[0x12..0x14].copy_from_slice(&1u16.to_le_bytes());
    let mut off = 0x38usize;
    buf[0x14..0x16].copy_from_slice(&(off as u16).to_le_bytes());
    buf[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
    buf[0x1C..0x20].copy_from_slice(&record_size.to_le_bytes());
    for a in attrs {
        if off + a.len() > size - 8 {
            return Err(Error::InvalidArg(format!(
                "record {number} cannot hold this content in {:?}-byte records",
                record_size
            )));
        }
        buf[off..off + a.len()].copy_from_slice(a);
        off += a.len();
    }
    buf[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    off += 4;
    buf[0x18..0x1C].copy_from_slice(&(off as u32).to_le_bytes());
    buf[0x28..0x2A].copy_from_slice(&(attrs.len() as u16 + 1).to_le_bytes());
    Record::refix(&mut buf, sector_size)?;
    Ok(buf)
}

/// Replace one resident attribute's value in a record, rebuilding the attribute chain.
fn replace_resident(raw: Vec<u8>, type_code: u32, value: Vec<u8>) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    let mut off = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let mut replaced = false;
    while off + 8 <= raw.len() {
        let t = u32::from_le_bytes(raw[off..off + 4].try_into().map_err(|_| Error::Corrupt("attr"))?);
        if t == 0xFFFF_FFFF {
            break;
        }
        let len = u32::from_le_bytes(raw[off + 4..off + 8].try_into().map_err(|_| Error::Corrupt("attr"))?)
            as usize;
        if len < 0x18 || off + len > raw.len() {
            return Err(Error::Corrupt("attribute chain is broken"));
        }
        if t == type_code && !replaced {
            out.push(resident_attr(type_code, &value));
            replaced = true;
        } else {
            out.push(raw[off..off + len].to_vec());
        }
        off += len;
    }
    if !replaced {
        return Err(Error::Corrupt("attribute to replace is missing"));
    }
    Ok(out)
}

/// Re-encode an index root with a new entry list.
fn rebuild_index_root(original: &[u8], entries: &[IndexEntry]) -> Result<Vec<u8>> {
    let header_len = 0x20usize;
    let mut value = original[..header_len.min(original.len())].to_vec();
    value.resize(header_len, 0);
    let mut encoded = Vec::new();
    for e in entries {
        encoded.extend_from_slice(&encode_index_entry(e)?);
    }
    let index_len = encoded.len() as u32;
    value[0x14..0x18].copy_from_slice(&index_len.to_le_bytes());
    let alloc = (original.len().max(header_len + encoded.len()) - header_len) as u32;
    value[0x18..0x1C].copy_from_slice(&alloc.to_le_bytes());
    value[0x1C] = 0; // still resident: no allocation flag
    value.extend_from_slice(&encoded);
    Ok(value)
}

fn encode_index_entry(e: &IndexEntry) -> Result<Vec<u8>> {
    let mut v = vec![0u8; 16];
    let file_ref = (e.file_ref & MASK48) | (1u64 << 48);
    v[0..8].copy_from_slice(&file_ref.to_le_bytes());
    if e.is_last {
        v[8..10].copy_from_slice(&16u16.to_le_bytes());
        v[10..12].copy_from_slice(&0u16.to_le_bytes());
        let flags: u16 = if e.child_vcn.is_some() { 0x0003 } else { 0x0002 };
        v[12..14].copy_from_slice(&flags.to_le_bytes());
        if let Some(vcn) = e.child_vcn {
            v.extend_from_slice(&vcn.to_le_bytes());
        }
        return Ok(v);
    }
    let units = &e.name.name;
    let mut key = vec![0u8; 0x42];
    let parent_ref = (e.name.parent & MASK48) | (1u64 << 48);
    key[0..8].copy_from_slice(&parent_ref.to_le_bytes());
    key[0x08..0x10].copy_from_slice(&e.name.created.to_le_bytes());
    key[0x10..0x18].copy_from_slice(&e.name.modified.to_le_bytes());
    key[0x18..0x20].copy_from_slice(&e.name.mft_modified.to_le_bytes());
    key[0x20..0x28].copy_from_slice(&e.name.accessed.to_le_bytes());
    key[0x28..0x30].copy_from_slice(&e.name.alloc_size.to_le_bytes());
    key[0x30..0x38].copy_from_slice(&e.name.size.to_le_bytes());
    key[0x38..0x3C].copy_from_slice(&e.name.flags.to_le_bytes());
    key[0x40] = units.len() as u8;
    key[0x41] = e.name.namespace;
    for u in units {
        key.extend_from_slice(&u.to_le_bytes());
    }
    let total = align8(16 + key.len());
    v[8..10].copy_from_slice(&(total as u16).to_le_bytes());
    v[10..12].copy_from_slice(&(key.len() as u16).to_le_bytes());
    let flags: u16 = if e.child_vcn.is_some() { 0x0001 } else { 0x0000 };
    v[12..14].copy_from_slice(&flags.to_le_bytes());
    v.extend_from_slice(&key);
    v.resize(total, 0);
    Ok(v)
}

/// A view of the volume's content read back through `read_runs`, for tests inside this module.
#[allow(dead_code)]
fn read_attr_runs(dev: &dyn BlockDevice, runs: &[DataRun], cs: u32, len: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
    read_runs(dev, runs, cs, 0, &mut buf)?;
    Ok(buf)
}
