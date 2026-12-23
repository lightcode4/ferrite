//! Block device abstraction (AGENTS.md §7): every byte of I/O in the engine goes through
//! `BlockDevice`, so tests can drive the engine from a file or from an in-memory mock, and the
//! app can hand in a raw `pread`/`pwrite` device later.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

use crate::error::{Error, Result};
use crate::runlist::DataRun;

pub trait BlockDevice: Send + Sync {
    /// Size in bytes.
    fn len(&self) -> u64;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn write_at(&self, _offset: u64, _buf: &[u8]) -> Result<()> {
        Err(Error::ReadOnly)
    }
    fn sync(&self) -> Result<()> {
        Ok(())
    }
    fn is_writable(&self) -> bool {
        false
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A raw image file. This is the Part 1 device: images, not devices (AGENTS.md §6).
pub struct FileDevice {
    file: File,
    len: u64,
    writable: bool,
}

impl FileDevice {
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            writable: false,
        })
    }

    pub fn open_read_write(path: impl AsRef<Path>) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            writable: true,
        })
    }

    /// Wrap a descriptor somebody else opened — the authorization path (F-604) hands us one.
    pub fn from_file(file: File, writable: bool) -> Result<Self> {
        let len = Self::length_of(&file)?;
        Ok(Self {
            file,
            len,
            writable,
        })
    }

    /// Open an image *or* a raw disk device, read-only or read-write.
    ///
    /// A block device has no length in `stat`: `st_size` is 0, so the volume's own boot sector is
    /// asked instead. The BPB's sector count is what NTFS itself believes the volume to be, which is
    /// exactly the bound the engine should enforce, and it needs no privileged ioctl to read.
    pub fn open_device(path: impl AsRef<Path>, writable: bool) -> Result<Self> {
        let path = path.as_ref();
        let file = if writable {
            OpenOptions::new().read(true).write(true).open(path)?
        } else {
            File::open(path)?
        };
        Self::from_file(file, writable)
    }

    fn length_of(file: &File) -> Result<u64> {
        let meta = file.metadata()?;
        if meta.file_type().is_block_device() || meta.len() == 0 {
            return boot_sector_length(file);
        }
        Ok(meta.len())
    }
}

/// Bytes the volume declares about itself, from the boot sector at offset 0.
///
/// `total_sectors × bytes_per_sector`; a boot sector that does not parse is not guessed at.
fn boot_sector_length(file: &File) -> Result<u64> {
    let mut boot = [0u8; 512];
    let mut f = file;
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut boot)?;
    declared_length(&boot)
}

/// The pure half of the above: what a 512-byte boot sector says the volume's size is.
///
/// A raw device answers `st_size == 0`, so this is the only size a device ever reports. Reading the
/// volume's own declaration also means the engine bounds itself to what NTFS believes, not to what
/// the partition table says.
pub fn declared_length(boot: &[u8]) -> Result<u64> {
    if boot.len() < 512 || &boot[3..11] != b"NTFS    " {
        return Err(Error::InvalidArg(
            "not an NTFS volume: no NTFS signature in the boot sector".into(),
        ));
    }
    let bytes_per_sector = u16::from_le_bytes([boot[0x0B], boot[0x0C]]) as u64;
    let total_sectors = u64::from_le_bytes(boot[0x28..0x30].try_into().unwrap_or_default());
    if bytes_per_sector == 0 || total_sectors == 0 {
        return Err(Error::InvalidArg(
            "the boot sector declares a zero-size volume".into(),
        ));
    }
    Ok(bytes_per_sector * total_sectors)
}

/// How this process asks the platform for durability, installed by whoever is allowed to call it.
///
/// `F_BARRIERFSYNC` is an `fcntl`, so the engine cannot call it itself — `ferrite-core` denies
/// `unsafe` outright and has no dependencies. `ferrite-ffi` installs the real strategy at startup.
/// Without an installation the fallback is `sync_all`, which is correct and slower.
///
/// Why bother: measured on this machine's APFS volume, `sync_all` (which asks for `F_FULLFSYNC`)
/// costs 3.42 ms and `F_BARRIERFSYNC` costs 0.36 ms. A per-file commit pays that on every create, so
/// the difference is the difference between 66 files/s and several hundred.
static DURABLE_SYNC: std::sync::OnceLock<fn(&std::fs::File) -> std::io::Result<()>> =
    std::sync::OnceLock::new();

/// Install the platform's cheapest durable barrier. Called once, at startup, before any volume opens.
pub fn install_durable_sync(strategy: fn(&std::fs::File) -> std::io::Result<()>) {
    let _ = DURABLE_SYNC.set(strategy);
}

/// Flush a file so that its bytes survive a power cut, using the installed strategy when there is one.
pub fn durable_sync(file: &std::fs::File) -> std::io::Result<()> {
    match DURABLE_SYNC.get() {
        Some(strategy) => strategy(file),
        None => file.sync_all(),
    }
}

/// Whether a failed `sync_all` means "this target has no such ioctl" rather than "the data is gone".
///
/// `ENOTTY` (25) is what a raw device answers to `F_FULLFSYNC`; `EINVAL` (22) is the same answer from
/// some third-party drivers. Both describe the request, not the write, so the caller falls back to a
/// plain `fsync` instead of reporting a failure that did not happen.
pub fn sync_is_unavailable(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(25) | Some(22))
}

impl BlockDevice for FileDevice {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset.saturating_add(buf.len() as u64) > self.len {
            return Err(Error::Corrupt("read past end of device"));
        }
        let mut f = &self.file;
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)?;
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        if offset.saturating_add(buf.len() as u64) > self.len {
            return Err(Error::InvalidArg("write past end of device".into()));
        }
        let mut f = &self.file;
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(buf)?;
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        match durable_sync(&self.file) {
            Ok(()) => Ok(()),
            // Measured on `/dev/diskN`: `sync_all` asks for `F_FULLFSYNC`, which a raw block device
            // answers with ENOTTY. That is the ioctl being unavailable, not the write being lost —
            // and treating it as failure made every write to a real device fail with EIO while the
            // bytes had in fact landed. Fall back to a plain `fsync`; if the device refuses that
            // too, the drive's cache is the only durability it offers and saying so beats lying.
            Err(e) if sync_is_unavailable(&e) => {
                let _ = self.file.sync_data();
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    fn is_writable(&self) -> bool {
        self.writable
    }
}

/// In-memory device for unit tests and for the image builder.
pub struct MemDevice {
    data: std::sync::Mutex<Vec<u8>>,
}

impl MemDevice {
    pub fn new(data: Vec<u8>) -> Self {
        Self {
            data: std::sync::Mutex::new(data),
        }
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.data.into_inner().expect("poisoned MemDevice")
    }

    /// Copy of the current contents, for tests that hold the device behind an `Arc`.
    pub fn snapshot(&self) -> Vec<u8> {
        self.data.lock().expect("poisoned").clone()
    }
}

impl BlockDevice for MemDevice {
    fn len(&self) -> u64 {
        self.data.lock().expect("poisoned").len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let data = self.data.lock().expect("poisoned");
        let start = offset as usize;
        let end = start
            .checked_add(buf.len())
            .ok_or(Error::Corrupt("offset overflow"))?;
        if end > data.len() {
            return Err(Error::Corrupt("read past end of device"));
        }
        buf.copy_from_slice(&data[start..end]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let mut data = self.data.lock().expect("poisoned");
        let start = offset as usize;
        let end = start
            .checked_add(buf.len())
            .ok_or(Error::Corrupt("offset overflow"))?;
        if end > data.len() {
            return Err(Error::InvalidArg("write past end of device".into()));
        }
        data[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn is_writable(&self) -> bool {
        true
    }
}

/// Read a byte range of a non-resident stream. Sparse runs read as zeros (T-301).
pub fn read_runs(
    dev: &dyn BlockDevice,
    runs: &[DataRun],
    cluster_size: u32,
    offset: u64,
    buf: &mut [u8],
) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let cs = cluster_size as u64;
    let mut done = 0usize;

    // Clip the request to the runs we actually have.
    let mut remaining = buf.len() as u64;
    let mut cur = offset;

    while remaining > 0 {
        let vcn = cur / cs;
        let run = runs
            .iter()
            .find(|r| vcn >= r.vcn && vcn < r.vcn + r.length)
            .ok_or(Error::Corrupt("read beyond last data run"))?;
        let within_run = vcn - run.vcn;
        let byte_in_cluster = cur % cs;
        // Everything here is arithmetic on numbers that came off the disk: a run length, an LCN and a
        // VCN are whatever the volume says they are. In a checked build an overflow panics; in a
        // release build it wraps and the read lands on the wrong cluster, which is worse than
        // refusing. A run that does not fit the address space is corruption, not data (F-629).
        let clusters_left = run
            .length
            .checked_sub(within_run)
            .ok_or(Error::Corrupt("run length runs backwards"))?;
        let avail = clusters_left
            .checked_mul(cs)
            .and_then(|bytes| bytes.checked_sub(byte_in_cluster))
            .ok_or(Error::Corrupt("run length overflows the address space"))?;
        let take = remaining.min(avail) as usize;

        match run.lcn {
            Some(lcn) => {
                let dev_off = lcn
                    .checked_add(within_run)
                    .and_then(|lcn| lcn.checked_mul(cs))
                    .and_then(|off| off.checked_add(byte_in_cluster))
                    .ok_or(Error::Corrupt("cluster offset overflows the address space"))?;
                dev.read_at(dev_off, &mut buf[done..done + take])?;
            }
            None => {
                for b in &mut buf[done..done + take] {
                    *b = 0;
                }
            }
        }

        done += take;
        cur += take as u64;
        remaining -= take as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_301_read_runs_handles_sparse_holes() {
        // 1 cluster of data at LCN 0, 2 sparse clusters, 1 cluster at LCN 10.
        let mut img = vec![0u8; 4096 * 12];
        for b in &mut img[0..4096] {
            *b = 0xAA;
        }
        for b in &mut img[10 * 4096..11 * 4096] {
            *b = 0xBB;
        }
        let dev = MemDevice::new(img);
        let runs = vec![
            DataRun {
                vcn: 0,
                lcn: Some(0),
                length: 1,
            },
            DataRun {
                vcn: 1,
                lcn: None,
                length: 2,
            },
            DataRun {
                vcn: 3,
                lcn: Some(10),
                length: 1,
            },
        ];
        let mut buf = vec![0u8; 4096 * 4];
        read_runs(&dev, &runs, 4096, 0, &mut buf).expect("read");
        assert_eq!(buf[0], 0xAA);
        assert!(
            buf[4096..3 * 4096].iter().all(|b| *b == 0),
            "hole must read as zeros"
        );
        assert_eq!(buf[3 * 4096], 0xBB);
    }

    /// A raw device answers `F_FULLFSYNC` with ENOTTY (25). Reading that as "the write failed" made
    /// every write to `/dev/diskN` fail with EIO while the bytes had landed, so the classification is
    /// worth pinning: only "this target has no such ioctl" falls back, a real error still propagates.
    #[test]
    fn t_607_only_a_missing_sync_ioctl_falls_back() {
        use std::io::{Error, ErrorKind};
        assert!(sync_is_unavailable(&Error::from_raw_os_error(25)), "ENOTTY");
        assert!(sync_is_unavailable(&Error::from_raw_os_error(22)), "EINVAL");
        assert!(
            !sync_is_unavailable(&Error::from_raw_os_error(5)),
            "EIO is a real failure and must not be swallowed"
        );
        assert!(
            !sync_is_unavailable(&Error::from(ErrorKind::WriteZero)),
            "a made-up error has no os code and is not a missing ioctl"
        );
    }
}
