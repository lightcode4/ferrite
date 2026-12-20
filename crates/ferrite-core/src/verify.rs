//! `ferrite verify --deep`: structural checks that never write (F-405).
//!
//! Every finding carries a stable code so a support script can match on it, and a class so a
//! person can tell at a glance which layer is at fault. Codes do not change meaning between
//! releases; new checks get new numbers.

use std::collections::HashSet;

use crate::attr::{ATTR_DATA, ATTR_FILE_NAME, Value};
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
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Boot => "boot",
            Class::Record => "record",
            Class::Runlist => "runlist",
            Class::Bitmap => "bitmap",
            Class::Upcase => "upcase",
            Class::Journal => "journal",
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

/// Run lists: out of range, overlapping (double allocation), or short of the declared size.
pub const RUNS_OUT_OF_RANGE: u32 = 0x3001;
pub const RUNS_OVERLAP: u32 = 0x3002;
pub const RUNS_SHORT: u32 = 0x3003;
pub const RUNS_NOT_DENSE: u32 = 0x3004;

/// `$Bitmap`: allocated-but-unowned, and owned-but-free.
pub const BITMAP_LEAK: u32 = 0x4001;
pub const BITMAP_UNOWNED: u32 = 0x4002;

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

    // Orphans: an in-use user record no directory index points at.
    let reachable = reachable(vol);
    for n in in_use {
        if n >= 16 && !reachable.contains(&n) {
            let name = vol
                .record(n)
                .ok()
                .and_then(|r| r.file_name().ok().flatten())
                .map(|f| String::from_utf16_lossy(&f.name))
                .unwrap_or_default();
            out.push(Finding::new(
                RECORD_ORPHANED,
                Class::Record,
                format!("record {n} ({name:?}) is in use but no directory lists it"),
            ));
        }
    }

    // Journal state, same meaning as the quick check.
    if info.logfile_size > 0 {
        out.push(Finding::new(
            JOURNAL_BUSY,
            Class::Journal,
            format!("$LogFile is non-empty ({} bytes)", info.logfile_size),
        ));
    }
    if info.dirty {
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
