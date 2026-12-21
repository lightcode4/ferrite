//! Two narrow repairs: the bitmap against record ownership (F-406), and a directory index
//! against the records that name it (F-215).
//!
//! Scope is narrow on purpose: we reconcile `$Bitmap` against what the records actually own, and
//! nothing else. We refuse outright when the records themselves disagree — repairing an MFT we do
//! not understand is how "repair" tools lose data. Every change is reported by name.

use crate::attr::Value;
use crate::error::{Error, Result};
use crate::runlist;
use crate::verify::{self, Class};
use crate::volume::Volume;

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
    let findings = verify::verify_deep(vol);
    let mut report = RepairReport {
        refused: None,
        changes: Vec::new(),
        findings_before: findings.len(),
    };

    // Only bitmap-class findings are ours to fix. Anything structural means "do not touch".
    if let Some(blocking) = findings.iter().find(|f| f.class != Class::Bitmap) {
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
