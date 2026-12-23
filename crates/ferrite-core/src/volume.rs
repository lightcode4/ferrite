//! Volume: geometry, `$MFT` access, `$UpCase`, and the read path over attributes.
//!
//! Part 1 is read-only by construction: `Volume::open` takes `&dyn BlockDevice` and the only
//! write API is in `mkfs`, which builds a byte image in memory.

use std::sync::Arc;

use crate::attr::{self, ATTR_DATA, ATTR_VOLUME_INFORMATION, ATTR_VOLUME_NAME, Attribute, Value};
use crate::blockdev::{BlockDevice, read_runs};
use crate::boot::BootSector;
use crate::error::{Error, Result};
use crate::lznt1;
use crate::mft::{Mft, ROOT_RECORD, Record, UPCASE_RECORD};
use crate::upcase::UpCase;

#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub label: Option<String>,
    pub serial: u64,
    pub bytes_per_sector: u16,
    pub cluster_size: u32,
    pub cluster_count: u64,
    pub size_bytes: u64,
    pub mft_record_size: u32,
    pub index_block_size: u32,
    pub record_capacity: u64,
    pub mft_lcn: u64,
    pub mft_mirror_lcn: u64,
    pub dirty: bool,
    pub logfile_size: u64,
    /// What `$LogFile`'s own restart pages say (F-610). A log's size is not its state: a real
    /// volume's log is 64 MiB and empty, and a 24-byte stub is unreadable rather than quiet.
    pub journal: crate::journal::State,
    pub read_only: bool,
    /// Clusters `$Bitmap` says are free, and the same figure in bytes (F-234).
    pub free_clusters: u64,
    pub free_bytes: u64,
}

/// Why a mount was refused read-write (F-107). Each hazard gets its own code, because "the
/// volume is dirty" and "Windows is asleep inside it" need different answers from the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `$LogFile` holds a transaction only Windows can replay (F-403).
    BusyLogFile,
    /// `VOLUME_DIRTY` was set by a session that did not finish.
    Dirty,
    /// The root holds a hibernation file: a sleeping Windows session owns these clusters.
    Hibernated,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::BusyLogFile => "BUSY_LOGFILE",
            Refusal::Dirty => "VOLUME_DIRTY",
            Refusal::Hibernated => "HIBERNATED",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Refusal::BusyLogFile => {
                "$LogFile is non-empty: a Windows session must replay it before we write"
            }
            Refusal::Dirty => "VOLUME_DIRTY is set and no journal of ours explains it",
            Refusal::Hibernated => {
                "/hiberfil.sys is present: a sleeping Windows session owns these clusters"
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WritePolicy {
    /// Mount RW even though `$LogFile` has content that only Windows can replay.
    pub allow_busy_logfile: bool,
    /// Mount RW even though `VOLUME_DIRTY` was already set on arrival.
    pub allow_dirty: bool,
    /// Mount RW even though `/hiberfil.sys` says a Windows session is sleeping in the image
    /// (F-107). Writing under a hibernation file corrupts both sessions at once.
    pub allow_hibernated: bool,
    /// Rewrite a compressed file uncompressed when it is written to. Off by default: a silent
    /// decompression is a silent format change, and F-304 says the caller has to ask for it.
    pub decompress_on_write: bool,
}

pub struct Volume {
    dev: Arc<dyn BlockDevice>,
    boot: BootSector,
    mft: std::sync::RwLock<Mft>,
    upcase: UpCase,
    record_size: u32,
    cluster_size: u32,
    sector_size: u32,
    index_block_size: u32,
    wal: Option<Arc<crate::txn::Wal>>,
    policy: WritePolicy,
    /// Sticky fail-stop state (INV-5). Once set, every write returns EIO with this code.
    fault: std::sync::Mutex<Option<(&'static str, String)>>,
    /// Whether this session has already set `VOLUME_DIRTY` (F-402).
    dirty_marked: std::sync::atomic::AtomicBool,
    /// Serialises mutations against every other reader and writer (F-308). A commit touches
    /// several regions; without this a reader could see the new record with the old clusters.
    gate: Gate,
    /// Whether metadata mutations promise durability immediately or only when the caller says so
    /// (F-624). A mount sets this: NFSv3 asks for durability at `COMMIT`, not at each create.
    defer_metadata: std::sync::atomic::AtomicBool,
}

/// A re-entrant mutual-exclusion gate: one thread at a time, but that thread may re-enter freely.
///
/// Re-entrancy is not a convenience here, it is the point: a mutation holds the gate and then
/// calls the read helpers (`lookup`, `info`, `record_data`) to do its own work.
struct Gate {
    state: std::sync::Mutex<GateState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct GateState {
    owner: Option<std::thread::ThreadId>,
    depth: usize,
}

impl Gate {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(GateState::default()),
            cv: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> GateGuard<'_> {
        let me = std::thread::current().id();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match state.owner {
                None => {
                    state.owner = Some(me);
                    state.depth = 1;
                    break;
                }
                Some(owner) if owner == me => {
                    state.depth += 1;
                    break;
                }
                Some(_) => state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner()),
            }
        }
        GateGuard { gate: self }
    }
}

struct GateGuard<'a> {
    gate: &'a Gate,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        state.depth -= 1;
        if state.depth == 0 {
            state.owner = None;
            self.gate.cv.notify_one();
        }
    }
}

impl Volume {
    pub fn open(dev: Arc<dyn BlockDevice>) -> Result<Self> {
        Self::open_inner(dev, None, WritePolicy::default())
    }

    /// Open for writing: the sidecar log is replayed first, so a previous crash is repaired
    /// before anything is read through this handle (F-401/F-404).
    pub fn open_rw(dev: Arc<dyn BlockDevice>, wal: Arc<crate::txn::Wal>) -> Result<Self> {
        Self::open_rw_with_policy(dev, wal, WritePolicy::default())
    }

    /// Open for writing under an explicit policy.
    ///
    /// The order matters more than the code (F-107): every hazard is decided from a read-only
    /// probe, so a refused mount has written nothing at all — no replay, no dirty bit, not one
    /// byte. Only after the volume passes does the sidecar log replay (F-404) and the handle
    /// become writable.
    ///
    /// A non-empty `$LogFile` means Windows did not finish a transaction (F-403); we refuse
    /// rather than guess. `VOLUME_DIRTY` with no journal of ours is somebody else's unfinished
    /// session; with one of ours pending it is our own crash, which replay repairs.
    pub fn open_rw_with_policy(
        dev: Arc<dyn BlockDevice>,
        wal: Arc<crate::txn::Wal>,
        policy: WritePolicy,
    ) -> Result<Self> {
        if !dev.is_writable() {
            return Err(Error::ReadOnly);
        }

        let probe = Self::open_inner(dev.clone(), None, policy.clone())?;
        let info = probe.info()?;
        let hibernated = probe.lookup("/hiberfil.sys").is_ok();
        drop(probe);

        // A log is a reason to refuse only when it holds something we cannot read (F-403) — a
        // log that parses and is empty, or one whose records a clean volume has already flushed,
        // is what every real NTFS volume looks like (F-610). A torn or stubbed log still refuses.
        if info.logfile_size > 0
            && info.journal == crate::journal::State::Unreadable
            && !policy.allow_busy_logfile
        {
            return Err(Error::Refused(Refusal::BusyLogFile.detail()));
        }

        // A dirty bit is only repairable when it is ours: either a transaction of ours is
        // still staged, or our marker in the log directory says a session of ours mounted here
        // and never closed. Otherwise the bit belongs to a session we cannot see, and writing
        // over it would be guessing.
        let our_journal = wal.pending().unwrap_or(0) > 0;
        let ours = our_journal || wal.mounted();
        if info.dirty && !policy.allow_dirty && !ours {
            return Err(Error::Refused(Refusal::Dirty.detail()));
        }

        if hibernated && !policy.allow_hibernated {
            return Err(Error::Refused(Refusal::Hibernated.detail()));
        }

        let vol = Self::open_inner(dev, Some(wal), policy.clone())?;
        // Announce the session (F-107/F-402): the marker makes the dirty bit, once the first
        // write sets it, explainable as ours. It lives in the log directory, so it costs the
        // image nothing.
        vol.wal
            .as_ref()
            .expect("writable handle has a log")
            .mark_mounted()?;
        if info.dirty {
            vol.dirty_marked
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if info.logfile_size > 0 {
            vol.log_session(&format!(
                "mount: $LogFile is {} ({} bytes) and was left untouched",
                info.journal.as_str(),
                info.logfile_size
            ))?;
        }
        if info.dirty {
            if our_journal {
                vol.log_session("mount: dirty with our own pending journal, replayed")?;
            } else {
                vol.log_session("mount: dirty-flag override accepted")?;
            }
        }
        if hibernated {
            vol.log_session("mount: hibernation override accepted")?;
        }
        Ok(vol)
    }

    /// Append one line to this volume's session log (F-403/F-505 decision log).
    pub fn log_session(&self, event: &str) -> Result<()> {
        match &self.wal {
            Some(w) => w.log(event),
            None => Ok(()),
        }
    }

    fn open_inner(
        dev: Arc<dyn BlockDevice>,
        wal: Option<Arc<crate::txn::Wal>>,
        policy: WritePolicy,
    ) -> Result<Self> {
        let mut boot_buf = [0u8; crate::boot::BOOT_SECTOR_SIZE];
        dev.read_at(0, &mut boot_buf)?;
        let boot = BootSector::parse(&boot_buf)?;

        let sector_size = boot.bytes_per_sector as u32;
        let cluster_size = boot.cluster_size();
        let record_size = boot.mft_record_size()?;
        let index_block_size = boot.index_block_size()?;

        // A 4Kn volume keeps 4096-byte FILE records; a 1024-byte record inside 4096-byte sectors
        // has no meaningful update-sequence array, so that layout is a contradiction, not a
        // volume we can read. Refuse it by name instead of misparsing it (F-309).
        if sector_size > record_size {
            return Err(Error::Corrupt(
                "record size below sector size: 4Kn volumes need 4096-byte FILE records",
            ));
        }

        // Record 0 is the only record we can find without a run list, so read it directly.
        let mut raw = vec![0u8; record_size as usize];
        // `mft_lcn` is a number from the disk: a wild one must be a refusal, not a wrapped offset
        // into the middle of somebody's volume (F-629).
        let mft_at = boot
            .mft_lcn
            .checked_mul(cluster_size as u64)
            .ok_or(Error::Corrupt("$MFT location overflows the address space"))?;
        dev.read_at(mft_at, &mut raw)?;
        let rec0 = Record::parse(raw, 0, sector_size)?;
        if !rec0.in_use() {
            return Err(Error::Corrupt("$MFT record 0 is not in use"));
        }
        let data = rec0
            .attr(ATTR_DATA)?
            .ok_or(Error::Corrupt("$MFT has no $DATA"))?;
        let runs = match &data.value {
            Value::NonResident(nr) => nr.runs.clone(),
            Value::Resident(_) => return Err(Error::Corrupt("$MFT $DATA must be non-resident")),
        };

        let mft = Mft::new(dev.clone(), runs, record_size, sector_size, cluster_size);

        // $UpCase is the case-folding authority for this volume (INV-6).
        let up_rec = mft.record(UPCASE_RECORD)?;
        let up_data = up_rec
            .attr(ATTR_DATA)?
            .ok_or(Error::Corrupt("$UpCase has no $DATA"))?;
        let table = read_attribute_stream(dev.as_ref(), &up_data, cluster_size)?;
        let upcase = UpCase::from_bytes(&table)?;

        // A volume without a usable root directory is not mountable.
        let root = mft.record(ROOT_RECORD)?;
        if !root.is_dir() {
            return Err(Error::Corrupt("record 5 is not a directory"));
        }

        // Repair any transaction the previous session left in flight before exposing the volume.
        if let Some(w) = &wal {
            w.replay(dev.as_ref())?;
        }

        Ok(Self {
            dev,
            boot,
            mft: std::sync::RwLock::new(mft),
            upcase,
            record_size,
            cluster_size,
            sector_size,
            index_block_size,
            wal,
            policy,
            fault: std::sync::Mutex::new(None),
            dirty_marked: std::sync::atomic::AtomicBool::new(false),
            gate: Gate::new(),
            defer_metadata: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Begin a transaction against this volume (the only write entry point, INV-2).
    pub fn txn(&self) -> Result<crate::txn::Txn<'_>> {
        self.check_writable()?;
        let wal = self.wal.as_ref().ok_or(Error::ReadOnly)?;
        Ok(wal.begin(self.dev.as_ref()))
    }

    /// Drop this handle to read-only after an inconsistency (INV-5, F-408).
    ///
    /// We never repair while serving and never keep writing "best effort": the first fault wins,
    /// is recorded once, and every later write fails with `EIO` naming it.
    pub fn fail_stop(&self, code: &'static str, detail: impl Into<String>) {
        let mut f = self.fault.lock().unwrap_or_else(|e| e.into_inner());
        if f.is_none() {
            *f = Some((code, detail.into()));
        }
    }

    /// The first fault this handle hit, if any.
    pub fn fault(&self) -> Option<(&'static str, String)> {
        self.fault.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whether this handle has been fail-stopped.
    pub fn is_fail_stopped(&self) -> bool {
        self.fault
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Flush the device (F-306): what a caller expects `fsync` to mean. Commits sync on their
    /// own; this is for the barrier a filesystem client asks for explicitly.
    /// Ask the metadata paths to promise durability only when `sync` is called (F-624).
    ///
    /// Left off for every caller that wants a mutation on the platter before it returns — the CLI,
    /// the filesystem bridge, the tests. A mount turns it on because the protocol it speaks has an
    /// explicit `COMMIT` for exactly this.
    pub fn defer_metadata(&self, on: bool) {
        self.defer_metadata
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// The writer a metadata mutation should use: durable unless this handle defers (F-624).
    pub(crate) fn metadata_writer(&self) -> crate::write::Writer<'_> {
        if self
            .defer_metadata
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            crate::write::Writer::new_deferred(self)
        } else {
            crate::write::Writer::new(self)
        }
    }

    pub fn sync(&self) -> Result<()> {
        let _gate = self.write_gate();
        // Nothing has been applied since the last promise: there is nothing to promise. A client
        // that commits a file it only wrote through an `UNSTABLE` write (F-616) or not at all pays
        // no barrier here, which is the common case for a folder of small files.
        if let Some(wal) = &self.wal {
            if wal.applied() <= wal.marked() {
                return Ok(());
            }
        }
        self.dev.sync()?;
        // Transactions whose after-images are on the device become promises here (F-624).
        if let Some(wal) = &self.wal {
            wal.mark_applied()?;
        }
        Ok(())
    }

    /// Hold this for the length of one mutation or one read (F-308). Re-entrant on the thread
    /// that already holds it, so a mutation can use the ordinary read helpers underneath.
    pub fn write_gate(&self) -> impl Drop + '_ {
        self.gate.lock()
    }

    /// Guard every write path: a fail-stopped handle refuses with the original code.
    pub fn check_writable(&self) -> Result<()> {
        match self.fault() {
            Some((code, detail)) => Err(Error::Fault { code, detail }),
            None => Ok(()),
        }
    }

    pub fn mft_record_offset(&self, number: u64) -> Result<u64> {
        self.mft().record_offset(number)
    }

    /// Raw record bytes, still update-sequence protected — what the write path patches.
    pub fn mft_record_raw(&self, number: u64) -> Result<Vec<u8>> {
        Ok(self.mft().read_record_raw(number)?.1)
    }

    /// This handle's write policy (F-304's decompress-on-write switch lives here).
    pub fn write_policy(&self) -> &WritePolicy {
        &self.policy
    }

    /// The sidecar log, when this handle is writable.
    pub fn wal(&self) -> Option<&Arc<crate::txn::Wal>> {
        self.wal.as_ref()
    }

    /// Fold the dirty bit into the transaction that is about to commit this session's first
    /// mutation (F-402). Riding along means the announcement costs no extra barrier and rolls
    /// back with the write it announces: either both landed or neither did.
    pub(crate) fn stage_dirty(&self, txn: &mut crate::txn::Txn<'_>) -> Result<()> {
        if self
            .dirty_marked
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(());
        }
        let (dev_off, mut raw) = self.mft().read_record_raw(3)?;
        crate::mft::Record::unfix(&mut raw, self.sector_size)?;
        let value_off = resident_value_offset(&raw, ATTR_VOLUME_INFORMATION)
            .ok_or(Error::Corrupt("$Volume has no $VOLUME_INFORMATION"))?;
        let flags_at = value_off + attr::VOLINFO_FLAGS;
        if flags_at + 2 > raw.len() {
            return Err(Error::Corrupt("$VOLUME_INFORMATION value truncated"));
        }
        let mut flags = u16::from_le_bytes([raw[flags_at], raw[flags_at + 1]]);
        if flags & attr::VOLINFO_FLAG_DIRTY != 0 {
            return Ok(());
        }
        flags |= attr::VOLINFO_FLAG_DIRTY;
        raw[flags_at..flags_at + 2].copy_from_slice(&flags.to_le_bytes());
        crate::mft::Record::refix(&mut raw, self.sector_size)?;
        txn.write(dev_off, &raw)?;
        let moff = self.mft_mirror_offset() + 3 * self.record_size as u64;
        txn.write(moff, &raw)?;
        Ok(())
    }

    /// Set or clear `VOLUME_DIRTY` in `$Volume` (records 3), through the WAL (F-402).
    ///
    /// Windows and every other NTFS reader interpret this bit the same way, so a crash that
    /// leaves it set makes the next reader refuse to write without a check.
    pub fn set_dirty(&self, dirty: bool) -> Result<()> {
        let wal = self.wal.as_ref().ok_or(Error::ReadOnly)?;
        let (dev_off, mut raw) = self.mft().read_record_raw(3)?;
        crate::mft::Record::unfix(&mut raw, self.sector_size)?;

        let value_off = resident_value_offset(&raw, ATTR_VOLUME_INFORMATION)
            .ok_or(Error::Corrupt("$Volume has no $VOLUME_INFORMATION"))?;
        let flags_at = value_off + attr::VOLINFO_FLAGS;
        if flags_at + 2 > raw.len() {
            return Err(Error::Corrupt("$VOLUME_INFORMATION value truncated"));
        }
        let mut flags = u16::from_le_bytes([raw[flags_at], raw[flags_at + 1]]);
        let want = if dirty {
            flags | attr::VOLINFO_FLAG_DIRTY
        } else {
            flags & !attr::VOLINFO_FLAG_DIRTY
        };
        if want == flags {
            return Ok(());
        }
        flags = want;
        raw[flags_at..flags_at + 2].copy_from_slice(&flags.to_le_bytes());
        crate::mft::Record::refix(&mut raw, self.sector_size)?;

        let mut txn = wal.begin(self.dev.as_ref());
        txn.write(dev_off, &raw)?;
        // `$Volume` (record 3) is mirrored verbatim in `$MFTMirr`; a flag change that skips the
        // copy leaves a volume whose two halves disagree (F-229/F-402).
        let moff = self.mft_mirror_offset() + 3 * self.record_size as u64;
        txn.write(moff, &raw)?;
        txn.commit()
    }

    /// Clean-unmount sequence: clear the dirty flag, then release the handle.
    pub fn close_clean(self) -> Result<()> {
        if let Some(wal) = &self.wal {
            self.set_dirty(false)?;
            // Only after the bit is clear may the marker go: a crash between the two leaves a
            // clean volume with a stale marker, which costs one needless replay, not correctness.
            wal.mark_closed()?;
        }
        Ok(())
    }

    pub fn cluster_size(&self) -> u32 {
        self.cluster_size
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    pub fn record_size(&self) -> u32 {
        self.record_size
    }

    pub fn index_block_size(&self) -> u32 {
        self.index_block_size
    }

    pub fn upcase(&self) -> &UpCase {
        &self.upcase
    }

    pub fn dev(&self) -> &dyn BlockDevice {
        self.dev.as_ref()
    }

    /// Read access to the `$MFT` geometry. Wrapped so `$MFT` can grow (F-302) while readers
    /// keep holding `&Volume`.
    pub fn mft(&self) -> std::sync::RwLockReadGuard<'_, Mft> {
        self.mft
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Adopt a longer `$MFT` run list after a growth transaction commits. Callers must have
    /// already written the new `$DATA` value for record 0.
    pub fn set_mft_runs(&self, runs: Vec<crate::runlist::DataRun>) {
        let mut guard = self
            .mft
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Mft::new(
            self.dev.clone(),
            runs,
            self.record_size,
            self.sector_size,
            self.cluster_size,
        );
    }

    /// Device offset of `$MFTMirr`, the copy of records 0–3 Windows checks first.
    pub fn mft_mirror_offset(&self) -> u64 {
        self.boot.mftmirr_lcn * self.cluster_size as u64
    }

    pub fn record(&self, number: u64) -> Result<Record> {
        let _gate = self.write_gate();
        self.record_inner(number)
    }

    fn record_inner(&self, number: u64) -> Result<Record> {
        self.mft().record(number)
    }

    /// `$Volume` information: label, and the dirty flag Windows uses (F-402/F-107).
    pub fn info(&self) -> Result<VolumeInfo> {
        let vol = self.mft().record(3)?;
        let label = vol.attr(ATTR_VOLUME_NAME)?.and_then(|a| match a.value {
            Value::Resident(v) => Some(String::from_utf16_lossy(
                &v.chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect::<Vec<u16>>(),
            )),
            _ => None,
        });
        let dirty = match vol.attr(ATTR_VOLUME_INFORMATION)? {
            Some(Attribute {
                value: Value::Resident(v),
                ..
            }) if v.len() >= attr::VOLINFO_MIN_LEN => {
                u16::from_le_bytes([v[attr::VOLINFO_FLAGS], v[attr::VOLINFO_FLAGS + 1]])
                    & attr::VOLINFO_FLAG_DIRTY
                    != 0
            }
            _ => false,
        };
        let logfile_size = match self.mft().record(2) {
            Ok(rec) => match rec.attr(ATTR_DATA) {
                Ok(Some(a)) => a.stream_size(),
                _ => 0,
            },
            Err(_) => 0,
        };
        // The restart pages decide what the log is doing; its length says nothing (F-610).
        let journal = {
            let prefix = self.mft().record(2).ok().and_then(|r| {
                let attr = r.attr(ATTR_DATA).ok().flatten()?;
                if logfile_size == 0 {
                    return None;
                }
                self.attr_prefix(&attr, 2 * crate::journal::PAGE).ok()
            });
            match prefix {
                Some(bytes) => crate::journal::state(&bytes),
                None => crate::journal::State::Unreadable,
            }
        };

        // Free space is what the cluster map says, counted for the whole volume; a bitmap that
        // cannot be read says "unknown" (0) rather than a guess.
        let cluster_count = self.boot.cluster_count();
        let free_clusters = match self.bitmap_stream() {
            Ok(bits) => {
                let used: u64 = bits
                    .iter()
                    .take((cluster_count as usize).div_ceil(8))
                    .map(|b| b.count_ones() as u64)
                    .sum();
                cluster_count.saturating_sub(used)
            }
            Err(_) => 0,
        };

        Ok(VolumeInfo {
            label,
            serial: self.boot.serial,
            bytes_per_sector: self.boot.bytes_per_sector,
            cluster_size: self.cluster_size,
            cluster_count: self.boot.cluster_count(),
            size_bytes: self.boot.size_bytes(),
            mft_record_size: self.record_size,
            index_block_size: self.index_block_size,
            record_capacity: self.mft().record_capacity(),
            mft_lcn: self.boot.mft_lcn,
            mft_mirror_lcn: self.boot.mftmirr_lcn,
            dirty,
            logfile_size,
            journal,
            read_only: !self.dev.is_writable(),
            free_clusters,
            free_bytes: free_clusters * self.cluster_size as u64,
        })
    }

    /// The `$MFT` run list, for the checkpoint and for diagnostics.
    pub fn mft_runs(&self) -> Vec<crate::runlist::DataRun> {
        self.mft().runs().to_vec()
    }

    /// The whole `$MFT` stream as bytes (used by the session checkpoint, F-407).
    pub fn mft_stream(&self) -> Result<Vec<u8>> {
        let runs = self.mft().runs().to_vec();
        let len = crate::runlist::total_clusters(&runs) * self.cluster_size as u64;
        let mut buf = vec![0u8; len as usize];
        read_runs(self.dev.as_ref(), &runs, self.cluster_size, 0, &mut buf)?;
        Ok(buf)
    }

    /// The `$Bitmap` attribute of record 6, as a stream.
    pub fn bitmap_stream(&self) -> Result<Vec<u8>> {
        let rec = self.mft().record(6)?;
        let attr = rec
            .attr(ATTR_DATA)?
            .ok_or(Error::Corrupt("$Bitmap has no $DATA"))?;
        read_attribute_stream(self.dev.as_ref(), &attr, self.cluster_size)
    }

    pub fn bitmap_runs(&self) -> Result<Vec<crate::runlist::DataRun>> {
        let rec = self.mft().record(6)?;
        let attr = rec
            .attr(ATTR_DATA)?
            .ok_or(Error::Corrupt("$Bitmap has no $DATA"))?;
        match &attr.value {
            Value::NonResident(nr) => Ok(nr.runs.clone()),
            Value::Resident(_) => Ok(Vec::new()),
        }
    }

    /// Read a whole attribute value (resident, or non-resident without compression).
    pub fn attr_bytes(&self, a: &Attribute<'_>) -> Result<Vec<u8>> {
        read_attribute_stream(self.dev.as_ref(), a, self.cluster_size)
    }

    /// Read at most `len` bytes from the front of a stream — enough for a header, without paying
    /// for a whole 64 MiB log to look at its first page (F-610).
    pub fn attr_prefix(&self, a: &Attribute<'_>, len: usize) -> Result<Vec<u8>> {
        match &a.value {
            Value::Resident(v) => Ok(v.iter().take(len).copied().collect()),
            Value::NonResident(nr) => {
                if nr.compressed {
                    return Err(Error::Unsupported(
                        "compressed attribute needs record context",
                    ));
                }
                let want = (nr.data_size as usize).min(len);
                let mut buf = vec![0u8; want];
                read_runs(self.dev.as_ref(), &nr.runs, self.cluster_size, 0, &mut buf)?;
                Ok(buf)
            }
        }
    }

    /// `st_nlink` for a record the caller already resolved.
    ///
    /// `nlink(path)` resolves the path and then comes here; a caller that is already holding an
    /// entry (the NFS attribute reply is the one that matters) must not pay for the walk again —
    /// that walk is the part that grows with the size of the directory, and it was being paid three
    /// times per `GETATTR` through a mount (F-618).
    pub fn nlink_of(&self, record: u64) -> Result<u32> {
        let n = self.link_values(record)?.len();
        Ok(n.max(1) as u32)
    }

    /// Every `$FILE_NAME` value a record carries, following `$ATTRIBUTE_LIST` (F-229).
    ///
    /// NTFS lets a record overflow: the extra names live in extension records, and the base
    /// record's `$ATTRIBUTE_LIST` says which record holds each attribute. A reader that only looks
    /// at the base record under-counts `st_nlink` and cannot see — or drop — a hostile-looking
    /// link, so every name lookup goes through here.
    pub fn link_values(&self, record: u64) -> Result<Vec<Vec<u8>>> {
        let rec = self.record(record)?;
        let mut out = Vec::new();
        for a in rec.attrs(crate::attr::ATTR_FILE_NAME)? {
            out.push(self.attr_bytes(&a)?);
        }
        let Some(list) = rec.attr(crate::attr::ATTR_ATTRIBUTE_LIST)? else {
            return Ok(out);
        };
        let entries = crate::attr::parse_list(&self.attr_bytes(&list)?)?;
        for e in entries {
            if e.type_code != crate::attr::ATTR_FILE_NAME || e.record == record {
                continue;
            }
            let ext = self.record(e.record)?;
            for a in ext.attrs(crate::attr::ATTR_FILE_NAME)? {
                if a.id == e.id {
                    out.push(self.attr_bytes(&a)?);
                }
            }
        }
        Ok(out)
    }

    /// The record numbers an `$ATTRIBUTE_LIST` points at besides this one, in list order (F-229).
    pub fn extension_records(&self, record: u64) -> Result<Vec<u64>> {
        let rec = self.record(record)?;
        let Some(list) = rec.attr(crate::attr::ATTR_ATTRIBUTE_LIST)? else {
            return Ok(Vec::new());
        };
        let mut out: Vec<u64> = Vec::new();
        for e in crate::attr::parse_list(&self.attr_bytes(&list)?)? {
            if e.record != record && !out.contains(&e.record) {
                out.push(e.record);
            }
        }
        Ok(out)
    }

    /// The attribute flags out of `$STANDARD_INFORMATION` — where NTFS actually keeps "read-only",
    /// "hidden", "system" and "archive".
    ///
    /// This exists because `$FILE_NAME` has a *flags* field too, and it means something else
    /// (namespace and duplicate-name bookkeeping). Reading the read-only bit from the wrong one made
    /// every file we created look locked: `ls -l` printed `-r--r--r--` for a fresh 3-byte file.
    /// Nothing here guesses; `None` means the record did not say.
    pub fn file_attributes(&self, rec: &Record) -> Result<Option<u32>> {
        let Some(attr) = rec.attr(crate::attr::ATTR_STANDARD_INFORMATION)? else {
            return Ok(None);
        };
        let bytes = self.attr_bytes(&attr)?;
        if bytes.len() < 0x24 {
            return Ok(None);
        }
        Ok(Some(u32::from_le_bytes(
            bytes[0x20..0x24].try_into().unwrap_or_default(),
        )))
    }

    /// Read a file's unnamed `$DATA`, decompressing when the attribute is compressed (F-303).
    /// The four timestamps straight off `$STANDARD_INFORMATION` (F-207): no rounding, no
    /// timezone, no host clock — the on-disk values, at 100 ns resolution.
    pub fn times(&self, rec: &Record) -> Result<crate::fs::Times> {
        let attr = rec
            .attr(crate::attr::ATTR_STANDARD_INFORMATION)?
            .ok_or(Error::Corrupt("record has no $STANDARD_INFORMATION"))?;
        let bytes = self.attr_bytes(&attr)?;
        if bytes.len() < 0x20 {
            return Err(Error::Corrupt("$STANDARD_INFORMATION truncated"));
        }
        let at = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap_or_default());
        Ok(crate::fs::Times {
            created: at(0x00),
            modified: at(0x08),
            mft_modified: at(0x10),
            accessed: at(0x18),
        })
    }

    pub fn record_data(&self, rec: &Record) -> Result<Vec<u8>> {
        let data = rec.data_attr()?.ok_or(Error::NotFound)?;
        match &data.value {
            Value::Resident(v) => Ok(v.to_vec()),
            Value::NonResident(nr) => {
                if nr.compressed {
                    lznt1::decompress_stream(
                        self.dev.as_ref(),
                        &nr.runs,
                        self.cluster_size,
                        nr.compression_unit,
                        nr.data_size,
                    )
                } else {
                    // Bytes past valid-data-length are not part of the file yet, whatever the
                    // clusters happen to hold: read only up to VDL and leave the rest zero (F-305).
                    let size = nr.data_size as usize;
                    let init = nr.init_size.min(nr.data_size) as usize;
                    let mut buf = vec![0u8; size];
                    if init > 0 {
                        read_runs(
                            self.dev.as_ref(),
                            &nr.runs,
                            self.cluster_size,
                            0,
                            &mut buf[..init],
                        )?;
                    }
                    Ok(buf)
                }
            }
        }
    }

    /// Structural checks that do not touch user data (F-405, Part 1 subset).
    /// Entries of a directory identified by record number (verify walks the tree by record).
    pub fn list_entries(&self, dir: u64) -> Result<Vec<crate::fs::Entry>> {
        self.dir_entries(dir)
    }

    /// Read `len` bytes at `offset`, without materialising the whole file (F-305's sparse ranges).
    pub fn read_record_range(&self, rec: &Record, offset: u64, len: usize) -> Result<Vec<u8>> {
        let data = rec.data_attr()?.ok_or(Error::NotFound)?;
        let mut buf = vec![0u8; len];
        match &data.value {
            Value::Resident(v) => {
                let start = (offset as usize).min(v.len());
                let end = (start + len).min(v.len());
                buf[..end - start].copy_from_slice(&v[start..end]);
            }
            Value::NonResident(nr) => {
                let init = nr.init_size.min(nr.data_size);
                let end = offset + len as u64;
                if offset < init {
                    let n = (init.min(end) - offset) as usize;
                    read_runs(
                        self.dev.as_ref(),
                        &nr.runs,
                        self.cluster_size,
                        offset,
                        &mut buf[..n],
                    )?;
                }
            }
        }
        Ok(buf)
    }

    pub fn verify_basic(&self) -> Vec<(u32, String)> {
        let mut findings = Vec::new();
        // Records 0-11 are the system records we expect to be present and in use;
        // 12-15 are reserved by NTFS and carry no name on a real volume either.
        for n in 0..12u64 {
            match self.mft().record(n) {
                Ok(r) => {
                    if !r.in_use() {
                        findings.push((
                            0x1000 + n as u32,
                            format!("system record {n} is not in use"),
                        ));
                    }
                }
                Err(e) => findings.push((
                    0x2000 + n as u32,
                    format!("system record {n} unreadable: {e}"),
                )),
            }
        }
        let info = self.info();
        match info {
            Ok(i) if i.journal == crate::journal::State::NeedsReplay => findings.push((
                0x3001,
                format!(
                    "$LogFile holds records only an NTFS driver can replay ({} bytes)",
                    i.logfile_size
                ),
            )),
            Ok(i) if i.journal == crate::journal::State::Unreadable => findings.push((
                0x3004,
                format!(
                    "$LogFile is not a readable log ({} bytes): restart pages do not parse",
                    i.logfile_size
                ),
            )),
            // Our own writable session sets the bit (F-402); only a read-only look at it is a
            // finding about unfinished work.
            Ok(i) if i.dirty && self.wal.is_none() => {
                findings.push((0x3002, "volume dirty flag is set".to_string()))
            }
            Err(e) => findings.push((0x3003, format!("$Volume unreadable: {e}"))),
            _ => {}
        }
        findings
    }

    /// Make a volume with no `$LogFile` content and no dirty flag — what Part 1 fixtures look like.
    pub fn is_clean(&self) -> bool {
        match self.info() {
            Ok(i) => !i.dirty && i.journal == crate::journal::State::Empty,
            Err(_) => false,
        }
    }
}

/// Read any attribute's stream. Shared with the fixture builder.
pub fn read_attribute_stream(
    dev: &dyn BlockDevice,
    a: &Attribute<'_>,
    cluster_size: u32,
) -> Result<Vec<u8>> {
    match &a.value {
        Value::Resident(v) => Ok(v.to_vec()),
        Value::NonResident(nr) => {
            if nr.compressed {
                return Err(Error::Unsupported(
                    "compressed attribute needs record context",
                ));
            }
            let mut buf = vec![0u8; nr.data_size as usize];
            read_runs(dev, &nr.runs, cluster_size, 0, &mut buf)?;
            Ok(buf)
        }
    }
}

/// Convenience for callers that already hold attribute bytes.
pub fn attr_type_name(t: u32) -> &'static str {
    match t {
        attr::ATTR_STANDARD_INFORMATION => "$STANDARD_INFORMATION",
        attr::ATTR_ATTRIBUTE_LIST => "$ATTRIBUTE_LIST",
        attr::ATTR_FILE_NAME => "$FILE_NAME",
        attr::ATTR_OBJECT_ID => "$OBJECT_ID",
        attr::ATTR_SECURITY_DESCRIPTOR => "$SECURITY_DESCRIPTOR",
        attr::ATTR_VOLUME_NAME => "$VOLUME_NAME",
        attr::ATTR_VOLUME_INFORMATION => "$VOLUME_INFORMATION",
        attr::ATTR_DATA => "$DATA",
        attr::ATTR_INDEX_ROOT => "$INDEX_ROOT",
        attr::ATTR_INDEX_ALLOCATION => "$INDEX_ALLOCATION",
        attr::ATTR_BITMAP => "$BITMAP",
        attr::ATTR_REPARSE_POINT => "$REPARSE_POINT",
        _ => "unknown",
    }
}

/// Offset of a resident attribute's value inside an unfixed record buffer.
fn resident_value_offset(rec: &[u8], type_code: u32) -> Option<usize> {
    if rec.len() < 0x18 {
        return None;
    }
    let mut off = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;
    while off + 8 <= rec.len() {
        let t = u32::from_le_bytes(rec[off..off + 4].try_into().ok()?);
        if t == 0xFFFF_FFFF {
            return None;
        }
        let len = u32::from_le_bytes(rec[off + 4..off + 8].try_into().ok()?) as usize;
        if len < 0x18 || off + len > rec.len() {
            return None;
        }
        if t == type_code && rec[off + 8] == 0 {
            let vlen = u16::from_le_bytes([rec[off + 0x10], rec[off + 0x11]]) as usize;
            let voff = u16::from_le_bytes([rec[off + 0x14], rec[off + 0x15]]) as usize;
            return (voff + vlen <= len).then_some(off + voff);
        }
        off += len;
    }
    None
}
