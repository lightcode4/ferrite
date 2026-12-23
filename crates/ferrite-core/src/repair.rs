//! Four narrow repairs: the bitmap against record ownership (F-406), a directory index against the
//! records that name it (F-215), `$MFT`'s own record map against the records it names (F-221), and
//! `$MFTMirr` against `$MFT` (F-222).
//!
//! Scope is narrow on purpose: we reconcile `$Bitmap` against what the records actually own, and
//! nothing else. We refuse outright when the records themselves disagree — repairing an MFT we do
//! not understand is how "repair" tools lose data. Every change is reported by name.

use crate::attr::{ATTR_BITMAP, Value};
use crate::error::{Error, Result};
use crate::runlist;
use crate::verify::{self, Class};
use crate::volume::Volume;
use crate::write::{MFT_BITMAP_BYTES, replace_attr, resident_attr};

/// One cluster whose bit moved, with the reason.
#[derive(Debug, Clone)]
pub struct Change {
    pub lcn: u64,
    pub was_used: bool,
    pub now_used: bool,
    pub detail: String,
}

/// What a repair attempt did, or why it declined to act.
#[derive(Debug, Clone, Default)]
pub struct RepairReport {
    pub refused: Option<String>,
    pub changes: Vec<Change>,
    pub findings_before: usize,
}

impl RepairReport {
    pub fn changed(&self) -> bool {
        !self.changes.is_empty()
    }
}

/// Reconcile `$Bitmap` with record ownership. Refuses when anything besides the bitmap is wrong.
pub fn repair_bitmap(vol: &Volume) -> Result<RepairReport> {
    repair_bitmap_ignoring(vol, &[])
}

/// The same repair, not refusing on findings the caller has another repair for.
pub fn repair_bitmap_ignoring(vol: &Volume, ignore: &[u32]) -> Result<RepairReport> {
    let findings = verify::verify_deep(vol);
    let mut report = RepairReport {
        refused: None,
        changes: Vec::new(),
        findings_before: findings.len(),
    };

    // Only bitmap-class findings are ours to fix. Anything structural means "do not touch".
    if let Some(blocking) = findings
        .iter()
        .find(|f| f.class != Class::Bitmap && !ignore.contains(&f.code))
    {
        report.refused = Some(format!(
            "refusing to repair: {} finding in {} layer ({:#06x} {})",
            "a",
            blocking.class.as_str(),
            blocking.code,
            blocking.detail
        ));
        return Ok(report);
    }

    let info = vol.info()?;
    let cluster_count = info.cluster_count;
    let records = info.record_capacity;

    // Same ownership walk as verify, kept here so repair never depends on parse order elsewhere.
    let mut owner = vec![0u64; cluster_count as usize];
    for n in 0..records {
        let Ok(rec) = vol.record(n) else { continue };
        if !rec.in_use() {
            continue;
        }
        for a in rec.attributes()? {
            let Value::NonResident(nr) = &a.value else {
                continue;
            };
            for r in &nr.runs {
                let Some(lcn) = r.lcn else { continue };
                for l in lcn..lcn + r.length {
                    if l >= cluster_count {
                        continue;
                    }
                    let slot = &mut owner[l as usize];
                    if *slot != 0 && *slot != n + 1 {
                        // Two records claim one cluster: the records are inconsistent, not the
                        // bitmap, so this is a refusal, not a repair.
                        report.refused = Some(format!(
                            "refusing to repair: cluster {l} is claimed by records {} and {n}",
                            *slot - 1
                        ));
                        return Ok(report);
                    }
                    *slot = n + 1;
                }
            }
        }
    }

    let mut bits = vol.bitmap_stream()?;
    bits.resize(cluster_count.div_ceil(8) as usize, 0);
    let original = bits.clone();
    for l in 0..cluster_count {
        let byte = (l / 8) as usize;
        let mask = 1u8 << (l % 8);
        let used = bits[byte] & mask != 0;
        let owned = owner[l as usize] != 0;
        if used == owned {
            continue;
        }
        if owned {
            bits[byte] |= mask;
            report.changes.push(Change {
                lcn: l,
                was_used: false,
                now_used: true,
                detail: format!("allocated: record {} owns it", owner[l as usize] - 1),
            });
        } else {
            bits[byte] &= !mask;
            report.changes.push(Change {
                lcn: l,
                was_used: true,
                now_used: false,
                detail: "freed: no record owns it".to_string(),
            });
        }
    }

    if bits == original {
        return Ok(report);
    }

    // One transaction: the new bitmap, or nothing.
    let mut txn = vol.txn()?;
    write_bitmap(vol, &bits, &mut txn)?;
    txn.commit()?;
    Ok(report)
}

/// Stage the whole `$Bitmap` stream.
fn write_bitmap(vol: &Volume, bits: &[u8], txn: &mut crate::txn::Txn<'_>) -> Result<()> {
    let rec = vol.record(6)?;
    let attr = rec
        .data_attr()?
        .ok_or(Error::Corrupt("$Bitmap has no $DATA"))?;
    let cs = vol.cluster_size() as u64;

    match &attr.value {
        Value::Resident(_) => {
            // Resident `$Bitmap` only happens on toy volumes: rewrite the record's value.
            let mut raw = vol.mft_record_raw(6)?;
            let usn = {
                let off = u16::from_le_bytes([raw[4], raw[5]]) as usize;
                let u = u16::from_le_bytes([raw[off], raw[off + 1]]);
                crate::mft::Record::unfix(&mut raw, vol.sector_size())?;
                u
            };
            let value = crate::write::resident_attr(crate::attr::ATTR_DATA, bits);
            crate::write::replace_attr(&mut raw, crate::attr::ATTR_DATA, &value)?;
            crate::mft::Record::protect(&mut raw, vol.sector_size(), usn)?;
            let off = vol.mft_record_offset(6)?;
            txn.write(off, &raw)?;
            Ok(())
        }
        Value::NonResident(nr) => {
            // `$Bitmap` clusters are written whole: the stream is cluster-sized by construction.
            let mut full = vec![0u8; runlist::total_clusters(&nr.runs) as usize * cs as usize];
            let taken = full.len().min(bits.len());
            full[..taken].copy_from_slice(&bits[..taken]);
            for r in &nr.runs {
                let Some(lcn) = r.lcn else { continue };
                let start = r.vcn * cs;
                let end = ((r.vcn + r.length) * cs).min(full.len() as u64);
                if start >= end {
                    continue;
                }
                txn.write(lcn * cs, &full[start as usize..end as usize])?;
            }
            Ok(())
        }
    }
}

/// One record slot whose bit moved, with the reason.
#[derive(Debug, Clone)]
pub struct SlotChange {
    pub slot: u64,
    pub was_used: bool,
    pub now_used: bool,
}

/// What a `$MFT` bitmap repair did, or why it declined to act.
#[derive(Debug, Clone, Default)]
pub struct MftBitmapReport {
    pub refused: Option<String>,
    pub changes: Vec<SlotChange>,
    pub findings_before: usize,
    /// Findings left after the repair (should be empty outside the map; a non-empty list is a bug).
    pub findings_after: Vec<String>,
}

/// Reconcile `$MFT`'s own `$BITMAP` with the records it is supposed to name (F-221).
///
/// The observed state is the records themselves: a slot is "used" when the record there parses, has
/// the `FILE` magic, and says it is in use. The map is then rewritten to say exactly that, in one
/// transaction, together with its `$MFTMirr` copy — never one without the other.
///
/// Scope is the map and nothing else. Any finding outside `MFT_BITMAP_MISMATCH` means a record is
/// wrong, and a map built from wrong records would bless the damage, so we refuse.
pub fn repair_mft_bitmap(vol: &Volume) -> Result<MftBitmapReport> {
    repair_mft_bitmap_ignoring(vol, &[])
}

/// The same repair, not refusing on findings the caller has another repair for.
pub fn repair_mft_bitmap_ignoring(vol: &Volume, ignore: &[u32]) -> Result<MftBitmapReport> {
    let findings = verify::verify_deep(vol);
    let mut report = MftBitmapReport {
        refused: None,
        changes: Vec::new(),
        findings_before: findings.len(),
        findings_after: Vec::new(),
    };

    if let Some(blocking) = findings
        .iter()
        .find(|f| f.code != verify::MFT_BITMAP_MISMATCH && !ignore.contains(&f.code))
    {
        report.refused = Some(format!(
            "refusing to repair the $MFT map: a finding in {} layer ({:#06x} {})",
            blocking.class.as_str(),
            blocking.code,
            blocking.detail
        ));
        return Ok(report);
    }

    let info = vol.info()?;
    let capacity = info.record_capacity;

    // The current value, which the repair keeps everywhere the records do not disagree.
    let rec0 = vol.record(0)?;
    let Some(attr) = rec0.attr(ATTR_BITMAP)? else {
        report.refused = Some("refusing to repair: $MFT has no $BITMAP".to_string());
        return Ok(report);
    };
    // Resident on a small table, in clusters on a large one (F-223). Either way the value is the
    // same bit array; only where it is written differs.
    let in_clusters = match &attr.value {
        Value::Resident(v) => {
            let _ = v;
            None
        }
        Value::NonResident(nr) => Some(nr.runs.clone()),
    };
    let current = vol.attr_bytes(&attr)?;

    // What the records say. An unreadable record is a record-layer defect: refuse, do not guess.
    let ceiling = if in_clusters.is_some() {
        current.len()
    } else {
        MFT_BITMAP_BYTES
    };
    let covered = (capacity.div_ceil(8) as usize).min(ceiling);
    let mut want = vec![0u8; covered];
    for n in 0..covered as u64 * 8 {
        // An empty slot is not damage: a record that does not start with the `FILE` magic has
        // never been written, which is exactly what "free" means.
        let used = match vol.mft_record_raw(n) {
            Ok(raw) if raw.len() >= 4 && &raw[0..4] != b"FILE" => false,
            Ok(raw) => match crate::mft::Record::parse(raw, n, vol.sector_size()) {
                Ok(rec) => rec.in_use(),
                Err(e) => {
                    report.refused = Some(format!(
                        "refusing to repair: record {n} is unreadable ({e})"
                    ));
                    return Ok(report);
                }
            },
            Err(e) => {
                report.refused = Some(format!(
                    "refusing to repair: record {n} is unreadable ({e})"
                ));
                return Ok(report);
            }
        };
        if used {
            want[(n / 8) as usize] |= 1u8 << (n % 8);
        }
    }

    let mut value = current.clone();
    value.resize(covered.max(value.len().min(ceiling)), 0);
    for (i, byte) in want.iter().enumerate() {
        value[i] = *byte;
    }

    for n in 0..covered as u64 * 8 {
        let byte = (n / 8) as usize;
        let mask = 1u8 << (n % 8);
        let was = current.get(byte).is_some_and(|b| b & mask != 0);
        let now = want[byte] & mask != 0;
        if was != now {
            report.changes.push(SlotChange {
                slot: n,
                was_used: was,
                now_used: now,
            });
        }
    }

    if report.changes.is_empty() {
        return Ok(report);
    }

    // One transaction: the whole map, or neither copy of it.
    let mut txn = vol.txn()?;
    match &in_clusters {
        Some(runs) => {
            // The value keeps its own length, so the run list does not move: only its bytes change.
            let cs = vol.cluster_size() as u64;
            let mut full = vec![0u8; runlist::total_clusters(runs) as usize * cs as usize];
            let taken = full.len().min(value.len());
            full[..taken].copy_from_slice(&value[..taken]);
            for r in runs {
                let Some(lcn) = r.lcn else { continue };
                let start = r.vcn * cs;
                let end = ((r.vcn + r.length) * cs).min(full.len() as u64);
                if start >= end {
                    continue;
                }
                txn.write(lcn * cs, &full[start as usize..end as usize])?;
            }
        }
        None => {
            let mut raw = vol.mft_record_raw(0)?;
            let usa_off = u16::from_le_bytes([raw[4], raw[5]]) as usize;
            let usn = u16::from_le_bytes([raw[usa_off], raw[usa_off + 1]]);
            crate::mft::Record::unfix(&mut raw, vol.sector_size())?;
            replace_attr(&mut raw, ATTR_BITMAP, &resident_attr(ATTR_BITMAP, &value))?;
            crate::mft::Record::protect(&mut raw, vol.sector_size(), usn)?;
            txn.write(vol.mft_record_offset(0)?, &raw)?;
            // The mirror keeps records 0–3 verbatim, so record 0's twin moves with it.
            txn.write(vol.mft_mirror_offset(), &raw)?;
        }
    }
    txn.commit()?;

    for f in verify::verify_deep(vol) {
        if f.code != verify::MFT_BITMAP_MISMATCH {
            report
                .findings_after
                .push(format!("{:#06x} {}", f.code, f.detail));
        }
    }
    Ok(report)
}

/// What an ordered repair pass did.
#[derive(Debug, Clone, Default)]
pub struct AllReport {
    /// Per stage: its name and how many things it changed.
    pub stages: Vec<(String, usize)>,
    /// Findings still present afterwards, as `code detail`. Empty means a clean volume.
    pub left: Vec<String>,
}

/// Repair a volume in dependency order, repeating until nothing more can be done (F-225).
///
/// The order is not arbitrary: `$MFTMirr` is restored from `$MFT` first, because a stale backup
/// makes every later check disagree with itself; the record map comes next, because it is the
/// allocator; then `$Bitmap`; then the directory indexes, which are rebuilt from records that must
/// already be trustworthy. Each stage keeps its own refusal rules; a stage that declines is simply
/// retried on the next pass, after the earlier ones have cleared its blockers. Two passes with no
/// change end the loop, whatever is left is reported, and nothing is claimed about it.
pub fn repair_all(vol: &Volume) -> Result<AllReport> {
    let mut report = AllReport::default();
    let map_owned = [verify::MFT_BITMAP_MISMATCH];
    let bitmap_owned = [verify::BITMAP_LEAK, verify::BITMAP_UNOWNED];

    for _pass in 0..8 {
        let mut progress = false;

        let mirror = repair_mft_mirror(vol)?;
        if !mirror.repaired.is_empty() {
            report
                .stages
                .push(("mirror".to_string(), mirror.repaired.len()));
            progress = true;
        }

        let map = repair_mft_bitmap_ignoring(vol, &bitmap_owned)?;
        if !map.changes.is_empty() {
            report
                .stages
                .push(("mft-map".to_string(), map.changes.len()));
            progress = true;
        }

        let bits = repair_bitmap_ignoring(vol, &map_owned)?;
        if !bits.changes.is_empty() {
            report
                .stages
                .push(("bitmap".to_string(), bits.changes.len()));
            progress = true;
        }

        let indexes = repair_indexes(vol)?;
        if !indexes.rebuilt.is_empty() {
            report
                .stages
                .push(("indexes".to_string(), indexes.rebuilt.len()));
            progress = true;
        }

        if !progress {
            break;
        }
    }

    for f in verify::verify_deep(vol) {
        report.left.push(format!("{:#06x} {}", f.code, f.detail));
    }
    Ok(report)
}

/// What a mirror repair did, or why it declined.
#[derive(Debug, Clone, Default)]
pub struct MirrorReport {
    pub refused: Option<String>,
    /// Mirrored slots that were rewritten.
    pub repaired: Vec<u64>,
    pub findings_before: usize,
    /// Findings left after the repair (should be empty outside the mirror; extra ones are not ours).
    pub findings_after: Vec<String>,
}

/// `$MFTMirr` holds records 0–3 verbatim. Rewrite those four slots from `$MFT` (F-222).
///
/// This is the one repair that copies bytes rather than interpreting them, so it does not consult
/// the other layers: whatever `$MFT` says is what the mirror must say. It refuses only when a
/// source record cannot be read or does not start with the `FILE` magic — copying a zeroed or
/// truncated record over the backup is how a backup stops being one.
pub fn repair_mft_mirror(vol: &Volume) -> Result<MirrorReport> {
    let findings = verify::verify_deep(vol);
    let mut report = MirrorReport {
        refused: None,
        repaired: Vec::new(),
        findings_before: findings.len(),
        findings_after: Vec::new(),
    };

    let rec_size = vol.record_size() as u64;
    let mirror_at = vol.mft_mirror_offset();

    // Gather the source bytes first: a refusal must not have written anything.
    let mut slots: Vec<(u64, Vec<u8>, Vec<u8>)> = Vec::new();
    for n in 0..4u64 {
        let raw = match vol.mft_record_raw(n) {
            Ok(raw) => raw,
            Err(e) => {
                report.refused = Some(format!(
                    "refusing to repair the mirror: $MFT record {n} is unreadable ({e})"
                ));
                return Ok(report);
            }
        };
        if raw.len() < 4 || &raw[0..4] != b"FILE" {
            report.refused = Some(format!(
                "refusing to repair the mirror: $MFT record {n} is not a record"
            ));
            return Ok(report);
        }
        let mut have = vec![0u8; raw.len()];
        if vol
            .dev()
            .read_at(mirror_at + n * rec_size, &mut have)
            .is_err()
        {
            have.clear();
        }
        if have != raw {
            slots.push((n, have, raw));
        }
    }

    if slots.is_empty() {
        return Ok(report);
    }

    let mut txn = vol.txn()?;
    for (n, _, raw) in &slots {
        txn.write(mirror_at + n * rec_size, raw)?;
        report.repaired.push(*n);
    }
    txn.commit()?;

    for f in verify::verify_deep(vol) {
        if f.code != verify::RECORD_MIRROR_MISMATCH {
            report
                .findings_after
                .push(format!("{:#06x} {}", f.code, f.detail));
        }
    }
    Ok(report)
}

/// What an index repair did, or why it declined.
#[derive(Debug, Clone, Default)]
pub struct IndexReport {
    pub refused: Option<String>,
    /// Directories whose index was rewritten, with the number of keys the rebuild produced.
    pub rebuilt: Vec<(u64, u64)>,
    pub findings_before: usize,
    /// Index findings that survived the repair (should be empty; a non-empty list is a bug).
    pub findings_after: Vec<String>,
}

/// Rebuild every directory index that deep verify names as corrupt (F-215).
///
/// Scope is the index, nothing else. If a finding outside the index class exists we refuse: a
/// corrupt record would be copied into the new index, and rebuilding an index from bad records is
/// how a "repair" tool makes a volume worse. Each directory is committed on its own, so a failure
/// on the fifth leaves the first four fixed.
pub fn repair_indexes(vol: &Volume) -> Result<IndexReport> {
    let findings = verify::verify_deep(vol);
    let mut report = IndexReport {
        refused: None,
        rebuilt: Vec::new(),
        findings_before: findings.len(),
        findings_after: Vec::new(),
    };

    // An orphaned record is an index *completeness* defect — the directory does not list a record
    // that claims it — so it is in scope. Anything else means the records disagree, and refuse.
    let in_scope = |f: &verify::Finding| {
        f.class == Class::Index || (f.class == Class::Record && f.code == verify::RECORD_ORPHANED)
    };
    if let Some(blocking) = findings.iter().find(|f| !in_scope(f)) {
        report.refused = Some(format!(
            "refusing to rebuild indexes: {} finding in {} layer ({:#06x} {})",
            "a",
            blocking.class.as_str(),
            blocking.code,
            blocking.detail
        ));
        return Ok(report);
    }

    // Which directories the findings point at: the detail names them, but the set is cheaper to
    // recompute — every in-use directory is checked, and only the ones with findings are rebuilt.
    let info = vol.info()?;
    let mut dirty: Vec<u64> = Vec::new();
    for n in 0..info.record_capacity {
        let Ok(rec) = vol.record(n) else { continue };
        if !rec.in_use() || !rec.is_dir() {
            continue;
        }
        if findings
            .iter()
            .any(|f| f.class == Class::Index && mentions(f, n))
            || findings
                .iter()
                .filter(|f| f.code == verify::RECORD_ORPHANED)
                .filter_map(orphan_record)
                .any(|orphan| parent_of(vol, orphan).is_some_and(|p| p == n))
        {
            dirty.push(n);
        }
    }

    for dir in dirty {
        let keys = vol.rebuild_index(dir)?;
        report.rebuilt.push((dir, keys));
    }

    for f in verify::verify_deep(vol) {
        if f.class == Class::Index {
            report
                .findings_after
                .push(format!("{:#06x} {}", f.code, f.detail));
        }
    }
    Ok(report)
}

/// The record number an orphan finding is about.
fn orphan_record(f: &verify::Finding) -> Option<u64> {
    f.detail
        .strip_prefix("record ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
}

/// The directory a record's first name claims to live in.
fn parent_of(vol: &Volume, record: u64) -> Option<u64> {
    let rec = vol.record(record).ok()?;
    let name = rec.file_name().ok().flatten()?;
    Some(name.parent & 0x0000_FFFF_FFFF_FFFF)
}

/// Findings carry the directory number in their detail; match it without re-parsing the text.
fn mentions(f: &verify::Finding, dir: u64) -> bool {
    f.detail
        .strip_prefix("directory ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| n == dir)
}

/// What a journal reset did, or why it declined.
#[derive(Debug, Clone, Default)]
pub struct LogReset {
    pub refused: Option<String>,
    /// Bytes of the log stream rewritten.
    pub bytes: u64,
    /// The byte the old log was full of, when there was one to replace.
    pub was_filled_with: Option<u8>,
    pub findings_before: usize,
    /// Findings that survived the reset (should be empty; non-empty is a bug).
    pub findings_after: Vec<String>,
}

/// Put a clean `$LogFile` on a volume whose log an outside program destroyed (F-636).
///
/// macOS does this deliberately: attaching a disk image, or letting Apple's own NTFS driver touch a
/// disk, fills the `$LogFile` extent with `0xFF` so Windows is forced to replay and repair. Measured
/// on a Ferrite volume that was clean as a file: `diskutil image attach` wrote exactly 262144 bytes
/// of `0xFF` over the log's clusters, first bytes `RSTR` → `0xFF`. The volume then refuses
/// read-write here too, correctly — `0xFF` is not a log — and the only way back was a Windows
/// machine.
///
/// The reset is narrow enough to be safe, and refuses everything else:
///
/// * the volume must verify clean deeply *without* the log (nothing to replay, nothing to lose);
/// * the log's bytes must be **one repeated byte** — every byte equal. A destroyed log and a zeroed
///   log both mean "no log at all"; anything with structure is somebody's records and is refused;
/// * what replaces it is exactly what `mkfs` writes: two `RSTR` pages, one `NTFS` client, LSNs zero.
///
/// The volume is left clean, in one transaction, and the result is verified again.
pub fn reset_logfile(vol: &Volume) -> Result<LogReset> {
    let findings = verify::verify_deep(vol);
    let mut report = LogReset {
        findings_before: findings.len(),
        ..LogReset::default()
    };

    // The one finding that is ours to fix: the log itself. Anything else means the volume needs
    // more than a new journal, and replacing the log would hide the reason it was unreadable.
    if let Some(blocking) = findings.iter().find(|f| f.code != verify::JOURNAL_BUSY) {
        report.refused = Some(format!(
            "refusing to reset the journal: the volume has a finding in {} layer ({:#06x} {}), \
             and a journal is only replaceable on a volume that does not need one",
            blocking.class.as_str(),
            blocking.code,
            blocking.detail
        ));
        return Ok(report);
    }

    let rec = vol.record(2)?;
    let Some(attr) = rec.attr(crate::attr::ATTR_DATA)? else {
        report.refused = Some("refusing to reset the journal: $LogFile has no $DATA".to_string());
        return Ok(report);
    };
    let Value::NonResident(nr) = &attr.value else {
        report.refused = Some(
            "refusing to reset the journal: $LogFile is resident, which is not a journal"
                .to_string(),
        );
        return Ok(report);
    };
    let size = nr.data_size;
    let runs = nr.runs.clone();
    if size < 2 * crate::journal::PAGE as u64 {
        report.refused = Some(format!(
            "refusing to reset the journal: it is {size} bytes, smaller than two restart pages"
        ));
        return Ok(report);
    }

    // Read the whole stream and require a single repeated byte. A partially destroyed log keeps
    // somebody's records and is not ours to throw away.
    let extent = vol.attr_bytes(&attr)?;
    let first = extent[0];
    if let Some(at) = extent.iter().position(|b| *b != first) {
        report.refused = Some(format!(
            "refusing to reset the journal: byte {:#x} of it is {:#04x}, not the {:#04x} the rest is \
             — that is a log with content, not a destroyed one",
            at, extent[at], first
        ));
        return Ok(report);
    }
    if crate::journal::state(&extent) == crate::journal::State::Empty {
        report.refused =
            Some("refusing to reset the journal: it already is a clean log".to_string());
        return Ok(report);
    }

    let fresh = crate::journal::build(size, vol.sector_size());
    let cs = vol.cluster_size() as u64;
    let mut victim: Vec<u8> = Vec::with_capacity(extent.len());
    victim.extend_from_slice(&fresh);
    victim.resize(extent.len().max(fresh.len()), 0);

    let mut txn = vol.txn()?;
    // Cluster at a time, so the mapping is the same one the reader proved.
    for run in &runs {
        let Some(lcn) = run.lcn else { continue };
        for i in 0..run.length {
            let start = ((run.vcn + i) * cs) as usize;
            if start >= victim.len() {
                break;
            }
            let end = (start + cs as usize).min(victim.len());
            let mut cluster = vec![0u8; cs as usize];
            cluster[..end - start].copy_from_slice(&victim[start..end]);
            txn.write((lcn + i) * cs, &cluster)?;
        }
    }
    txn.commit()?;
    // A log we replaced is a volume we now believe: the mark Windows would have cleared.
    vol.set_dirty(false)?;

    report.bytes = size;
    report.was_filled_with = Some(first);
    for f in verify::verify_deep(vol) {
        report
            .findings_after
            .push(format!("{:#06x} {}", f.code, f.detail));
    }
    Ok(report)
}
