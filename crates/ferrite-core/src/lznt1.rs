//! LZNT1 decompression (F-303) and the compression-unit walk.
//!
//! A compressed stream is a sequence of compression units, one per `2^compression_unit` clusters.
//! Sparse clusters inside a unit are simply zeros on disk, so mapping the unit through its run
//! list already gives us "compressed data followed by nothing", which is exactly what the
//! decompressor expects: it stops at the first empty chunk header.

use crate::blockdev::{BlockDevice, read_runs};
use crate::error::{Error, Result};
use crate::runlist::{DataRun, total_clusters};

pub const CHUNK_SIZE: usize = 4096;
const CHUNK_COMPRESSED: u16 = 0x8000;
const CHUNK_SIGNATURE: u16 = 0x3000;

/// Decompress one compression unit (up to 64 KiB) from `src`.
pub fn decompress_unit(src: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(CHUNK_SIZE * 16);
    let mut pos = 0usize;

    while pos + 2 <= src.len() {
        let header = u16::from_le_bytes([src[pos], src[pos + 1]]);
        if header == 0 {
            break;
        }
        if header & CHUNK_SIGNATURE != CHUNK_SIGNATURE {
            return Err(Error::Corrupt("LZNT1 chunk signature"));
        }
        let size = (header & 0x0FFF) as usize + 1;
        let body_start = pos + 2;
        let body_end = body_start
            .checked_add(size)
            .ok_or(Error::Corrupt("LZNT1 chunk overflow"))?;
        if body_end > src.len() {
            return Err(Error::Corrupt("LZNT1 chunk past end of unit"));
        }
        let body = &src[body_start..body_end];

        if header & CHUNK_COMPRESSED == 0 {
            out.extend_from_slice(body);
        } else {
            decompress_chunk(body, &mut out)?;
        }
        pos = body_end;
    }

    Ok(out)
}

fn decompress_chunk(body: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let chunk_start = out.len();
    let mut pos = 0usize;

    while pos < body.len() && out.len() - chunk_start < CHUNK_SIZE {
        let flags = body[pos];
        pos += 1;
        for bit in 0..8 {
            if pos >= body.len() || out.len() - chunk_start >= CHUNK_SIZE {
                break;
            }
            if flags & (1 << bit) == 0 {
                out.push(body[pos]);
                pos += 1;
            } else {
                if pos + 2 > body.len() {
                    return Err(Error::Corrupt("LZNT1 token truncated"));
                }
                let token = u16::from_le_bytes([body[pos], body[pos + 1]]);
                pos += 2;
                let distance = ((token >> 12) & 0x0F) as usize + 1;
                let length = (token & 0x0FFF) as usize + 3;
                let from = out
                    .len()
                    .checked_sub(distance)
                    .ok_or(Error::Corrupt("LZNT1 back-reference before start"))?;
                for i in 0..length {
                    let byte = out[from + i];
                    out.push(byte);
                }
            }
        }
    }
    Ok(())
}

/// Decompress a whole compressed `$DATA` stream into memory.
///
/// Part 1 trade-off: files are read whole. Streaming per unit lands with the FSKit read path.
pub fn decompress_stream(
    dev: &dyn BlockDevice,
    runs: &[DataRun],
    cluster_size: u32,
    compression_unit_log2: u16,
    data_size: u64,
) -> Result<Vec<u8>> {
    let cs = cluster_size as u64;
    let clusters = total_clusters(runs);
    let mut raw = vec![0u8; (clusters * cs) as usize];
    read_runs(dev, runs, cluster_size, 0, &mut raw)?;

    let unit_clusters = 1u64 << compression_unit_log2.clamp(1, 16);
    let unit_bytes = (unit_clusters * cs) as usize;
    let mut out = Vec::with_capacity(data_size as usize);

    let mut off = 0usize;
    while off < raw.len() && (out.len() as u64) < data_size {
        let end = (off + unit_bytes).min(raw.len());
        let decoded = decompress_unit(&raw[off..end])?;
        out.extend_from_slice(&decoded);
        off = end;
    }

    out.truncate(data_size as usize);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chunk with four literals and one back-reference: "ABCD" + copy(distance 4, length 6).
    fn chunk_with_match() -> Vec<u8> {
        let mut body = vec![0x10u8]; // only token #4 is compressed
        body.extend_from_slice(b"ABCD");
        body.extend_from_slice(&0x3003u16.to_le_bytes()); // distance 4, length 6
        let header = 0xB000u16 | (body.len() as u16 - 1);
        let mut chunk = header.to_le_bytes().to_vec();
        chunk.extend_from_slice(&body);
        chunk
    }

    #[test]
    fn t_303_decompresses_back_references() {
        let out = decompress_unit(&chunk_with_match()).expect("decompress");
        assert_eq!(out, b"ABCDABCDAB");
    }

    #[test]
    fn t_303_uncompressed_chunk_is_copied() {
        let body = b"hello";
        let header = 0x3000u16 | (body.len() as u16 - 1);
        let mut chunk = header.to_le_bytes().to_vec();
        chunk.extend_from_slice(body);
        chunk.extend_from_slice(&[0, 0]); // terminator
        assert_eq!(decompress_unit(&chunk).expect("decompress"), b"hello");
    }

    #[test]
    fn rejects_back_reference_before_start() {
        let mut body = vec![0x01u8]; // token #0 is compressed
        body.extend_from_slice(&0x0000u16.to_le_bytes()); // distance 1, length 3
        let header = 0xB000u16 | (body.len() as u16 - 1);
        let mut chunk = header.to_le_bytes().to_vec();
        chunk.extend_from_slice(&body);
        assert!(matches!(decompress_unit(&chunk), Err(Error::Corrupt(_))));
    }

    #[test]
    fn rejects_bad_chunk_signature() {
        let chunk = vec![0x12, 0x00, 0x41];
        assert!(matches!(decompress_unit(&chunk), Err(Error::Corrupt(_))));
    }
}
