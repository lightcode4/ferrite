//! Write-ahead log and the only write path (INV-2/INV-3, F-401).
//!
//! The log lives **beside** the volume, not inside it (ADR-0004): writing journal records into a
//! volume we are not yet trusted to write would mean inventing non-NTFS metadata in a filesystem
//! Windows must accept. A sidecar directory (`~/Library/Application Support/Ferrite/wal/<serial>`)
//! is invisible to every other reader and still gives before-image rollback.
//!
//! Protocol for one transaction:
//!
//! 1. `prepare` — write `<seq>.wal` containing the before-image of every byte range, `fsync` it.
//! 2. apply — write the after-images to their real offsets, then `fsync` the device.
//! 3. `commit` — create `<seq>.ok`, `fsync` the directory.
//! 4. `clear` — remove both files.
//!
//! A crash before (3) leaves a `.wal` with no `.ok`, and `replay` restores the before-images:
//! the volume is back to its pre-transaction state, never half-way. A crash after (3) means the
//! writes are already applied, so `replay` only cleans up.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::blockdev::BlockDevice;
use crate::error::{Error, Result};

const WAL_MAGIC: &[u8; 8] = b"FTWAL001";

/// A before-image of one staged range.
#[derive(Debug, Clone)]
pub struct WalEntry {
    pub offset: u64,
    pub before: Vec<u8>,
}

/// What `replay` did, for the decision log (F-408 diagnostics).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReplayReport {
    pub rolled_back: usize,
    pub discarded: usize,
    pub restored_bytes: u64,
}

/// One transaction's staged writes.
#[derive(Debug, Clone)]
struct StagedWrite {
    offset: u64,
    before: Vec<u8>,
    after: Vec<u8>,
}

/// The sidecar log.
#[derive(Debug)]
pub struct Wal {
    dir: PathBuf,
    seq: AtomicU64,
}

impl Wal {
    /// Open (creating if needed) the log directory for one volume.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let mut seq = 0u64;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(stem) = name.strip_suffix(".wal")
                && let Ok(n) = stem.parse::<u64>()
            {
                seq = seq.max(n + 1);
            }
        }
        Ok(Self {
            dir,
            seq: AtomicU64::new(seq),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn wal_path(&self, seq: u64) -> PathBuf {
        self.dir.join(format!("{seq:016}.wal"))
    }

    fn ok_path(&self, seq: u64) -> PathBuf {
        self.dir.join(format!("{seq:016}.ok"))
    }

    /// Write the before-images and make them durable. After this returns, the transaction can
    /// be rolled back no matter where the machine dies.
    fn prepare(&self, seq: u64, ops: &[StagedWrite]) -> Result<()> {
        let path = self.wal_path(seq);
        let mut buf = Vec::with_capacity(32 + ops.len() * 16);
        buf.extend_from_slice(WAL_MAGIC);
        buf.extend_from_slice(&seq.to_le_bytes());
        buf.extend_from_slice(&(ops.len() as u32).to_le_bytes());
        for op in ops {
            buf.extend_from_slice(&op.offset.to_le_bytes());
            buf.extend_from_slice(&(op.before.len() as u32).to_le_bytes());
            buf.extend_from_slice(&op.before);
        }
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)?;
        f.write_all(&buf)?;
        crate::blockdev::durable_sync(&f)?;
        // The directory entry itself must be durable before we touch the volume.
        if let Ok(d) = File::open(&self.dir) {
            let _ = crate::blockdev::durable_sync(&d);
        }
        Ok(())
    }

    fn mark_committed(&self, seq: u64) -> Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(self.ok_path(seq))?;
        f.write_all(b"ok")?;
        crate::blockdev::durable_sync(&f)?;
        if let Ok(d) = File::open(&self.dir) {
            let _ = crate::blockdev::durable_sync(&d);
        }
        Ok(())
    }

    fn clear(&self, seq: u64) -> Result<()> {
        // Deliberately no directory barrier here. A crash between the two unlinks leaves a journal
        // file behind, and recovery already knows what that means: an `ok` marker beside it means
        // "committed, discard", no marker means "roll back". Paying a barrier per commit to tidy up
        // a file recovery is designed to ignore bought nothing (measured: 1 of 5 barriers, ~20%).
        let _ = fs::remove_file(self.wal_path(seq));
        let _ = fs::remove_file(self.ok_path(seq));
        Ok(())
    }

    fn mounted_path(&self) -> PathBuf {
        self.dir.join("mounted")
    }

    /// Announce that a session owns this volume's dirty bit (F-107/F-402). Written and `fsync`ed
    /// before the bit itself, so a bit found on disk is never unexplained by a marker: either the
    /// marker says the session was ours, or the bit is somebody else's and we refuse.
    pub fn mark_mounted(&self) -> Result<()> {
        if self.mounted() {
            return Ok(());
        }
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(self.mounted_path())?;
        f.write_all(b"mounted\n")?;
        crate::blockdev::durable_sync(&f)?;
        if let Ok(d) = File::open(&self.dir) {
            let _ = crate::blockdev::durable_sync(&d);
        }
        Ok(())
    }

    /// Did a session of ours mount this volume? Reading it writes nothing.
    pub fn mounted(&self) -> bool {
        self.mounted_path().exists()
    }

    /// The session ended cleanly: nothing of ours is outstanding any more.
    pub fn mark_closed(&self) -> Result<()> {
        let _ = fs::remove_file(self.mounted_path());
        if let Ok(d) = File::open(&self.dir) {
            let _ = crate::blockdev::durable_sync(&d);
        }
        Ok(())
    }

    /// Transactions staged but never marked committed: what a crash leaves behind. Reading
    /// this must not write (F-107), so it only looks at the files already on disk.
    pub fn pending(&self) -> Result<usize> {
        let mut pending = 0;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".wal") {
                let ok = self.dir.join(format!("{stem}.ok"));
                if !ok.exists() {
                    pending += 1;
                }
            }
        }
        Ok(pending)
    }

    /// Append a decision-log line next to the log (F-503/F-505). Line-oriented, append-only,
    /// `fsync`ed: an override that is not durable is not an audit trail.
    pub fn log(&self, event: &str) -> Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("session.log"))?;
        writeln!(f, "{event}")?;
        crate::blockdev::durable_sync(&f)?;
        Ok(())
    }

    /// The session log as lines, oldest first.
    pub fn session_log(&self) -> Result<Vec<String>> {
        let path = self.dir.join("session.log");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut text = String::new();
        File::open(&path)?.read_to_string(&mut text)?;
        Ok(text.lines().map(|l| l.to_string()).collect())
    }

    /// Roll back every prepared-but-uncommitted transaction, discard every committed one.
    ///
    /// Runs before the volume is exposed for reading, so a caller never observes a torn state.
    pub fn replay(&self, dev: &dyn BlockDevice) -> Result<ReplayReport> {
        let mut report = ReplayReport::default();
        let mut seqs: Vec<(u64, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".wal")
                && let Ok(n) = stem.parse::<u64>()
            {
                seqs.push((n, entry.path()));
            }
        }
        seqs.sort_by_key(|(n, _)| *n);

        for (seq, path) in seqs {
            let committed = self.ok_path(seq).exists();
            if committed {
                report.discarded += 1;
                self.clear(seq)?;
                continue;
            }
            let mut buf = Vec::new();
            File::open(&path)?.read_to_end(&mut buf)?;
            let entries = parse_wal(&buf, seq)?;
            for e in &entries {
                dev.write_at(e.offset, &e.before)?;
                report.restored_bytes += e.before.len() as u64;
            }
            dev.sync()?;
            report.rolled_back += 1;
            self.clear(seq)?;
        }
        Ok(report)
    }

    /// Begin a transaction against this device.
    pub fn begin<'a>(&'a self, dev: &'a dyn BlockDevice) -> Txn<'a> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        Txn {
            wal: self,
            dev,
            seq,
            ops: Vec::new(),
            finished: false,
        }
    }
}

fn parse_wal(buf: &[u8], seq: u64) -> Result<Vec<WalEntry>> {
    if buf.len() < 20 || &buf[0..8] != WAL_MAGIC {
        return Err(Error::Corrupt("WAL record has no magic"));
    }
    let stored_seq = u64::from_le_bytes(
        buf[8..16]
            .try_into()
            .map_err(|_| Error::Corrupt("WAL seq"))?,
    );
    if stored_seq != seq {
        return Err(Error::Corrupt("WAL record sequence mismatch"));
    }
    let count = u32::from_le_bytes(
        buf[16..20]
            .try_into()
            .map_err(|_| Error::Corrupt("WAL count"))?,
    ) as usize;
    let mut pos = 20usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 12 > buf.len() {
            return Err(Error::Corrupt("WAL entry truncated"));
        }
        let offset = u64::from_le_bytes(
            buf[pos..pos + 8]
                .try_into()
                .map_err(|_| Error::Corrupt("WAL off"))?,
        );
        let len = u32::from_le_bytes(
            buf[pos + 8..pos + 12]
                .try_into()
                .map_err(|_| Error::Corrupt("WAL len"))?,
        ) as usize;
        pos += 12;
        if pos + len > buf.len() {
            return Err(Error::Corrupt("WAL before-image truncated"));
        }
        out.push(WalEntry {
            offset,
            before: buf[pos..pos + len].to_vec(),
        });
        pos += len;
    }
    Ok(out)
}

/// One in-flight transaction. Dropping it without `commit` applies nothing.
pub struct Txn<'a> {
    wal: &'a Wal,
    dev: &'a dyn BlockDevice,
    seq: u64,
    ops: Vec<StagedWrite>,
    finished: bool,
}

impl Txn<'_> {
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Stage a write. The before-image is read now, while the old bytes are still there.
    pub fn write(&mut self, offset: u64, after: &[u8]) -> Result<()> {
        if !self.dev.is_writable() {
            return Err(Error::ReadOnly);
        }
        let mut before = vec![0u8; after.len()];
        self.dev.read_at(offset, &mut before)?;
        self.ops.push(StagedWrite {
            offset,
            before,
            after: after.to_vec(),
        });
        Ok(())
    }

    /// Read-modify-write helper: stage `f` applied to the current bytes.
    pub fn patch(&mut self, offset: u64, len: usize, f: impl FnOnce(&mut [u8])) -> Result<()> {
        let mut cur = vec![0u8; len];
        self.dev.read_at(offset, &mut cur)?;
        f(&mut cur);
        self.write(offset, &cur)
    }

    pub fn pending(&self) -> usize {
        self.ops.len()
    }

    pub fn commit(mut self) -> Result<()> {
        self.finished = true;
        if self.ops.is_empty() {
            return Ok(());
        }
        self.wal.prepare(self.seq, &self.ops)?;
        for op in &self.ops {
            self.dev.write_at(op.offset, &op.after)?;
        }
        self.dev.sync()?;
        self.wal.mark_committed(self.seq)?;
        self.wal.clear(self.seq)?;
        Ok(())
    }

    /// Commit without the journal prepare and without asking the disk to be sure (F-616).
    ///
    /// This is the shape an NFS client's `UNSTABLE` write asks for: the bytes are in the file and
    /// every later read sees them, but nobody has promised they survive a power cut yet. It exists
    /// because the alternative costs a full flush per 4 KiB RPC, which measured 2.2 MB/s through a
    /// mount — and `UNSTABLE` is the client saying, in the protocol, that it does not need that.
    ///
    /// It is only safe under a rule the caller keeps: something must sync the device before the
    /// session claims to be closed, and before any answer that says the data is durable. `Txn::commit`
    /// does that for its own transaction, and `Volume::sync` flushes everything written before it.
    ///
    /// The window it opens is the ordinary one: a crash here can tear a write that no `COMMIT` ever
    /// covered. That is what `dirty` is for — the volume says so on the next open.
    pub fn commit_loose(mut self) -> Result<()> {
        self.finished = true;
        for op in &self.ops {
            self.dev.write_at(op.offset, &op.after)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockdev::MemDevice;

    #[test]
    fn committed_transaction_is_visible_and_log_is_empty() {
        let dir = std::env::temp_dir().join(format!("ferrite-wal-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dev = MemDevice::new(vec![0xAAu8; 4096]);
        let wal = Wal::open(&dir).expect("open wal");

        let mut txn = wal.begin(&dev);
        txn.write(100, &[1, 2, 3, 4]).expect("stage");
        txn.commit().expect("commit");

        let mut got = [0u8; 4];
        dev.read_at(100, &mut got).expect("read back");
        assert_eq!(got, [1, 2, 3, 4]);
        assert_eq!(
            fs::read_dir(&dir).expect("list").count(),
            0,
            "log must be empty after commit"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_transaction_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("ferrite-wal-drop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dev = MemDevice::new(vec![0u8; 4096]);
        let wal = Wal::open(&dir).expect("open wal");
        {
            let mut txn = wal.begin(&dev);
            txn.write(0, &[9, 9]).expect("stage");
            // Dropped without commit.
        }
        let mut got = [0u8; 2];
        dev.read_at(0, &mut got).expect("read");
        assert_eq!(got, [0, 0]);
        assert_eq!(wal.replay(&dev).expect("replay"), ReplayReport::default());
        let _ = fs::remove_dir_all(&dir);
    }
}
