//! Data runs: the mapping from VCN (virtual cluster number) to LCN (logical cluster number).
//!
//! Encoding: a header byte whose low nibble is the byte count of the unsigned length field and
//! whose high nibble is the byte count of the *signed* LCN delta; then the fields. A zero length
//! field count terminates the list. A missing LCN delta means a sparse run (reads as zeros).

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataRun {
    pub vcn: u64,
    pub lcn: Option<u64>,
    pub length: u64,
}

impl DataRun {
    pub fn end_vcn(&self) -> u64 {
        self.vcn + self.length
    }
}

fn read_uint_le(bytes: &[u8]) -> u64 {
    let mut v = 0u64;
    for (i, b) in bytes.iter().enumerate() {
        v |= (*b as u64) << (8 * i);
    }
    v
}

fn read_int_le(bytes: &[u8]) -> i64 {
    let v = read_uint_le(bytes);
    let bits = bytes.len() * 8;
    if bits == 64 {
        return v as i64;
    }
    let sign = 1u64 << (bits - 1);
    if v & sign != 0 {
        (v | (!0u64 << bits)) as i64
    } else {
        v as i64
    }
}

pub fn parse(buf: &[u8]) -> Result<Vec<DataRun>> {
    let mut runs = Vec::new();
    let mut pos = 0usize;
    let mut vcn = 0i64;
    let mut lcn = 0i64;

    loop {
        let header = *buf
            .get(pos)
            .ok_or(Error::Corrupt("runlist not terminated"))?;
        pos += 1;
        if header == 0 {
            break;
        }
        let len_bytes = (header & 0x0F) as usize;
        let off_bytes = (header >> 4) as usize;
        if len_bytes == 0 || len_bytes > 8 || off_bytes > 8 {
            return Err(Error::Corrupt("bad data run header"));
        }
        if pos + len_bytes + off_bytes > buf.len() {
            return Err(Error::Corrupt("truncated data run"));
        }
        let length = read_uint_le(&buf[pos..pos + len_bytes]);
        pos += len_bytes;
        if length == 0 {
            return Err(Error::Corrupt("zero-length data run"));
        }
        let run_lcn = if off_bytes == 0 {
            None
        } else {
            lcn = lcn
                .checked_add(read_int_le(&buf[pos..pos + off_bytes]))
                .ok_or(Error::Corrupt("lcn overflow"))?;
            pos += off_bytes;
            if lcn < 0 {
                return Err(Error::Corrupt("negative lcn"));
            }
            Some(lcn as u64)
        };
        runs.push(DataRun {
            vcn: vcn as u64,
            lcn: run_lcn,
            length,
        });
        vcn = vcn
            .checked_add(length as i64)
            .ok_or(Error::Corrupt("vcn overflow"))?;
    }

    Ok(runs)
}

/// Locate the run covering `vcn`. Returns `None` if the VCN is not mapped at all.
pub fn run_for_vcn(runs: &[DataRun], vcn: u64) -> Option<&DataRun> {
    runs.iter().find(|r| vcn >= r.vcn && vcn < r.end_vcn())
}

pub fn total_clusters(runs: &[DataRun]) -> u64 {
    runs.last().map(|r| r.end_vcn()).unwrap_or(0)
}

/// Device byte offset for a stream byte offset. `None` when the run is sparse or unmapped,
/// which the write path treats as "cannot be a metadata target".
pub fn map_offset(runs: &[DataRun], cluster_size: u32, offset: u64) -> Option<u64> {
    let cs = cluster_size as u64;
    if cs == 0 {
        return None;
    }
    let vcn = offset / cs;
    let run = run_for_vcn(runs, vcn)?;
    let lcn = run.lcn?;
    Some((lcn + (vcn - run.vcn)) * cs + offset % cs)
}

/// Encode runs. `segments` is `(lcn or None for sparse, length in clusters)`.
pub fn encode(segments: &[(Option<u64>, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev_lcn = 0i64;
    for (lcn, length) in segments {
        if *length == 0 {
            continue;
        }
        let len_bytes = min_signed_bytes(*length as i64, false);
        let delta = match lcn {
            Some(l) => (*l as i64) - prev_lcn,
            None => 0,
        };
        let off_bytes = match lcn {
            Some(_) => min_signed_bytes(delta, true),
            None => 0,
        };
        out.push(((off_bytes as u8) << 4) | len_bytes as u8);
        out.extend_from_slice(&(*length).to_le_bytes()[..len_bytes]);
        if let Some(l) = lcn {
            out.extend_from_slice(&delta.to_le_bytes()[..off_bytes]);
            prev_lcn = *l as i64;
        }
    }
    out.push(0);
    out
}

fn min_signed_bytes(value: i64, signed: bool) -> usize {
    let mut n = 1;
    while n < 8 {
        let bits = n * 8;
        let fits_pos = if bits >= 64 {
            true
        } else {
            value < (1i64 << (bits - 1))
        };
        let fits_neg = !signed || bits >= 64 || value >= -(1i64 << (bits - 1));
        if fits_pos && fits_neg {
            break;
        }
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_runs_with_sparse_hole() {
        let segments = vec![(Some(4u64), 2u64), (None, 3), (Some(20), 5)];
        let encoded = encode(&segments);
        let runs = parse(&encoded).expect("parse");
        assert_eq!(runs.len(), 3);
        assert_eq!(
            runs[0],
            DataRun {
                vcn: 0,
                lcn: Some(4),
                length: 2
            }
        );
        assert_eq!(
            runs[1],
            DataRun {
                vcn: 2,
                lcn: None,
                length: 3
            }
        );
        assert_eq!(
            runs[2],
            DataRun {
                vcn: 5,
                lcn: Some(20),
                length: 5
            }
        );
        assert_eq!(total_clusters(&runs), 10);
    }

    #[test]
    fn parses_negative_lcn_delta() {
        // Run 1: length 1 at LCN 0x200. Run 2: length 1 at delta -0x100, i.e. LCN 0x100.
        let encoded = vec![0x21, 0x01, 0x00, 0x02, 0x21, 0x01, 0x00, 0xFF, 0x00];
        let runs = parse(&encoded).expect("parse");
        assert_eq!(runs[0].lcn, Some(0x200));
        assert_eq!(runs[1].lcn, Some(0x100));
    }

    #[test]
    fn rejects_unterminated_runlist() {
        let encoded = vec![0x11, 0x01, 0x04];
        assert!(matches!(parse(&encoded), Err(Error::Corrupt(_))));
    }
}
