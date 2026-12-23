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

/// Where a commit's milliseconds go, when `FERRITE_TXN_STATS=1` is set.
///
/// A create on a file-backed volume costs 2.2 ms and only 0.5 ms of that is the engine's own work
/// (measured with `xtask bench --commit none`), so the ranking of the four phases below is the whole
/// question. Counting them costs two `Instant::now()` calls per phase and nothing when the variable
/// is unset.
pub mod stats {
    use std::sync::atomic::{AtomicU64, Ordering};

    pub static COMMITS: AtomicU64 = AtomicU64::new(0);
    pub static PREPARE_NS: AtomicU64 = AtomicU64::new(0);
    pub static APPLY_NS: AtomicU64 = AtomicU64::new(0);
    pub static DEVICE_SYNC_NS: AtomicU64 = AtomicU64::new(0);
    pub static MARK_NS: AtomicU64 = AtomicU64::new(0);
    pub static CLEAR_NS: AtomicU64 = AtomicU64::new(0);

    pub fn enabled() -> bool {
        std::env::var_os("FERRITE_TXN_STATS").is_some()
    }

    pub fn add(counter: &AtomicU64, ns: u128) {
        counter.fetch_add(ns as u64, Ordering::Relaxed);
    }

    /// One line: how many commits, and the average microseconds each phase took.
    pub fn report() -> String {
        let n = COMMITS.load(Ordering::Relaxed).max(1) as f64;
        let us = |c: &AtomicU64| c.load(Ordering::Relaxed) as f64 / 1000.0 / n;
        format!(
            "txn: {} commits, per commit: prepare {:.0}us apply {:.0}us device sync {:.0}us mark {:.0}us clear {:.0}us",
            n as u64,
            us(&PREPARE_NS),
            us(&APPLY_NS),
            us(&DEVICE_SYNC_NS),
            us(&MARK_NS),
            us(&CLEAR_NS)
        )
    }
}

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
    /// The newest sequence number the marker records as committed, mirrored in memory so a commit
    /// does not have to read the file (F-624).
    marked: AtomicU64,
    /// The newest sequence number whose after-images were applied but not yet promised durable.
    /// `Volume::sync` and `end_session` are what turn these into a promise.
    applied: AtomicU64,
}

/// How many `slotNN.wal` files the log keeps.
///
/// One transaction is in flight at a time (the write gate), so a handful would do; sixteen means a
/// slot is not rewritten until fifteen commits later, which keeps a stale record readable for the
/// whole window in which recovery might still need to look at it.
const POOL: u64 = 16;

/// The append-only commit marker, compacted once it passes this many bytes (512 commits).
const MARKER_COMPACT: u64 = 4096;

impl Wal {
    /// Open (creating if needed) the log directory for one volume, and lay out the files it reuses.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let wal = Self {
            dir,
            seq: AtomicU64::new(0),
            marked: AtomicU64::new(0),
            applied: AtomicU64::new(0),
        };
        wal.layout()?;

        // The next sequence number must be higher than anything a crash could have left behind:
        // the marker's newest record, any slot's record, and any per-transaction log from before
        // the pool existed.
        let mut seq = wal.last_committed()?;
        for slot in 0..POOL {
            if let Some(n) = wal.slot_seq(slot)? {
                seq = seq.max(n);
            }
        }
        for entry in fs::read_dir(&wal.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".wal")
                && let Ok(n) = stem.parse::<u64>()
            {
                seq = seq.max(n);
            }
        }
        wal.seq.store(seq + 1, Ordering::Relaxed);
        wal.marked.store(wal.last_committed()?, Ordering::Relaxed);
        wal.applied
            .store(wal.marked.load(Ordering::Relaxed), Ordering::Relaxed);
        Ok(wal)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Create the files every commit will reuse, and make their directory entries durable once.
    ///
    /// This is the whole point of the pool (F-623): a commit used to create `<seq>.wal`, create
    /// `<seq>.ok` and unlink both — measured at 867 us for the first and 680 us for the second, of
    /// which the directory `fsync`s and the file creations were most. Doing it here, once, costs the
    /// same and then costs nothing for every transaction afterwards.
    fn layout(&self) -> Result<()> {
        let mut made = false;
        for slot in 0..POOL {
            let path = self.slot_path(slot);
            if !path.exists() {
                let f = OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&path)?;
                crate::blockdev::durable_sync(&f)?;
                made = true;
            }
        }
        if !self.marker_path().exists() {
            let f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(self.marker_path())?;
            crate::blockdev::durable_sync(&f)?;
            made = true;
        }
        if made && let Ok(d) = File::open(&self.dir) {
            let _ = crate::blockdev::durable_sync(&d);
        }
        Ok(())
    }

    fn slot_path(&self, slot: u64) -> PathBuf {
        self.dir.join(format!("slot{slot:02x}.wal"))
    }

    /// Legacy per-transaction log, from before the pool existed: still replayed, never written.
    fn wal_path(&self, seq: u64) -> PathBuf {
        self.dir.join(format!("{seq:016}.wal"))
    }

    fn ok_path(&self, seq: u64) -> PathBuf {
        self.dir.join(format!("{seq:016}.ok"))
    }

    fn marker_path(&self) -> PathBuf {
        self.dir.join("committed")
    }

    /// The newest sequence number the marker records as committed; 0 when it records none.
    ///
    /// Only whole 8-byte records count. The marker is appended to, never rewritten, so a crash in
    /// the middle of an append leaves a partial record that says nothing — and says it safely.
    fn last_committed(&self) -> Result<u64> {
        let Ok(mut f) = File::open(self.marker_path()) else {
            return Ok(0);
        };
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        let whole = buf.len() / 8 * 8;
        let mut last = 0;
        for chunk in buf[..whole].chunks_exact(8) {
            let n = u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
            last = last.max(n);
        }
        Ok(last)
    }

    /// Which transaction a slot's record belongs to, or `None` when the slot holds no record.
    fn slot_seq(&self, slot: u64) -> Result<Option<u64>> {
        let Ok(mut f) = File::open(self.slot_path(slot)) else {
            return Ok(None);
        };
        let mut head = [0u8; 16];
        let mut got = 0;
        while got < head.len() {
            let n = f.read(&mut head[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        if got < head.len() || &head[0..8] != WAL_MAGIC {
            return Ok(None);
        }
        Ok(Some(u64::from_le_bytes(
            head[8..16].try_into().expect("8-byte head"),
        )))
    }

    /// Write the before-images into this transaction's slot and make them durable.
    ///
    /// After this returns the transaction can be rolled back no matter where the machine dies, and
    /// no device write has happened yet.
    fn prepare(&self, seq: u64, ops: &[StagedWrite], dev: &dyn BlockDevice) -> Result<()> {
        self.make_room(seq, dev)?;
        let path = self.slot_path(seq % POOL);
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
        // The directory entry is already durable (`layout`), so the record's own contents are the
        // only thing that needs one here.
        crate::blockdev::durable_sync(&f)?;
        Ok(())
    }

    /// Record that `seq` is committed. One append, one `fsync`, no file created.
    fn mark_committed(&self, seq: u64) -> Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.marker_path())?;
        f.write_all(&seq.to_le_bytes())?;
        crate::blockdev::durable_sync(&f)?;
        self.compact_marker()?;
        self.marked.fetch_max(seq, Ordering::Relaxed);
        Ok(())
    }

    /// The newest sequence number the marker promises, as far as this handle knows.
    pub fn marked(&self) -> u64 {
        self.marked.load(Ordering::Relaxed)
    }

    /// The newest sequence whose after-images are on the device (F-624). Equal to `marked` between a
    /// promise and the next deferred commit, which is what makes an idle `sync` free.
    pub fn applied(&self) -> u64 {
        self.applied.load(Ordering::Relaxed)
    }

    /// Note that a transaction's after-images are on the device but not promised (F-624).
    fn note_applied(&self, seq: u64) {
        self.applied.fetch_max(seq, Ordering::Relaxed);
    }

    /// Promise everything applied so far: what `COMMIT`, `fsync` and the end of a session mean.
    pub fn mark_applied(&self) -> Result<()> {
        let applied = self.applied.load(Ordering::Relaxed);
        if applied > self.marked() {
            self.mark_committed(applied)?;
        }
        Ok(())
    }

    /// Make room in the pool for `seq` before writing its record.
    ///
    /// A slot may only be reused once the marker has caught up with the record it holds, or a crash
    /// would find a record whose slot had been overwritten and lose the ability to roll it back. One
    /// barrier per sixteen deferred commits is the price of deferring at all.
    fn make_room(&self, seq: u64, dev: &dyn BlockDevice) -> Result<()> {
        if seq < self.marked().saturating_add(POOL - 1) {
            return Ok(());
        }
        dev.sync()?;
        self.mark_applied()
    }

    /// Keep the marker from growing without bound: rewrite it with its newest record alone.
    ///
    /// Rare enough (every 512 commits) to afford the `rename` and the directory barrier.
    fn compact_marker(&self) -> Result<()> {
        let len = fs::metadata(self.marker_path())
            .map(|m| m.len())
            .unwrap_or(0);
        if len < MARKER_COMPACT {
            return Ok(());
        }
        let last = self.last_committed()?;
        let tmp = self.dir.join("committed.tmp");
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(&last.to_le_bytes())?;
        crate::blockdev::durable_sync(&f)?;
        fs::rename(&tmp, self.marker_path())?;
        if let Ok(d) = File::open(&self.dir) {
            let _ = crate::blockdev::durable_sync(&d);
        }
        Ok(())
    }

    /// Nothing to clean up: the slot this transaction wrote is reused by a later one, and the
    /// marker says what it needs to say (F-623).
    fn clear(&self, _seq: u64) -> Result<()> {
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
        let last = self.last_committed()?;
        let mut pending = 0;
        for slot in 0..POOL {
            if let Some(seq) = self.slot_seq(slot)?
                && seq > last
            {
                pending += 1;
            }
        }
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".wal")
                && stem.parse::<u64>().is_ok()
                && !self.ok_path(stem.parse().expect("checked")).exists()
            {
                pending += 1;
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
    /// Runs before the volume is exposed for reading, so a caller never observes a torn state. Three
    /// kinds of evidence are read: pooled slots (the only kind written now), the append-only marker,
    /// and per-transaction `.wal`/`.ok` pairs left by an older build, which are replayed and removed.
    pub fn replay(&self, dev: &dyn BlockDevice) -> Result<ReplayReport> {
        let mut report = ReplayReport::default();
        let last = self.last_committed()?;

        // Newest first: a later transaction's before-images are the ones that must be restored
        // last, or an earlier one would overwrite them.
        let mut todo: Vec<(u64, Vec<WalEntry>)> = Vec::new();
        for slot in 0..POOL {
            let Some(seq) = self.slot_seq(slot)? else {
                continue;
            };
            if seq <= last {
                report.discarded += 1;
                continue;
            }
            let mut buf = Vec::new();
            File::open(self.slot_path(slot))?.read_to_end(&mut buf)?;
            match parse_wal(&buf, seq) {
                Ok(entries) => todo.push((seq, entries)),
                // A record that does not parse was never a promise: `prepare` returns only once the
                // record is durable, and no device write happens before that.
                Err(_) => continue,
            }
        }
        todo.sort_by_key(|(seq, _)| std::cmp::Reverse(*seq));
        let mut highest = last;
        for (seq, entries) in todo {
            for e in &entries {
                dev.write_at(e.offset, &e.before)?;
                report.restored_bytes += e.before.len() as u64;
            }
            dev.sync()?;
            report.rolled_back += 1;
            highest = highest.max(seq);
        }
        // Say so in the marker: these transactions are resolved, and a second open must not roll
        // them back again.
        if highest > last {
            self.mark_committed(highest)?;
        }

        // Before the pool, the log was one file per transaction. Those are still honoured: an
        // `.ok` beside a `.wal` meant committed, and neither belongs in the directory afterwards.
        let mut legacy: Vec<(u64, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".wal")
                && let Ok(n) = stem.parse::<u64>()
            {
                legacy.push((n, entry.path()));
            }
        }
        legacy.sort_by_key(|(n, _)| *n);
        for (seq, path) in legacy {
            if self.ok_path(seq).exists() {
                report.discarded += 1;
                self.clear_legacy(seq);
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
            self.clear_legacy(seq);
        }
        Ok(report)
    }

    fn clear_legacy(&self, seq: u64) {
        let _ = fs::remove_file(self.wal_path(seq));
        let _ = fs::remove_file(self.ok_path(seq));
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

    /// Write the before-images and make them durable, without committing — what a test needs to
    /// leave the volume in the state a crash between prepare and mark leaves it in.
    pub fn prepare_for_test(&self) -> Result<()> {
        self.wal.prepare(self.seq, &self.ops, self.dev)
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
        let watch = stats::enabled();
        let mut t = std::time::Instant::now();
        self.wal.prepare(self.seq, &self.ops, self.dev)?;
        if watch {
            stats::add(&stats::PREPARE_NS, t.elapsed().as_nanos());
            t = std::time::Instant::now();
        }
        for op in &self.ops {
            self.dev.write_at(op.offset, &op.after)?;
        }
        if watch {
            stats::add(&stats::APPLY_NS, t.elapsed().as_nanos());
            t = std::time::Instant::now();
        }
        self.dev.sync()?;
        if watch {
            stats::add(&stats::DEVICE_SYNC_NS, t.elapsed().as_nanos());
            t = std::time::Instant::now();
        }
        self.wal.mark_committed(self.seq)?;
        if watch {
            stats::add(&stats::MARK_NS, t.elapsed().as_nanos());
            t = std::time::Instant::now();
        }
        self.wal.clear(self.seq)?;
        if watch {
            stats::add(&stats::CLEAR_NS, t.elapsed().as_nanos());
            stats::COMMITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }

    /// Commit with the before-images durable, but without promising the after-images yet (F-624).
    ///
    /// This is the shape a metadata mutation wants from an NFS client: the protocol only asks for
    /// durability at `COMMIT`, and a create that pays a device barrier and a marker `fsync` costs
    /// 0.84 ms of which 0.48 ms is that promise. The journal record is still written and `fsync`ed
    /// first, so a crash before `Volume::sync` rolls the transaction back exactly as before — the
    /// dirty bit is explained by `pending() > 0`, not by `repair` being needed.
    pub fn commit_deferred(mut self) -> Result<()> {
        self.finished = true;
        if self.ops.is_empty() {
            return Ok(());
        }
        let watch = stats::enabled();
        let t = std::time::Instant::now();
        self.wal.prepare(self.seq, &self.ops, self.dev)?;
        for op in &self.ops {
            self.dev.write_at(op.offset, &op.after)?;
        }
        self.wal.note_applied(self.seq);
        if watch {
            stats::add(&stats::PREPARE_NS, t.elapsed().as_nanos());
            stats::COMMITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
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
    fn committed_transaction_is_visible_and_nothing_is_pending() {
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
        // The files the log reuses stay on disk (F-623); what must be empty is the set of
        // transactions waiting to be rolled back.
        assert_eq!(
            wal.pending().expect("pending"),
            0,
            "nothing waits for recovery"
        );
        assert_eq!(
            fs::read_dir(&dir).expect("list").count(),
            (POOL + 1) as usize,
            "the pool and the marker, and nothing else"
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
