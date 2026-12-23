//! The POSIX-facing view: path lookup, directory listing, file reads.
//!
//! This is what the bridge exposes to FSKit later; keeping it here means the whole namespace
//! behaviour is testable without an app extension.

use crate::attr::{ATTR_INDEX_ALLOCATION, ATTR_INDEX_ROOT, ATTR_REPARSE_POINT, Value};
use crate::error::{Error, Result};
use crate::index::{self, INDX_HEADER_OFF, IndexEntry, ROOT_HEADER_OFF};
use crate::mft::{ROOT_RECORD, Record};
use crate::name;
use crate::volume::Volume;

const MAX_INDEX_DEPTH: u32 = 32;

/// The largest extended attribute macOS can ask us to store (F-209).
pub const XATTR_MAX_VALUE: usize = 64 * 1024;

/// How a mount presents ownership and permissions (F-206, SPEC §3.6).
///
/// NTFS has no POSIX owner, so ownership is a *presentation* decision made at mount time and
/// never written back to disk. That is also why `chown` cannot be honoured.
#[derive(Debug, Clone)]
pub struct MountOptions {
    pub uid: u32,
    pub gid: u32,
    pub file_mode: u32,
    pub dir_mode: u32,
    /// When true, the NTFS read-only attribute clears the write bits (0444/0555).
    pub honor_readonly: bool,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            uid: 0,
            gid: 0,
            file_mode: 0o644,
            dir_mode: 0o755,
            honor_readonly: true,
        }
    }
}

impl MountOptions {
    /// `-o owner=501:20` equivalent: report every entry as owned by this uid/gid.
    pub fn owner(uid: u32, gid: u32) -> Self {
        Self {
            uid,
            gid,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PosixAttrs {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

/// The four NTFS timestamps, in 100 ns units since 1601-01-01 (`FILETIME`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Times {
    pub created: u64,
    pub modified: u64,
    pub mft_modified: u64,
    pub accessed: u64,
}

impl Times {
    /// The fields a caller may change; `None` leaves a stamp alone (F-207).
    pub fn patched_with(self, modified: Option<u64>, accessed: Option<u64>) -> Self {
        Self {
            modified: modified.unwrap_or(self.modified),
            accessed: accessed.unwrap_or(self.accessed),
            ..self
        }
    }
}

/// Windows `FILETIME` (100 ns ticks since 1601) to Unix seconds. Exact for whole seconds.
pub fn filetime_to_unix(filetime: u64) -> i64 {
    (filetime / 10_000_000) as i64 - 11_644_473_600
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub record: u64,
    pub parent: u64,
    pub name: String,
    pub name_units: Vec<u16>,
    pub is_dir: bool,
    pub size: u64,
    pub alloc_size: u64,
    /// The `$FILE_NAME` flags field: namespace and duplicate-name bookkeeping. **Not** the file's
    /// attributes — those are `attr_flags` below, and confusing the two is how a fresh file once
    /// came back read-only.
    pub flags: u32,
    /// `$STANDARD_INFORMATION` attribute flags, when the record was read to find out.
    pub attr_flags: Option<u32>,
    /// The record carries a reparse point we can follow (F-205). Filled in where the record is read
    /// anyway, so `ls -l` in a mount can show `l` instead of `-` without a second walk.
    pub is_symlink: bool,
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
}

impl Entry {
    fn from_index(e: &IndexEntry) -> Self {
        Self {
            record: e.file_ref,
            parent: e.name.parent,
            name: name::from_storage(&e.name.name),
            name_units: e.name.name.clone(),
            is_dir: e.name.is_dir(),
            size: e.name.size,
            alloc_size: e.name.alloc_size,
            flags: e.name.flags,
            attr_flags: None,
            is_symlink: false,
            created: e.name.created,
            modified: e.name.modified,
            accessed: e.name.accessed,
        }
    }

    /// POSIX ownership and mode for this entry under the given mount options.
    pub fn posix(&self, opts: &MountOptions) -> PosixAttrs {
        let base = if self.is_dir {
            opts.dir_mode
        } else {
            opts.file_mode
        };
        // Only a record that actually told us may make a file look read-only. `flags` is
        // `$FILE_NAME`'s namespace field, and treating it as attributes made every file we created
        // print as `-r--r--r--` (found through a real mount, not a test).
        let readonly = self
            .attr_flags
            .is_some_and(|f| f & crate::mft::FILE_ATTR_READONLY != 0);
        let mode = if opts.honor_readonly && readonly {
            base & !0o222
        } else {
            base
        };
        PosixAttrs {
            uid: opts.uid,
            gid: opts.gid,
            mode,
        }
    }

    /// Entry for a record we reached without an index hit (root itself).
    pub fn from_record(rec: &Record) -> Result<Self> {
        let fname = rec
            .file_name()?
            .ok_or(Error::Corrupt("record has no $FILE_NAME"))?;
        Ok(Self {
            record: rec.number,
            parent: fname.parent,
            name: name::from_storage(&fname.name),
            name_units: fname.name,
            is_dir: rec.is_dir(),
            size: fname.size,
            alloc_size: fname.alloc_size,
            flags: fname.flags,
            attr_flags: None,
            is_symlink: false,
            created: fname.created,
            modified: fname.modified,
            accessed: fname.accessed,
        })
    }
}

impl Volume {
    pub fn root_record(&self) -> u64 {
        ROOT_RECORD
    }

    /// Resolve a slash-separated path. Symlinks are not followed in Part 1 (F-205 is Part 2).
    pub fn lookup(&self, path: &str) -> Result<Entry> {
        // A read must not overlap a commit, or it can see the new record with the old clusters.
        let _gate = self.write_gate();
        let mut current = self.root_record();
        let parts = name::split_path(path)?;
        if parts.is_empty() {
            return Entry::from_record(&self.record(ROOT_RECORD)?);
        }
        for (i, part) in parts.iter().enumerate() {
            let mut entry = self.dir_lookup(current, part)?.ok_or(Error::NotFound)?;
            if i + 1 == parts.len() {
                // The index gives `$FILE_NAME`, which does not carry the attribute flags. One
                // record read fills them in, so `posix()` can answer about the read-only bit
                // instead of inferring it from a namespace field.
                if let Ok(rec) = self.record(entry.record) {
                    entry.attr_flags = self.file_attributes(&rec).unwrap_or(None);
                    entry.is_symlink = self.reparse_link_of(&rec).unwrap_or(None).is_some();
                }
                return Ok(entry);
            }
            if !entry.is_dir {
                return Err(Error::NotDir);
            }
            current = entry.record;
        }
        Err(Error::NotFound)
    }

    pub fn list(&self, path: &str) -> Result<Vec<Entry>> {
        let entry = self.lookup(path)?;
        if !entry.is_dir {
            return Err(Error::NotDir);
        }
        let mut entries = self.dir_entries(entry.record)?;
        // The index carries `$FILE_NAME`, which does not hold the file's attributes. Reading each
        // child's record is what makes `ls -l` show the read-only flag that is actually on disk.
        for e in &mut entries {
            if let Ok(rec) = self.record(e.record) {
                e.attr_flags = self.file_attributes(&rec).unwrap_or(None);
                e.is_symlink = self.reparse_link_of(&rec).unwrap_or(None).is_some();
            }
        }
        Ok(entries)
    }

    pub fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        let entry = self.lookup(path)?;
        if entry.is_dir {
            return Err(Error::Unsupported("reading a directory as a file"));
        }
        let rec = self.record(entry.record)?;
        self.record_data(&rec)
    }

    /// Read a file's unnamed `$DATA` by record number, for callers that already have the record
    /// (export walks the tree by record, F-227).
    pub fn read_record_data(&self, record: u64) -> Result<Vec<u8>> {
        let rec = self.record(record)?;
        self.record_data(&rec)
    }

    /// Every extended attribute on a file, in the order they sit in its record (F-209).
    ///
    /// Streams the volume keeps to itself — anything introduced with `$`, plus the unnamed
    /// `$DATA` itself — are not attributes anyone asked for and never appear here, so
    /// `listxattr` cannot leak engine bookkeeping into the Finder.
    pub fn list_xattrs(&self, path: &str) -> Result<Vec<String>> {
        let entry = self.lookup(path)?;
        let rec = self.record(entry.record)?;
        let mut out = Vec::new();
        for a in rec.attributes()? {
            if a.type_code != crate::attr::ATTR_DATA {
                continue;
            }
            let Some(name) = a.name.clone() else { continue };
            if name.starts_with('$') || name.starts_with("com.ferrite.") {
                continue;
            }
            out.push(name);
        }
        Ok(out)
    }

    /// Read one extended attribute; `NotFound` when the file has no such stream (F-209).
    pub fn get_xattr(&self, path: &str, name: &str) -> Result<Vec<u8>> {
        crate::name::validate_stream(name)?;
        let entry = self.lookup(path)?;
        let rec = self.record(entry.record)?;
        let attr = rec
            .attributes()?
            .into_iter()
            .find(|a| a.type_code == crate::attr::ATTR_DATA && a.name.as_deref() == Some(name))
            .ok_or(Error::NotFound)?;
        self.attr_bytes(&attr)
    }

    /// Store an extended attribute, up to 64 KiB (F-209; larger values are `InvalidArg`).
    pub fn set_xattr(&self, path: &str, name: &str, value: &[u8]) -> Result<()> {
        if value.len() > XATTR_MAX_VALUE {
            return Err(Error::InvalidArg(format!(
                "extended attribute larger than {XATTR_MAX_VALUE} bytes"
            )));
        }
        self.metadata_writer().set_stream(path, name, value)
    }

    /// Delete one extended attribute; clusters it held go back to `$Bitmap` (F-209).
    pub fn remove_xattr(&self, path: &str, name: &str) -> Result<()> {
        self.metadata_writer().remove_stream(path, name)
    }

    /// Create a file with contents (F-204).
    pub fn create_file(&self, dir_path: &str, file_name: &str, data: &[u8]) -> Result<u64> {
        self.metadata_writer()
            .create_file(dir_path, file_name, data)
    }

    /// Create many files in one directory in a single transaction (F-211).
    ///
    /// Nothing appears unless the whole batch lands: a folder copy either shows up complete or
    /// not at all.
    pub fn create_files(&self, dir_path: &str, files: &[(&str, &[u8])]) -> Result<Vec<u64>> {
        self.metadata_writer().create_files_in(dir_path, files)
    }

    /// Delete an empty directory (F-240). A non-empty one is `NotEmpty`, the way `rmdir` is.
    pub fn remove_dir(&self, path: &str) -> Result<()> {
        let entry = self.lookup(path)?;
        if !entry.is_dir {
            return Err(Error::NotDir);
        }
        if !self.list(path)?.is_empty() {
            return Err(Error::NotEmpty);
        }
        self.remove_tree(path).map(|_| ())
    }

    /// Delete a directory and everything under it in one transaction (F-212).
    pub fn remove_tree(&self, path: &str) -> Result<u64> {
        self.metadata_writer().remove_tree(path)
    }

    /// Set a file's length, growing with zeros or releasing what the truncation frees (F-303).
    pub fn truncate(&self, path: &str, size: u64) -> Result<()> {
        self.metadata_writer().truncate(path, size)
    }

    /// Append bytes to a file, extending it in one transaction (F-303).
    pub fn append(&self, path: &str, data: &[u8]) -> Result<()> {
        self.metadata_writer().append(path, data)
    }

    /// Create one directory (F-216). Returns its record number.
    pub fn create_dir(&self, dir_path: &str, dir_name: &str) -> Result<u64> {
        self.metadata_writer().create_dir(dir_path, dir_name)
    }

    /// Rebuild one directory's index from its records (F-215). Returns the number of keys.
    pub fn rebuild_index(&self, dir: u64) -> Result<u64> {
        self.metadata_writer().rebuild_index(dir)
    }

    /// Move every entry of one directory into another, in one transaction (F-213).
    pub fn move_children(&self, from: &str, to: &str) -> Result<u64> {
        self.metadata_writer().move_children(from, to)
    }

    /// Rename, possibly across directories on the same volume (F-204).
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.metadata_writer().rename(from, to)
    }

    /// Create a hard link (F-205).
    pub fn link(&self, existing: &str, new_path: &str) -> Result<()> {
        self.metadata_writer().link(existing, new_path)
    }

    /// Create a symbolic link: a record with a `$REPARSE_POINT` and no data (F-612).
    pub fn create_symlink(&self, dir_path: &str, dir_name: &str, target: &str) -> Result<u64> {
        self.metadata_writer()
            .create_symlink(dir_path, dir_name, target)
    }

    /// Remove one name for a file (F-205); the data goes only when the last name does.
    pub fn unlink(&self, path: &str) -> Result<()> {
        self.metadata_writer().unlink(path)
    }

    /// One entry, given only its record number: `..` is `$FILE_NAME.parent`, nothing more (F-204).
    pub fn entry_by_record(&self, record: u64) -> Result<Entry> {
        let rec = self.record(record)?;
        // Names can live in extension records (F-229), so pick from everything the list names.
        let mut chosen = None;
        for value in self.link_values(record)? {
            let name = crate::mft::FileName::parse(&value)?;
            // namespace: 0 POSIX, 1 Win32, 2 DOS, 3 Win32+DOS
            if name.namespace == 1 || name.namespace == 3 {
                chosen = Some(name);
                break;
            }
            chosen.get_or_insert(name);
        }
        let name = chosen.ok_or(Error::Corrupt("record has no $FILE_NAME"))?;
        Ok(Entry {
            record,
            parent: name.parent,
            name: crate::name::from_storage(&name.name),
            name_units: name.name.clone(),
            is_dir: rec.is_dir(),
            size: name.size,
            alloc_size: name.alloc_size,
            flags: name.flags,
            attr_flags: None,
            is_symlink: false,
            created: name.created,
            modified: name.modified,
            accessed: name.accessed,
        })
    }

    /// Start a batched directory walk (F-210).
    ///
    /// The cursor holds one compact key per entry — record number, name, kind, size — and hands
    /// out `Entry` values in batches, so a caller can cap what it materialises at once without
    /// the engine ever holding a parsed record per file.
    pub fn open_dir(&self, path: &str) -> Result<DirCursor<'_>> {
        let entry = self.lookup(path)?;
        if !entry.is_dir {
            return Err(Error::NotDir);
        }
        let entries = self.dir_entries(entry.record)?;
        let keys = entries
            .into_iter()
            .map(|e| Key {
                record: e.record,
                name: e.name,
                is_dir: e.is_dir,
                size: e.size,
                alloc_size: e.alloc_size,
                flags: e.flags,
                created: e.created,
                modified: e.modified,
                accessed: e.accessed,
            })
            .collect();
        Ok(DirCursor {
            vol: self,
            keys,
            pos: 0,
        })
    }

    /// How many names point at this record — `st_nlink` (F-205), across extension records (F-229).
    pub fn nlink(&self, path: &str) -> Result<u32> {
        self.nlink_of(self.lookup(path)?.record)
    }

    /// True when the entry carries a reparse point macOS should show as a symlink (F-205).
    pub fn is_symlink(&self, path: &str) -> Result<bool> {
        Ok(self.reparse_link(path)?.is_some())
    }

    /// `readlink`: the recorded target, with the NTFS `\??\` prefix removed and `\` mapped to `/`.
    ///
    /// A reparse point we do not understand (cloud placeholders, AppExecLink, volume mount points
    /// that point at another volume) is not a broken link: it is an opaque file, so `read_link`
    /// reports `Unsupported` and `is_symlink` says false (F-205).
    pub fn read_link(&self, path: &str) -> Result<String> {
        match self.reparse_link(path)? {
            Some(target) => Ok(target),
            None => Err(Error::Unsupported("entry is not a symlink")),
        }
    }

    fn reparse_link(&self, path: &str) -> Result<Option<String>> {
        let entry = self.lookup(path)?;
        self.reparse_link_of(&self.record(entry.record)?)
    }

    fn reparse_link_of(&self, rec: &Record) -> Result<Option<String>> {
        let Some(attr) = rec.attr(ATTR_REPARSE_POINT)? else {
            return Ok(None);
        };
        let value = self.attr_bytes(&attr)?;
        Ok(parse_reparse_target(&value))
    }

    /// Case-insensitive lookup inside one directory, via the index B-tree (F-201).
    pub fn dir_lookup(&self, dir: u64, wanted: &[u16]) -> Result<Option<Entry>> {
        let rec = self.record(dir)?;
        let root = rec
            .index_attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?;
        let value = match &root.value {
            Value::Resident(v) => *v,
            Value::NonResident(_) => return Err(Error::Corrupt("$INDEX_ROOT must be resident")),
        };
        let entries = index::parse_block(value, ROOT_HEADER_OFF)?;
        self.search_block(dir, &entries, wanted)
    }

    fn search_block(
        &self,
        dir: u64,
        entries: &[IndexEntry],
        wanted: &[u16],
    ) -> Result<Option<Entry>> {
        // Blocks are visited iteratively, not recursively: a directory whose leaf blocks are
        // chained by `END` pointers is linear in *entries*, and recursing per link would both
        // exhaust a depth limit and allocate a frame per block. The step budget comes from the
        // allocation's own size, so a corrupted cycle ends in a `Corrupt`, not a hang.
        let mut current: Vec<IndexEntry> = entries.to_vec();
        let mut steps = 0u64;
        let budget = self.index_step_budget(dir)?;
        loop {
            steps += 1;
            if steps > budget {
                return Err(Error::Corrupt("index chain does not terminate"));
            }
            let mut next: Option<u64> = None;
            let mut found: Option<Entry> = None;
            for e in &current {
                if e.is_last {
                    next = e.child_vcn;
                    break;
                }
                match self.upcase().cmp_name(wanted, &e.name.name) {
                    // Keys sort down-and-left: a smaller key lives under this key's child block.
                    std::cmp::Ordering::Less => {
                        next = e.child_vcn;
                        break;
                    }
                    std::cmp::Ordering::Equal => {
                        // A key that points at a child block is a copy: the root's separator for
                        // a leaf, never the file itself. An equal name therefore still lives one
                        // level down, in the block it names. This used to be decided by
                        // `file_ref == 0`, an invented marker — a separator is a real copy of a
                        // real entry and carries its reference (F-634), so the pointer is the
                        // only honest signal.
                        match e.child_vcn {
                            Some(vcn) => next = Some(vcn),
                            None => found = Some(Entry::from_index(e)),
                        }
                        break;
                    }
                    std::cmp::Ordering::Greater => continue,
                }
            }
            if let Some(hit) = found {
                return Ok(Some(hit));
            }
            match next {
                Some(vcn) => {
                    let block = self.read_indx(dir, vcn)?;
                    current = crate::index::parse_block(&block, INDX_HEADER_OFF)?;
                }
                None => return Ok(None),
            }
        }
    }

    /// How many index blocks a directory could hold: one step per block, plus slack.
    fn index_step_budget(&self, dir: u64) -> Result<u64> {
        let rec = self.record(dir)?;
        let blocks = match rec.index_attr(ATTR_INDEX_ALLOCATION)? {
            Some(a) => match &a.value {
                Value::NonResident(nr) => nr.alloc_size / self.cluster_size() as u64,
                Value::Resident(_) => 0,
            },
            None => 0,
        };
        Ok(blocks + 2)
    }

    /// Every entry in a directory, following the whole B-tree.
    /// List a directory as a streaming iterator (F-210).
    ///
    /// Only one index block is parsed at a time; memory is bounded by tree depth, not by
    /// directory size. Callers that want a `Vec` can `collect`.
    pub fn read_dir(&self, dir: u64) -> Result<DirIter<'_>> {
        let rec = self.record(dir)?;
        let root = rec
            .index_attr(ATTR_INDEX_ROOT)?
            .ok_or(Error::Corrupt("directory has no $INDEX_ROOT"))?;
        let value = match &root.value {
            Value::Resident(v) => *v,
            Value::NonResident(_) => return Err(Error::Corrupt("$INDEX_ROOT must be resident")),
        };
        let entries = index::parse_block(value, ROOT_HEADER_OFF)?;

        // A root holding one separator per leaf block is a pointer level: the separators repeat
        // keys that the leaves already hold, so the walk starts at the leaves, in block order,
        // and never emits a separator as an entry.
        let separators = entries.len() >= 2
            && entries
                .last()
                .is_some_and(|e| e.is_last && e.child_vcn.is_none())
            && entries[..entries.len() - 1]
                .iter()
                .all(|e| !e.is_last && e.child_vcn.is_some());
        if separators {
            return Ok(DirIter {
                vol: self,
                dir,
                stack: Vec::new(),
                pending: entries[..entries.len() - 1]
                    .iter()
                    .filter_map(|e| e.child_vcn)
                    .collect(),
            });
        }

        Ok(DirIter {
            vol: self,
            dir,
            stack: vec![Frame { entries, pos: 0 }],
            pending: std::collections::VecDeque::new(),
        })
    }

    pub fn dir_entries(&self, dir: u64) -> Result<Vec<Entry>> {
        self.read_dir(dir)?.collect()
    }

    /// Raw bytes of one INDX block, for the write path as well as the iterator.
    pub fn read_indx(&self, dir: u64, vcn: u64) -> Result<Vec<u8>> {
        let rec = self.record(dir)?;
        let alloc = rec
            .index_attr(ATTR_INDEX_ALLOCATION)?
            .ok_or(Error::Corrupt(
                "index root points at missing $INDEX_ALLOCATION",
            ))?;
        let nr = match &alloc.value {
            Value::NonResident(nr) => nr.clone(),
            Value::Resident(_) => {
                return Err(Error::Corrupt("$INDEX_ALLOCATION must be non-resident"));
            }
        };
        let block_size = self.index_block_size();
        let mut block = vec![0u8; block_size as usize];
        crate::blockdev::read_runs(
            self.dev(),
            &nr.runs,
            self.cluster_size(),
            vcn * self.cluster_size() as u64,
            &mut block,
        )?;
        index::fixup_indx(&mut block, self.sector_size() as usize)?;
        Ok(block)
    }
}

struct Frame {
    entries: Vec<IndexEntry>,
    pos: usize,
}

/// Depth-first cursor over a directory's B-tree (F-210).
///
/// One parsed index block per level of depth is resident at a time, so walking a directory with
/// a million entries costs the same memory as walking one with a hundred. Errors are reported
/// inline, after the entries that were still readable.
pub struct DirIter<'a> {
    vol: &'a Volume,
    dir: u64,
    stack: Vec<Frame>,
    /// Leaf blocks still to open, in index order, when the root holds separators. One at a time,
    /// so a directory of a thousand blocks still costs one parsed block of memory.
    pending: std::collections::VecDeque<u64>,
}

impl DirIter<'_> {
    fn descend(&mut self, vcn: u64) -> Result<()> {
        if self.stack.len() >= MAX_INDEX_DEPTH as usize {
            return Err(Error::Corrupt("index tree too deep"));
        }
        let block = self.vol.read_indx(self.dir, vcn)?;
        let entries = index::parse_block(&block, INDX_HEADER_OFF)?;
        self.stack.push(Frame { entries, pos: 0 });
        Ok(())
    }
}

impl Iterator for DirIter<'_> {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        loop {
            if self.stack.is_empty() {
                let vcn = self.pending.pop_front()?;
                if let Err(err) = self.descend(vcn) {
                    self.stack.clear();
                    return Some(Err(err));
                }
                continue;
            }
            let next = {
                let frame = self.stack.last_mut()?;
                if frame.pos >= frame.entries.len() {
                    None
                } else {
                    let e = frame.entries[frame.pos].clone();
                    frame.pos += 1;
                    Some(e)
                }
            };
            let Some(e) = next else {
                self.stack.pop();
                continue;
            };

            if e.is_last {
                // The end entry's child VCN links the *next block at the same level*, not a
                // deeper level: the frame is exhausted, so replace it rather than stacking on it.
                self.stack.pop();
                if let Some(vcn) = e.child_vcn {
                    if let Err(err) = self.descend(vcn) {
                        self.stack.clear();
                        return Some(Err(err));
                    }
                }
                continue;
            }

            // The subtree under a key is emitted before that key's next sibling.
            if let Some(vcn) = e.child_vcn {
                if let Err(err) = self.descend(vcn) {
                    self.stack.clear();
                    return Some(Err(err));
                }
            }
            return Some(Ok(Entry::from_index(&e)));
        }
    }
}

/// `IO_REPARSE_TAG_SYMLINK` and `IO_REPARSE_TAG_MOUNT_POINT` (a junction, or a volume mount point).
pub const REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
pub const REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Turn a `$REPARSE_POINT` value into a POSIX link target, or `None` when it is not a link we
/// can represent.
///
/// The payload layout is the same for both tags: four `u16` offsets/lengths (substitute name,
/// then print name), a `u32` flags word, then a buffer holding both names. Windows stores the
/// substitute name in `\??\` form, which is a namespace prefix, not part of the path.
pub fn parse_reparse_target(value: &[u8]) -> Option<String> {
    if value.len() < 8 {
        return None;
    }
    let tag = u32::from_le_bytes(value[0..4].try_into().ok()?);
    let data_len = u16::from_le_bytes(value[4..6].try_into().ok()?) as usize;
    if tag != REPARSE_TAG_SYMLINK && tag != REPARSE_TAG_MOUNT_POINT {
        return None;
    }
    let data = value.get(8..8 + data_len)?;
    if data.len() < 12 {
        return None;
    }
    let subst_off = u16::from_le_bytes(data[0..2].try_into().ok()?) as usize;
    let subst_len = u16::from_le_bytes(data[2..4].try_into().ok()?) as usize;
    let print_off = u16::from_le_bytes(data[4..6].try_into().ok()?) as usize;
    let print_len = u16::from_le_bytes(data[6..8].try_into().ok()?) as usize;

    let read = |off: usize, len: usize| -> Option<String> {
        let bytes = data.get(off..off + len)?;
        let mut units = Vec::with_capacity(len / 2);
        for c in bytes.chunks_exact(2) {
            units.push(u16::from_le_bytes([c[0], c[1]]));
        }
        Some(String::from_utf16_lossy(&units))
    };

    let print = read(print_off, print_len).unwrap_or_default();
    let subst = read(subst_off, subst_len).unwrap_or_default();
    let shown = if print.is_empty() { subst } else { print };
    Some(to_posix(&shown))
}

fn to_posix(nt_path: &str) -> String {
    let mut s = nt_path;
    for prefix in ["\\??\\", "\\?\\"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
            break;
        }
    }
    s.replace('\\', "/")
}

/// One key in a directory walk: everything `readdir` needs and nothing it does not.
#[derive(Debug, Clone)]
struct Key {
    record: u64,
    name: String,
    is_dir: bool,
    size: u64,
    alloc_size: u64,
    flags: u32,
    created: u64,
    modified: u64,
    accessed: u64,
}

/// A resumable directory enumeration (F-210).
///
/// `cookie` is an opaque position: pass it back to `seek` to continue where a previous batch
/// stopped. It is stable while the directory is not modified, which is exactly the guarantee a
/// batched `readdir` loop needs.
pub struct DirCursor<'a> {
    vol: &'a Volume,
    keys: Vec<Key>,
    pos: usize,
}

impl DirCursor<'_> {
    /// Current position, to be replayed with `seek`.
    pub fn cookie(&self) -> u64 {
        self.pos as u64
    }

    /// Resume from a cookie handed out by `cookie`.
    pub fn seek(&mut self, cookie: u64) {
        self.pos = (cookie as usize).min(self.keys.len());
    }

    /// Number of entries the walk will still return.
    pub fn remaining(&self) -> usize {
        self.keys.len().saturating_sub(self.pos)
    }

    /// The next `max` entries, or an empty vector at the end of the directory.
    pub fn next_batch(&mut self, max: usize) -> Vec<Entry> {
        let end = (self.pos + max.max(1)).min(self.keys.len());
        let batch = self.keys[self.pos..end]
            .iter()
            .map(|k| Entry {
                record: k.record,
                parent: 0,
                name: k.name.clone(),
                name_units: crate::name::to_storage(&k.name)
                    .unwrap_or_else(|_| k.name.encode_utf16().collect()),
                is_dir: k.is_dir,
                size: k.size,
                alloc_size: k.alloc_size,
                flags: k.flags,
                attr_flags: None,
                is_symlink: false,
                created: k.created,
                modified: k.modified,
                accessed: k.accessed,
            })
            .collect();
        self.pos = end;
        batch
    }

    /// The volume this walk belongs to, so callers can read a batch's contents in place.
    pub fn volume(&self) -> &Volume {
        self.vol
    }
}
