//! Block device abstraction (AGENTS.md §7): every byte of I/O in the engine goes through
//! `BlockDevice`, so tests can drive the engine from a file or from an in-memory mock, and the
//! app can hand in a raw `pread`/`pwrite` device later.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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
        if self.writable {
            self.file.sync_all()?;
        }
        Ok(())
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
        let avail = (run.length - within_run) * cs - byte_in_cluster;
        let take = remaining.min(avail) as usize;

        match run.lcn {
            Some(lcn) => {
                let dev_off = (lcn + within_run) * cs + byte_in_cluster;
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
}
