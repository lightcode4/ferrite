//! `ferrite verify --deep`: structural checks that never write (F-405).
//!
//! Every finding carries a stable code so a support script can match on it, and a class so a
//! person can tell at a glance which layer is at fault. Codes do not change meaning between
//! releases; new checks get new numbers.

use std::collections::HashSet;

use crate::attr::{ATTR_BITMAP, ATTR_DATA, ATTR_FILE_NAME, Value};
use crate::error::Result;
use crate::runlist::{self, DataRun};
use crate::volume::Volume;

/// Which layer produced a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Boot,
    Record,
    Runlist,
    Bitmap,
    Upcase,
    Journal,
    Index,
    AttrList,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Boot => "boot",
            Class::Record => "record",
            Class::Runlist => "runlist",
            Class::Bitmap => "bitmap",
            Class::Upcase => "upcase",
            Class::Index => "index",
            Class::Journal => "journal",
            Class::AttrList => "attrlist",
        }
    }
}

/// One structural problem. `code` is stable, `detail` is for humans.
#[derive(Debug, Clone)]
pub struct Finding {
    pub code: u32,
    pub class: Class,
    pub detail: String,
}

impl Finding {
    fn new(code: u32, class: Class, detail: impl Into<String>) -> Self {
        Self {
            code,
            class,
            detail: detail.into(),
        }
    }
}

/// Boot sector: signature, geometry, and the two MFT pointers.
pub const BOOT_SIGNATURE: u32 = 0x1001;
pub const BOOT_GEOMETRY: u32 = 0x1002;
pub const BOOT_MFT_POINTER: u32 = 0x1003;

/// Records: parse failures, `$MFTMirr` disagreement, orphaned user records.
pub const RECORD_UNREADABLE: u32 = 0x2001;
pub const RECORD_MIRROR_MISMATCH: u32 = 0x2002;
pub const RECORD_ORPHANED: u32 = 0x2003;
/// `$MFT`'s own `$BITMAP` disagrees with the records it describes (F-220).
pub const MFT_BITMAP_MISMATCH: u32 = 0x2004;

/// Run lists: out of range, overlapping (double allocation), or short of the declared size.
pub const RUNS_OUT_OF_RANGE: u32 = 0x3001;
pub const RUNS_OVERLAP: u32 = 0x3002;
pub const RUNS_SHORT: u32 = 0x3003;
pub const RUNS_NOT_DENSE: u32 = 0x3004;

/// `$Bitmap`: allocated-but-unowned, and owned-but-free.
pub const BITMAP_LEAK: u32 = 0x4001;
pub const BITMAP_UNOWNED: u32 = 0x4002;

/// Directory indexes: what `chkdsk` calls a corrupt index — a key that points nowhere, the same
/// name twice, keys out of order, a chain that loops, or a key that disagrees with its record.
pub const INDEX_DANGLING: u32 = 0x7001;
pub const INDEX_DUPLICATE_NAME: u32 = 0x7002;
pub const INDEX_UNSORTED: u32 = 0x7003;
pub const INDEX_CYCLE: u32 = 0x7004;
pub const INDEX_NAME_MISMATCH: u32 = 0x7005;
pub const INDEX_SEPARATOR_MISMATCH: u32 = 0x7006;
/// A key whose size fields disagree with the record it names (F-228).
pub const INDEX_KEY_STALE: u32 = 0x7007;

/// `$ATTRIBUTE_LIST`: an entry that names a record, or an attribute, that is not there (F-229).
pub const ATTRIBUTE_LIST_BROKEN: u32 = 0x8001;

/// `$UpCase`: wrong length, or it does not fold ASCII.
pub const UPCASE_SIZE: u32 = 0x5001;
pub const UPCASE_FOLD: u32 = 0x5002;

/// Journal and dirty flag.
pub const JOURNAL_BUSY: u32 = 0x6001;
pub const JOURNAL_DIRTY: u32 = 0x6002;

/// Run structural checks that need to exist on their own (no volume).
pub fn check_runs(
    runs: &[DataRun],
    cluster_count: u64,
    alloc_size: u64,
    data_size: u64,
    cs: u64,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut expect_vcn = 0u64;
    for r in runs {
        if r.vcn != expect_vcn {
            out.push(Finding::new(
                RUNS_NOT_DENSE,
                Class::Runlist,
                format!(
                    "run starts at VCN {} but {} was expected",
                    r.vcn, expect_vcn
                ),
            ));
        }
        expect_vcn = r.vcn + r.length;
        if let Some(lcn) = r.lcn {
            if lcn + r.length > cluster_count {
                out.push(Finding::new(
                    RUNS_OUT_OF_RANGE,
                    Class::Runlist,
                    format!(
                        "run covers clusters {lcn}..{} past the volume end ({cluster_count})",
                        lcn + r.length
                    ),
                ));
            }
        }
    }
    let covered = runlist::total_clusters(runs) * cs;
    if alloc_size > covered {
        out.push(Finding::new(
            RUNS_SHORT,
            Class::Runlist,
            format!("declared allocation {alloc_size} exceeds the {covered} bytes the runs cover"),
        ));
    }
    if data_size > alloc_size.max(covered) {
        out.push(Finding::new(
            RUNS_SHORT,
            Class::Runlist,
            format!("declared size {data_size} exceeds the {covered} bytes the runs cover"),
        ));
    }
    out
}

/// Mark a stream's clusters in `owner`; report clusters claimed twice.
fn claim(
    owner: &mut [u64],
    runs: &[DataRun],
    who: u64,
    cluster_count: u64,
    out: &mut Vec<Finding>,
) {
    for r in runs {
        let Some(lcn) = r.lcn else { continue };
        for l in lcn..lcn + r.length {
            if l >= cluster_count {
                continue;
            }
            // The owner slot stores `record + 1`, because record 0 (`$MFT`) is a legitimate
            // owner and zero has to mean "nobody".
            let mark = who + 1;
            if owner[l as usize] != 0 && owner[l as usize] != mark {
                out.push(Finding::new(
                    RUNS_OVERLAP,
                    Class::Runlist,
                    format!(
                        "cluster {l} is claimed by records {} and {who}",
                        owner[l as usize] - 1
                    ),
                ));
            } else {
                owner[l as usize] = mark;
            }
        }
    }
}

/// Walk the directory tree from the root and return every record number it reaches.
fn reachable(vol: &Volume) -> HashSet<u64> {
    let mut seen = HashSet::new();
    let mut stack = vec![vol.root_record()];
    seen.insert(vol.root_record());
    while let Some(dir) = stack.pop() {
        let Ok(entries) = vol.list_entries(dir) else {
            continue;
        };
        for e in entries {
            if seen.insert(e.record) && e.is_dir {
                stack.push(e.record);
            }
        }
    }
    seen
}

/// The full structural check. Reads only; the device is never written.
pub fn verify_deep(vol: &Volume) -> Vec<Finding> {
    let mut out = Vec::new();
    let info = match vol.info() {
        Ok(i) => i,
        Err(e) => {
            out.push(Finding::new(
                BOOT_GEOMETRY,
                Class::Boot,
                format!("$Volume unreadable: {e}"),
            ));
            return out;
        }
    };
    let cluster_count = info.cluster_count;
    let cs = info.cluster_size as u64;
    let records = info.record_capacity;

    if info.bytes_per_sector < 512 || !info.bytes_per_sector.is_power_of_two() {
        out.push(Finding::new(
            BOOT_GEOMETRY,
            Class::Boot,
            format!(
                "sector size {} is not a valid power of two",
                info.bytes_per_sector
            ),
        ));
    }
    if cluster_count == 0 || info.mft_record_size == 0 {
        out.push(Finding::new(
            BOOT_GEOMETRY,
            Class::Boot,
            "volume geometry is degenerate",
        ));
    }
    if cluster_count != 0 && (info.mft_lcn >= cluster_count || info.mft_mirror_lcn >= cluster_count)
    {
        out.push(Finding::new(
            BOOT_MFT_POINTER,
            Class::Boot,
            format!(
                "$MFT at {} or $MFTMirr at {} lies past the volume",
                info.mft_lcn, info.mft_mirror_lcn
            ),
        ));
    }

    // `$MFTMirr` must hold records 0–3 verbatim.
    let rec_size = vol.record_size() as u64;
    for n in 0..4u64 {
        let raw = vol.mft_record_raw(n).unwrap_or_default();
        let mut mirror = vec![0u8; raw.len()];
        if vol
            .dev()
            .read_at(vol.mft_mirror_offset() + n * rec_size, &mut mirror)
            .is_err()
        {
            out.push(Finding::new(
                RECORD_MIRROR_MISMATCH,
                Class::Record,
                format!("$MFTMirr slot {n} is unreadable"),
            ));
            continue;
        }
        if raw.is_empty() || mirror != raw {
            out.push(Finding::new(
                RECORD_MIRROR_MISMATCH,
                Class::Record,
                format!("$MFTMirr slot {n} does not match $MFT"),
            ));
        }
    }

    let mut owner = vec![0u64; cluster_count as usize];
    let mut in_use = Vec::new();
    for n in 0..records {
        let rec = match vol.record(n) {
            Ok(r) => r,
            Err(e) => {
                if n < 16 {
                    out.push(Finding::new(
                        RECORD_UNREADABLE,
                        Class::Record,
                        format!("system record {n} is unreadable: {e}"),
                    ));
                }
                continue;
            }
        };
        if !rec.in_use() {
            continue;
        }
        in_use.push(n);
        let Ok(attrs) = rec.attributes() else {
            out.push(Finding::new(
                RECORD_UNREADABLE,
                Class::Record,
                format!("record {n} has an unparsable attribute list"),
            ));
            continue;
        };
        for a in attrs {
            if let Value::NonResident(nr) = &a.value {
                if nr.compressed || nr.sparse {
                    // Compressed units and sparse extents still own the clusters their runs name;
                    // only the size arithmetic is different, so claim them without checking size.
                    claim(&mut owner, &nr.runs, n, cluster_count, &mut out);
                    continue;
                }
                let alloc = if nr.alloc_size == 0 {
                    nr.data_size
                } else {
                    nr.alloc_size
                };
                out.extend(check_runs(&nr.runs, cluster_count, alloc, nr.data_size, cs));
                claim(&mut owner, &nr.runs, n, cluster_count, &mut out);
            }
        }
    }

    // `$Bitmap` agrees with ownership.
    match vol.bitmap_stream() {
        Ok(bits) => {
            for l in 0..cluster_count {
                let marked = bits
                    .get((l / 8) as usize)
                    .is_some_and(|b| b & (1 << (l % 8)) != 0);
                match (marked, owner[l as usize] != 0) {
                    (true, false) => out.push(Finding::new(
                        BITMAP_LEAK,
                        Class::Bitmap,
                        format!("cluster {l} is marked used but no record owns it"),
                    )),
                    (false, true) => out.push(Finding::new(
                        BITMAP_UNOWNED,
                        Class::Bitmap,
                        format!(
                            "cluster {l} belongs to record {} but is marked free",
                            owner[l as usize] - 1
                        ),
                    )),
                    _ => {}
                }
            }
        }
        Err(e) => out.push(Finding::new(
            BITMAP_LEAK,
            Class::Bitmap,
            format!("$Bitmap unreadable: {e}"),
        )),
    }

    // `$MFT`'s own `$BITMAP` must agree with the records it describes: one bit per slot, the way
    // `$Bitmap` speaks for clusters (F-220). A volume from another tool that omits it is not a
    // defect of ours, so a missing map is silent.
    let mut used_slot = vec![false; records as usize];
    for n in &in_use {
        if let Some(slot) = used_slot.get_mut(*n as usize) {
            *slot = true;
        }
    }
    // The bytes are copied out: a `Record` owns its buffer, and the map outlives this borrow.
    // Resident on a small table, in clusters on a large one (F-223); both are read the same way.
    let mft_map = match vol.record(0) {
        Ok(rec) => match rec.attr(ATTR_BITMAP) {
            Ok(Some(attr)) => vol.attr_bytes(&attr).map(Some),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };
    match mft_map {
        Ok(Some(bits)) => {
            let covered = (bits.len() as u64 * 8).min(records);
            for n in 0..covered {
                let byte = bits.get((n / 8) as usize).copied().unwrap_or(0);
                let marked = byte & (1 << (n % 8)) != 0;
                let used = used_slot.get(n as usize).copied().unwrap_or(false);
                match (marked, used) {
                    (true, false) => out.push(Finding::new(
                        MFT_BITMAP_MISMATCH,
                        Class::Record,
                        format!("$MFT's bitmap marks record {n} in use, but the record is free"),
                    )),
                    (false, true) => out.push(Finding::new(
                        MFT_BITMAP_MISMATCH,
                        Class::Record,
                        format!("record {n} is in use, but $MFT's bitmap marks it free"),
                    )),
                    _ => {}
                }
            }
        }
        Ok(None) => {}
        Err(e) => out.push(Finding::new(
            MFT_BITMAP_MISMATCH,
            Class::Record,
            format!("$MFT's $BITMAP is unreadable: {e}"),
        )),
    }

    // `$UpCase` must be the full 64 KiB table and must fold ASCII.
    let up = vol.upcase();
    match vol
        .record(10)
        .map(|r| r.attr(ATTR_DATA).map(|a| a.map(|a| a.stream_size())))
    {
        Ok(Ok(Some(size))) if size != 0x20_000 => out.push(Finding::new(
            UPCASE_SIZE,
            Class::Upcase,
            format!("$UpCase holds {size} bytes, expected 65536"),
        )),
        Ok(Ok(None)) => out.push(Finding::new(
            UPCASE_SIZE,
            Class::Upcase,
            "$UpCase has no $DATA",
        )),
        Ok(Err(e)) | Err(e) => out.push(Finding::new(
            UPCASE_SIZE,
            Class::Upcase,
            format!("$UpCase unreadable: {e}"),
        )),
        _ => {}
    }
    if up.fold(b'a' as u16) != b'A' as u16 || up.fold(b'Z' as u16) != b'Z' as u16 {
        out.push(Finding::new(
            UPCASE_FOLD,
            Class::Upcase,
            "$UpCase does not fold ASCII letters to upper case",
        ));
    }

    // Directory indexes: a lookup that "loses" a name is the symptom, a corrupt index is the cause.
    for n in &in_use {
        if (12..16).contains(n) {
            continue;
        }
        if vol.record(*n).map(|r| r.is_dir()).unwrap_or(false) {
            check_index(vol, *n, records, &mut out);
        }
    }

    // `$ATTRIBUTE_LIST`: every entry must name a record that exists, is in use, and really holds
    // that attribute. An entry that points at nothing is how a record silently loses a name or a
    // stream — the attribute is on disk but unreachable, or the list says "there" and nothing is
    // there (F-229).
    for n in &in_use {
        let Ok(rec) = vol.record(*n) else { continue };
        let Ok(Some(list)) = rec.attr(crate::attr::ATTR_ATTRIBUTE_LIST) else {
            continue;
        };
        let Ok(value) = vol.attr_bytes(&list) else {
            out.push(Finding::new(
                ATTRIBUTE_LIST_BROKEN,
                Class::AttrList,
                format!("record {n} has an unreadable $ATTRIBUTE_LIST"),
            ));
            continue;
        };
        let entries = match crate::attr::parse_list(&value) {
            Ok(e) => e,
            Err(e) => {
                out.push(Finding::new(
                    ATTRIBUTE_LIST_BROKEN,
                    Class::AttrList,
                    format!("record {n} has an unparsable $ATTRIBUTE_LIST: {e}"),
                ));
                continue;
            }
        };
        let mut listed_here = 0usize;
        for e in &entries {
            if e.record == *n {
                listed_here += 1;
                continue;
            }
            let target = match vol.record(e.record) {
                Ok(t) if t.in_use() && t.is_extension() && t.base_record == *n => t,
                Ok(_) => {
                    out.push(Finding::new(
                        ATTRIBUTE_LIST_BROKEN,
                        Class::AttrList,
                        format!(
                            "record {n}'s list points at record {} which is not its extension",
                            e.record
                        ),
                    ));
                    continue;
                }
                Err(err) => {
                    out.push(Finding::new(
                        ATTRIBUTE_LIST_BROKEN,
                        Class::AttrList,
                        format!(
                            "record {n}'s list points at record {}, which is unreadable: {err}",
                            e.record
                        ),
                    ));
                    continue;
                }
            };
            let held = target
                .attributes()
                .map(|attrs| {
                    attrs
                        .iter()
                        .any(|a| a.type_code == e.type_code && a.id == e.id)
                })
                .unwrap_or(false);
            if !held {
                out.push(Finding::new(
                    ATTRIBUTE_LIST_BROKEN,
                    Class::AttrList,
                    format!(
                        "record {n}'s list says attribute 0x{:X}/{} is in record {}, but it is not",
                        e.type_code, e.id, e.record
                    ),
                ));
            }
        }
        if listed_here == 0 {
            out.push(Finding::new(
                ATTRIBUTE_LIST_BROKEN,
                Class::AttrList,
                format!("record {n}'s list names no attribute in the record itself"),
            ));
        }
    }

    // Orphans: an in-use user record no directory index points at.
    let reachable = reachable(vol);
    for n in in_use {
        if n >= 16 && !reachable.contains(&n) {
            // An extension record is not a file: it is reachable through its base record's list.
            let Ok(rec) = vol.record(n) else { continue };
            if rec.is_extension() {
                if vol
                    .record(rec.base_record)
                    .map(|b| !b.in_use())
                    .unwrap_or(true)
                {
                    out.push(Finding::new(
                        ATTRIBUTE_LIST_BROKEN,
                        Class::AttrList,
                        format!(
                            "record {n} says it extends record {}, which is not a live record",
                            rec.base_record
                        ),
                    ));
                }
                continue;
            }
            let name = rec
                .file_name()
                .ok()
                .flatten()
                .map(|f| String::from_utf16_lossy(&f.name))
                .unwrap_or_default();
            out.push(Finding::new(
                RECORD_ORPHANED,
                Class::Record,
                format!("record {n} ({name:?}) is in use but no directory lists it"),
            ));
        }
    }

    // Journal state, by what its restart pages say rather than by its length (F-610): every
    // volume we format now carries a real 64-page log, and its presence is not a finding.
    match info.journal {
        crate::journal::State::NeedsReplay => out.push(Finding::new(
            JOURNAL_BUSY,
            Class::Journal,
            format!(
                "$LogFile holds records only an NTFS driver can replay ({} bytes)",
                info.logfile_size
            ),
        )),
        crate::journal::State::Unreadable => out.push(Finding::new(
            JOURNAL_BUSY,
            Class::Journal,
            format!(
                "$LogFile is not a readable log ({} bytes): its restart pages do not parse",
                info.logfile_size
            ),
        )),
        crate::journal::State::Empty => {}
    }
    // A live writable handle sets the dirty bit on itself (F-402); flagging that would be
    // reporting our own session as a crash. Only a third-party read sees it as unfinished work.
    if info.dirty && vol.wal().is_none() {
        out.push(Finding::new(
            JOURNAL_DIRTY,
            Class::Journal,
            "volume dirty flag is set",
        ));
    }

    out
}

/// Verify straight from a device, so a volume whose boot sector is too broken to open still gets
/// a finding instead of an error (F-405 checks the boot sector first for exactly this reason).
pub fn verify_device(dev: std::sync::Arc<dyn crate::blockdev::BlockDevice>) -> Vec<Finding> {
    match Volume::open(dev.clone()) {
        Ok(vol) => verify_deep(&vol),
        Err(e) => {
            let mut head = [0u8; crate::boot::BOOT_SECTOR_SIZE];
            let signature_ok =
                dev.read_at(0, &mut head).is_ok() && head[510] == 0x55 && head[511] == 0xAA;
            let code = if signature_ok {
                BOOT_GEOMETRY
            } else {
                BOOT_SIGNATURE
            };
            vec![Finding::new(
                code,
                Class::Boot,
                format!("volume cannot be opened: {e}"),
            )]
        }
    }
}

/// Convenience for the CLI: is any finding severe enough to stop a write?
pub fn is_blocking(f: &Finding) -> bool {
    !matches!(f.code, JOURNAL_DIRTY)
}

/// A record's `$FILE_NAME` must point at a record that exists.
pub fn check_file_name_parent(vol: &Volume, record: u64) -> Result<Option<Finding>> {
    let rec = vol.record(record)?;
    let Some(attr) = rec.attr(ATTR_FILE_NAME)? else {
        return Ok(None);
    };
    let Value::Resident(v) = attr.value else {
        return Ok(None);
    };
    if v.len() < 8 {
        return Ok(Some(Finding::new(
            RECORD_UNREADABLE,
            Class::Record,
            format!("record {record} has a truncated $FILE_NAME"),
        )));
    }
    let parent =
        u64::from_le_bytes(v[0..8].try_into().expect("parent ref")) & 0x0000_FFFF_FFFF_FFFF;
    if parent >= vol.info()?.record_capacity {
        return Ok(Some(Finding::new(
            RECORD_UNREADABLE,
            Class::Record,
            format!("record {record} names parent {parent}, which is outside $MFT"),
        )));
    }
    Ok(None)
}

/// Walk one directory's index and report every way it disagrees with the records it names.
///
/// Every block reachable from `$INDEX_ROOT` is visited once; a VCN seen twice means the chain
/// loops, which a lookup would follow until something else failed.
fn check_index(vol: &Volume, dir: u64, records: u64, out: &mut Vec<Finding>) {
    use crate::index::{self, IndexEntry};

    let rec = match vol.record(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    let root = match rec.attr(crate::attr::ATTR_INDEX_ROOT) {
        Ok(Some(a)) => match &a.value {
            Value::Resident(v) => *v,
            Value::NonResident(_) => {
                out.push(Finding::new(
                    INDEX_DANGLING,
                    Class::Index,
                    format!("directory {dir} has a non-resident $INDEX_ROOT"),
                ));
                return;
            }
        },
        Ok(None) => return,
        Err(e) => {
            out.push(Finding::new(
                INDEX_DANGLING,
                Class::Index,
                format!("directory {dir} has an unreadable $INDEX_ROOT: {e}"),
            ));
            return;
        }
    };

    // Two shapes are legal. Either the root holds keys and its `END` links a chain of sibling
    // blocks, or the root holds one *separator* per leaf block (each block's last key) and the
    // leaves have no siblings. In the second shape the separators are pointers, not names, so the
    // name checks below must not see them.
    let root_entries = match index::parse_block(root, index::ROOT_HEADER_OFF) {
        Ok(entries) => entries,
        Err(e) => {
            out.push(Finding::new(
                INDEX_DANGLING,
                Class::Index,
                format!("directory {dir} has an unparsable $INDEX_ROOT: {e}"),
            ));
            return;
        }
    };
    let separators = root_entries.len() >= 2
        && root_entries
            .last()
            .is_some_and(|e| e.is_last && e.child_vcn.is_none())
        && root_entries[..root_entries.len() - 1]
            .iter()
            .all(|e| !e.is_last && e.child_vcn.is_some());

    let mut blocks: Vec<Vec<IndexEntry>> = Vec::new();
    let mut expected: std::collections::VecDeque<Option<Vec<u16>>> =
        std::collections::VecDeque::new();
    if separators {
        for e in &root_entries[..root_entries.len() - 1] {
            expected.push_back(Some(e.name.name.clone()));
        }
    } else {
        blocks.push(root_entries.clone());
        expected.push_back(None);
    }

    // Children are followed breadth-first with a visited set: a repeated VCN is a loop, and a
    // lookup would follow it until the step budget ran out.
    let mut queue: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
    let mut visited: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    if separators {
        for e in &root_entries[..root_entries.len() - 1] {
            if let Some(vcn) = e.child_vcn {
                queue.push_back(vcn);
            }
        }
    } else {
        push_children(&blocks[0], &mut queue);
    }
    while let Some(vcn) = queue.pop_front() {
        let want = expected.pop_front().flatten();
        if !visited.insert(vcn) {
            out.push(Finding::new(
                INDEX_CYCLE,
                Class::Index,
                format!("directory {dir} index block {vcn} is reached twice"),
            ));
            continue;
        }
        match vol
            .read_indx(dir, vcn)
            .and_then(|b| index::parse_block(&b, index::INDX_HEADER_OFF))
        {
            Ok(entries) => {
                // A separator must be exactly the last key of the block it points at; anything
                // else means a lookup can be routed to a block that cannot contain the key.
                if let Some(want) = want {
                    let last = entries.iter().rev().find(|e| !e.is_last);
                    let agrees =
                        last.is_some_and(|e| vol.upcase().cmp_name(&e.name.name, &want).is_eq());
                    if !agrees {
                        out.push(Finding::new(
                            INDEX_SEPARATOR_MISMATCH,
                            Class::Index,
                            format!(
                                "directory {dir} uses {:?} as the last key of block {vcn}, but the block ends elsewhere",
                                crate::name::from_storage(&want)
                            ),
                        ));
                    }
                }
                push_children(&entries, &mut queue);
                blocks.push(entries);
            }
            Err(e) => out.push(Finding::new(
                INDEX_DANGLING,
                Class::Index,
                format!("directory {dir} index block {vcn} is unreadable: {e}"),
            )),
        }
    }

    let mut seen: Vec<Vec<u16>> = Vec::new();
    for entries in &blocks {
        let mut previous: Option<&IndexEntry> = None;
        for e in entries.iter().filter(|e| !e.is_last) {
            let shown = crate::name::from_storage(&e.name.name);
            let file = e.file_ref & 0x0000_FFFF_FFFF_FFFF;

            if file >= records || !vol.record(file).map(|r| r.in_use()).unwrap_or(false) {
                out.push(Finding::new(
                    INDEX_DANGLING,
                    Class::Index,
                    format!(
                        "directory {dir} lists {shown:?} as record {file}, which is not in use"
                    ),
                ));
            } else if !names_of(vol, file)
                .iter()
                .any(|units| vol.upcase().cmp_name(units, &e.name.name).is_eq())
            {
                // A key the record does not carry under any of its names: the index and the
                // record disagree about what this entry is called.
                out.push(Finding::new(
                    INDEX_NAME_MISMATCH,
                    Class::Index,
                    format!("directory {dir} calls record {file} {shown:?}; the record disagrees"),
                ));
            }

            // A directory shows a file's size straight out of its key, so a key that disagrees
            // with the record is a lie the Finder would repeat (F-228).
            if let Some((alloc, size)) = name_fields(vol, file, dir) {
                if e.name.alloc_size != alloc || e.name.size != size {
                    out.push(Finding::new(
                        INDEX_KEY_STALE,
                        Class::Index,
                        format!(
                            "directory {dir} says {shown:?} is {} bytes ({} allocated); the record says {} ({} allocated)",
                            e.name.size, e.name.alloc_size, size, alloc
                        ),
                    ));
                }
            }

            if seen
                .iter()
                .any(|existing| vol.upcase().cmp_name(existing, &e.name.name).is_eq())
            {
                out.push(Finding::new(
                    INDEX_DUPLICATE_NAME,
                    Class::Index,
                    format!("directory {dir} lists {shown:?} twice"),
                ));
            } else {
                seen.push(e.name.name.clone());
            }

            if let Some(prev) = previous {
                if vol.upcase().cmp_name(&prev.name.name, &e.name.name).is_gt() {
                    out.push(Finding::new(
                        INDEX_UNSORTED,
                        Class::Index,
                        format!(
                            "directory {dir} has {:?} after {:?}",
                            shown,
                            crate::name::from_storage(&prev.name.name)
                        ),
                    ));
                }
            }
            previous = Some(e);
        }
    }
}

fn push_children(
    entries: &[crate::index::IndexEntry],
    queue: &mut std::collections::VecDeque<u64>,
) {
    for e in entries {
        if let Some(vcn) = e.child_vcn {
            queue.push_back(vcn);
        }
    }
}

/// The sizes carried by a record's `$FILE_NAME` for one parent, as (allocated, size).
fn name_fields(vol: &Volume, record: u64, parent: u64) -> Option<(u64, u64)> {
    // Every name the record carries, including any that live in an extension record (F-229).
    for v in vol.link_values(record).ok()? {
        if v.len() < 0x38 {
            continue;
        }
        let link_parent = u64::from_le_bytes(v[0..8].try_into().ok()?) & 0x0000_FFFF_FFFF_FFFF;
        if link_parent != parent {
            continue;
        }
        let alloc = u64::from_le_bytes(v[0x28..0x30].try_into().ok()?);
        let size = u64::from_le_bytes(v[0x30..0x38].try_into().ok()?);
        return Some((alloc, size));
    }
    None
}

/// Every `$FILE_NAME` a record carries, as storage units (one per hard link), including the ones
/// that live in extension records (F-229).
fn names_of(vol: &Volume, record: u64) -> Vec<Vec<u16>> {
    let Ok(values) = vol.link_values(record) else {
        return Vec::new();
    };
    values
        .into_iter()
        .filter_map(|v| {
            if v.len() < 0x42 {
                return None;
            }
            let len = v[0x40] as usize;
            if v.len() < 0x42 + len * 2 {
                return None;
            }
            Some(
                (0..len)
                    .map(|i| u16::from_le_bytes([v[0x42 + i * 2], v[0x43 + i * 2]]))
                    .collect(),
            )
        })
        .collect()
}
