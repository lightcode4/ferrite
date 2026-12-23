//! The write path for Part 2: allocation, record rebuilds, namespace mutations.
//!
//! Every mutation here is one transaction: the bytes it changes are staged, the log records their
//! before-images, and the commit applies them in order. A crash therefore lands on the old state
//! or the new one, never in between (F-404).
//!
//! What it does now: appends and overwrites extend a file's run list in place, `$MFT` grows by
//! new extents when its record slots run out, and a directory whose `$INDEX_ROOT` overflows packs
//! its keys into `$INDEX_ALLOCATION` blocks and folds them back when entries go away.
//!
//! Deliberate v1 limits, so the code stays honest instead of pretending:
//! - a directory index is re-packed from scratch on every mutation, and splits into a flat
//!   same-level chain rather than a real B-tree; the cost is F-308's problem;
//! - `$MFT` record allocation scans record headers for a free slot; the `$MFT::$BITMAP` stream is
//!   not maintained yet (noted in AGENTS.md as a Part 2 gap);
//! - `truncate` still rebuilds a file's content instead of trimming its run list (F-305).

use crate::attr::{
    ATTR_ATTRIBUTE_LIST, ATTR_BITMAP, ATTR_DATA, ATTR_FILE_NAME, ATTR_INDEX_ALLOCATION,
    ATTR_INDEX_ROOT, ATTR_REPARSE_POINT, ATTR_STANDARD_INFORMATION,
};
use crate::blockdev::{BlockDevice, read_runs};
use crate::error::{Error, Result};
use crate::index::{self, INDX_HEADER_OFF, IndexEntry, ROOT_HEADER_OFF};
use crate::mft::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, RECORD_FLAG_DIRECTORY, RECORD_FLAG_IN_USE, Record,
};
use crate::name;
use crate::runlist::{self, DataRun};
use crate::volume::Volume;

/// Resident data above this size goes to clusters. A record is 1 KiB and the other attributes
/// need room, so anything close to a full record must be non-resident.
const RESIDENT_LIMIT: usize = 600;

/// How much to extend `$MFT` by when it fills up. Larger chunks keep growth transactions rare.
const MFT_GROW_CLUSTERS: u64 = 64;

/// Ceiling on the resident `$MFT::$BITMAP`: one bit per slot, so 480 bytes names 3,840 records.
/// Past that the map simply stops speaking for the tail — documented, and the record scan covers it.
pub(crate) const MFT_BITMAP_BYTES: usize = 480;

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
        self.bits
            .get(byte)
            .is_some_and(|b| b & (1 << (lcn % 8)) != 0)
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
                return Err(Error::NoSpace);
            };
            let mut len = 1u64;
            while start + len < self.cluster_count && !self.used(start + len) {
                len += 1;
            }
            let take = len.min(clusters - done);
            for l in start..start + take {
                self.set(l, true);
            }
            runs.push(DataRun {
                vcn,
                lcn: Some(start),
                length: take,
            });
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
    /// Commit without the journal barrier, for callers whose protocol already said the data does not
    /// have to be on the platter yet (F-616). Everything else is unchanged: the bytes are written,
    /// every read sees them, and the next ordinary commit or `Volume::sync` makes them durable.
    loose: bool,
    /// Promise durability only at `Volume::sync` (F-624), for a client that has a `COMMIT`.
    deferred: bool,
}

/// What a staged write will do to the disk.
struct Plan {
    writes: Vec<(u64, Vec<u8>)>,
    freed: Vec<DataRun>,
    /// Set when this transaction grew `$MFT`; published to the volume after the commit lands.
    mft_runs: Option<Vec<DataRun>>,
    /// Record numbers whose in-use bit changed, as (record, in use). `$MFT`'s own `$BITMAP`
    /// carries one bit per slot, and Windows trusts it as much as it trusts the record itself.
    mft_bits: Vec<(u64, bool)>,
    /// Record 0 already rewritten by this transaction (a `$MFT` growth); the commit folds the
    /// bitmap into it rather than reading a stale copy back.
    mft0: Option<Vec<u8>>,
    /// A cluster-stream record map whose run list grew with `$MFT`, with its new byte image. The
    /// commit writes this stream instead of reading the (now stale) attribute back.
    map_image: Option<(Vec<DataRun>, Vec<u8>)>,
}

impl Plan {
    fn new() -> Self {
        Self {
            writes: Vec::new(),
            freed: Vec::new(),
            mft_runs: None,
            mft_bits: Vec::new(),
            mft0: None,
            map_image: None,
        }
    }
}

impl<'a> Writer<'a> {
    pub fn new(vol: &'a Volume) -> Self {
        Self {
            vol,
            loose: false,
            deferred: false,
        }
    }

    /// The same writer, but a mutation it makes lands on the device instead of a journalled,
    /// flushed transaction. Only an `UNSTABLE` write wants this (F-616); see `Txn::commit_loose`.
    pub fn new_loose(vol: &'a Volume) -> Self {
        Self {
            vol,
            loose: true,
            deferred: false,
        }
    }

    /// Metadata mutations whose after-images land on the device but are only promised at the next
    /// `Volume::sync` (F-624). The journal record is still written and `fsync`ed first, so a crash
    /// rolls the transaction back rather than needing a repair.
    pub fn new_deferred(vol: &'a Volume) -> Self {
        Self {
            vol,
            loose: false,
            deferred: true,
        }
    }

    /// Turn any structural corruption a write path discovers into a sticky fail-stop (F-408).
    fn guarded<T>(&self, r: Result<T>) -> Result<T> {
        match r {
            // The handle stops here, and this call still reports the failure it actually saw.
            Err(Error::Corrupt(code)) => {
                let detail = format!("write path hit {code}; handle is now read-only");
                self.vol.fail_stop(code, detail.clone());
                Err(Error::Fault { code, detail })
            }
            other => other,
        }
    }

    /// Create a file in `dir_path`. Returns its record number.
    pub fn create_file(&self, dir_path: &str, file_name: &str, data: &[u8]) -> Result<u64> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.create_file_inner(dir_path, file_name, data);
        self.guarded(r)
    }

    /// Create one directory, in one transaction (F-216).
    ///
    /// A directory record is a name plus an empty `$INDEX_ROOT`; the new index is written before
    /// the parent's index gains the name, so a reader either sees a usable empty directory or
    /// nothing at all.
    pub fn create_dir(&self, dir_path: &str, dir_name: &str) -> Result<u64> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.create_dir_inner(dir_path, dir_name);
        self.guarded(r)
    }

    fn create_dir_inner(&self, dir_path: &str, dir_name: &str) -> Result<u64> {
        let parent = self.vol.lookup(dir_path)?;
        if !parent.is_dir {
            return Err(Error::NotDir);
        }
        let units = name::to_storage(dir_name)
            .map_err(|_| Error::InvalidArg(format!("invalid directory name {dir_name:?}")))?;

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        let mut entries = self.all_entries(parent.record)?;
        if entries
            .iter()
            .any(|e| self.vol.upcase().cmp_name(&e.name.name, &units).is_eq())
        {
            return Err(Error::InvalidArg(format!("{dir_name} already exists")));
        }

        let number = self.free_record(&mut alloc, &mut plan)?;
        let times = now_filetime();
        let prefix = index_root_prefix(self.vol.info()?.index_block_size);
        let empty_index = rebuild_index_root(&prefix, &[], false)?;
        let rec = assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            number,
            1,
            // 0x0002 is the record header's "this record is a directory" bit. 0x0001 alone says
            // "in use" and every outsider — TSK, Windows — then reads the new directory as a file
            // and refuses to open it as one (F-633).
            RECORD_FLAG_IN_USE | RECORD_FLAG_DIRECTORY,
            &[
                std_info_attr(times, FILE_ATTR_DIRECTORY),
                file_name_attr(parent.record, &units, 0, 0, FILE_ATTR_DIRECTORY, times),
                resident_attr(ATTR_INDEX_ROOT, &empty_index),
            ],
        )?;
        entries.push(IndexEntry {
            file_ref: number,
            name: crate::mft::FileName {
                parent: parent.record,
                name: units,
                name_string: String::new(),
                namespace: 3,
                flags: FILE_ATTR_DIRECTORY,
                alloc_size: 0,
                size: 0,
                created: times,
                modified: times,
                mft_modified: times,
                accessed: times,
            },
            child_vcn: None,
            is_last: false,
        });

        let parent_rec = self.vol.record(parent.record)?;
        let parent_raw = self.vol.mft_record_raw(parent.record)?;
        let root_value = match &parent_rec
            .index_attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?
            .value
        {
            crate::attr::Value::Resident(v) => *v,
            crate::attr::Value::NonResident(_) => {
                return Err(Error::Corrupt("$INDEX_ROOT must be resident"));
            }
        };
        let dir_raw = self.rebuild_dir(
            parent.record,
            &parent_rec,
            root_value,
            parent_raw,
            entries,
            &mut alloc,
            &mut plan,
        )?;
        self.commit(number, &rec, Some((parent.record, &dir_raw)), &alloc, plan)?;
        Ok(number)
    }

    /// Create many files in one directory, in one transaction.
    ///
    /// A folder copy is one logical change, and paying a full durable transaction per file costs
    /// milliseconds each — the WAL's three `F_FULLFSYNC`s on macOS — for work that is otherwise
    /// microseconds. This stages every record and the directory's index once, so the batch is
    /// atomic as a whole: either every name appears or none does.
    pub fn create_files_in(&self, dir_path: &str, files: &[(&str, &[u8])]) -> Result<Vec<u64>> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.create_files_inner(dir_path, files);
        self.guarded(r)
    }

    fn create_files_inner(&self, dir_path: &str, files: &[(&str, &[u8])]) -> Result<Vec<u64>> {
        let parent = self.vol.lookup(dir_path)?;
        if !parent.is_dir {
            return Err(Error::NotDir);
        }
        if files.is_empty() {
            return Ok(Vec::new());
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        // One walk of the directory, then names are checked against it and against the batch.
        let mut entries = self.all_entries(parent.record)?;
        let mut seen: Vec<Vec<u16>> = entries.iter().map(|e| e.name.name.clone()).collect();
        let numbers = self.free_records(files.len(), &mut alloc, &mut plan)?;

        let mut records: Vec<(u64, Vec<u8>)> = Vec::with_capacity(files.len());
        for (i, (name, data)) in files.iter().enumerate() {
            let units = name::to_storage(name)
                .map_err(|_| Error::InvalidArg(format!("invalid file name {name:?}")))?;
            if seen
                .iter()
                .any(|existing| self.vol.upcase().cmp_name(existing, &units).is_eq())
            {
                return Err(Error::InvalidArg(format!("{name} already exists")));
            }
            seen.push(units.clone());

            let number = numbers[i];
            let data_attr = self.build_data_attr(data, &mut alloc, &mut plan)?;
            let alloc_size = if data.len() <= RESIDENT_LIMIT {
                0
            } else {
                alloc_bytes(data.len(), alloc.cluster_size())
            };
            let times = now_filetime();
            let rec = assemble(
                self.vol.record_size(),
                self.vol.sector_size(),
                number,
                1,
                1,
                &[
                    std_info_attr(times, FILE_ATTR_ARCHIVE),
                    file_name_attr(
                        parent.record,
                        &units,
                        alloc_size,
                        data.len() as u64,
                        FILE_ATTR_ARCHIVE,
                        times,
                    ),
                    data_attr,
                ],
            )?;
            records.push((number, rec));
            entries.push(IndexEntry {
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
            });
        }

        // Stage every record now that any `$MFT` growth is known, so offsets use the new mapping.
        let parent_rec = self.vol.record(parent.record)?;
        let parent_raw = self.vol.mft_record_raw(parent.record)?;
        let root_value = match &parent_rec
            .index_attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?
            .value
        {
            crate::attr::Value::Resident(v) => *v,
            crate::attr::Value::NonResident(_) => {
                return Err(Error::Corrupt("$INDEX_ROOT must be resident"));
            }
        };
        let dir_raw = self.rebuild_dir(
            parent.record,
            &parent_rec,
            root_value,
            parent_raw,
            entries,
            &mut alloc,
            &mut plan,
        )?;

        // The first record rides the commit's own write; the rest go through the plan.
        for (number, rec) in records.iter().skip(1) {
            plan.writes
                .push((self.record_offset(*number, &plan)?, rec.clone()));
        }
        let (first_no, first_rec) = records
            .first()
            .ok_or(Error::InvalidArg("no files to create".into()))?;
        self.commit(
            *first_no,
            first_rec,
            Some((parent.record, &dir_raw)),
            &alloc,
            plan,
        )?;
        Ok(numbers)
    }

    /// Where record `n` will live once this transaction lands.
    fn record_offset(&self, n: u64, plan: &Plan) -> Result<u64> {
        match &plan.mft_runs {
            Some(runs) => runlist::map_offset(
                runs,
                self.vol.cluster_size(),
                n * self.vol.record_size() as u64,
            )
            .ok_or(Error::Corrupt("record outside the extended $MFT")),
            None => self.vol.mft_record_offset(n),
        }
    }

    /// `count` free record numbers, growing `$MFT` as needed. One scan, not one per file.
    fn free_records(
        &self,
        count: usize,
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<Vec<u64>> {
        let mut out = Vec::with_capacity(count);
        let mut capacity = self.vol.info()?.record_capacity;
        let mut n = 16u64;
        while out.len() < count {
            if n >= capacity {
                let grown = self.grow_mft(MFT_GROW_CLUSTERS, alloc, plan)?;
                if grown <= capacity {
                    return Err(Error::InvalidArg("$MFT cannot grow further".into()));
                }
                capacity = grown;
                continue;
            }
            let raw = self.vol.mft_record_raw(n)?;
            let free =
                &raw[0..4] != b"FILE" || !Record::parse(raw, n, self.vol.sector_size())?.in_use();
            if free {
                plan.mft_bits.push((n, true));
                out.push(n);
            }
            n += 1;
        }
        Ok(out)
    }

    fn create_file_inner(&self, dir_path: &str, file_name: &str, data: &[u8]) -> Result<u64> {
        let parent = self.vol.lookup(dir_path)?;
        if !parent.is_dir {
            return Err(Error::NotDir);
        }
        let child_path = join(dir_path, file_name);
        if self.vol.lookup(&child_path).is_ok() {
            return Err(Error::InvalidArg(format!("{file_name} already exists")));
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();
        let number = self.free_record(&mut alloc, &mut plan)?;
        let data_attr = self.build_data_attr(data, &mut alloc, &mut plan)?;
        let alloc_size = if data.len() <= RESIDENT_LIMIT {
            0
        } else {
            alloc_bytes(data.len(), alloc.cluster_size())
        };

        let units = name::to_storage(file_name)
            .map_err(|_| Error::InvalidArg("invalid file name".into()))?;
        let times = now_filetime();
        let rec = assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            number,
            1,
            1,
            &[
                std_info_attr(times, FILE_ATTR_ARCHIVE),
                file_name_attr(
                    parent.record,
                    &units,
                    alloc_size,
                    data.len() as u64,
                    FILE_ATTR_ARCHIVE,
                    times,
                ),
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
            &mut alloc,
            &mut plan,
        )?;

        self.commit(
            number,
            &rec,
            Some((parent.record, &parent_raw)),
            &alloc,
            plan,
        )?;
        Ok(number)
    }

    /// Create a symbolic link as the file Windows understands: no data, and a `$REPARSE_POINT`
    /// holding a symlink buffer (F-612).
    ///
    /// This is the write half of F-205's read side. A reparse point is not a stream, so the record
    /// gets `$STANDARD_INFORMATION`, one `$FILE_NAME` and the reparse attribute, with
    /// `FILE_ATTRIBUTE_REPARSE_POINT` in both the record and the parent's index key — which is what
    /// makes `ls -l` through a mount show an `l` and what Windows shows as a link arrow.
    pub fn create_symlink(&self, dir_path: &str, dir_name: &str, target: &str) -> Result<u64> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.create_symlink_inner(dir_path, dir_name, target);
        self.guarded(r)
    }

    fn create_symlink_inner(&self, dir_path: &str, dir_name: &str, target: &str) -> Result<u64> {
        if target.is_empty() {
            return Err(Error::InvalidArg("a symlink needs a target".into()));
        }
        if target.contains('\0') {
            return Err(Error::InvalidArg(
                "a symlink target cannot hold a NUL".into(),
            ));
        }
        let parent = self.vol.lookup(dir_path)?;
        if !parent.is_dir {
            return Err(Error::NotDir);
        }
        let child_path = join(dir_path, dir_name);
        if self.vol.lookup(&child_path).is_ok() {
            return Err(Error::InvalidArg(format!("{dir_name} already exists")));
        }

        let units = name::to_storage(dir_name)
            .map_err(|_| Error::InvalidArg(format!("invalid file name {dir_name:?}")))?;
        let value = crate::reparse::symlink(target);
        let flags = FILE_ATTR_ARCHIVE | crate::mkfs::FILE_ATTR_REPARSE_POINT;

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();
        let number = self.free_record(&mut alloc, &mut plan)?;
        let times = now_filetime();
        let rec = assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            number,
            1,
            1,
            &[
                std_info_attr(times, flags),
                file_name_attr(parent.record, &units, 0, 0, flags, times),
                resident_attr(ATTR_REPARSE_POINT, &value),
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
                    flags,
                    alloc_size: 0,
                    size: 0,
                    created: times,
                    modified: times,
                    mft_modified: times,
                    accessed: times,
                },
                child_vcn: None,
                is_last: false,
            },
            true,
            &mut alloc,
            &mut plan,
        )?;

        self.commit(
            number,
            &rec,
            Some((parent.record, &parent_raw)),
            &alloc,
            plan,
        )?;
        Ok(number)
    }

    /// Remove a file (or empty directory) and free what it owned.
    pub fn unlink(&self, path: &str) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.unlink_inner(path);
        self.guarded(r)
    }

    fn unlink_inner(&self, path: &str) -> Result<()> {
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() && !self.vol.list(path)?.is_empty() {
            return Err(Error::InvalidArg("directory is not empty".into()));
        }

        // A hard-linked file keeps its record: only the name being removed goes away (F-205).
        // Names may live in an extension record (F-229), so count and edit the whole set.
        let all_names = self.vol.link_values(entry.record)?;
        if all_names.len() > 1 {
            let mut alloc = Allocator::load(self.vol)?;
            let mut plan = Plan::new();
            let (dev_off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
            let usn = unfix_record(&mut raw, self.vol.sector_size())?;
            let mut kept = Vec::with_capacity(all_names.len());
            let mut dropped = false;
            for v in all_names {
                let same = !dropped
                    && v.len() >= 0x42
                    && (u64::from_le_bytes(v[0..8].try_into().expect("parent")) & MASK48)
                        == entry.parent
                    && v.get(0x42..)
                        .map(|rest| {
                            rest.chunks_exact(2)
                                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                                .take_while(|u| *u != 0)
                                .eq(entry.name_units.iter().copied())
                        })
                        .unwrap_or(false);
                if same {
                    dropped = true;
                    continue;
                }
                kept.push(v);
            }
            if !dropped {
                return Err(Error::NotFound);
            }
            self.rewrite_names(entry.record, &mut raw, kept, &mut alloc, &mut plan)?;
            Record::protect(&mut raw, self.vol.sector_size(), usn)?;
            plan.writes.push((dev_off, raw));

            let parent_raw = self.parent_with_entry(
                entry.parent,
                IndexEntry {
                    file_ref: entry.record,
                    // The key being removed is the one just unlinked, not the record's first name.
                    name: self.entry_name(&entry)?,
                    child_vcn: None,
                    is_last: false,
                },
                false,
                &mut alloc,
                &mut plan,
            )?;
            return self.commit(
                entry.record,
                &[],
                Some((entry.parent, &parent_raw)),
                &alloc,
                plan,
            );
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();
        // The last name going away takes any extension record with it (F-229).
        let exts = self.vol.extension_records(entry.record).unwrap_or_default();
        self.drop_extensions(&exts, &mut plan)?;
        if let Some(data) = rec.data_attr()? {
            if let crate::attr::Value::NonResident(nr) = &data.value {
                alloc.free(&nr.runs);
                plan.freed.extend(nr.runs.clone());
            }
        }

        plan.mft_bits.push((entry.record, false));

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
            &mut alloc,
            &mut plan,
        )?;

        self.commit(
            entry.record,
            &cleared,
            Some((entry.parent, &parent_raw)),
            &alloc,
            plan,
        )
    }

    /// Move every entry out of one directory into another, in one transaction (F-213).
    ///
    /// Dragging a folder over a mount is one user action, and it is `N` renames — one durable
    /// transaction each, which makes moving a large folder as slow as copying it. Here the names
    /// stay the same, only the parent reference and the two directory indexes change, and all of
    /// it lands at once: if a single name collides, nothing moves.
    pub fn move_children(&self, from: &str, to: &str) -> Result<u64> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.move_children_inner(from, to);
        self.guarded(r)
    }

    fn move_children_inner(&self, from: &str, to: &str) -> Result<u64> {
        let src = self.vol.lookup(from)?;
        let dst = self.vol.lookup(to)?;
        if !src.is_dir || !dst.is_dir {
            return Err(Error::NotDir);
        }
        if src.record == dst.record {
            return Err(Error::InvalidArg(
                "source and destination are the same".into(),
            ));
        }
        if self.is_inside(src.record, dst.record)? {
            return Err(Error::InvalidArg(
                "cannot move a directory into its own subtree".into(),
            ));
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        let src_rec = self.vol.record(src.record)?;
        let src_raw = self.vol.mft_record_raw(src.record)?;
        let dst_rec = self.vol.record(dst.record)?;
        let dst_raw = self.vol.mft_record_raw(dst.record)?;

        let moved = self.all_entries(src.record)?;
        let mut destination = self.all_entries(dst.record)?;
        for e in &moved {
            if destination.iter().any(|d| {
                self.vol
                    .upcase()
                    .cmp_name(&d.name.name, &e.name.name)
                    .is_eq()
            }) {
                return Err(Error::InvalidArg(format!(
                    "{:?} already exists in the destination",
                    crate::name::from_storage(&e.name.name)
                )));
            }
        }

        // Each moved record now names the new parent; a hard-linked file moves only the name that
        // was in the source directory.
        for e in &moved {
            self.retarget_link(
                e.file_ref,
                src.record,
                &e.name.name,
                dst.record,
                &mut alloc,
                &mut plan,
            )?;

            let mut moved_key = e.clone();
            moved_key.name.parent = dst.record;
            destination.push(moved_key);
        }

        // Two index rebuilds, not two per name.
        let dst_index = self.rebuild_dir(
            dst.record,
            &dst_rec,
            self.index_root_value(&dst_rec)?,
            dst_raw,
            destination,
            &mut alloc,
            &mut plan,
        )?;
        let src_index = self.rebuild_dir(
            src.record,
            &src_rec,
            self.index_root_value(&src_rec)?,
            src_raw,
            Vec::new(),
            &mut alloc,
            &mut plan,
        )?;
        plan.writes
            .push((self.vol.mft_record_offset(src.record)?, src_index));
        self.commit(
            dst.record,
            &[],
            Some((dst.record, &dst_index)),
            &alloc,
            plan,
        )?;
        Ok(moved.len() as u64)
    }

    /// The directory's resident `$INDEX_ROOT` value.
    fn index_root_value<'r>(&self, rec: &'r Record) -> Result<&'r [u8]> {
        match &rec
            .index_attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?
            .value
        {
            crate::attr::Value::Resident(v) => Ok(v),
            crate::attr::Value::NonResident(_) => {
                Err(Error::Corrupt("$INDEX_ROOT must be resident"))
            }
        }
    }

    /// Remove a directory and everything under it, in one transaction (F-212).
    ///
    /// A folder delete through a mount is one user action; paying a durable transaction per file
    /// makes it as slow as the copy that created it. Only the parent's index changes — the
    /// directories inside are being deleted, so their indexes are never rebuilt — and every
    /// record and cluster the subtree owned is released in the same commit.
    /// Rebuild one directory's index from the records that name it (F-215).
    ///
    /// Repair, not editing: the index is the only thing rewritten, and every key comes from a
    /// record's own `$FILE_NAME`, so a dangling key, a duplicated name, or a broken chain is
    /// replaced rather than patched. Returns how many keys the rebuilt index holds.
    pub fn rebuild_index(&self, dir: u64) -> Result<u64> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.rebuild_index_inner(dir);
        self.guarded(r)
    }

    fn rebuild_index_inner(&self, dir: u64) -> Result<u64> {
        let rec = self.vol.record(dir)?;
        if !rec.is_dir() {
            return Err(Error::NotDir);
        }

        // Every name any in-use record claims for this directory. A record with two hard links in
        // one directory contributes two keys, which is what the directory should have said.
        let capacity = self.vol.info()?.record_capacity;
        let mut entries: Vec<IndexEntry> = Vec::new();
        for n in 16..capacity {
            let Ok(raw) = self.vol.mft_record_raw(n) else {
                continue;
            };
            if &raw[0..4] != b"FILE" {
                continue;
            }
            let Ok(child) = Record::parse(raw, n, self.vol.sector_size()) else {
                continue;
            };
            if !child.in_use() {
                continue;
            }
            let Ok(attrs) = child.attributes() else {
                continue;
            };
            for a in attrs {
                if a.type_code != ATTR_FILE_NAME {
                    continue;
                }
                let Ok(value) = self.vol.attr_bytes(&a) else {
                    continue;
                };
                let Ok(name) = crate::mft::FileName::parse(&value) else {
                    continue;
                };
                if name.parent & MASK48 != dir {
                    continue;
                }
                entries.push(IndexEntry {
                    file_ref: n | ((child.sequence as u64) << 48),
                    name,
                    child_vcn: None,
                    is_last: false,
                });
            }
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();
        // The new root prefix is canonical rather than copied: a corrupt index may have a garbage
        // header, and `rebuild_dir` only needs the geometry to lay keys out again.
        let prefix = index_root_prefix(self.vol.info()?.index_block_size);
        let raw = self.vol.mft_record_raw(dir)?;
        let rebuilt = self.rebuild_dir(
            dir,
            &rec,
            &prefix,
            raw,
            entries.clone(),
            &mut alloc,
            &mut plan,
        )?;
        self.commit(dir, &rebuilt, None, &alloc, plan)?;
        Ok(entries.len() as u64)
    }

    pub fn remove_tree(&self, path: &str) -> Result<u64> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.remove_tree_inner(path);
        self.guarded(r)
    }

    fn remove_tree_inner(&self, path: &str) -> Result<u64> {
        let top = self.vol.lookup(path)?;
        if !top.is_dir {
            self.unlink_inner(path)?;
            return Ok(1);
        }

        // Depth-first, so the walk sees children before it needs the parent's entries.
        let mut victims: Vec<crate::fs::Entry> = Vec::new();
        let mut stack = vec![(path.trim_end_matches('/').to_string(), top.clone())];
        while let Some((at, entry)) = stack.pop() {
            if entry.is_dir {
                for child in self.vol.list(&at)? {
                    stack.push((join(&at, &child.name), child.clone()));
                }
            }
            victims.push(entry);
        }

        let top_rec = self.vol.record(top.record)?;
        if self.name_count(&top_rec)? > 1 {
            return Err(Error::InvalidArg(
                "directory has another name; unlink that name first".into(),
            ));
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();
        let rec_size = self.vol.record_size();
        let sector = self.vol.sector_size();

        for entry in &victims {
            let rec = self.vol.record(entry.record)?;
            let names = self.vol.link_values(entry.record)?;
            if names.len() > 1 {
                // One name of a hard-linked file: the record and its data stay, unless this is
                // the directory we were asked to delete (refused above).
                let (off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
                let usn = unfix_record(&mut raw, sector)?;
                let mut kept = Vec::with_capacity(names.len());
                let mut dropped = false;
                for v in names {
                    let same = !dropped
                        && v.len() >= 0x42
                        && (u64::from_le_bytes(v[0..8].try_into().expect("parent")) & MASK48)
                            == entry.parent
                        && v[0x42..]
                            .chunks_exact(2)
                            .map(|c| u16::from_le_bytes([c[0], c[1]]))
                            .take_while(|u| *u != 0)
                            .eq(entry.name_units.iter().copied());
                    if same {
                        dropped = true;
                        continue;
                    }
                    kept.push(v);
                }
                if !dropped {
                    return Err(Error::NotFound);
                }
                self.rewrite_names(entry.record, &mut raw, kept, &mut alloc, &mut plan)?;
                Record::protect(&mut raw, sector, usn)?;
                plan.writes.push((off, raw));
                continue;
            }
            for a in rec.attributes()? {
                if let crate::attr::Value::NonResident(nr) = &a.value {
                    alloc.free(&nr.runs);
                    plan.freed.extend(nr.runs.clone());
                }
            }
            let exts = self.vol.extension_records(entry.record).unwrap_or_default();
            self.drop_extensions(&exts, &mut plan)?;
            let cleared = assemble(rec_size, sector, entry.record, rec.sequence, 0, &[])?;
            plan.mft_bits.push((entry.record, false));
            plan.writes
                .push((self.vol.mft_record_offset(entry.record)?, cleared));
        }

        // Exactly one index changes: the deleted directory's name in its parent.
        let parent_raw = self.parent_with_entry(
            top.parent,
            IndexEntry {
                file_ref: top.record,
                name: self.file_name_of(&top_rec)?,
                child_vcn: None,
                is_last: false,
            },
            false,
            &mut alloc,
            &mut plan,
        )?;
        self.commit(
            top.record,
            &[],
            Some((top.parent, &parent_raw)),
            &alloc,
            plan,
        )?;
        Ok(victims.len() as u64)
    }

    /// How many `$FILE_NAME` attributes a record carries (one per hard link).
    fn name_count(&self, rec: &Record) -> Result<usize> {
        Ok(rec
            .attributes()?
            .iter()
            .filter(|a| a.type_code == ATTR_FILE_NAME)
            .count())
    }

    /// Append bytes to a file, extending its run list in place (F-302).
    pub fn append(&self, path: &str, data: &[u8]) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.append_inner(path, data);
        self.guarded(r)
    }

    fn append_inner(&self, path: &str, data: &[u8]) -> Result<()> {
        let size = self.vol.lookup(path)?.size;
        // Inner call: the public `overwrite_at` would take the write gate we already hold.
        self.overwrite_inner(path, size, data)
    }

    /// Resize a file (F-305). Growing is sparse: the size grows, the valid-data-length does not,
    /// and no cluster is allocated — reads past the valid data return zeros. Shrinking trims the
    /// run list and gives the tail's clusters back to `$Bitmap`.
    pub fn truncate(&self, path: &str, size: u64) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.truncate_inner(path, size);
        self.guarded(r)
    }

    fn truncate_inner(&self, path: &str, size: u64) -> Result<()> {
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() {
            return Err(Error::InvalidArg("path is a directory".into()));
        }
        let compressed = rec.data_attr()?.is_some_and(|a| a.is_compressed());
        if compressed {
            if !self.vol.write_policy().decompress_on_write {
                return Err(Error::Unsupported(
                    "file is compressed; truncating it needs the decompress-on-write policy",
                ));
            }
            let mut content = self.vol.read_file(path)?;
            content.resize(size as usize, 0);
            self.vol.log_session(
                "truncate: compressed file decompressed because the policy allowed it",
            )?;
            return self.rewrite(path, &content);
        }
        let data_attr = rec
            .data_attr()?
            .ok_or(Error::Corrupt("file has no $DATA"))?;

        let (old_size, old_init, runs) = match &data_attr.value {
            crate::attr::Value::Resident(v) => (v.len() as u64, v.len() as u64, Vec::new()),
            crate::attr::Value::NonResident(nr) => (nr.data_size, nr.init_size, nr.runs.clone()),
        };
        if size == old_size {
            return Ok(());
        }

        // Resident files are tiny: rebuild the value, and let `rewrite` decide residency.
        if runs.is_empty() && size <= RESIDENT_LIMIT as u64 {
            let mut content = self.vol.read_file(path)?;
            content.resize(size as usize, 0);
            return self.rewrite(path, &content);
        }

        let cs = self.vol.cluster_size() as u64;
        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        let (new_runs, new_init, new_alloc) = if size > old_size {
            // Sparse growth: clusters that were never written stay unallocated. A file that was
            // resident still has to move its bytes into clusters, once.
            let mut runs = runs;
            let mut alloc_size = runlist::total_clusters(&runs) * cs;
            if alloc_size == 0 && old_size > 0 {
                let need = old_init.div_ceil(cs).max(1);
                runs = alloc.alloc(need)?;
                alloc_size = runlist::total_clusters(&runs) * cs;
                let old = self.vol.read_file(path)?;
                stage_stream(&runs, cs, 0, &old, &mut plan)?;
            }
            // The run list has to span the new size, or the file claims bytes it cannot map: the
            // extra clusters are a sparse tail, which stores nothing (F-236).
            let covered = runlist::total_clusters(&runs);
            let need = size.div_ceil(cs);
            if need > covered {
                runs.push(DataRun {
                    vcn: covered,
                    lcn: None,
                    length: need - covered,
                });
            }
            (runs, old_init, alloc_size)
        } else {
            // Shrink: keep only the clusters that still hold valid data.
            let new_init = old_init.min(size);
            let keep_clusters = new_init.div_ceil(cs);
            let mut kept: Vec<DataRun> = Vec::new();
            let mut dropped: Vec<DataRun> = Vec::new();
            for r in &runs {
                if r.vcn >= keep_clusters {
                    dropped.push(*r);
                } else if r.vcn + r.length > keep_clusters {
                    let keep = keep_clusters - r.vcn;
                    let mut head = *r;
                    head.length = keep;
                    kept.push(head);
                    let mut tail = *r;
                    tail.vcn = keep_clusters;
                    // The tail starts `keep` clusters further into the same extent, so its LCN
                    // moves with it. Freeing the wrong address leaks one cluster and frees one
                    // that a record still points at (F-308 found this).
                    tail.lcn = r.lcn.map(|lcn| lcn + keep);
                    tail.length = r.length - keep;
                    dropped.push(tail);
                } else {
                    kept.push(*r);
                }
            }
            kept.retain(|r| r.length > 0);
            if !dropped.is_empty() {
                alloc.free(&dropped);
                plan.freed.extend(dropped);
            }
            let kept_stored: u64 = kept
                .iter()
                .filter(|r| r.lcn.is_some())
                .map(|r| r.length)
                .sum();
            (kept, new_init, kept_stored * cs)
        };

        let times = now_filetime();
        let new_attr = if new_runs.is_empty() && new_init == 0 {
            resident_attr(ATTR_DATA, &[])
        } else {
            nonresident_attr(&new_runs, new_alloc, size, new_init)
        };

        let mut fn_value = self.vol.attr_bytes(
            &rec.attr(ATTR_FILE_NAME)?
                .ok_or(Error::Corrupt("file has no $FILE_NAME"))?,
        )?;
        fn_value[0x28..0x30].copy_from_slice(&new_alloc.to_le_bytes());
        fn_value[0x30..0x38].copy_from_slice(&size.to_le_bytes());
        for i in 1..4 {
            fn_value[8 + i * 8..8 + i * 8 + 8].copy_from_slice(&times.to_le_bytes());
        }
        let fn_attr = resident_attr(ATTR_FILE_NAME, &fn_value);

        let (dev_off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        replace_attr(&mut raw, ATTR_DATA, &new_attr)?;
        replace_attr(&mut raw, ATTR_FILE_NAME, &fn_attr)?;
        patch_standard_info(&mut raw, times)?;
        Record::protect(&mut raw, self.vol.sector_size(), usn)?;
        plan.writes.push((dev_off, raw));

        let key = IndexEntry {
            file_ref: entry.record,
            name: crate::mft::FileName {
                alloc_size: new_alloc,
                size,
                ..self.file_name_of(&rec)?
            },
            child_vcn: None,
            is_last: false,
        };
        let parent_raw = self.parent_with_entry(entry.parent, key, true, &mut alloc, &mut plan)?;
        self.commit(
            entry.record,
            &[],
            Some((entry.parent, &parent_raw)),
            &alloc,
            plan,
        )
    }

    fn rewrite(&self, path: &str, content: &[u8]) -> Result<()> {
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() {
            return Err(Error::InvalidArg("path is a directory".into()));
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();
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

        let parent_raw =
            self.parent_with_entry(entry.parent, updated_key, true, &mut alloc, &mut plan)?;
        self.commit(
            entry.record,
            &rebuilt,
            Some((entry.parent, &parent_raw)),
            &alloc,
            plan,
        )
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

        // −1. The session announces itself in the same transaction as its first mutation
        //     (F-402): one barrier, and a crash either keeps both or neither.
        self.vol.stage_dirty(&mut txn)?;

        // 0. Record 0 carries `$MFT`'s own `$BITMAP`. Any transaction that claims or releases a
        //    record rewrites it here, together with its `$MFTMirr` copy, so the two never diverge.
        let record0 = self.vol.record(0)?;
        let map = record0.attr(ATTR_BITMAP)?;
        let map_in_clusters = plan.map_image.is_some()
            || map
                .as_ref()
                .is_some_and(|a| matches!(a.value, crate::attr::Value::NonResident(_)));
        let mut map_cluster_write: Option<(Vec<DataRun>, Vec<u8>)> = None;
        let mft0 = if plan.mft0.is_none() && plan.mft_bits.is_empty() {
            None
        } else if map_in_clusters {
            // Large table: the map is a cluster stream, so the deltas are applied to that stream
            // and record 0 is only rewritten when the transaction itself grew `$MFT`.
            if !plan.mft_bits.is_empty() || plan.map_image.is_some() {
                let (runs, mut bytes) = match plan.map_image.clone() {
                    Some(image) => image,
                    None => {
                        let attr = map.as_ref().ok_or(Error::Corrupt("$MFT has no $BITMAP"))?;
                        let runs = match &attr.value {
                            crate::attr::Value::NonResident(nr) => nr.runs.clone(),
                            _ => Vec::new(),
                        };
                        (runs, self.vol.attr_bytes(attr)?)
                    }
                };
                for (n, in_use) in &plan.mft_bits {
                    let Some(byte) = bytes.get_mut((n / 8) as usize) else {
                        continue;
                    };
                    let mask = 1u8 << (n % 8);
                    if *in_use {
                        *byte |= mask;
                    } else {
                        *byte &= !mask;
                    }
                }
                map_cluster_write = Some((runs, bytes));
            }
            plan.mft0.clone()
        } else {
            let base = match plan.mft0.clone() {
                Some(raw) => raw,
                None => {
                    let (_, raw) = self.vol.mft().read_record_raw(0)?;
                    raw
                }
            };
            Some(self.patch_mft_bitmap(base, &plan.mft_bits, plan.mft_runs.as_deref())?)
        };
        if let Some(raw) = &mft0 {
            txn.write(self.vol.mft_record_offset(0)?, raw)?;
            txn.write(self.vol.mft_mirror_offset(), raw)?;
        }
        if let Some((runs, bytes)) = map_cluster_write {
            let cs = self.vol.cluster_size() as u64;
            let mut full = vec![0u8; runlist::total_clusters(&runs) as usize * cs as usize];
            let taken = full.len().min(bytes.len());
            full[..taken].copy_from_slice(&bytes[..taken]);
            for r in &runs {
                let Some(lcn) = r.lcn else { continue };
                let start = r.vcn * cs;
                let end = ((r.vcn + r.length) * cs).min(full.len() as u64);
                if start >= end {
                    continue;
                }
                txn.write(lcn * cs, &full[start as usize..end as usize])?;
            }
        }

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

        // 2. The record itself. A growth in this same transaction moves the record's home, so
        // the offset comes from the new run list when there is one.
        let off = match &plan.mft_runs {
            Some(runs) => runlist::map_offset(
                runs,
                self.vol.cluster_size(),
                record_no * self.vol.record_size() as u64,
            )
            .ok_or(Error::Corrupt("record outside the extended $MFT"))?,
            None => self.vol.mft_record_offset(record_no)?,
        };
        txn.write(off, record_bytes)?;

        // 3. The parent's index, so the name resolves.
        if let Some((parent_no, parent_bytes)) = parent {
            let poff = self.vol.mft_record_offset(parent_no)?;
            txn.write(poff, parent_bytes)?;
            if parent_no < 4 {
                let moff = self.vol.mft_mirror_offset() + parent_no * self.vol.record_size() as u64;
                txn.write(moff, parent_bytes)?;
            }
        }

        // 4. `$MFTMirr` holds records 0–3 verbatim; keep the copy true or Windows will not trust us.
        if record_no < 4 {
            let moff = self.vol.mft_mirror_offset() + record_no * self.vol.record_size() as u64;
            txn.write(moff, record_bytes)?;
        }

        let grown = plan.mft_runs.clone();
        if self.loose {
            txn.commit_loose()?;
        } else if self.deferred {
            txn.commit_deferred()?;
        } else {
            txn.commit()?;
        }
        if let Some(runs) = grown {
            self.vol.set_mft_runs(runs);
        }
        Ok(())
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
        // A cluster of zeros is a hole: a sparse run reads back as zeros, costs no cluster and shows
        // up in no bitmap, so a file that is mostly zeros occupies only what it actually stores.
        let mut zero = Vec::with_capacity(clusters as usize);
        for c in 0..clusters {
            let start = (c * cs) as usize;
            let end = (((c + 1) * cs) as usize).min(content.len());
            zero.push(content[start..end].iter().all(|b| *b == 0));
        }
        let mut runs: Vec<DataRun> = Vec::new();
        let mut allocated = 0u64;
        let mut vcn = 0u64;
        let mut c = 0u64;
        while c < clusters {
            let is_zero = zero[c as usize];
            let mut length = 1u64;
            while c + length < clusters && zero[(c + length) as usize] == is_zero {
                length += 1;
            }
            if is_zero {
                runs.push(DataRun {
                    vcn,
                    lcn: None,
                    length,
                });
            } else {
                // The allocator may split a request into several runs; keep their VCNs.
                for run in alloc.alloc(length)? {
                    let run_vcn = vcn + run.vcn;
                    let lcn = run.lcn.expect("allocator never returns sparse runs");
                    let start = run_vcn * cs;
                    let end = ((run_vcn + run.length) * cs).min(content.len() as u64);
                    let mut chunk = vec![0u8; (run.length * cs) as usize];
                    if start < content.len() as u64 {
                        chunk[..(end - start) as usize]
                            .copy_from_slice(&content[start as usize..end as usize]);
                    }
                    plan.writes.push((lcn * cs, chunk));
                    allocated += run.length;
                    runs.push(DataRun {
                        vcn: run_vcn,
                        lcn: Some(lcn),
                        length: run.length,
                    });
                }
            }
            c += length;
            vcn += length;
        }
        let alloc_size = allocated * cs;
        Ok(nonresident_attr(
            &runs,
            alloc_size,
            content.len() as u64,
            content.len() as u64,
        ))
    }

    /// Read every key in a directory, following the INDX chain (end markers excluded).
    fn all_entries(&self, dir: u64) -> Result<Vec<IndexEntry>> {
        let rec = self.vol.record(dir)?;
        let root = rec
            .index_attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?;
        let value = match &root.value {
            crate::attr::Value::Resident(v) => *v,
            crate::attr::Value::NonResident(_) => {
                return Err(Error::Corrupt("$INDEX_ROOT must be resident"));
            }
        };
        let mut out = Vec::new();
        let root_entries = index::parse_block(value, ROOT_HEADER_OFF)?;
        // Two shapes reach here. A separator root names each leaf block by that block's last key,
        // so the keys live in the blocks it points at; a chained root carries one `END` that
        // links to the first block, and the blocks link on from there.
        let separators = root_entries.len() >= 2
            && root_entries
                .last()
                .is_some_and(|e| e.is_last && e.child_vcn.is_none())
            && root_entries[..root_entries.len() - 1]
                .iter()
                .all(|e| !e.is_last && e.child_vcn.is_some());
        if separators {
            for e in &root_entries[..root_entries.len() - 1] {
                let vcn = e
                    .child_vcn
                    .ok_or(Error::Corrupt("separator has no block"))?;
                let block = index::parse_block(&self.vol.read_indx(dir, vcn)?, INDX_HEADER_OFF)?;
                out.extend(block.into_iter().filter(|k| !k.is_last));
            }
            return Ok(out);
        }
        let mut next = None;
        for e in root_entries {
            if e.is_last {
                next = e.child_vcn;
            } else {
                out.push(e);
            }
        }
        let mut hops = 0;
        while let Some(vcn) = next {
            hops += 1;
            if hops > 4096 {
                return Err(Error::Corrupt("index chain does not terminate"));
            }
            let entries = index::parse_block(&self.vol.read_indx(dir, vcn)?, INDX_HEADER_OFF)?;
            next = None;
            for e in entries {
                if e.is_last {
                    next = e.child_vcn;
                } else {
                    out.push(e);
                }
            }
        }
        Ok(out)
    }

    /// Apply one insert or removal to a directory, rebuilding its whole index.
    ///
    /// Rebuilding rather than surgically inserting is deliberate for v1: the resulting tree is
    /// exactly what the fixture builder emits (a root pointing at a chain of INDX blocks), so it
    /// is a shape our reader already proves and Windows already accepts. Sorting the keys costs
    /// one directory walk per mutation, which F-308's stress test will price out.
    fn parent_with_entry(
        &self,
        parent: u64,
        entry: IndexEntry,
        insert: bool,
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<Vec<u8>> {
        let rec = self.vol.record(parent)?;
        let raw = self.vol.mft_record_raw(parent)?;
        let root_value = match &rec
            .index_attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?
            .value
        {
            crate::attr::Value::Resident(v) => *v,
            crate::attr::Value::NonResident(_) => {
                return Err(Error::Corrupt("$INDEX_ROOT must be resident"));
            }
        };

        // A directory that already spilled its index is a chain of INDX blocks; the new key
        // belongs in exactly one of them, so rewrite that block (plus a split, at most) and leave
        // the rest of the tree alone — including its keys, which this path never reads. Rebuilding
        // instead costs O(directory) per insert, which is what made a large directory quadratic
        // (F-210).
        if insert && rec.index_attr(ATTR_INDEX_ALLOCATION)?.is_some() {
            if let Some(patched) = self.insert_into_separators(
                parent,
                &rec,
                root_value,
                raw.clone(),
                &entry,
                alloc,
                plan,
            )? {
                return Ok(patched);
            }
            if let Some(patched) =
                self.insert_into_chain(parent, &rec, root_value, raw.clone(), &entry, alloc, plan)?
            {
                return Ok(patched);
            }
        }

        let mut entries = self.all_entries(parent)?;
        let target = &entry.name.name;
        entries.retain(|e| {
            !(self.vol.upcase().cmp_name(&e.name.name, target).is_eq()
                && e.file_ref == entry.file_ref)
        });
        if insert {
            if entries
                .iter()
                .any(|e| self.vol.upcase().cmp_name(&e.name.name, target).is_eq())
            {
                return Err(Error::InvalidArg(
                    "name already exists in this directory".into(),
                ));
            }
            entries.push(entry);
        }
        self.rebuild_dir(parent, &rec, root_value, raw, entries, alloc, plan)
    }

    /// Insert one key into a spilled index whose `$INDEX_ROOT` holds separator keys.
    ///
    /// The root names each leaf block by that block's last key, so the target block is chosen by
    /// the first separator that is not below the key — no walk of the sibling chain, which is what
    /// made a large directory's lookup linear in blocks. Only that block is rewritten, plus the
    /// root when the block's own last key changed (a split adds one separator).
    ///
    /// Returns `None` when the root is not in this shape, or when a separator disagrees with its
    /// block; the caller then falls back to a full rebuild, which recomputes the separators.
    #[allow(clippy::too_many_arguments)]
    fn insert_into_separators(
        &self,
        parent: u64,
        rec: &Record,
        root_value: &[u8],
        raw: Vec<u8>,
        entry: &IndexEntry,
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<Option<Vec<u8>>> {
        let root = crate::index::parse_block(root_value, ROOT_HEADER_OFF)?;
        let shape = root.len() >= 2
            && root
                .last()
                .is_some_and(|e| e.is_last && e.child_vcn.is_none())
            && root[..root.len() - 1]
                .iter()
                .all(|e| !e.is_last && e.child_vcn.is_some());
        if !shape {
            return Ok(None);
        }
        let mut seps: Vec<IndexEntry> = root[..root.len() - 1].to_vec();

        let Some(alloc_attr) = rec.index_attr(ATTR_INDEX_ALLOCATION)? else {
            return Ok(None);
        };
        let (mut runs, alloc_size) = match &alloc_attr.value {
            crate::attr::Value::NonResident(nr) => (nr.runs.clone(), nr.alloc_size),
            _ => return Ok(None),
        };
        let cs = self.vol.cluster_size() as u64;
        let target = &entry.name.name;

        // The block that covers the key: the first separator not below it.
        let mut pick = seps.len() - 1;
        for (i, s) in seps.iter().enumerate() {
            if !self.vol.upcase().cmp_name(&s.name.name, target).is_lt() {
                pick = i;
                break;
            }
        }
        let vcn = seps[pick]
            .child_vcn
            .ok_or(Error::Corrupt("separator has no block"))?;
        let block = self.vol.read_indx(parent, vcn)?;
        let entries = crate::index::parse_block(&block, crate::index::INDX_HEADER_OFF)?;
        let mut keys: Vec<IndexEntry> = entries.iter().filter(|e| !e.is_last).cloned().collect();

        let mut pos = keys.len();
        let mut replace = false;
        for (i, e) in keys.iter().enumerate() {
            match self.vol.upcase().cmp_name(target, &e.name.name) {
                std::cmp::Ordering::Greater => continue,
                std::cmp::Ordering::Equal => {
                    if e.file_ref != entry.file_ref {
                        return Err(Error::InvalidArg(
                            "name already exists in this directory".into(),
                        ));
                    }
                    pos = i;
                    replace = true;
                    break;
                }
                std::cmp::Ordering::Less => {
                    pos = i;
                    break;
                }
            }
        }
        // Past every key in a block that is not the last one: the separator level is stale, so
        // let the rebuild path recompute it rather than guess where the key belongs.
        if pos == keys.len() && pick + 1 != seps.len() {
            return Ok(None);
        }
        if replace {
            keys[pos] = entry.clone();
        } else {
            keys.insert(pos, entry.clone());
        }

        let block_size = self.vol.info()?.index_block_size as usize;
        let room = block_size.saturating_sub(crate::index::indx_entries_start(
            block_size,
            self.vol.sector_size() as usize,
        ));
        let fits = index_block_used(&keys, self.vol.sector_size())
            .map(|used| used <= room)
            .unwrap_or(false);
        let prefix = index_root_prefix(self.vol.info()?.index_block_size);
        // The separator is a copy of a real entry, file reference included. Both writers that
        // know the format do it that way — ntfs-3g's `ntfs_ih_insert` duplicates the median entry
        // and grows it by a VCN — and a separator carrying reference 0 is a key with no file
        // behind it, which a reader listing entries shows as a ghost name (F-634).
        let last_key = keys
            .last()
            .cloned()
            .ok_or(Error::Corrupt("index block emptied by an insert"))?;

        // The root is resident: before touching anything, prove the separators it would need
        // still fit beside the record's other attributes. If they do not, the caller rebuilds —
        // which either packs them tighter or drops to the chain shape.
        // Space for `$INDEX_ROOT` alone: `$INDEX_ALLOCATION` keeps whatever it already holds.
        let room = self.attr_room(&raw, ATTR_INDEX_ROOT)?;
        let prospective = if fits {
            keys.last().map(|last| {
                let mut seps = seps.clone();
                seps[pick].name = last.name.clone();
                seps[pick].file_ref = last.file_ref;
                seps
            })
        } else {
            let mut halves = keys.clone();
            let upper = halves.split_off(halves.len() / 2);
            let lower = halves;
            lower.last().zip(upper.last()).map(|(low, high)| {
                let mut seps = seps.clone();
                seps[pick].name = low.name.clone();
                let mut high_sep = IndexEntry {
                    file_ref: high.file_ref,
                    name: high.name.clone(),
                    child_vcn: Some(0),
                    is_last: false,
                };
                high_sep.child_vcn = Some(u64::MAX);
                seps.insert(pick + 1, high_sep);
                seps
            })
        };
        let Some(prospective) = prospective else {
            return Ok(None);
        };
        let prospective_value = rebuild_index_root(&prefix, &prospective, false)?;
        if resident_attr(ATTR_INDEX_ROOT, &prospective_value).len() > room {
            return Ok(None);
        }

        if fits {
            let fresh = build_indx_block(
                vcn,
                &keys,
                None,
                self.vol.sector_size(),
                self.vol.index_block_size(),
            )?;
            let off = block_offset(&runs, vcn, cs)?;
            plan.writes.push((off, fresh));
            if self
                .vol
                .upcase()
                .cmp_name(&last_key.name.name, &seps[pick].name.name)
                .is_ne()
            {
                seps[pick] = IndexEntry {
                    file_ref: last_key.file_ref,
                    name: last_key.name.clone(),
                    child_vcn: Some(vcn),
                    is_last: false,
                };
                let value = rebuild_index_root(&prefix, &seps, false)?;
                return Ok(Some(self.repatch_index(&raw, Some(&value), None)?));
            }
            return Ok(Some(raw));
        }

        // Split: the lower half keeps the block, the upper half takes a fresh VCN at the tail.
        // Both the grown run list and the extra separator have to fit the resident root; if they
        // do not, the caller rebuilds instead, which can pack both tighter.
        let new_vcn = alloc_size / cs;
        let new_size = alloc_size + cs;
        let mut sim = runs.clone();
        sim.push(DataRun {
            vcn: new_vcn,
            length: 1,
            lcn: None,
        });
        let sim_value = nonresident_typed(ATTR_INDEX_ALLOCATION, &sim, new_size, new_size);
        if sim_value.len() > self.attr_room(&raw, ATTR_INDEX_ALLOCATION)? {
            return Ok(None);
        }
        // Both attributes grow in this repatch — the root gains a separator and the allocation gains
        // a run — and each one alone can fit while the pair does not. Checking them separately is
        // how the 138th name in a folder created through a mount came back EINVAL (F-625).
        let (low_last, high_last) = match (keys.get(keys.len() / 2 - 1), keys.last()) {
            (Some(low), Some(high)) => (low.clone(), high.clone()),
            _ => return Ok(None),
        };
        let mut prospective = seps.clone();
        prospective[pick] = IndexEntry {
            file_ref: low_last.file_ref,
            name: low_last.name.clone(),
            child_vcn: Some(vcn),
            is_last: false,
        };
        prospective.insert(
            pick + 1,
            IndexEntry {
                file_ref: high_last.file_ref,
                name: high_last.name.clone(),
                child_vcn: Some(new_vcn),
                is_last: false,
            },
        );
        let value = rebuild_index_root(&prefix, &prospective, false)?;
        if !self.index_growth_fits(&raw, &value, &sim_value)? {
            return Ok(None);
        }
        let mut added = alloc.alloc(1)?;
        for r in &mut added {
            r.vcn = new_vcn;
        }
        runs.extend(added.iter().copied());
        let upper = keys.split_off(keys.len() / 2);
        let lower = keys;

        let low = build_indx_block(
            vcn,
            &lower,
            None,
            self.vol.sector_size(),
            self.vol.index_block_size(),
        )?;
        let high = build_indx_block(
            new_vcn,
            &upper,
            None,
            self.vol.sector_size(),
            self.vol.index_block_size(),
        )?;
        plan.writes.push((block_offset(&runs, vcn, cs)?, low));
        plan.writes.push((block_offset(&runs, new_vcn, cs)?, high));

        let alloc_value = nonresident_typed(ATTR_INDEX_ALLOCATION, &runs, new_size, new_size);
        Ok(Some(self.repatch_index(
            &raw,
            Some(&value),
            Some(&alloc_value),
        )?))
    }

    /// Bytes a record has left for a resident `$INDEX_ROOT` value: the record minus its other
    /// attributes, the terminator, and this attribute's own header.
    /// Bytes one attribute may occupy in this record, header included.
    fn attr_room(&self, raw: &[u8], type_code: u32) -> Result<usize> {
        let others: u32 = collect_attrs(raw)?
            .iter()
            .filter(|a| attr_type(a) != type_code)
            .map(|a| a.len() as u32)
            .sum();
        // The record header is not free space: attributes begin at the record's attribute offset.
        let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
        Ok(self
            .vol
            .record_size()
            .saturating_sub(start as u32)
            .saturating_sub(others)
            .saturating_sub(4) as usize)
    }

    /// Whether a record can hold a new `$INDEX_ROOT` and a new `$INDEX_ALLOCATION` at once.
    ///
    /// `attr_room` answers for one attribute against the record as it stands; a split changes both,
    /// so this adds the two sizes to everything else the record carries.
    fn index_growth_fits(&self, raw: &[u8], root_value: &[u8], alloc_attr: &[u8]) -> Result<bool> {
        let others: u32 = collect_attrs(raw)?
            .iter()
            .filter(|a| {
                let t = attr_type(a);
                t != ATTR_INDEX_ROOT && t != ATTR_INDEX_ALLOCATION
            })
            .map(|a| a.len() as u32)
            .sum();
        let root_len = resident_attr(ATTR_INDEX_ROOT, root_value).len() as u32;
        let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as u32;
        Ok(start + others + root_len + alloc_attr.len() as u32 + 4 <= self.vol.record_size())
    }

    /// Rewrite a directory record with a new `$INDEX_ROOT` and, when it grew, a new allocation.
    fn repatch_index(
        &self,
        raw: &[u8],
        root: Option<&[u8]>,
        alloc_attr: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        let mut patched = raw.to_vec();
        let usn = unfix_record(&mut patched, self.vol.sector_size())?;
        if let Some(value) = root {
            replace_attr(
                &mut patched,
                ATTR_INDEX_ROOT,
                &resident_attr(ATTR_INDEX_ROOT, value),
            )?;
        }
        if let Some(value) = alloc_attr {
            replace_attr(&mut patched, ATTR_INDEX_ALLOCATION, value)?;
        }
        Record::protect(&mut patched, self.vol.sector_size(), usn)?;
        Ok(patched)
    }

    /// Insert one key into an already-spilled directory index by rewriting a single block.
    ///
    /// Returns `None` when the directory's shape is not the chain this path writes (one `END`
    /// entry in `$INDEX_ROOT` pointing at VCN 0), so the caller falls back to a full rebuild.
    /// A block that overflows splits in two: the original keeps the lower half and its `END`
    /// pointer moves to the new block, which inherits the old successor. Only the split block and
    /// the new one are written — the rest of the chain is untouched, and no key is ever re-sorted
    /// against the whole directory.
    #[allow(clippy::too_many_arguments)]
    fn insert_into_chain(
        &self,
        parent: u64,
        rec: &Record,
        root_value: &[u8],
        raw: Vec<u8>,
        entry: &IndexEntry,
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<Option<Vec<u8>>> {
        let root_entries = crate::index::parse_block(root_value, crate::index::ROOT_HEADER_OFF)?;
        if root_entries.len() != 1 || !root_entries[0].is_last {
            return Ok(None);
        }
        let Some(first) = root_entries[0].child_vcn else {
            return Ok(None);
        };
        let Some(alloc_attr) = rec.index_attr(ATTR_INDEX_ALLOCATION)? else {
            return Ok(None);
        };
        let (mut runs, alloc_size) = match &alloc_attr.value {
            crate::attr::Value::NonResident(nr) => (nr.runs.clone(), nr.alloc_size),
            _ => return Ok(None),
        };

        let cs = self.vol.cluster_size() as u64;
        let target = &entry.name.name;
        let mut vcn = first;
        loop {
            let block = self.vol.read_indx(parent, vcn)?;
            let entries = crate::index::parse_block(&block, crate::index::INDX_HEADER_OFF)?;
            let next = entries
                .iter()
                .rev()
                .find(|e| e.is_last)
                .and_then(|e| e.child_vcn);
            let mut keys: Vec<IndexEntry> =
                entries.iter().filter(|e| !e.is_last).cloned().collect();

            // Where the key belongs in this block, and whether it is already here. A key that
            // matches the same record is an update (a data write rewrites the parent's entry);
            // the same name on a different record is a real collision.
            let mut pos = keys.len();
            let mut replace = false;
            for (i, e) in keys.iter().enumerate() {
                match self.vol.upcase().cmp_name(target, &e.name.name) {
                    std::cmp::Ordering::Greater => continue,
                    std::cmp::Ordering::Equal => {
                        if e.file_ref != entry.file_ref {
                            return Err(Error::InvalidArg(
                                "name already exists in this directory".into(),
                            ));
                        }
                        pos = i;
                        replace = true;
                        break;
                    }
                    std::cmp::Ordering::Less => {
                        pos = i;
                        break;
                    }
                }
            }

            // Keys sort after everything in this block: descend, unless this is the tail.
            if pos == keys.len() {
                if let Some(child) = next {
                    vcn = child;
                    continue;
                }
            }

            if replace {
                keys[pos] = entry.clone();
            } else {
                keys.insert(pos, entry.clone());
            }
            let block_size = self.vol.info()?.index_block_size as usize;
            let room = block_size.saturating_sub(crate::index::indx_entries_start(
                block_size,
                self.vol.sector_size() as usize,
            ));
            let fits = index_block_used(&keys, self.vol.sector_size())
                .map(|used| used <= room)
                .unwrap_or(false);

            if fits {
                let fresh = build_indx_block(
                    vcn,
                    &keys,
                    next,
                    self.vol.sector_size(),
                    self.vol.index_block_size(),
                )?;
                let off = block_offset(&runs, vcn, cs)?;
                plan.writes.push((off, fresh));
                return Ok(Some(raw));
            }

            // Split in half: lower half stays, upper half moves to a fresh block at the tail VCN.
            // A longer run list needs more record space than the current attribute takes, and the
            // record may have none left; a rebuild can pack the runs differently, so hand it back
            // rather than fail — and do so *before* allocating, or the cluster would leak.
            let new_vcn = alloc_size / cs;
            let new_size = alloc_size + cs;
            let mut sim = runs.clone();
            sim.push(DataRun {
                vcn: new_vcn,
                length: 1,
                lcn: None,
            });
            let sim_value = nonresident_typed(ATTR_INDEX_ALLOCATION, &sim, new_size, new_size);
            if sim_value.len() > self.attr_room(&raw, ATTR_INDEX_ALLOCATION)? {
                return Ok(None);
            }
            let mut added = alloc.alloc(1)?;
            for r in &mut added {
                r.vcn = new_vcn;
            }
            runs.extend(added.iter().copied());
            let upper = keys.split_off(keys.len() / 2);
            let lower = keys;

            let low_vcn = vcn;
            let low = build_indx_block(
                low_vcn,
                &lower,
                Some(new_vcn),
                self.vol.sector_size(),
                self.vol.index_block_size(),
            )?;
            let high = build_indx_block(
                new_vcn,
                &upper,
                next,
                self.vol.sector_size(),
                self.vol.index_block_size(),
            )?;
            plan.writes.push((block_offset(&runs, low_vcn, cs)?, low));
            plan.writes.push((block_offset(&runs, new_vcn, cs)?, high));

            let value = nonresident_typed(ATTR_INDEX_ALLOCATION, &runs, new_size, new_size);
            let mut patched = raw;
            let usn = unfix_record(&mut patched, self.vol.sector_size())?;
            replace_attr(&mut patched, ATTR_INDEX_ALLOCATION, &value)?;
            Record::protect(&mut patched, self.vol.sector_size(), usn)?;
            return Ok(Some(patched));
        }
    }

    /// Rewrite a directory's index from a sorted list of entries, inline when it fits.
    ///
    /// Kept separate from `parent_with_entry` because a rename can change two directories at once
    /// and, in the same-directory case, needs to remove one name and insert another in one pass.
    #[allow(clippy::too_many_arguments)] // one directory, one index, one allocation, one plan
    fn rebuild_dir(
        &self,
        parent: u64,
        rec: &Record,
        root_value: &[u8],
        raw: Vec<u8>,
        mut entries: Vec<IndexEntry>,
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<Vec<u8>> {
        entries.sort_by(|a, b| self.vol.upcase().cmp_name(&a.name.name, &b.name.name));

        // Retire the old INDX allocation; the rebuild may or may not need a new one.
        if let Some(a) = rec.index_attr(ATTR_INDEX_ALLOCATION)? {
            if let crate::attr::Value::NonResident(nr) = &a.value {
                alloc.free(&nr.runs);
                plan.freed.extend(nr.runs.clone());
            }
        }

        let attrs = collect_attrs(&raw)?;
        let without_root: Vec<Vec<u8>> = attrs
            .into_iter()
            .filter(|a| attr_type(a) != ATTR_INDEX_ROOT && attr_type(a) != ATTR_INDEX_ALLOCATION)
            .collect();

        // Try inline first: one record, no allocation.
        let inline_value = rebuild_index_root(root_value, &entries, false)?;
        let mut candidate = without_root.clone();
        candidate.push(resident_attr(ATTR_INDEX_ROOT, &inline_value));
        if let Ok(record) = assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            parent,
            rec.sequence,
            rec.flags,
            &candidate,
        ) {
            return Ok(record);
        }

        // Spill: pack the sorted keys into INDX blocks, one cluster each.
        let block_size = self.vol.info()?.index_block_size as usize;
        let cs = alloc.cluster_size() as usize;
        if block_size != cs {
            return Err(Error::Unsupported(
                "index block size differs from cluster size; split path assumes one block per cluster",
            ));
        }
        let chunks = pack_blocks(&entries, block_size, self.vol.sector_size() as usize)?;
        let runs = alloc.alloc(chunks.len() as u64)?;
        // Blocks are leaves: the root's separators are what orders them, so no `END` links a
        // block to its sibling. One separator per block, keyed by the block's own last key, is
        // exactly the "key and its subtree" shape the lookup already understands.
        let separators: Vec<IndexEntry> = chunks
            .iter()
            .enumerate()
            .filter_map(|(i, chunk)| {
                chunk.last().map(|last| IndexEntry {
                    file_ref: last.file_ref,
                    name: last.name.clone(),
                    child_vcn: Some(i as u64),
                    is_last: false,
                })
            })
            .collect();
        let prefix = index_root_prefix(self.vol.info()?.index_block_size);
        let separator_value = rebuild_index_root(&prefix, &separators, false)?;
        let alloc_value = nonresident_typed(
            ATTR_INDEX_ALLOCATION,
            &runs,
            chunks.len() as u64 * cs as u64,
            chunks.len() as u64 * cs as u64,
        );

        // Which shape this directory gets is decided *before* its blocks are written: a separator
        // root is resident and has a ceiling, and a directory past that ceiling needs the blocks
        // chained instead, or its later blocks would be unreachable.
        let separated = if separators.is_empty() {
            false
        } else {
            let mut probe = without_root.clone();
            probe.push(resident_attr(ATTR_INDEX_ROOT, &separator_value));
            probe.push(alloc_value.clone());
            assemble(
                self.vol.record_size(),
                self.vol.sector_size(),
                parent,
                rec.sequence,
                rec.flags,
                &probe,
            )
            .is_ok()
        };

        for (i, chunk) in chunks.iter().enumerate() {
            let vcn = i as u64;
            let next_vcn = if separated {
                None
            } else {
                (i + 1 < chunks.len()).then_some(vcn + 1)
            };
            let block = build_indx_block(
                vcn,
                chunk,
                next_vcn,
                self.vol.sector_size(),
                self.vol.index_block_size(),
            )?;
            // The block's device offset is where its VCN actually maps — a run list split by
            // fragmentation does not start every run at VCN 0.
            let off = runs
                .iter()
                .find(|r| vcn >= r.vcn && vcn < r.vcn + r.length)
                .and_then(|r| r.lcn.map(|lcn| (lcn + (vcn - r.vcn)) * cs as u64))
                .ok_or(Error::Corrupt(
                    "index blocks were not allocated contiguously",
                ))?;
            plan.writes.push((off, block));
        }

        let root_value = if separated {
            separator_value
        } else {
            rebuild_index_root(&prefix, &[], true)?
        };
        let mut final_attrs = without_root;
        final_attrs.push(resident_attr(ATTR_INDEX_ROOT, &root_value));
        final_attrs.push(alloc_value);
        assemble(
            self.vol.record_size(),
            self.vol.sector_size(),
            parent,
            rec.sequence,
            rec.flags,
            &final_attrs,
        )
    }

    fn file_name_of(&self, rec: &Record) -> Result<crate::mft::FileName> {
        rec.file_name()?
            .ok_or(Error::Corrupt("record has no $FILE_NAME"))
    }

    /// The `$FILE_NAME` a directory entry stands for — its own name, not the record's first one.
    fn entry_name(&self, entry: &crate::fs::Entry) -> Result<crate::mft::FileName> {
        Ok(crate::mft::FileName {
            parent: entry.parent,
            name: entry.name_units.clone(),
            name_string: entry.name.clone(),
            namespace: 3,
            flags: entry.flags,
            alloc_size: entry.alloc_size,
            size: entry.size,
            created: entry.created,
            modified: entry.modified,
            mft_modified: entry.modified,
            accessed: entry.accessed,
        })
    }

    fn file_name_units(&self, rec: &Record) -> Result<Vec<u16>> {
        Ok(self.file_name_of(rec)?.name)
    }

    /// `$MFT`'s own `$BITMAP`, as (record, in use) pairs for every slot it covers.
    fn mft_bitmap(&self) -> Result<Vec<(u64, bool)>> {
        let rec = self.vol.record(0)?;
        let Some(attr) = rec.attr(ATTR_BITMAP)? else {
            return Ok(Vec::new());
        };
        // Resident on a small table, in clusters on a large one (F-223); `attr_bytes` reads both.
        let bytes = self.vol.attr_bytes(&attr)?;
        let capacity = self.vol.info()?.record_capacity;
        let covered = capacity.min(bytes.len() as u64 * 8);
        let mut out = Vec::with_capacity(covered as usize);
        for n in 0..covered {
            let byte = bytes.get((n / 8) as usize).copied().unwrap_or(0);
            out.push((n, (byte >> (n % 8)) & 1 == 1));
        }
        Ok(out)
    }

    /// Apply a transaction's record-usage changes to record 0's `$BITMAP`.
    ///
    /// The attribute is resident, so its coverage is the record's ceiling — a volume that outgrows
    /// it keeps working (the bitmap simply stops speaking for the tail) instead of failing a write
    /// over bookkeeping.
    fn patch_mft_bitmap(
        &self,
        raw: Vec<u8>,
        bits: &[(u64, bool)],
        grown: Option<&[DataRun]>,
    ) -> Result<Vec<u8>> {
        let capacity = match grown {
            Some(runs) => {
                runlist::total_clusters(runs) * self.vol.cluster_size() as u64
                    / self.vol.record_size() as u64
            }
            None => self.vol.info()?.record_capacity,
        };
        let mut raw = raw;
        // Parse the protected copy first — the parser owns its fixups — then unfix in place to edit.
        let value = {
            let rec = Record::parse(raw.clone(), 0, self.vol.sector_size())?;
            match rec.attr(ATTR_BITMAP)? {
                Some(attr) => match &attr.value {
                    crate::attr::Value::Resident(v) => Some(v.to_vec()),
                    crate::attr::Value::NonResident(_) => {
                        return Err(Error::Corrupt("$MFT $BITMAP must be resident"));
                    }
                },
                None => None,
            }
        };
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        let Some(mut value) = value else {
            Record::protect(&mut raw, self.vol.sector_size(), usn)?;
            return Ok(raw);
        };
        // Cover the new capacity, never past the resident ceiling; slots that appear this way are
        // zeroed, which is what "free" means.
        let covered = (capacity.div_ceil(8) as usize).min(MFT_BITMAP_BYTES);
        value.resize(covered.max(value.len().min(MFT_BITMAP_BYTES)), 0);

        for (n, in_use) in bits {
            if *n >= value.len() as u64 * 8 {
                continue; // past what the resident map can speak for
            }
            let byte = (n / 8) as usize;
            let mask = 1u8 << (n % 8);
            if *in_use {
                value[byte] |= mask;
            } else {
                value[byte] &= !mask;
            }
        }

        replace_attr(&mut raw, ATTR_BITMAP, &resident_attr(ATTR_BITMAP, &value))?;
        Record::protect(&mut raw, self.vol.sector_size(), usn)?;
        Ok(raw)
    }

    /// The next record number that is not in use, growing `$MFT` when the current extent is full.
    fn free_record(&self, alloc: &mut Allocator, plan: &mut Plan) -> Result<u64> {
        let capacity = self.vol.info()?.record_capacity;
        // `$MFT`'s own `$BITMAP` is the record allocator, exactly as `$Bitmap` is the cluster
        // allocator: the first clear bit in the covered range is the free slot, and the record
        // itself is checked before it is handed out, because a bitmap can be wrong.
        for (n, used) in self.mft_bitmap()? {
            if used || n < 16 {
                continue;
            }
            let raw = self.vol.mft_record_raw(n)?;
            if &raw[0..4] != b"FILE" || !Record::parse(raw, n, self.vol.sector_size())?.in_use() {
                plan.mft_bits.push((n, true));
                return Ok(n);
            }
        }
        for n in 16..capacity {
            let raw = self.vol.mft_record_raw(n)?;
            if &raw[0..4] != b"FILE" {
                return Ok(n);
            }
            let rec = Record::parse(raw, n, self.vol.sector_size())?;
            if !rec.in_use() {
                plan.mft_bits.push((n, true));
                return Ok(n);
            }
        }
        // Every slot in the current extent is taken: extend `$MFT`. The added extent is zeroed in
        // this same transaction, so its first slot is free by construction.
        let grown = self.grow_mft(MFT_GROW_CLUSTERS, alloc, plan)?;
        if grown <= capacity {
            return Err(Error::InvalidArg("$MFT cannot grow further".into()));
        }
        plan.mft_bits.push((capacity, true));
        Ok(capacity)
    }

    /// Extend `$MFT` by `clusters` clusters: allocate them, zero them, and patch record 0's
    /// `$DATA` run list in place (F-302). The new run list is published only after commit.
    /// Returns the record capacity of the extended `$MFT` (the volume only learns about it once
    /// the transaction commits, so the caller cannot ask `info()` yet).
    fn grow_mft(&self, clusters: u64, alloc: &mut Allocator, plan: &mut Plan) -> Result<u64> {
        let cs = self.vol.cluster_size() as u64;
        let rec_size = self.vol.record_size() as u64;
        if cs < rec_size {
            return Err(Error::Unsupported(
                "cluster smaller than a record: $MFT cannot grow",
            ));
        }

        let rec0 = self.vol.record(0)?;
        let data = rec0
            .data_attr()?
            .ok_or(Error::Corrupt("$MFT has no $DATA"))?;
        let nr = match &data.value {
            crate::attr::Value::NonResident(nr) => nr.clone(),
            crate::attr::Value::Resident(_) => {
                return Err(Error::Corrupt("$MFT $DATA must be non-resident"));
            }
        };

        let more = alloc.alloc(clusters)?;
        let runs = append_runs(&nr.runs, &more);

        // Zero the new extent so fresh records read as free slots.
        for run in &more {
            let lcn = run.lcn.expect("allocator never returns sparse runs");
            plan.writes
                .push((lcn * cs, vec![0u8; (run.length * cs) as usize]));
        }

        let alloc_size = runlist::total_clusters(&runs) * cs;
        let size = alloc_size;
        let new_attr = nonresident_attr(&runs, alloc_size, size, size);

        let (_, mut raw) = self.vol.mft().read_record_raw(0)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        replace_attr(&mut raw, ATTR_DATA, &new_attr)?;

        let capacity = size / rec_size;

        // The map grows with the table (F-224): extend its stream so the new slots are named
        // instead of falling back to the record scan. The attribute is small (a run list and three
        // lengths), so it usually still fits; when it would not, the map keeps its old coverage and
        // the tail is scanned — bookkeeping never fails a write.
        if let Some(map) = rec0.attr(ATTR_BITMAP)? {
            if let crate::attr::Value::NonResident(m) = &map.value {
                let needed = capacity.div_ceil(8);
                if needed > m.data_size {
                    let total = needed.div_ceil(cs).max(runlist::total_clusters(&m.runs));
                    let attr = nonresident_typed(ATTR_BITMAP, &m.runs, total * cs, needed);
                    if attr.len() + 0x10 <= self.attr_room(&raw, ATTR_BITMAP)? {
                        let grow_by = total.saturating_sub(runlist::total_clusters(&m.runs));
                        let extra = if grow_by > 0 {
                            alloc.alloc(grow_by)?
                        } else {
                            Vec::new()
                        };
                        for run in &extra {
                            let lcn = run.lcn.expect("allocator never returns sparse runs");
                            plan.writes
                                .push((lcn * cs, vec![0u8; (run.length * cs) as usize]));
                        }
                        let new_runs = append_runs(&m.runs, &extra);
                        let mut bytes = self.vol.attr_bytes(&map)?;
                        bytes.resize((total * cs) as usize, 0);
                        let attr = nonresident_typed(ATTR_BITMAP, &new_runs, total * cs, needed);
                        replace_attr(&mut raw, ATTR_BITMAP, &attr)?;
                        plan.map_image = Some((new_runs, bytes));
                    }
                }
            }
        }

        Record::protect(&mut raw, self.vol.sector_size(), usn)?;

        // The commit folds this record's new `$BITMAP` coverage in and writes record 0 with its
        // `$MFTMirr` copy.
        plan.mft0 = Some(raw);
        plan.mft_runs = Some(runs);
        Ok(capacity)
    }

    /// Reserve `bytes` of allocation beyond the current file size (F-307, `F_PREALLOCATE`).
    ///
    /// The file's `data_size` and valid-data-length do not move: nothing readable appears, and a
    /// reader sees the same bytes as before. What changes is `alloc_size` — the clusters are
    /// claimed in `$Bitmap` now, so the stream that fills them later does not fragment.
    pub fn preallocate(&self, path: &str, bytes: u64) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.preallocate_inner(path, bytes);
        self.guarded(r)
    }

    fn preallocate_inner(&self, path: &str, bytes: u64) -> Result<()> {
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() {
            return Err(Error::InvalidArg("path is a directory".into()));
        }
        let data_attr = rec
            .data_attr()?
            .ok_or(Error::Corrupt("file has no $DATA"))?;
        if data_attr.is_compressed() {
            return Err(Error::Unsupported("preallocating a compressed file"));
        }

        let (size, init, old_runs, old_alloc) = match &data_attr.value {
            crate::attr::Value::Resident(v) => (v.len() as u64, v.len() as u64, Vec::new(), 0u64),
            crate::attr::Value::NonResident(nr) => {
                (nr.data_size, nr.init_size, nr.runs.clone(), nr.alloc_size)
            }
        };
        let cs = self.vol.cluster_size() as u64;
        let want = (size + bytes).div_ceil(cs) * cs;
        if want <= old_alloc {
            return Ok(()); // already reserved at least this much
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        // A resident file has no clusters yet: its bytes move out before anything is reserved.
        let mut runs = old_runs;
        if runs.is_empty() && size > 0 {
            let need = size.div_ceil(cs);
            runs = alloc.alloc(need)?;
            let old = self.vol.read_file(path)?;
            stage_stream(&runs, cs, 0, &old, &mut plan)?;
        }

        let have = runlist::total_clusters(&runs);
        let need = want / cs - have;
        if need > 0 {
            let more = alloc.alloc(need)?;
            runs = append_runs(&runs, &more);
        }
        let alloc_size = runlist::total_clusters(&runs) * cs;

        // Size and valid-data-length are untouched: this is a reservation, not a write.
        let new_attr = nonresident_attr(&runs, alloc_size, size, init);
        let times = now_filetime();
        let mut fn_value = self.vol.attr_bytes(
            &rec.attr(ATTR_FILE_NAME)?
                .ok_or(Error::Corrupt("file has no $FILE_NAME"))?,
        )?;
        fn_value[0x28..0x30].copy_from_slice(&alloc_size.to_le_bytes());
        fn_value[0x30..0x38].copy_from_slice(&size.to_le_bytes());
        let fn_attr = resident_attr(ATTR_FILE_NAME, &fn_value);

        let (dev_off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        replace_attr(&mut raw, ATTR_DATA, &new_attr)?;
        replace_attr(&mut raw, ATTR_FILE_NAME, &fn_attr)?;
        patch_standard_info(&mut raw, times)?;
        Record::protect(&mut raw, self.vol.sector_size(), usn)?;
        plan.writes.push((dev_off, raw));

        // The directory entry's sizes describe the file, not the reservation.
        let key = IndexEntry {
            file_ref: entry.record,
            name: crate::mft::FileName {
                alloc_size,
                size,
                ..self.file_name_of(&rec)?
            },
            child_vcn: None,
            is_last: false,
        };
        let parent_raw = self.parent_with_entry(entry.parent, key, true, &mut alloc, &mut plan)?;
        self.commit(
            entry.record,
            &[],
            Some((entry.parent, &parent_raw)),
            &alloc,
            plan,
        )
    }

    /// Write `bytes` at `offset`, zero-filling any gap. Small files stay resident; larger ones
    /// extend their run list in place rather than being rebuilt (F-302).
    pub fn overwrite_at(&self, path: &str, offset: u64, bytes: &[u8]) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.overwrite_inner(path, offset, bytes);
        self.guarded(r)
    }

    fn overwrite_inner(&self, path: &str, offset: u64, bytes: &[u8]) -> Result<()> {
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() {
            return Err(Error::InvalidArg("path is a directory".into()));
        }
        let data_attr = rec
            .data_attr()?
            .ok_or(Error::Corrupt("file has no $DATA"))?;

        // Compressed data is read-only unless the caller opted into decompress-on-write (F-304).
        if data_attr.is_compressed() {
            let end = offset + bytes.len() as u64;
            if !self.vol.write_policy().decompress_on_write {
                return Err(Error::Unsupported(
                    "file is compressed; writing needs the decompress-on-write policy",
                ));
            }
            let mut content = self.vol.read_file(path)?;
            if (content.len() as u64) < end {
                content.resize(end as usize, 0);
            }
            content[offset as usize..end as usize].copy_from_slice(bytes);
            self.vol
                .log_session("write: compressed file decompressed because the policy allowed it")?;
            return self.rewrite(path, &content);
        }

        let (old_size, old_init, old_runs) = match &data_attr.value {
            crate::attr::Value::Resident(v) => (v.len() as u64, v.len() as u64, Vec::new()),
            crate::attr::Value::NonResident(nr) => (nr.data_size, nr.init_size, nr.runs.clone()),
        };

        let end = offset + bytes.len() as u64;
        // Past the valid data length the file reads as zeros, so a write that starts beyond it has
        // to lay those zeros down rather than promote stale clusters into view (F-305). The
        // resident path grows its value; the clustered path writes the gap cluster by cluster.
        let zero_from = old_init.min(offset);

        // Resident files are tiny by definition: splice the whole value and rewrite the record.
        if old_runs.is_empty() && end <= RESIDENT_LIMIT as u64 {
            let mut content = match &data_attr.value {
                crate::attr::Value::Resident(v) => v.to_vec(),
                _ => Vec::new(),
            };
            if (content.len() as u64) < end {
                content.resize(end as usize, 0);
            }
            content[offset as usize..end as usize].copy_from_slice(bytes);
            return self.rewrite(path, &content);
        }

        let cs = self.vol.cluster_size() as u64;
        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        let mut runs = old_runs;
        let mut alloc_size = runlist::total_clusters(&runs) * cs;

        // A resident file that just outgrew its record: move its bytes into fresh clusters first.
        if alloc_size == 0 && old_size > 0 {
            let need = old_size.div_ceil(cs);
            runs = alloc.alloc(need)?;
            alloc_size = runlist::total_clusters(&runs) * cs;
            let old = self.vol.read_file(path)?;
            stage_stream(&runs, cs, 0, &old, &mut plan)?;
        }

        if end > alloc_size {
            let extra = (end - alloc_size).div_ceil(cs);
            let more = alloc.alloc(extra)?;
            runs = append_runs(&runs, &more);
            alloc_size = runlist::total_clusters(&runs) * cs;
        }

        // Write only the clusters this call touches. A boundary cluster is read back so bytes
        // outside the written range survive — but the read must see this transaction's own staged
        // bytes, not the on-disk ones it is about to replace.
        let first = zero_from / cs;
        let last = end.div_ceil(cs);
        let mut punch: Vec<u64> = Vec::new();
        for c in first..last.max(first + 1) {
            let lo = c * cs;
            if lo >= alloc_size {
                break;
            }
            let hi = lo + cs;
            let lcn = match runlist::map_offset(&runs, cs as u32, lo) {
                Some(off) => off,
                None => {
                    // The cluster is a hole: a write has to give it storage of its own.
                    allocate_at(&mut runs, lo / cs, &mut alloc)?;
                    runlist::map_offset(&runs, cs as u32, lo)
                        .ok_or(Error::Corrupt("cluster outside the run list"))?
                }
            };
            let slot = plan.writes.iter().position(|(off, _)| *off == lcn);
            let mut buf = match slot {
                Some(i) => plan.writes[i].1.clone(),
                None => {
                    let mut b = vec![0u8; cs as usize];
                    if lo < old_init {
                        let keep = (old_init.min(hi) - lo) as usize;
                        read_stream(&runs, cs, lo, &mut b[..keep], self.vol.dev())?;
                    }
                    b
                }
            };
            // The gap the write skipped over is defined as zeros, and we are writing it.
            let zero_lo = zero_from.max(lo);
            let zero_hi = offset.min(hi);
            if zero_hi > zero_lo {
                let dst = (zero_lo - lo) as usize;
                buf[dst..dst + (zero_hi - zero_lo) as usize].fill(0);
            }
            let from = offset.max(lo);
            let to = end.min(hi);
            if to > from {
                let dst = (from - lo) as usize;
                buf[dst..dst + (to - from) as usize]
                    .copy_from_slice(&bytes[(from - offset) as usize..(to - offset) as usize]);
            }
            // A cluster this call covered completely and left holding nothing but zeros goes back
            // to being a hole: the space is freed in the same transaction that wrote the zeros.
            if offset <= lo && hi <= end && buf.iter().all(|b| *b == 0) {
                punch.push(lo / cs);
            }
            match slot {
                Some(i) => plan.writes[i].1 = buf,
                None => plan.writes.push((lcn, buf)),
            }
        }
        for vcn in punch {
            sparsify_at(&mut runs, vcn, &mut alloc);
        }

        let new_size = old_size.max(end);
        let new_init = old_init.max(end);
        let alloc_size = runlist::total_clusters(&runs) * cs
            - runs
                .iter()
                .filter(|r| r.lcn.is_none())
                .map(|r| r.length)
                .sum::<u64>()
                * cs;
        let new_attr = nonresident_attr(&runs, alloc_size, new_size, new_init);
        let times = now_filetime();
        let mut fn_value = self.vol.attr_bytes(
            &rec.attr(ATTR_FILE_NAME)?
                .ok_or(Error::Corrupt("file has no $FILE_NAME"))?,
        )?;
        fn_value[0x28..0x30].copy_from_slice(&alloc_size.to_le_bytes());
        fn_value[0x30..0x38].copy_from_slice(&new_size.to_le_bytes());
        for i in 1..4 {
            fn_value[8 + i * 8..8 + i * 8 + 8].copy_from_slice(&times.to_le_bytes());
        }
        let fn_attr = resident_attr(ATTR_FILE_NAME, &fn_value);

        let (dev_off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        replace_attr(&mut raw, ATTR_DATA, &new_attr)?;
        replace_attr(&mut raw, ATTR_FILE_NAME, &fn_attr)?;
        patch_standard_info(&mut raw, times)?;
        Record::protect(&mut raw, self.vol.sector_size(), usn)?;
        plan.writes.push((dev_off, raw));

        let key = IndexEntry {
            file_ref: entry.record,
            name: crate::mft::FileName {
                alloc_size,
                size: new_size,
                ..self.file_name_of(&rec)?
            },
            child_vcn: None,
            is_last: false,
        };
        let parent_raw = self.parent_with_entry(entry.parent, key, true, &mut alloc, &mut plan)?;
        self.commit(
            entry.record,
            &[],
            Some((entry.parent, &parent_raw)),
            &alloc,
            plan,
        )
    }
}

/// Give the hole at `vcn` a cluster of its own, splitting the sparse run around it.
fn allocate_at(runs: &mut Vec<DataRun>, vcn: u64, alloc: &mut Allocator) -> Result<()> {
    let i = runs
        .iter()
        .position(|r| r.vcn <= vcn && vcn < r.end_vcn())
        .ok_or(Error::Corrupt("cluster outside the run list"))?;
    let hole = runs[i];
    if hole.lcn.is_some() {
        return Ok(());
    }
    let made = alloc.alloc(1)?;
    let lcn = made.first().and_then(|r| r.lcn).ok_or(Error::NoSpace)?;
    let mut split: Vec<DataRun> = Vec::with_capacity(3);
    if vcn > hole.vcn {
        split.push(DataRun {
            vcn: hole.vcn,
            lcn: None,
            length: vcn - hole.vcn,
        });
    }
    split.push(DataRun {
        vcn,
        lcn: Some(lcn),
        length: 1,
    });
    if hole.end_vcn() > vcn + 1 {
        split.push(DataRun {
            vcn: vcn + 1,
            lcn: None,
            length: hole.end_vcn() - vcn - 1,
        });
    }
    runs.splice(i..i + 1, split);
    Ok(())
}

/// Turn the stored cluster at `vcn` back into a hole, freeing its cluster.
fn sparsify_at(runs: &mut Vec<DataRun>, vcn: u64, alloc: &mut Allocator) {
    let Some(i) = runs.iter().position(|r| r.vcn <= vcn && vcn < r.end_vcn()) else {
        return;
    };
    let run = runs[i];
    let Some(lcn) = run.lcn else {
        return;
    };
    let at = lcn + (vcn - run.vcn);
    alloc.free(&[DataRun {
        vcn: 0,
        lcn: Some(at),
        length: 1,
    }]);
    let mut split: Vec<DataRun> = Vec::with_capacity(3);
    if vcn > run.vcn {
        split.push(DataRun {
            vcn: run.vcn,
            lcn: Some(lcn),
            length: vcn - run.vcn,
        });
    }
    split.push(DataRun {
        vcn,
        lcn: None,
        length: 1,
    });
    if run.end_vcn() > vcn + 1 {
        split.push(DataRun {
            vcn: vcn + 1,
            lcn: Some(at + 1),
            length: run.end_vcn() - vcn - 1,
        });
    }
    runs.splice(i..i + 1, split);
    coalesce(runs);
}

/// Merge neighbouring runs that describe the same thing, then renumber VCNs.
fn coalesce(runs: &mut Vec<DataRun>) {
    let mut out: Vec<DataRun> = Vec::with_capacity(runs.len());
    for r in runs.iter().copied() {
        if r.length == 0 {
            continue;
        }
        match out.last_mut() {
            Some(last)
                if last.lcn.is_none() && r.lcn.is_none()
                    || matches!((last.lcn, r.lcn), (Some(a), Some(b)) if a + last.length == b) =>
            {
                last.length += r.length;
            }
            _ => out.push(r),
        }
    }
    let mut vcn = 0u64;
    for r in out.iter_mut() {
        r.vcn = vcn;
        vcn += r.length;
    }
    *runs = out;
}

/// Append `more` runs to a run list, merging when the clusters happen to be adjacent.
fn append_runs(base: &[DataRun], more: &[DataRun]) -> Vec<DataRun> {
    let mut out: Vec<DataRun> = base.to_vec();
    let mut vcn = runlist::total_clusters(base);
    for r in more {
        let start = vcn;
        vcn += r.length;
        match (out.last_mut(), r.lcn) {
            (Some(last), Some(lcn)) if last.lcn.map(|l| l + last.length) == Some(lcn) => {
                last.length += r.length;
            }
            _ => out.push(DataRun {
                vcn: start,
                lcn: r.lcn,
                length: r.length,
            }),
        }
    }
    // Re-number VCNs after merges so the encoded run list stays dense.
    let mut v = 0u64;
    for r in out.iter_mut() {
        r.vcn = v;
        v += r.length;
    }
    out
}

/// Read `len` bytes at stream offset `off` into `buf`.
fn read_stream(
    runs: &[DataRun],
    cs: u64,
    off: u64,
    buf: &mut [u8],
    dev: &dyn BlockDevice,
) -> Result<()> {
    read_runs(dev, runs, cs as u32, off, buf)
}

/// Stage a byte range of a stream into cluster-aligned writes.
fn stage_stream(runs: &[DataRun], cs: u64, off: u64, bytes: &[u8], plan: &mut Plan) -> Result<()> {
    let mut done = 0usize;
    while done < bytes.len() {
        let pos = off + done as u64;
        let cluster = pos / cs;
        let lo = cluster * cs;
        let mut buf = vec![0u8; cs as usize];
        let keep = (cs - (pos - lo)) as usize;
        let take = keep.min(bytes.len() - done);
        buf[(pos - lo) as usize..(pos - lo) as usize + take]
            .copy_from_slice(&bytes[done..done + take]);
        let lcn = runlist::map_offset(runs, cs as u32, lo)
            .ok_or(Error::Corrupt("cluster outside the run list"))?;
        plan.writes.push((lcn, buf));
        done += take;
    }
    Ok(())
}

/// Unfix a record and report the update sequence number it carried, so `protect` can put it back.
fn unfix_record(raw: &mut [u8], sector_size: u32) -> Result<u16> {
    let usa_off = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    if usa_off + 2 > raw.len() {
        return Err(Error::Corrupt("record has no update sequence array"));
    }
    let usn = u16::from_le_bytes([raw[usa_off], raw[usa_off + 1]]);
    Record::unfix(raw, sector_size)?;
    Ok(usn)
}

/// Replace the first attribute of `type_code` in an unfixed record, keeping its attribute id.
pub(crate) fn replace_attr(raw: &mut Vec<u8>, type_code: u32, new_attr: &[u8]) -> Result<()> {
    let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let used = u32::from_le_bytes(raw[0x18..0x1C].try_into().expect("record header")) as usize;
    if start < 0x20 || used > raw.len() || used < start + 4 {
        return Err(Error::Corrupt("record attribute list is not usable"));
    }

    let mut attrs: Vec<Vec<u8>> = Vec::new();
    let mut pos = start;
    loop {
        if pos + 4 > used {
            return Err(Error::Corrupt("attribute list runs past the record"));
        }
        let t = u32::from_le_bytes(raw[pos..pos + 4].try_into().expect("attr type"));
        if t == crate::attr::ATTR_END {
            break;
        }
        if pos + 8 > used {
            return Err(Error::Corrupt("truncated attribute header"));
        }
        let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().expect("attr len")) as usize;
        if len < 0x18 || pos + len > used {
            return Err(Error::Corrupt("attribute length is out of bounds"));
        }
        attrs.push(raw[pos..pos + len].to_vec());
        pos += len;
    }

    let mut replaced = false;
    let mut total = start;
    for a in attrs.iter_mut() {
        if !replaced && u32::from_le_bytes(a[0..4].try_into().expect("attr type")) == type_code {
            let mut na = new_attr.to_vec();
            na[0x0E..0x10].copy_from_slice(&a[0x0E..0x10]);
            *a = na;
            replaced = true;
        }
        total += a.len();
    }
    if !replaced {
        return Err(Error::Corrupt("attribute to replace is not in the record"));
    }

    let record_size = u32::from_le_bytes(raw[0x1C..0x20].try_into().expect("record size")) as usize;
    if total + 4 > record_size {
        return Err(Error::InvalidArg(
            "record is too full for this attribute".into(),
        ));
    }
    let mut out = raw[..start].to_vec();
    for a in &attrs {
        out.extend_from_slice(a);
    }
    out.extend_from_slice(&crate::attr::ATTR_END.to_le_bytes());
    let used_new = out.len();
    out.resize(record_size, 0);
    out[0x18..0x1C].copy_from_slice(&(used_new as u32).to_le_bytes());
    *raw = out;
    Ok(())
}

/// Refresh the four timestamps in a resident `$STANDARD_INFORMATION`.
///
/// It touches the timestamps and nothing else. The flags at `0x20` are the file's attributes, and
/// this used to be handed `Record::flags` — the *record* header's in-use/directory bits — so a
/// timestamp refresh wrote `1` (read-only) over them. It only showed up once a file grew big enough
/// to take this path: a 40 KiB `cp` came back `-r--r--r--` through the mount while a 4-byte one was
/// fine.
fn patch_standard_info(raw: &mut [u8], times: u64) -> Result<()> {
    let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let used = u32::from_le_bytes(raw[0x18..0x1C].try_into().expect("record header")) as usize;
    let mut pos = start;
    while pos + 8 <= used {
        let t = u32::from_le_bytes(raw[pos..pos + 4].try_into().expect("attr type"));
        if t == crate::attr::ATTR_END {
            break;
        }
        let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().expect("attr len")) as usize;
        if len < 0x18 || pos + len > used || pos + len > raw.len() {
            return Err(Error::Corrupt("attribute length is out of bounds"));
        }
        if t == ATTR_STANDARD_INFORMATION {
            let val = pos + u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
            if val + 0x48 > raw.len() {
                return Err(Error::Corrupt("$STANDARD_INFORMATION value is truncated"));
            }
            for i in 0..4 {
                raw[val + i * 8..val + i * 8 + 8].copy_from_slice(&times.to_le_bytes());
            }
            return Ok(());
        }
        pos += len;
    }
    Err(Error::Corrupt("record has no $STANDARD_INFORMATION"))
}

/// Set mtime/atime on an existing record (F-207, `utimensat`). `$STANDARD_INFORMATION` is the
/// authority for times; `$FILE_NAME` carries a copy that Windows shows in a directory listing, so
/// both move together or a Windows user sees a stale date.
impl Volume {
    pub fn set_times(&self, path: &str, times: crate::fs::Times) -> Result<()> {
        let _gate = self.write_gate();
        self.check_writable()?;
        let r = self.set_times_inner(path, times);
        match r {
            Err(Error::Corrupt(code)) => {
                let detail = format!("write path hit {code}; handle is now read-only");
                self.fail_stop(code, detail.clone());
                Err(Error::Fault { code, detail })
            }
            other => other,
        }
    }

    fn set_times_inner(&self, path: &str, times: crate::fs::Times) -> Result<()> {
        let entry = self.lookup(path)?;
        let rec = self.record(entry.record)?;
        if rec.is_dir() {
            return Err(Error::InvalidArg(
                "setting times on a directory is not supported yet".into(),
            ));
        }

        let (dev_off, mut raw) = self.mft().read_record_raw(entry.record)?;
        let usn = unfix_record(&mut raw, self.sector_size())?;
        set_standard_info_times(&mut raw, times)?;

        // Mirror the two user-visible stamps into `$FILE_NAME`.
        let fn_attr = rec
            .attr(ATTR_FILE_NAME)?
            .ok_or(Error::Corrupt("file has no $FILE_NAME"))?;
        let mut fn_value = self.attr_bytes(&fn_attr)?;
        fn_value[0x08..0x10].copy_from_slice(&times.created.to_le_bytes());
        fn_value[0x10..0x18].copy_from_slice(&times.modified.to_le_bytes());
        fn_value[0x18..0x20].copy_from_slice(&times.mft_modified.to_le_bytes());
        fn_value[0x20..0x28].copy_from_slice(&times.accessed.to_le_bytes());
        replace_attr(
            &mut raw,
            ATTR_FILE_NAME,
            &resident_attr(ATTR_FILE_NAME, &fn_value),
        )?;

        crate::mft::Record::protect(&mut raw, self.sector_size(), usn)?;
        let mut txn = self.txn()?;
        txn.write(dev_off, &raw)?;
        txn.commit()
    }
}

/// Overwrite the four stamps in the record's `$STANDARD_INFORMATION`, leaving flags alone.
fn set_standard_info_times(raw: &mut [u8], times: crate::fs::Times) -> Result<()> {
    let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let used = u32::from_le_bytes(raw[0x18..0x1C].try_into().expect("record header")) as usize;
    let mut pos = start;
    while pos + 8 <= used {
        let t = u32::from_le_bytes(raw[pos..pos + 4].try_into().expect("attr type"));
        if t == crate::attr::ATTR_END {
            break;
        }
        let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().expect("attr len")) as usize;
        if len < 0x18 || pos + len > used || pos + len > raw.len() {
            return Err(Error::Corrupt("attribute length is out of bounds"));
        }
        if t == ATTR_STANDARD_INFORMATION {
            let val = pos + u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
            if val + 0x20 > raw.len() {
                return Err(Error::Corrupt("$STANDARD_INFORMATION value is truncated"));
            }
            for (i, stamp) in [
                times.created,
                times.modified,
                times.mft_modified,
                times.accessed,
            ]
            .iter()
            .enumerate()
            {
                raw[val + i * 8..val + i * 8 + 8].copy_from_slice(&stamp.to_le_bytes());
            }
            return Ok(());
        }
        pos += len;
    }
    Err(Error::Corrupt("record has no $STANDARD_INFORMATION"))
}

/// Attribute name of a raw attribute slice, when it has one (F-209).
fn attr_name_of(a: &[u8]) -> Option<String> {
    let len = *a.get(9)? as usize;
    if len == 0 || a.len() < 0x10 {
        return None;
    }
    let off = u16::from_le_bytes([a[0x0A], a[0x0B]]) as usize;
    let raw = a.get(off..off + len * 2)?;
    let units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// Insert, replace or delete one attribute, matched by type *and* name (F-209).
///
/// `replace_attr` matches on type alone, which is correct for the unnamed `$DATA` and wrong for a
/// named stream: it would overwrite the file's own contents with an extended attribute.
fn upsert_attr(
    raw: &mut Vec<u8>,
    type_code: u32,
    name: Option<&str>,
    new_attr: Option<&[u8]>,
) -> Result<()> {
    let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let used = u32::from_le_bytes(raw[0x18..0x1C].try_into().expect("record header")) as usize;
    if start < 0x20 || used > raw.len() || used < start + 4 {
        return Err(Error::Corrupt("record attribute list is not usable"));
    }

    let mut attrs: Vec<Vec<u8>> = Vec::new();
    let mut pos = start;
    loop {
        if pos + 4 > used {
            return Err(Error::Corrupt("attribute list runs past the record"));
        }
        let t = u32::from_le_bytes(raw[pos..pos + 4].try_into().expect("attr type"));
        if t == crate::attr::ATTR_END {
            break;
        }
        let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().expect("attr len")) as usize;
        if len < 0x18 || pos + len > used {
            return Err(Error::Corrupt("attribute length is out of bounds"));
        }
        attrs.push(raw[pos..pos + len].to_vec());
        pos += len;
    }

    let mut found = false;
    let mut out_attrs: Vec<Vec<u8>> = Vec::new();
    for a in attrs.into_iter() {
        let same = u32::from_le_bytes(a[0..4].try_into().expect("type")) == type_code
            && attr_name_of(&a).as_deref() == name;
        if same {
            found = true;
            if let Some(na) = new_attr {
                let mut na = na.to_vec();
                // Keep the attribute id: references elsewhere (attribute lists) stay valid.
                na[0x0E..0x10].copy_from_slice(&a[0x0E..0x10]);
                out_attrs.push(na);
            }
            continue; // a delete drops it
        }
        out_attrs.push(a);
    }
    if !found {
        match new_attr {
            Some(na) => out_attrs.push(na.to_vec()),
            None => return Err(Error::NotFound),
        }
    }

    let record_size = u32::from_le_bytes(raw[0x1C..0x20].try_into().expect("record size")) as usize;
    let total: usize = start + out_attrs.iter().map(|a| a.len()).sum::<usize>() + 4;
    if total > record_size {
        return Err(Error::InvalidArg(
            "record is too full for this attribute".into(),
        ));
    }
    let mut out = raw[..start].to_vec();
    for a in &out_attrs {
        out.extend_from_slice(a);
    }
    out.extend_from_slice(&crate::attr::ATTR_END.to_le_bytes());
    let used_new = out.len();
    out.resize(record_size, 0);
    out[0x18..0x1C].copy_from_slice(&(used_new as u32).to_le_bytes());
    *raw = out;
    Ok(())
}

/// One list entry per raw attribute blob, all attributed to `record` (F-229).
fn list_entries_from(record: u64, attrs: &[Vec<u8>]) -> Vec<crate::attr::ListEntry> {
    attrs
        .iter()
        .map(|a| crate::attr::ListEntry {
            type_code: u32::from_le_bytes(a[0..4].try_into().expect("attr type")),
            name: attr_name_of(a),
            start_vcn: if *a.get(8).unwrap_or(&0) != 0 {
                u64::from_le_bytes(a[0x10..0x18].try_into().expect("start vcn"))
            } else {
                0
            },
            record,
            id: u16::from_le_bytes([a[0x0E], a[0x0F]]),
        })
        .collect()
}

/// A resident `$ATTRIBUTE_LIST` attribute naming where each attribute lives (F-229).
fn list_attr(entries: &[crate::attr::ListEntry]) -> Vec<u8> {
    resident_attr(ATTR_ATTRIBUTE_LIST, &crate::attr::encode_list(entries))
}

/// A resident attribute that carries a name (an extended-attribute stream, F-209).
fn named_resident_attr(type_code: u32, name: &str, value: &[u8]) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let value_off = align8(0x18 + units.len() * 2);
    let mut a = vec![0u8; value_off];
    a[0..4].copy_from_slice(&type_code.to_le_bytes());
    a[9] = units.len() as u8;
    a[0x0A..0x0C].copy_from_slice(&0x18u16.to_le_bytes());
    a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
    a[0x14..0x16].copy_from_slice(&(value_off as u16).to_le_bytes());
    for (i, u) in units.iter().enumerate() {
        a[0x18 + i * 2..0x18 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
    }
    a.extend_from_slice(value);
    a.resize(align8(a.len()), 0);
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

/// A non-resident attribute that carries a name, for streams too big for the record.
fn named_nonresident_attr(
    name: &str,
    runs: &[DataRun],
    alloc: u64,
    size: u64,
    init: u64,
) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let name_off = 0x40usize;
    let run_off = align8(name_off + units.len() * 2);
    let segments: Vec<(Option<u64>, u64)> = runs.iter().map(|r| (r.lcn, r.length)).collect();
    let encoded = runlist::encode(&segments);

    let mut a = vec![0u8; run_off];
    a[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
    a[8] = 1;
    a[9] = units.len() as u8;
    a[0x0A..0x0C].copy_from_slice(&(name_off as u16).to_le_bytes());
    for (i, u) in units.iter().enumerate() {
        a[name_off + i * 2..name_off + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
    }
    a[0x18..0x20].copy_from_slice(
        &runlist::total_clusters(runs)
            .saturating_sub(1)
            .to_le_bytes(),
    );
    a[0x20..0x22].copy_from_slice(&(run_off as u16).to_le_bytes());
    a[0x28..0x30].copy_from_slice(&alloc.to_le_bytes());
    a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    a[0x38..0x40].copy_from_slice(&init.to_le_bytes());
    a.extend_from_slice(&encoded);
    a.resize(align8(a.len()), 0);
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

/// Re-serialise a record's attribute area from a list of ready-made attributes.
fn rebuild_attrs(raw: &mut Vec<u8>, attrs: &[Vec<u8>]) -> Result<()> {
    let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let record_size = u32::from_le_bytes(raw[0x1C..0x20].try_into().expect("record size")) as usize;
    let total: usize = start + attrs.iter().map(|a| a.len()).sum::<usize>() + 4;
    if total > record_size {
        return Err(Error::InvalidArg(
            "record is too full for this attribute".into(),
        ));
    }
    let mut out = raw[..start].to_vec();
    for a in attrs {
        out.extend_from_slice(a);
    }
    out.extend_from_slice(&crate::attr::ATTR_END.to_le_bytes());
    let used_new = out.len();
    out.resize(record_size, 0);
    out[0x18..0x1C].copy_from_slice(&(used_new as u32).to_le_bytes());
    *raw = out;
    Ok(())
}

/// Split a record's attributes into owned byte vectors, plus the area's start offset.
fn split_attrs(raw: &[u8]) -> Result<(usize, Vec<Vec<u8>>)> {
    let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let used = u32::from_le_bytes(raw[0x18..0x1C].try_into().expect("record header")) as usize;
    if start < 0x20 || used > raw.len() || used < start + 4 {
        return Err(Error::Corrupt("record attribute list is not usable"));
    }
    let mut attrs = Vec::new();
    let mut pos = start;
    loop {
        if pos + 4 > used {
            return Err(Error::Corrupt("attribute list runs past the record"));
        }
        let t = u32::from_le_bytes(raw[pos..pos + 4].try_into().expect("attr type"));
        if t == crate::attr::ATTR_END {
            break;
        }
        let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().expect("attr len")) as usize;
        if len < 0x18 || pos + len > used {
            return Err(Error::Corrupt("attribute length is out of bounds"));
        }
        attrs.push(raw[pos..pos + len].to_vec());
        pos += len;
    }
    Ok((start, attrs))
}
/// Create a hard link: a second name for an existing file record (F-205).
impl Writer<'_> {
    pub fn link(&self, existing: &str, new_path: &str) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.link_inner(existing, new_path);
        self.guarded(r)
    }

    /// Replace the whole set of `$FILE_NAME`s a record carries (F-229).
    ///
    /// Names are the only attributes this engine ever spills: a hard-linked file grows one
    /// `$FILE_NAME` per link, and a record holds a fixed 1 KiB, so a file with enough links runs
    /// out of room. When the set fits, everything lives in the base record and any extension
    /// record that existed is freed. When it does not, the base keeps the first name and an
    /// `$ATTRIBUTE_LIST` plus one extension record hold the rest — the shape Windows writes.
    fn rewrite_names(
        &self,
        base: u64,
        raw: &mut Vec<u8>,
        names: Vec<Vec<u8>>,
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<()> {
        if names.is_empty() {
            return Err(Error::InvalidArg("a record needs at least one name".into()));
        }
        let (_, mut kept) = split_attrs(raw)?;
        kept.retain(|a| {
            let t = u32::from_le_bytes(a[0..4].try_into().expect("type"));
            t != ATTR_FILE_NAME && t != ATTR_ATTRIBUTE_LIST
        });
        let existing = self.vol.extension_records(base).unwrap_or_default();

        let mut name_attrs: Vec<Vec<u8>> = Vec::new();
        for (i, value) in names.iter().enumerate() {
            let mut a = resident_attr(ATTR_FILE_NAME, value);
            a[0x0E..0x10].copy_from_slice(&((i as u16) + 1).to_le_bytes());
            name_attrs.push(a);
        }

        let mut together = kept.clone();
        together.extend(name_attrs.iter().cloned());
        if rebuild_attrs(raw, &together).is_ok() {
            return self.drop_extensions(&existing, plan);
        }

        // Too full: first name in the base, the rest spread over as many extension records as it
        // takes. Each record carries its own chunk plus the list, so the limit is disk space, not
        // one record.
        if name_attrs.len() < 2 {
            return Err(Error::InvalidArg(
                "record is too full for this attribute".into(),
            ));
        }
        let budget = self.vol.record_size() as usize - 0x38 - 4;
        let mut pending = name_attrs[1..].to_vec();
        let mut homes: Vec<(u64, Vec<Vec<u8>>)> = vec![(base, vec![name_attrs[0].clone()])];
        let mut reused = 0usize;
        while !pending.is_empty() {
            let ext = match existing.get(reused) {
                Some(&n) => n,
                None => self.free_record(alloc, plan)?,
            };
            reused += 1;
            let mut take = Vec::new();
            let mut bytes = 0usize;
            while let Some(a) = pending.first() {
                if bytes + a.len() > budget {
                    break;
                }
                bytes += a.len();
                take.push(pending.remove(0));
            }
            if take.is_empty() {
                return Err(Error::InvalidArg(
                    "record is too full for this attribute".into(),
                ));
            }
            homes.push((ext, take));
        }

        let mut entries = Vec::new();
        for (record, attrs) in &homes {
            entries.extend(list_entries_from(*record, attrs));
        }
        let mut base_attrs = kept;
        for a in &homes[0].1 {
            base_attrs.push(a.clone());
        }
        base_attrs.push(list_attr(&entries));
        rebuild_attrs(raw, &base_attrs)?;

        for (record, attrs) in homes.iter().skip(1) {
            let seq = self.vol.record(*record).map(|r| r.sequence).unwrap_or(1);
            let mut ext_raw = assemble(
                self.vol.record_size(),
                self.vol.sector_size(),
                *record,
                seq,
                0x0001,
                attrs,
            )?;
            // Header `base record` is what makes a record an extension rather than a file.
            ext_raw[0x20..0x28].copy_from_slice(&(base | (1u64 << 48)).to_le_bytes());
            let off = self.record_offset(*record, plan)?;
            plan.writes.push((off, ext_raw));
        }

        // Any extension record this layout no longer needs goes back to the record map.
        let extra: Vec<u64> = existing.into_iter().skip(reused).collect();
        self.drop_extensions(&extra, plan)
    }

    /// Clear extension records and give their slots back (F-229).
    fn drop_extensions(&self, exts: &[u64], plan: &mut Plan) -> Result<()> {
        for &e in exts {
            let seq = self.vol.record(e).map(|r| r.sequence).unwrap_or(1);
            let cleared = assemble(
                self.vol.record_size(),
                self.vol.sector_size(),
                e,
                seq,
                0,
                &[],
            )?;
            let off = self.record_offset(e, plan)?;
            plan.writes.push((off, cleared));
            plan.mft_bits.push((e, false));
        }
        Ok(())
    }

    /// Point one link at a new parent, wherever that link lives (F-229).
    fn retarget_link(
        &self,
        base: u64,
        old_parent: u64,
        units: &[u16],
        new_parent: u64,
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<()> {
        let (dev_off, mut raw) = self.vol.mft().read_record_raw(base)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        let mut names = self.vol.link_values(base)?;
        let mut hit = false;
        for v in names.iter_mut() {
            if v.len() < 0x42 {
                continue;
            }
            let vparent = u64::from_le_bytes(v[0..8].try_into().expect("parent")) & MASK48;
            let vname: Vec<u16> = v[0x42..]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|u| *u != 0)
                .collect();
            if vparent == old_parent && vname == units {
                v[0..8].copy_from_slice(&(new_parent | (1u64 << 48)).to_le_bytes());
                hit = true;
                break;
            }
        }
        if !hit {
            return Err(Error::NotFound);
        }
        self.rewrite_names(base, &mut raw, names, alloc, plan)?;
        Record::protect(&mut raw, self.vol.sector_size(), usn)?;
        plan.writes.push((dev_off, raw));
        Ok(())
    }

    fn link_inner(&self, existing: &str, new_path: &str) -> Result<()> {
        let (parent_path, file_name) = split_path(new_path);
        let entry = self.vol.lookup(existing)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() {
            return Err(Error::InvalidArg(
                "hard links to directories are not supported".into(),
            ));
        }
        if self.vol.lookup(new_path).is_ok() {
            return Err(Error::InvalidArg(format!("{file_name} already exists")));
        }
        let parent = self.vol.lookup(parent_path)?;
        if !parent.is_dir {
            return Err(Error::NotDir);
        }

        // Copy the sizes and stamps from the name the file already has, so both names agree.
        let fn_attr = rec
            .attr(ATTR_FILE_NAME)?
            .ok_or(Error::Corrupt("file has no $FILE_NAME"))?;
        let fn_value = self.vol.attr_bytes(&fn_attr)?;
        let alloc_size = u64::from_le_bytes(fn_value[0x28..0x30].try_into().expect("alloc"));
        let size = u64::from_le_bytes(fn_value[0x30..0x38].try_into().expect("size"));
        let flags = u32::from_le_bytes(fn_value[0x38..0x3C].try_into().expect("flags"));
        let times = now_filetime();

        let units = name::to_storage(file_name)
            .map_err(|_| Error::InvalidArg("invalid file name".into()))?;
        // A fresh value, not a copy of the old one: the name and the parent both change.
        let new_name = file_name_attr(parent.record, &units, alloc_size, size, flags, times);
        let new_value = new_name[0x18..].to_vec();

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        let (dev_off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        let mut names = self.vol.link_values(entry.record)?;
        names.push(new_value);
        self.rewrite_names(entry.record, &mut raw, names, &mut alloc, &mut plan)?;
        Record::protect(&mut raw, self.vol.sector_size(), usn)?;

        let parent_raw = self.parent_with_entry(
            parent.record,
            IndexEntry {
                file_ref: entry.record,
                name: crate::mft::FileName {
                    parent: parent.record,
                    name: units,
                    name_string: String::new(),
                    namespace: 3,
                    flags,
                    alloc_size,
                    size,
                    created: times,
                    modified: times,
                    mft_modified: times,
                    accessed: times,
                },
                child_vcn: None,
                is_last: false,
            },
            true,
            &mut alloc,
            &mut plan,
        )?;

        plan.writes.push((dev_off, raw));
        self.commit(
            entry.record,
            &[],
            Some((parent.record, &parent_raw)),
            &alloc,
            plan,
        )
    }
}

/// Rename within a volume: same directory, another directory, or over an existing file (F-204).
impl Writer<'_> {
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.rename_inner(from, to);
        self.guarded(r)
    }

    fn rename_inner(&self, from: &str, to: &str) -> Result<()> {
        let entry = self.vol.lookup(from)?;
        let (parent_path, new_name) = split_path(to);
        let units = name::to_storage(new_name)
            .map_err(|_| Error::InvalidArg("invalid file name".into()))?;
        let new_parent = self.vol.lookup(parent_path)?;
        if !new_parent.is_dir {
            return Err(Error::NotDir);
        }

        // Where the rename lands.
        let target = match self.vol.lookup(to) {
            // Already named exactly this: nothing to do. A *case-only* rename still has to
            // proceed, because the stored case is part of the name.
            Ok(t) if t.record == entry.record && t.name == new_name => return Ok(()),
            Ok(t) if t.record == entry.record => None,
            Ok(t) => Some(t),
            Err(_) => None,
        };
        if let Some(t) = &target {
            if t.is_dir || entry.is_dir {
                // POSIX `rename(2)` allows a file over a file and an empty dir over an empty dir;
                // anything else is ENOTDIR/EISDIR. We refuse both mixed cases outright.
                return Err(Error::InvalidArg("cannot replace a directory".into()));
            }
        }
        if entry.is_dir && self.is_inside(entry.record, new_parent.record)? {
            return Err(Error::InvalidArg(
                "cannot move a directory into itself".into(),
            ));
        }

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        // 1. The record's own `$FILE_NAME`, rewritten to the new parent and name. Other names the
        //    record may have (hard links) are left exactly as they are.
        let (dev_off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        let names = self.vol.link_values(entry.record)?;
        let mut renamed = None;
        let mut fresh_names = Vec::with_capacity(names.len());
        for v in names {
            if renamed.is_none() && v.len() >= 0x42 {
                let vparent = u64::from_le_bytes(v[0..8].try_into().expect("parent")) & MASK48;
                let vname: Vec<u16> = v[0x42..]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .take_while(|u| *u != 0)
                    .collect();
                if vparent == entry.parent && vname == entry.name_units {
                    let alloc_size = u64::from_le_bytes(v[0x28..0x30].try_into().expect("alloc"));
                    let size = u64::from_le_bytes(v[0x30..0x38].try_into().expect("size"));
                    let flags = u32::from_le_bytes(v[0x38..0x3C].try_into().expect("flags"));
                    let times = now_filetime();
                    let fresh =
                        file_name_attr(new_parent.record, &units, alloc_size, size, flags, times);
                    renamed = Some((flags, alloc_size, size, times));
                    fresh_names.push(fresh[0x18..].to_vec());
                    continue;
                }
            }
            fresh_names.push(v);
        }
        let Some((flags, alloc_size, size, times)) = renamed else {
            return Err(Error::Corrupt("record has no $FILE_NAME for this name"));
        };
        self.rewrite_names(entry.record, &mut raw, fresh_names, &mut alloc, &mut plan)?;
        Record::protect(&mut raw, self.vol.sector_size(), usn)?;
        plan.writes.push((dev_off, raw));

        // 2. A replaced file disappears completely: its clusters go back to `$Bitmap` and its
        //    record is cleared in this same transaction, so no reader ever sees both names.
        if let Some(t) = &target {
            let trec = self.vol.record(t.record)?;
            if let Some(data) = trec.data_attr()? {
                if let crate::attr::Value::NonResident(nr) = &data.value {
                    alloc.free(&nr.runs);
                    plan.freed.extend(nr.runs.clone());
                }
            }
            let cleared = assemble(
                self.vol.record_size(),
                self.vol.sector_size(),
                t.record,
                trec.sequence,
                0,
                &[],
            )?;
            plan.mft_bits.push((t.record, false));
            let toff = self.vol.mft_record_offset(t.record)?;
            plan.writes.push((toff, cleared));
        }

        // 3. The directories, each rebuilt once from its final entry list.
        let new_entry = IndexEntry {
            file_ref: entry.record,
            name: crate::mft::FileName {
                parent: new_parent.record,
                name: units,
                name_string: String::new(),
                namespace: 3,
                flags,
                alloc_size,
                size,
                created: times,
                modified: times,
                mft_modified: times,
                accessed: times,
            },
            child_vcn: None,
            is_last: false,
        };

        if new_parent.record == entry.parent {
            // One rebuild: remove the old name (and the replaced one), insert the new name.
            let mut removes: Vec<(u64, Vec<u16>)> = vec![(entry.record, entry.name_units.clone())];
            if let Some(t) = &target {
                removes.push((t.record, t.name_units.clone()));
            }
            let parent_raw = self.rebuild_dir_filtered(
                entry.parent,
                &removes,
                Some(new_entry),
                &mut alloc,
                &mut plan,
            )?;
            return self.commit(
                entry.record,
                &[],
                Some((entry.parent, &parent_raw)),
                &alloc,
                plan,
            );
        }

        // Two directories: the source loses a name, the destination gains one.
        let old_parent_raw = self.rebuild_dir_filtered(
            entry.parent,
            &[(entry.record, entry.name_units.clone())],
            None,
            &mut alloc,
            &mut plan,
        )?;
        let removes_new: Vec<(u64, Vec<u16>)> = target
            .as_ref()
            .map(|t| vec![(t.record, t.name_units.clone())])
            .unwrap_or_default();
        let new_parent_raw = self.rebuild_dir_filtered(
            new_parent.record,
            &removes_new,
            Some(new_entry),
            &mut alloc,
            &mut plan,
        )?;
        // `commit` carries one parent; the second directory rides along in the same transaction.
        let new_off = self.vol.mft_record_offset(new_parent.record)?;
        plan.writes.push((new_off, new_parent_raw));
        self.commit(
            entry.record,
            &[],
            Some((entry.parent, &old_parent_raw)),
            &alloc,
            plan,
        )
    }

    /// Rewrite one directory's index: drop the named entries, add one, re-sort, rebuild (F-201).
    fn rebuild_dir_filtered(
        &self,
        dir: u64,
        removes: &[(u64, Vec<u16>)],
        insert: Option<IndexEntry>,
        alloc: &mut Allocator,
        plan: &mut Plan,
    ) -> Result<Vec<u8>> {
        let rec = self.vol.record(dir)?;
        let root_value = match &rec
            .index_attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?
            .value
        {
            crate::attr::Value::Resident(v) => *v,
            crate::attr::Value::NonResident(_) => {
                return Err(Error::Corrupt("$INDEX_ROOT must be resident"));
            }
        };
        let mut entries = self.all_entries(dir)?;
        entries.retain(|e| {
            !removes.iter().any(|(record, units)| {
                e.file_ref == *record && self.vol.upcase().cmp_name(&e.name.name, units).is_eq()
            })
        });
        let raw = self.vol.mft_record_raw(dir)?;
        if let Some(idx) = insert {
            entries.push(idx);
        }
        self.rebuild_dir(dir, &rec, root_value, raw, entries, alloc, plan)
    }

    /// Is `candidate` inside `dir` (or `dir` itself)? Used to refuse moving a directory into its
    /// own subtree, which would detach the whole subtree from the root.
    fn is_inside(&self, dir: u64, candidate: u64) -> Result<bool> {
        let mut here = candidate;
        for _ in 0..64 {
            if here == dir {
                return Ok(true);
            }
            if here == self.vol.root_record() {
                return Ok(false);
            }
            let entry = self.vol.entry_by_record(here)?;
            here = entry.parent;
        }
        Err(Error::Corrupt("directory tree is deeper than 64 levels"))
    }
}

/// Split `/a/b/c` into (`/a/b`, `c`).
fn split_path(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(0) => ("/", &path[1..]),
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("/", path),
    }
}

/// Set or replace a named `$DATA` stream (F-209, macOS extended attributes).
impl Writer<'_> {
    pub fn set_stream(&self, path: &str, name: &str, value: &[u8]) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.set_stream_inner(path, name, value);
        match r {
            Err(Error::Corrupt(code)) => {
                let detail = format!("write path hit {code}; handle is now read-only");
                self.vol.fail_stop(code, detail.clone());
                Err(Error::Fault { code, detail })
            }
            other => other,
        }
    }

    fn set_stream_inner(&self, path: &str, name: &str, value: &[u8]) -> Result<()> {
        crate::name::validate_stream(name)?;
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        if rec.is_dir() {
            return Err(Error::Unsupported("extended attributes on directories"));
        }

        let cs = self.vol.cluster_size() as u64;
        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();

        // Anything the old version of this stream owned goes back first.
        if let Some(old) = rec
            .attributes()?
            .into_iter()
            .find(|a| a.type_code == ATTR_DATA && a.name.as_deref() == Some(name))
        {
            if let crate::attr::Value::NonResident(nr) = &old.value {
                alloc.free(&nr.runs);
                plan.freed.extend(nr.runs.clone());
            }
        }

        let (dev_off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;

        if value.len() <= RESIDENT_LIMIT {
            let attr = named_resident_attr(ATTR_DATA, name, value);
            upsert_attr(&mut raw, ATTR_DATA, Some(name), Some(&attr))?;
        } else {
            let clusters = (value.len() as u64).div_ceil(cs);
            let runs = alloc.alloc(clusters)?;
            let alloc_size = runlist::total_clusters(&runs) * cs;
            stage_stream(&runs, cs, 0, value, &mut plan)?;
            let attr = named_nonresident_attr(
                name,
                &runs,
                alloc_size,
                value.len() as u64,
                value.len() as u64,
            );
            upsert_attr(&mut raw, ATTR_DATA, Some(name), Some(&attr))?;
        }

        Record::protect(&mut raw, self.vol.sector_size(), usn)?;
        plan.writes.push((dev_off, raw));
        self.commit(entry.record, &[], None, &alloc, plan)
    }

    /// Remove a named stream, returning its clusters to `$Bitmap` (F-209 `removexattr`).
    pub fn remove_stream(&self, path: &str, name: &str) -> Result<()> {
        let _gate = self.vol.write_gate();
        self.vol.check_writable()?;
        let r = self.remove_stream_inner(path, name);
        match r {
            Err(Error::Corrupt(code)) => {
                let detail = format!("write path hit {code}; handle is now read-only");
                self.vol.fail_stop(code, detail.clone());
                Err(Error::Fault { code, detail })
            }
            other => other,
        }
    }

    fn remove_stream_inner(&self, path: &str, name: &str) -> Result<()> {
        crate::name::validate_stream(name)?;
        let entry = self.vol.lookup(path)?;
        let rec = self.vol.record(entry.record)?;
        let old = rec
            .attributes()?
            .into_iter()
            .find(|a| a.type_code == ATTR_DATA && a.name.as_deref() == Some(name))
            .ok_or(Error::NotFound)?;

        let mut alloc = Allocator::load(self.vol)?;
        let mut plan = Plan::new();
        if let crate::attr::Value::NonResident(nr) = &old.value {
            alloc.free(&nr.runs);
            plan.freed.extend(nr.runs.clone());
        }

        let (dev_off, mut raw) = self.vol.mft().read_record_raw(entry.record)?;
        let usn = unfix_record(&mut raw, self.vol.sector_size())?;
        upsert_attr(&mut raw, ATTR_DATA, Some(name), None)?;
        Record::protect(&mut raw, self.vol.sector_size(), usn)?;
        plan.writes.push((dev_off, raw));
        self.commit(entry.record, &[], None, &alloc, plan)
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
    let lcn = first
        .lcn
        .ok_or(Error::Corrupt("$Bitmap starts with a hole"))?;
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

pub(crate) fn resident_attr(type_code: u32, value: &[u8]) -> Vec<u8> {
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
    // A brand-new record needs `protect` (save, then mark); `refix` would overwrite the bytes
    // it is supposed to be protecting.
    Record::protect(&mut buf, sector_size, 1)?;
    Ok(buf)
}

/// Re-encode an index root. `spilled` writes the "keys live in INDX blocks" shape: a single end
/// entry pointing at VCN 0 and the allocation flag set.
/// The 0x20-byte prefix of a resident `$INDEX_ROOT` value: geometry only, no keys.
fn index_root_prefix(block_size: u32) -> Vec<u8> {
    let mut v = vec![0u8; 0x20];
    v[0x00..0x04].copy_from_slice(&ATTR_FILE_NAME.to_le_bytes());
    v[0x04..0x08].copy_from_slice(&1u32.to_le_bytes()); // COLLATION_FILE_NAME
    v[0x08..0x0C].copy_from_slice(&block_size.to_le_bytes());
    v[0x0C] = 1; // clusters per index block
    v[0x10..0x14].copy_from_slice(&0x10u32.to_le_bytes());
    v
}

fn rebuild_index_root(original: &[u8], entries: &[IndexEntry], spilled: bool) -> Result<Vec<u8>> {
    let header_len = 0x20usize;
    let mut value = original[..header_len.min(original.len())].to_vec();
    value.resize(header_len, 0);

    let mut encoded = Vec::new();
    if spilled {
        encoded.extend_from_slice(&encode_index_entry(&IndexEntry {
            file_ref: 0,
            name: empty_file_name(),
            child_vcn: Some(0),
            is_last: true,
        })?);
    } else {
        for e in entries {
            encoded.extend_from_slice(&encode_index_entry(e)?);
        }
        encoded.extend_from_slice(&encode_index_entry(&IndexEntry {
            file_ref: 0,
            name: empty_file_name(),
            child_vcn: None,
            is_last: true,
        })?);
    }
    // The header's own arithmetic (F-632): the length counts the 0x10-byte header, and a resident
    // root's allocated size is that same number.
    let index_len = 0x10 + encoded.len() as u32;
    value[0x14..0x18].copy_from_slice(&index_len.to_le_bytes());
    value[0x18..0x1C].copy_from_slice(&index_len.to_le_bytes());
    value[0x1C] = u8::from(spilled);
    value.extend_from_slice(&encoded);
    Ok(value)
}

fn empty_file_name() -> crate::mft::FileName {
    crate::mft::FileName {
        parent: 0,
        name: Vec::new(),
        name_string: String::new(),
        namespace: 3,
        flags: 0,
        alloc_size: 0,
        size: 0,
        created: 0,
        modified: 0,
        mft_modified: 0,
        accessed: 0,
    }
}

/// Split keys into blocks that each fit `block_size` bytes, one end marker per block.
fn pack_blocks(
    entries: &[IndexEntry],
    block_size: usize,
    sector_size: usize,
) -> Result<Vec<Vec<IndexEntry>>> {
    let start = crate::index::indx_entries_start(block_size, sector_size);
    // The end marker is a full entry: 0x10 of header plus the 8-byte child VCN it points at. Reserving
    // only 16 for it let a block fill to the brim and then overflow when the marker was appended.
    let markers = 0x10 + 8;
    let capacity = block_size
        .checked_sub(start + markers)
        .ok_or(Error::InvalidArg(
            "index block is too small for entries".into(),
        ))?;
    let mut out: Vec<Vec<IndexEntry>> = Vec::new();
    let mut cur: Vec<IndexEntry> = Vec::new();
    let mut bytes = 0usize;
    for e in entries {
        let size = encode_index_entry(e)?.len();
        if size > capacity {
            return Err(Error::InvalidArg(
                "a single name is too large for an index block".into(),
            ));
        }
        if !cur.is_empty() && bytes + size > capacity {
            out.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        bytes += size;
        cur.push(e.clone());
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

/// One INDX block: magic, fixup, header at 0x18, entries at 0x40, chain pointer at the end entry.
fn build_indx_block(
    vcn: u64,
    children: &[IndexEntry],
    next_vcn: Option<u64>,
    sector_size: u32,
    block_size: u32,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; block_size as usize];
    buf[0..4].copy_from_slice(b"INDX");
    let usa_off = 0x28usize;
    let usa_count = 1 + buf.len() / sector_size as usize;
    buf[4..6].copy_from_slice(&(usa_off as u16).to_le_bytes());
    buf[6..8].copy_from_slice(&(usa_count as u16).to_le_bytes());
    buf[0x10..0x18].copy_from_slice(&vcn.to_le_bytes());

    let mut entries = Vec::new();
    for e in children {
        entries.extend_from_slice(&encode_index_entry(e)?);
    }
    entries.extend_from_slice(&encode_index_entry(&IndexEntry {
        file_ref: 0,
        name: empty_file_name(),
        child_vcn: next_vcn,
        is_last: true,
    })?);

    let entries_start = crate::index::indx_entries_start(buf.len(), sector_size as usize);
    if entries_start + entries.len() > buf.len() {
        return Err(Error::InvalidArg(format!(
            "index block overflow: entries_start {entries_start} + {} entries ({} keys, vcn {vcn}, next {next_vcn:?}) > block {}",
            entries.len(),
            children.len(),
            buf.len()
        )));
    }
    // `index_length` counts the INDEX_HEADER (F-632); allocated is the block minus that header.
    let entries_off = (entries_start - 0x18) as u32;
    buf[0x18..0x1C].copy_from_slice(&entries_off.to_le_bytes());
    buf[0x1C..0x20].copy_from_slice(&(entries_off + entries.len() as u32).to_le_bytes());
    let block_alloc = (buf.len() - 0x18) as u32;
    buf[0x20..0x24].copy_from_slice(&block_alloc.to_le_bytes());
    buf[0x24] = 1;
    buf[entries_start..entries_start + entries.len()].copy_from_slice(&entries);

    crate::mft::Record::protect(&mut buf, sector_size, 1)?;
    Ok(buf)
}

/// Non-resident attribute of an arbitrary type (the index allocation needs its own type code).
fn nonresident_typed(type_code: u32, runs: &[DataRun], alloc: u64, size: u64) -> Vec<u8> {
    let segments: Vec<(Option<u64>, u64)> = runs.iter().map(|r| (r.lcn, r.length)).collect();
    let encoded = runlist::encode(&segments);
    let mut a = vec![0u8; 0x40];
    a[0..4].copy_from_slice(&type_code.to_le_bytes());
    a[8] = 1;
    a[0x0A..0x0C].copy_from_slice(&0x40u16.to_le_bytes());
    let last_vcn = runlist::total_clusters(runs).saturating_sub(1);
    a[0x18..0x20].copy_from_slice(&last_vcn.to_le_bytes());
    a[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
    a[0x28..0x30].copy_from_slice(&alloc.to_le_bytes());
    a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    a[0x38..0x40].copy_from_slice(&size.to_le_bytes());
    a.extend_from_slice(&encoded);
    a.resize(align8(a.len()), 0);
    let len = a.len() as u32;
    a[4..8].copy_from_slice(&len.to_le_bytes());
    a
}

fn attr_type(attr: &[u8]) -> u32 {
    u32::from_le_bytes([attr[0], attr[1], attr[2], attr[3]])
}

/// Split a raw record into its attribute blobs, in on-disk order.
fn collect_attrs(raw: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    let mut off = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    while off + 8 <= raw.len() {
        let t = u32::from_le_bytes(
            raw[off..off + 4]
                .try_into()
                .map_err(|_| Error::Corrupt("attr"))?,
        );
        if t == 0xFFFF_FFFF {
            break;
        }
        let len = u32::from_le_bytes(
            raw[off + 4..off + 8]
                .try_into()
                .map_err(|_| Error::Corrupt("attr"))?,
        ) as usize;
        if len < 0x18 || off + len > raw.len() {
            return Err(Error::Corrupt("attribute chain is broken"));
        }
        out.push(raw[off..off + len].to_vec());
        off += len;
    }
    Ok(out)
}

fn encode_index_entry(e: &IndexEntry) -> Result<Vec<u8>> {
    let mut v = vec![0u8; 16];
    let file_ref = (e.file_ref & MASK48) | (1u64 << 48);
    v[0..8].copy_from_slice(&file_ref.to_le_bytes());
    if e.is_last {
        v[8..10].copy_from_slice(&16u16.to_le_bytes());
        v[10..12].copy_from_slice(&0u16.to_le_bytes());
        let flags: u16 = if e.child_vcn.is_some() {
            0x0003
        } else {
            0x0002
        };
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
    // A separator entry carries the block it covers, right after the key; dropping those eight
    // bytes would make every separator point at VCN 0.
    let child_bytes = if e.child_vcn.is_some() { 8 } else { 0 };
    let total = align8(16 + key.len() + child_bytes);
    v[8..10].copy_from_slice(&(total as u16).to_le_bytes());
    v[10..12].copy_from_slice(&(key.len() as u16).to_le_bytes());
    let flags: u16 = if e.child_vcn.is_some() {
        0x0001
    } else {
        0x0000
    };
    v[12..14].copy_from_slice(&flags.to_le_bytes());
    v.extend_from_slice(&key);
    if let Some(vcn) = e.child_vcn {
        v.extend_from_slice(&vcn.to_le_bytes());
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_entry_roundtrips_through_the_parser() {
        let units: Vec<u16> = "entry-0000.txt".encode_utf16().collect();
        let entry = IndexEntry {
            file_ref: 57,
            name: crate::mft::FileName {
                parent: 5,
                name: units.clone(),
                name_string: String::new(),
                namespace: 3,
                flags: crate::mft::FILE_ATTR_ARCHIVE,
                alloc_size: 0,
                size: 9,
                created: 1,
                modified: 1,
                mft_modified: 1,
                accessed: 1,
            },
            child_vcn: None,
            is_last: false,
        };
        let mut block = vec![0u8; 0x20];
        // A resident index-root header at 0x10: entries begin 0x10 bytes later.
        block[0x10..0x14].copy_from_slice(&0x10u32.to_le_bytes());
        block.extend_from_slice(&encode_index_entry(&entry).expect("encode"));
        block.extend_from_slice(
            &encode_index_entry(&IndexEntry {
                file_ref: 0,
                name: empty_file_name(),
                child_vcn: None,
                is_last: true,
            })
            .expect("end"),
        );
        let len = (block.len() - 0x20) as u32;
        block[0x14..0x18].copy_from_slice(&(0x10 + len).to_le_bytes());
        block[0x18..0x1C].copy_from_slice(&(0x10 + len).to_le_bytes());
        let parsed = index::parse_block(&block, 0x10).expect("parse");
        assert_eq!(
            parsed[0].name.name, units,
            "units must survive the round trip"
        );
    }
}

#[cfg(test)]
mod tests2 {
    use super::*;
    use crate::mft::FILE_ATTR_DIRECTORY;

    fn entry(name: &str, record: u64) -> IndexEntry {
        IndexEntry {
            file_ref: record,
            name: crate::mft::FileName {
                parent: 5,
                name: name.encode_utf16().collect(),
                name_string: String::new(),
                namespace: 3,
                flags: crate::mft::FILE_ATTR_ARCHIVE,
                alloc_size: 0,
                size: 1,
                created: 1,
                modified: 1,
                mft_modified: 1,
                accessed: 1,
            },
            child_vcn: None,
            is_last: false,
        }
    }

    #[test]
    fn rebuilt_root_parses_back_with_the_same_names() {
        let header = vec![0u8; 0x20];
        let mut value = header.clone();
        value[0x10..0x14].copy_from_slice(&0x10u32.to_le_bytes());

        let entries = vec![entry("entry-0000.txt", 57), entry("entry-0001.txt", 58)];
        let rebuilt = rebuild_index_root(&value, &entries, false).expect("rebuild");
        let parsed = index::parse_block(&rebuilt, ROOT_HEADER_OFF).expect("parse");
        let names: Vec<String> = parsed
            .iter()
            .filter(|e| !e.is_last)
            .map(|e| String::from_utf16_lossy(&e.name.name))
            .collect();
        assert_eq!(names, vec!["entry-0000.txt", "entry-0001.txt"]);
    }

    #[test]
    fn record_index_root_attribute_roundtrips() {
        let mut value = vec![0u8; 0x20];
        value[0x10..0x14].copy_from_slice(&0x10u32.to_le_bytes());
        let entries = vec![entry("entry-0000.txt", 57), entry("entry-0001.txt", 58)];
        let rebuilt = rebuild_index_root(&value, &entries, false).expect("rebuild");
        let attrs = vec![
            std_info_attr(1, FILE_ATTR_ARCHIVE),
            file_name_attr(
                5,
                &[101u16, 110, 116, 114, 121],
                0,
                0,
                FILE_ATTR_DIRECTORY,
                1,
            ),
            resident_attr(ATTR_INDEX_ROOT, &rebuilt),
        ];
        let rec = assemble(1024, 512, 5, 1, 3, &attrs).expect("assemble");
        let parsed = Record::parse(rec, 5, 512).expect("parse record");
        let root = parsed
            .index_attr(ATTR_INDEX_ROOT)
            .expect("attr")
            .expect("index root");
        let v = match &root.value {
            crate::attr::Value::Resident(v) => *v,
            _ => panic!("resident"),
        };
        let ents = index::parse_block(v, ROOT_HEADER_OFF).expect("parse index");
        let names: Vec<String> = ents
            .iter()
            .filter(|e| !e.is_last)
            .map(|e| String::from_utf16_lossy(&e.name.name))
            .collect();
        assert_eq!(names, vec!["entry-0000.txt", "entry-0001.txt"]);
    }
}

/// Bytes an INDX block spends on these keys plus the `END` marker.
fn index_block_used(keys: &[IndexEntry], sector_size: u32) -> Result<usize> {
    let mut used = 0usize;
    for k in keys {
        used += encode_index_entry(k)?.len();
    }
    // The end marker is measured with its widest shape (a child VCN, 24 bytes). A `None` marker is 8
    // bytes shorter, but a block that fits with the wide marker fits either way, and measuring the
    // narrow one let a block pass this check and then overflow when the marker carried a child.
    used += encode_index_entry(&IndexEntry {
        file_ref: 0,
        name: empty_file_name(),
        child_vcn: Some(0),
        is_last: true,
    })?
    .len();
    let _ = sector_size;
    Ok(used)
}

/// Device offset of one index block, given the allocation's run list.
fn block_offset(runs: &[DataRun], vcn: u64, cluster_size: u64) -> Result<u64> {
    runs.iter()
        .find(|r| vcn >= r.vcn && vcn < r.vcn + r.length)
        .and_then(|r| r.lcn.map(|lcn| (lcn + (vcn - r.vcn)) * cluster_size))
        .ok_or(Error::Corrupt(
            "index block is not mapped by $INDEX_ALLOCATION",
        ))
}
