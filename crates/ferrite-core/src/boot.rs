//! NTFS boot sector (BPB) — the geometry every other offset depends on.

use crate::error::{Error, Result};

pub const BOOT_SECTOR_SIZE: usize = 512;
const NTFS_OEM: &[u8; 8] = b"NTFS    ";

#[derive(Debug, Clone)]
pub struct BootSector {
    pub bytes_per_sector: u16,
    pub sectors_per_cluster: u8,
    pub total_sectors: u64,
    pub mft_lcn: u64,
    pub mftmirr_lcn: u64,
    pub clusters_per_mft_record: i8,
    pub clusters_per_index_buffer: i8,
    pub serial: u64,
    pub checksum: u32,
}

impl BootSector {
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < BOOT_SECTOR_SIZE {
            return Err(Error::Corrupt("boot sector truncated"));
        }
        if &buf[3..11] != NTFS_OEM {
            return Err(Error::Corrupt("missing NTFS OEM id"));
        }
        if buf[510] != 0x55 || buf[511] != 0xAA {
            return Err(Error::Corrupt("missing boot signature 0xAA55"));
        }

        let bytes_per_sector = u16::from_le_bytes([buf[0x0B], buf[0x0C]]);
        let sectors_per_cluster = buf[0x0D];
        let total_sectors = u64::from_le_bytes(
            buf[0x28..0x30]
                .try_into()
                .map_err(|_| Error::Corrupt("bpb"))?,
        );
        let mft_lcn = u64::from_le_bytes(
            buf[0x30..0x38]
                .try_into()
                .map_err(|_| Error::Corrupt("bpb"))?,
        );
        let mftmirr_lcn = u64::from_le_bytes(
            buf[0x38..0x40]
                .try_into()
                .map_err(|_| Error::Corrupt("bpb"))?,
        );
        let clusters_per_mft_record = buf[0x40] as i8;
        let clusters_per_index_buffer = buf[0x44] as i8;
        let serial = u64::from_le_bytes(
            buf[0x48..0x50]
                .try_into()
                .map_err(|_| Error::Corrupt("bpb"))?,
        );
        let checksum = u32::from_le_bytes(
            buf[0x50..0x54]
                .try_into()
                .map_err(|_| Error::Corrupt("bpb"))?,
        );

        // Geometry validation: reject anything a real NTFS volume cannot be (T-309 groundwork).
        if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) {
            return Err(Error::Corrupt("illegal bytes-per-sector"));
        }
        if sectors_per_cluster == 0 || !sectors_per_cluster.is_power_of_two() {
            return Err(Error::Corrupt("illegal sectors-per-cluster"));
        }
        let cluster_size = bytes_per_sector as u32 * sectors_per_cluster as u32;
        if !(512..=2 * 1024 * 1024).contains(&cluster_size) {
            return Err(Error::Corrupt("cluster size out of range"));
        }
        if total_sectors == 0 {
            return Err(Error::Corrupt("zero total sectors"));
        }
        if mft_lcn == 0 {
            // $MFT at cluster 0 would collide with the boot sector; NTFS never does this.
            return Err(Error::Corrupt("$MFT at cluster 0"));
        }

        Ok(Self {
            bytes_per_sector,
            sectors_per_cluster,
            total_sectors,
            mft_lcn,
            mftmirr_lcn,
            clusters_per_mft_record,
            clusters_per_index_buffer,
            serial,
            checksum,
        })
    }

    pub fn cluster_size(&self) -> u32 {
        self.bytes_per_sector as u32 * self.sectors_per_cluster as u32
    }

    pub fn cluster_count(&self) -> u64 {
        self.total_sectors / self.sectors_per_cluster as u64
    }

    pub fn size_bytes(&self) -> u64 {
        self.total_sectors * self.bytes_per_sector as u64
    }

    /// Negative `clusters_per_*` means "size = 2^-n bytes", the usual case.
    fn decode_size(clusters: i8, cluster_size: u32, what: &'static str) -> Result<u32> {
        if clusters == 0 {
            return Err(Error::Corrupt(what));
        }
        let size = if clusters > 0 {
            clusters as u32 * cluster_size
        } else {
            1u32 << (-(clusters as i32))
        };
        if !(128..=2 * 1024 * 1024).contains(&size) || !size.is_power_of_two() {
            return Err(Error::Corrupt(what));
        }
        Ok(size)
    }

    pub fn mft_record_size(&self) -> Result<u32> {
        Self::decode_size(
            self.clusters_per_mft_record,
            self.cluster_size(),
            "illegal $MFT record size",
        )
    }

    pub fn index_block_size(&self) -> Result<u32> {
        Self::decode_size(
            self.clusters_per_index_buffer,
            self.cluster_size(),
            "illegal index block size",
        )
    }

    /// Build a boot sector for a freshly formatted image (used by `mkfs`).
    pub fn build(
        bytes_per_sector: u16,
        sectors_per_cluster: u8,
        total_sectors: u64,
        mft_lcn: u64,
        mftmirr_lcn: u64,
        serial: u64,
        record_log2: i8,
    ) -> [u8; BOOT_SECTOR_SIZE] {
        let mut b = [0u8; BOOT_SECTOR_SIZE];
        b[0] = 0xEB;
        b[1] = 0x52;
        b[2] = 0x90;
        b[3..11].copy_from_slice(NTFS_OEM);
        b[0x0B..0x0D].copy_from_slice(&bytes_per_sector.to_le_bytes());
        b[0x0D] = sectors_per_cluster;
        b[0x0E..0x10].copy_from_slice(&0u16.to_le_bytes()); // reserved sectors
        // 0x10..0x15 is five bytes the format reserves as zero, and the media descriptor lives at
        // 0x15 — not at 0x10, where this used to write it (F-611). A real volume's BPB reads
        // `…00 00 00 00 00 f8 00 00 …` there; ours read `…f8 00 00 …`, so every field after it was
        // one byte off by inspection.
        b[0x10..0x15].copy_from_slice(&[0u8; 5]);
        b[0x15] = 0xF8; // media descriptor: fixed disk
        // 0x16..0x24: sectors/track, heads, hidden sectors — zero, as NTFS leaves them.
        b[0x24..0x28].copy_from_slice(&0x0080_0080u32.to_le_bytes()); // drive number + ext boot signature
        b[0x28..0x30].copy_from_slice(&total_sectors.to_le_bytes());
        b[0x30..0x38].copy_from_slice(&mft_lcn.to_le_bytes());
        b[0x38..0x40].copy_from_slice(&mftmirr_lcn.to_le_bytes());
        b[0x40] = record_log2 as u8; // negative: record size is 2^-n bytes
        b[0x44] = 1; // one-cluster index buffers
        b[0x48..0x50].copy_from_slice(&serial.to_le_bytes());
        b[510] = 0x55;
        b[511] = 0xAA;
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_geometry_it_built() {
        let raw = BootSector::build(512, 8, 32768, 1, 33, 0xDEAD_BEEF, -10);
        let b = BootSector::parse(&raw).expect("parse");
        assert_eq!(b.cluster_size(), 4096);
        assert_eq!(b.cluster_count(), 4096);
        assert_eq!(b.mft_record_size().expect("rec"), 1024);
        assert_eq!(b.index_block_size().expect("idx"), 4096);
        assert_eq!(b.serial, 0xDEAD_BEEF);
    }

    #[test]
    fn rejects_missing_signature() {
        let mut raw = BootSector::build(512, 8, 32768, 1, 33, 1, -10);
        raw[510] = 0;
        assert!(matches!(BootSector::parse(&raw), Err(Error::Corrupt(_))));
    }

    /// The BPB's reserved bytes and media descriptor sit where the format says they do (F-611).
    #[test]
    fn t_611_the_media_descriptor_is_where_the_format_says() {
        let raw = BootSector::build(512, 8, 32768, 1, 33, 0xDEAD_BEEF, -10);
        assert_eq!(
            &raw[0x10..0x16],
            &[0, 0, 0, 0, 0, 0xF8],
            "five reserved zeros, then 0xF8"
        );
        assert_eq!(&raw[0x24..0x28], &[0x80, 0x00, 0x80, 0x00]);
        assert_eq!(&raw[0x28..0x30], &32768u64.to_le_bytes()[..]);
    }

    #[test]
    fn rejects_zero_sectors_per_cluster() {
        let mut raw = BootSector::build(512, 8, 32768, 1, 33, 1, -10);
        raw[0x0D] = 0;
        assert!(matches!(BootSector::parse(&raw), Err(Error::Corrupt(_))));
    }
}
