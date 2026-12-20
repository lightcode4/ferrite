//! Bitmap repair, deliberately the only repair we offer (F-406).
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
