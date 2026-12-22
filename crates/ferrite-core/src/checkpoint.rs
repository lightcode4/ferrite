//! Session checkpoint and rollback (F-407).
//!
//! Before the first byte of a session is written, we snapshot the four structures whose loss
//! would make a volume unmountable or unbootable-by-Windows: the boot region, the `$MFT` stream,
//! its verbatim mirror `$MFTMirr`, and the `$Bitmap` stream. The mirror is captured separately
//! because a rollback that restored `$MFT` and left `$MFTMirr` stale would leave the volume
//! looking damaged to every other reader. `restore` puts them back verbatim, which is the coarse escape hatch
//! for a session that went wrong in a way the per-transaction log could not undo (for example a
//! bug that wrote through the wrong mapping).
//!
//! A checkpoint is *not* a backup of user data: it restores metadata only. That is enough for
//! `verify --deep` to pass again, because every finding we can produce is metadata-shaped.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::blockdev::BlockDevice;
use crate::error::{Error, Result};
use crate::runlist::DataRun;
use crate::volume::Volume;

const MAGIC: &str = "ferrite-checkpoint 1";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub boot_bytes: u64,
    pub mft_bytes: u64,
    pub mirror_bytes: u64,
    pub bitmap_bytes: u64,
}

#[derive(Debug)]
pub struct Checkpoint {
    dir: PathBuf,
}

impl Checkpoint {
    pub fn open(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn exists(&self) -> bool {
        self.manifest_path().exists() && self.dir.join("boot.bin").exists()
    }

    fn manifest_path(&self) -> PathBuf {
        self.dir.join("manifest.txt")
    }

    /// Take the checkpoint if this directory does not already hold one. Returns whether it wrote.
    pub fn ensure(&self, vol: &Volume) -> Result<bool> {
        if self.exists() {
            return Ok(false);
        }
        fs::create_dir_all(&self.dir)?;
        let cluster = vol.cluster_size();
        let boot_len = cluster as u64;
        let mut boot = vec![0u8; boot_len as usize];
        vol.dev().read_at(0, &mut boot)?;

        let mft = vol.mft_stream()?;
        let bitmap = vol.bitmap_stream()?;
        // `$MFTMirr` repeats records 0–3 verbatim; four is the number Windows keeps.
        let mirror_off = vol.mft_mirror_offset();
        let mirror_len = 4 * vol.record_size() as u64;
        let mut mirror = vec![0u8; mirror_len as usize];
        vol.dev().read_at(mirror_off, &mut mirror)?;

        let manifest = format!(
            "{MAGIC}\nserial {}\ncluster {}\nboot_len {}\nmft_len {}\nmft_runs {}\nmirror_off {}\nmirror_len {}\nbitmap_len {}\nbitmap_runs {}\n",
            vol.info()?.serial,
            cluster,
            boot_len,
            mft.len(),
            fmt_runs(&vol.mft_runs()),
            mirror_off,
            mirror_len,
            bitmap.len(),
            fmt_runs(&vol.bitmap_runs()?),
        );

        write_synced(&self.dir.join("boot.bin"), &boot)?;
        write_synced(&self.dir.join("mft.bin"), &mft)?;
        write_synced(&self.dir.join("mirror.bin"), &mirror)?;
        write_synced(&self.dir.join("bitmap.bin"), &bitmap)?;
        write_synced(&self.manifest_path(), manifest.as_bytes())?;
        if let Ok(d) = File::open(&self.dir) {
            let _ = d.sync_all();
        }
        Ok(true)
    }

    /// Put the checkpointed metadata back. The device must be writable.
    pub fn restore(&self, dev: &dyn BlockDevice) -> Result<RestoreReport> {
        if !self.exists() {
            return Err(Error::NotFound);
        }
        let manifest = fs::read_to_string(self.manifest_path())?;
        let mut lines = manifest.lines();
        if lines.next() != Some(MAGIC) {
            return Err(Error::Corrupt("checkpoint manifest has no magic"));
        }
        let mut mft_runs = Vec::new();
        let mut bitmap_runs = Vec::new();
        let mut mft_len = 0u64;
        let mut mirror_off = 0u64;
        let mut mirror_len = 0u64;
        let mut bitmap_len = 0u64;
        let mut boot_len = 0u64;
        let mut cluster = 0u64;
        for line in lines {
            let (key, value) = line
                .split_once(' ')
                .ok_or(Error::Corrupt("checkpoint manifest line"))?;
            match key {
                "cluster" => cluster = parse_u64(value)?,
                "boot_len" => boot_len = parse_u64(value)?,
                "mft_len" => mft_len = parse_u64(value)?,
                "mirror_off" => mirror_off = parse_u64(value)?,
                "mirror_len" => mirror_len = parse_u64(value)?,
                "bitmap_len" => bitmap_len = parse_u64(value)?,
                "mft_runs" => mft_runs = parse_runs(value)?,
                "bitmap_runs" => bitmap_runs = parse_runs(value)?,
                "serial" => {}
                _ => {}
            }
        }
        if cluster == 0 {
            return Err(Error::Corrupt("checkpoint manifest has no cluster size"));
        }

        let boot = fs::read(self.dir.join("boot.bin"))?;
        if boot.len() as u64 != boot_len {
            return Err(Error::Corrupt("checkpoint boot image is the wrong length"));
        }
        dev.write_at(0, &boot)?;

        let mft = read_exact_file(&self.dir.join("mft.bin"), mft_len)?;
        write_stream(dev, &mft_runs, cluster as u32, &mft)?;

        if mirror_len > 0 {
            let mirror = read_exact_file(&self.dir.join("mirror.bin"), mirror_len)?;
            dev.write_at(mirror_off, &mirror)?;
        }

        let bitmap = read_exact_file(&self.dir.join("bitmap.bin"), bitmap_len)?;
        write_stream(dev, &bitmap_runs, cluster as u32, &bitmap)?;

        dev.sync()?;
        Ok(RestoreReport {
            boot_bytes: boot_len,
            mft_bytes: mft_len,
            mirror_bytes: mirror_len,
            bitmap_bytes: bitmap_len,
        })
    }
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

fn read_exact_file(path: &Path, len: u64) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    File::open(path)?.read_to_end(&mut buf)?;
    if buf.len() as u64 != len {
        return Err(Error::Corrupt("checkpoint stream is the wrong length"));
    }
    Ok(buf)
}

fn write_stream(dev: &dyn BlockDevice, runs: &[DataRun], cluster: u32, data: &[u8]) -> Result<()> {
    let cs = cluster as u64;
    let mut done = 0u64;
    for run in runs {
        if done >= data.len() as u64 {
            break;
        }
        // Sparse runs carry no bytes on disk: the stream just skips them.
        let run_bytes = run.length * cs;
        if let Some(lcn) = run.lcn {
            let take = run_bytes.min(data.len() as u64 - done);
            dev.write_at(lcn * cs, &data[done as usize..(done + take) as usize])?;
        }
        done += run_bytes;
    }
    Ok(())
}

fn fmt_runs(runs: &[DataRun]) -> String {
    runs.iter()
        .map(|r| match r.lcn {
            Some(lcn) => format!("{lcn}:{}", r.length),
            None => format!("-:{}", r.length),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_runs(text: &str) -> Result<Vec<DataRun>> {
    let mut out = Vec::new();
    let mut vcn = 0u64;
    if text.trim().is_empty() {
        return Ok(out);
    }
    for part in text.split(',') {
        let (lcn, len) = part
            .split_once(':')
            .ok_or(Error::Corrupt("checkpoint run syntax"))?;
        let length = parse_u64(len)?;
        let lcn = if lcn == "-" {
            None
        } else {
            Some(parse_u64(lcn)?)
        };
        out.push(DataRun { vcn, lcn, length });
        vcn += length;
    }
    Ok(out)
}

fn parse_u64(text: &str) -> Result<u64> {
    text.parse::<u64>()
        .map_err(|_| Error::Corrupt("checkpoint manifest number"))
}
