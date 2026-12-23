//! `core_txn` — the write path: WAL protocol, dirty flag, and the crash-state invariant.
//!
//! Every mutation in the engine is staged in a `Txn` and only becomes visible after the log
//! says so (INV-2/INV-3). These tests interrupt the transaction at the only place that matters —
//! between "log prepared" and "log committed" — and check that the volume is still the old one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mkfs::{self, ImageOptions};
use ferrite_core::txn::{ReplayReport, Wal};
use ferrite_core::volume::WritePolicy;
use ferrite_core::{Error, Result, Volume, verify};

mod support;

/// A device that starts failing writes after `fail_after` of them, the way a powered-down
/// controller stops acknowledging I/O.
struct FailingDevice {
    inner: MemDevice,
    writes: AtomicUsize,
    fail_after: usize,
}

impl FailingDevice {
    fn new(bytes: Vec<u8>, fail_after: usize) -> Self {
        Self {
            inner: MemDevice::new(bytes),
            writes: AtomicUsize::new(0),
            fail_after,
        }
    }
}

impl BlockDevice for FailingDevice {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let n = self.writes.fetch_add(1, Ordering::SeqCst);
        if n >= self.fail_after {
            return Err(Error::Io(std::io::Error::other("device went away")));
        }
        self.inner.write_at(offset, buf)
    }

    fn is_writable(&self) -> bool {
        true
    }
}

fn wal_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferrite-wal-{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn image() -> Vec<u8> {
    mkfs::build(&ImageOptions::default()).expect("image builds")
}

/// T-401: a mutation interrupted before commit leaves the before-image; after commit it leaves
/// the after-image. And the structural half: no code outside the log writes to a device.
#[test]
fn t_401_all_metadata_goes_through_wal() {
    let original = image();

    // (a) interrupted before commit: the log was prepared, the device refused the apply.
    let dir = wal_dir("t401-abort");
    let dev = Arc::new(FailingDevice::new(original.clone(), 0));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let err = vol.set_dirty(true).expect_err("apply must fail");
        assert!(
            matches!(err, Error::Io(_)),
            "expected I/O failure, got {err:?}"
        );
    }
    // Reopen: the log still holds the before-image, so the volume is the old one again.
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    assert!(
        !vol.info().expect("info").dirty,
        "interrupted mutation must leave the old state"
    );
    assert_eq!(
        dev.snapshot(),
        original,
        "the volume must be byte-identical to its before-state"
    );

    // (b) committed: the after-image is on disk and the log is empty.
    let dir = wal_dir("t401-commit");
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    vol.set_dirty(true).expect("commit");
    assert!(vol.info().expect("info").dirty);
    drop(vol);
    let after = dev.snapshot();
    assert_ne!(
        after, original,
        "commit must change exactly the record it staged"
    );
    // Since F-623 the log reuses a pool of slot files and an append-only marker, so the check is
    // that no per-transaction log is left behind and nothing is waiting to be replayed.
    let left: Vec<String> = std::fs::read_dir(&dir)
        .expect("list wal")
        .map(|e| e.expect("entry").file_name().to_string_lossy().to_string())
        .filter(|n| {
            n.strip_suffix(".wal")
                .is_some_and(|stem| stem.parse::<u64>().is_ok())
                || n.ends_with(".ok")
        })
        .collect();
    assert!(
        left.is_empty(),
        "a committed transaction leaves no per-transaction log behind, found {left:?}",
    );

    // (c) structural: the raw write API is only reachable from the log and the builder.
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&src).expect("src dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // Allowed: the log itself, the device layer, the image builder, and checkpoint restore.
        // The last one is deliberate: rollback has to work when the volume cannot be mounted at
        // all, so it writes metadata verbatim rather than through a session transaction.
        if matches!(name, "txn.rs" | "blockdev.rs" | "mkfs.rs" | "checkpoint.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read source");
        if text.contains(".write_at(") {
            offenders.push(name.to_string());
        }
    }
    assert!(
        offenders.is_empty(),
        "these modules bypass the WAL with a raw write: {offenders:?}",
    );
}

/// T-402: `VOLUME_DIRTY` is set by the first write, cleared by a clean unmount, and left set
/// when the session dies — which is exactly what the next reader (Windows or us) acts on.
#[test]
fn t_402_dirty_flag_lifecycle() {
    let original = image();
    let dir = wal_dir("t402");

    // Clean volume to begin with.
    let dev = Arc::new(MemDevice::new(original.clone()));
    assert!(
        !Volume::open(dev.clone())
            .expect("open ro")
            .info()
            .expect("info")
            .dirty,
        "fixture starts clean"
    );

    // First write sets it.
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    vol.set_dirty(true).expect("set dirty");
    assert!(vol.info().expect("info").dirty);
    drop(vol);

    // A reader that never saw our handle still sees it: the bit is on disk.
    let reader = Volume::open(dev.clone()).expect("reopen ro");
    assert!(
        reader.info().expect("info").dirty,
        "crash must leave the dirty flag set"
    );
    assert!(!reader.is_clean());
    drop(reader);

    // Clean unmount clears it, and clearing is idempotent.
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");
    vol.close_clean().expect("clean unmount");
    let reader = Volume::open(dev.clone()).expect("reopen ro");
    assert!(
        !reader.info().expect("info").dirty,
        "clean unmount must clear the flag"
    );
    drop(reader);

    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");
    vol.set_dirty(false).expect("second clear must be a no-op");
}

/// The log is a durable sidecar: replay of an empty log is a no-op and never touches the volume.
#[test]
fn t_401_replay_of_empty_log_is_a_no_op() {
    let original = image();
    let dir = wal_dir("t401-empty");
    let wal = Wal::open(&dir).expect("wal");
    let dev = MemDevice::new(original.clone());
    assert_eq!(wal.replay(&dev).expect("replay"), ReplayReport::default());
    assert_eq!(dev.snapshot(), original);
}

/// T-407: the first write of a session is preceded by a checkpoint, and rollback restores the
/// pre-session metadata exactly — even after damage the per-transaction log cannot undo.
#[test]
fn t_407_checkpoint_and_rollback() {
    use ferrite_core::checkpoint::Checkpoint;

    let original = image();
    let dir = wal_dir("t407");
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

    let ckpt = Checkpoint::open(dir.join("checkpoint"));
    assert!(
        ckpt.ensure(&vol).expect("checkpoint"),
        "first session must write one"
    );
    assert!(
        !ckpt.ensure(&vol).expect("checkpoint"),
        "a second call must not rewrite it"
    );

    vol.set_dirty(true).expect("first write");

    // Damage that bypasses the log entirely: a boot sector full of 0xFF.
    dev.write_at(0, &[0xFFu8; 512]).expect("smash");
    drop(vol);
    assert!(
        Volume::open(dev.clone()).is_err(),
        "a smashed boot sector must not mount"
    );

    let report = ckpt.restore(dev.as_ref()).expect("rollback");
    assert!(report.boot_bytes > 0 && report.mft_bytes > 0 && report.bitmap_bytes > 0);
    assert_eq!(
        dev.snapshot(),
        original,
        "rollback must reproduce the pre-session metadata"
    );

    let vol = Volume::open(dev.clone()).expect("mount after rollback");
    assert!(
        vol.verify_basic().is_empty(),
        "a rolled-back volume must verify clean: {:?}",
        vol.verify_basic()
    );
    assert!(
        !vol.info().expect("info").dirty,
        "rollback also reverts the dirty flag"
    );
}

/// T-403: content in `$LogFile` means Windows owes us a replay. We refuse to write, the override
/// is recorded in the session log, and not one byte of `$LogFile` is ever touched.
#[test]
fn t_403_logfile_guard_never_truncates() {
    use ferrite_core::attr::{ATTR_DATA, Value};

    let img = mkfs::build(&ImageOptions {
        busy_logfile: true,
        ..ImageOptions::default()
    })
    .expect("busy fixture builds");

    // Locate the logfile's extents from the read-only view so we can hash exactly them.
    let ro = Volume::open(Arc::new(MemDevice::new(img.clone()))).expect("open ro");
    let info = ro.info().expect("info");
    assert!(
        info.logfile_size > 0,
        "fixture must have a non-empty $LogFile"
    );
    let cs = info.cluster_size as u64;
    let rec = ro.record(2).expect("$LogFile record");
    let data = rec
        .attr(ATTR_DATA)
        .expect("attr")
        .expect("$LogFile has $DATA");
    let runs = match &data.value {
        Value::NonResident(nr) => nr.runs.clone(),
        Value::Resident(_) => panic!("fixture logfile must be non-resident"),
    };
    drop(ro);

    let mut ranges = Vec::new();
    for r in &runs {
        if let Some(lcn) = r.lcn {
            ranges.push((lcn * cs, r.length * cs));
        }
    }
    assert!(!ranges.is_empty());
    let logfile_bytes = |image: &[u8]| -> [u8; 32] {
        let mut flat = Vec::new();
        for (off, len) in &ranges {
            flat.extend_from_slice(&image[*off as usize..(*off + *len) as usize]);
        }
        support::sha256(&flat)
    };
    let before = logfile_bytes(&img);

    // Default policy: refuse, with a reason that names the cause.
    let dir = wal_dir("t403");
    let dev = Arc::new(MemDevice::new(img.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    match Volume::open_rw(dev.clone(), wal) {
        Err(Error::Refused(reason)) => {
            assert!(
                reason.contains("$LogFile"),
                "reason must name the logfile: {reason}"
            );
        }
        Ok(_) => panic!("expected a refusal, got a mounted volume"),
        Err(e) => panic!("expected Error::Refused, got {e:?}"),
    }
    assert_eq!(dev.snapshot(), img, "a refusal must not write anything");

    // Override: mounts RW, records the decision, leaves the logfile alone.
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw_with_policy(
        dev.clone(),
        wal.clone(),
        WritePolicy {
            allow_busy_logfile: true,
            ..WritePolicy::default()
        },
    )
    .expect("override mounts");
    vol.set_dirty(true).expect("first write");
    drop(vol);

    let lines = wal.session_log().expect("session log");
    assert!(
        lines.iter().any(|l| l.contains("$LogFile is unreadable")),
        "the override must be in the session log: {lines:?}",
    );

    let after = dev.snapshot();
    assert_eq!(
        logfile_bytes(&after),
        before,
        "$LogFile bytes must be untouched"
    );

    // The only bytes that changed are inside one record (the dirty flag).
    let changed = after.iter().zip(img.iter()).filter(|(a, b)| a != b).count();
    assert!(
        changed > 0 && changed <= 1024,
        "exactly one record may have changed, got {changed} bytes",
    );

    // And the volume still reports the pending Windows replay.
    let reread = Volume::open(Arc::new(MemDevice::new(after))).expect("reopen ro");
    assert!(reread.info().expect("info").logfile_size > 0);
    assert!(reread.info().expect("info").dirty);
}

/// A workload of five transactions, each one a distinct kind of mutation.
fn workload(vol: &Volume) -> Vec<String> {
    use ferrite_core::write::Writer;
    let w = Writer::new(vol);
    let big: Vec<u8> = (0..9000u32).map(|i| (i % 97) as u8).collect();
    let mut log = Vec::new();
    w.create_file("", "a.txt", b"one").expect("create a");
    log.push("create a.txt=one".to_string());
    w.append("a.txt", b"-two").expect("append");
    log.push("append".to_string());
    w.create_file("", "big.bin", &big).expect("create big");
    log.push("create big.bin".to_string());
    w.truncate("a.txt", 3).expect("truncate");
    log.push("truncate a.txt=3".to_string());
    w.unlink("big.bin").expect("unlink");
    log.push("unlink big.bin".to_string());
    log
}

/// What a reader can observe: every visible name with its bytes, plus cluster usage.
fn signature(vol: &Volume) -> (Vec<(String, Vec<u8>)>, u64) {
    let mut files = Vec::new();
    for entry in vol.list("").expect("list") {
        if entry.is_dir {
            files.push((entry.name.clone(), vec![]));
            continue;
        }
        let data = vol.read_file(&entry.name).expect("read visible file");
        files.push((entry.name, data));
    }
    files.sort();

    let bm = vol.bitmap_stream().expect("bitmap");
    let info = vol.info().expect("info");
    let used = (0..info.cluster_count)
        .filter(|l| bm[(*l / 8) as usize] & (1 << (*l % 8)) != 0)
        .count() as u64;
    (files, used)
}

/// An image whose root index is still inline (v1 insert path) with enough `$MFT` records free.
fn mutable_image() -> Vec<u8> {
    use ferrite_core::mkfs::Node;
    let filler: Vec<Node> = (0..40)
        .map(|i| Node::file(&format!("f{i:03}.dat"), "x"))
        .collect();
    mkfs::build(&ImageOptions {
        tree: vec![Node::dir("filler", filler)],
        ..ImageOptions::default()
    })
    .expect("image builds")
}

/// T-404: cut the power at every write barrier of a create/append/truncate/unlink workload.
/// Every run must mount afterwards, and land exactly on a state the workload passed through.
#[test]
fn t_404_crash_replay_three_state() {
    let original = mutable_image();

    // Model: run the whole workload without interference and record each state it visited.
    let model_dir = wal_dir("t404-model");
    let model_dev = Arc::new(MemDevice::new(original.clone()));
    let model_wal = Arc::new(Wal::open(&model_dir).expect("wal"));
    let model_vol = Volume::open_rw(model_dev.clone(), model_wal).expect("open rw");
    let mut states = vec![signature(&model_vol)];
    {
        use ferrite_core::write::Writer;
        let w = Writer::new(&model_vol);
        let big: Vec<u8> = (0..9000u32).map(|i| (i % 97) as u8).collect();
        w.create_file("", "a.txt", b"one").expect("create a");
        states.push(signature(&model_vol));
        w.append("a.txt", b"-two").expect("append");
        states.push(signature(&model_vol));
        w.create_file("", "big.bin", &big).expect("create big");
        states.push(signature(&model_vol));
        w.truncate("a.txt", 3).expect("truncate");
        states.push(signature(&model_vol));
        w.unlink("big.bin").expect("unlink");
        states.push(signature(&model_vol));
    }
    drop(model_vol);
    let total_writes = {
        // The number of barriers the workload hits, measured on an unconstrained device.
        let counting = Arc::new(FailingDevice::new(original.clone(), usize::MAX));
        let dir = wal_dir("t404-count");
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(counting.clone(), wal).expect("open rw");
        workload(&vol);
        drop(vol);
        counting.writes.load(Ordering::SeqCst)
    };
    assert!(
        total_writes >= 5,
        "the workload must cross several barriers, got {total_writes}"
    );

    for crash_at in 0..=total_writes {
        // Fresh volume, fresh log, power cut after `crash_at` device writes.
        let dir = wal_dir(&format!("t404-{crash_at}"));
        let dev = Arc::new(FailingDevice::new(original.clone(), crash_at));
        {
            let wal = Arc::new(Wal::open(&dir).expect("wal"));
            let Ok(vol) = Volume::open_rw(dev.clone(), wal) else {
                continue;
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                workload(&vol);
            }));
        }
        let crashed = dev.inner.snapshot();

        // Power on: a new device over the crashed bytes, and a new handle over the same log.
        let rebooted = Arc::new(MemDevice::new(crashed));
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(rebooted.clone(), wal)
            .unwrap_or_else(|e| panic!("crash at {crash_at}: volume must mount after replay: {e}"));

        let seen = signature(&vol);
        assert!(
            states.contains(&seen),
            "crash at {crash_at} landed outside every state the workload visited: {seen:?}",
        );
        assert!(
            vol.verify_basic().is_empty(),
            "crash at {crash_at} left structural damage: {:?}",
            vol.verify_basic(),
        );
    }
}

/// A device whose writes sit in a buffer until a sync moves them down, the way a drive with a
/// volatile write cache behaves. Dropping the buffer is a power cut.
struct VolatileDevice {
    disk: MemDevice,
    pending: std::sync::Mutex<std::collections::BTreeMap<u64, Vec<u8>>>,
    syncing: AtomicBool,
}

impl VolatileDevice {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            disk: MemDevice::new(bytes),
            pending: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            syncing: AtomicBool::new(true),
        }
    }

    fn set_syncing(&self, on: bool) {
        self.syncing.store(on, Ordering::SeqCst);
    }

    /// The bytes that would survive a power cut right now.
    fn powered_off(&self) -> Vec<u8> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.disk.snapshot()
    }
}

impl BlockDevice for VolatileDevice {
    fn len(&self) -> u64 {
        self.disk.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.disk.read_at(offset, buf)?;
        // Reads see the buffer too: the drive is consistent, just not yet durable.
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let end = offset + buf.len() as u64;
        let mut covered: u64 = offset;
        for (at, bytes) in pending.range(..end) {
            let at = *at;
            let stop = (at + bytes.len() as u64).min(end);
            if stop <= covered {
                continue;
            }
            let from = covered.max(at);
            let skip = (from - at) as usize;
            let n = (stop - from) as usize;
            buf[(from - offset) as usize..(from - offset) as usize + n]
                .copy_from_slice(&bytes[skip..skip + n]);
            covered = stop;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(offset, buf.to_vec());
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        if !self.syncing.load(Ordering::SeqCst) {
            return Ok(()); // a lost flush
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (offset, bytes) in std::mem::take(&mut *pending) {
            self.disk.write_at(offset, &bytes)?;
        }
        Ok(())
    }

    fn is_writable(&self) -> bool {
        true
    }
}

/// T-306 / F-306: a committed-and-synced write survives power loss; a write whose sync was lost
/// leaves the previous state, never a half-applied one.
#[test]
fn t_306_durability_barriers() {
    use ferrite_core::write::Writer;

    let original = image();
    let dev = Arc::new(VolatileDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(wal_dir("durable")).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let w = Writer::new(&vol);

    // Write, then ask for the barrier the way a client's fsync does.
    w.create_file("", "durable.bin", b"first version")
        .expect("create");
    vol.sync().expect("explicit fsync");

    // Power cut: the buffer is gone.
    let after_fsync = dev.powered_off();
    {
        let vol = Volume::open(Arc::new(MemDevice::new(after_fsync.clone()))).expect("remount");
        assert_eq!(
            vol.read_file("durable.bin").expect("read"),
            b"first version"
        );
        let findings = verify::verify_deep(&vol);
        assert!(
            !findings.iter().any(verify::is_blocking),
            "a synced volume must verify structurally clean (the dirty bit after a power cut is \
             the point, and is not structural damage): {findings:?}"
        );
    }

    // A device that drops flushes must leave the old bytes — not half of them — and must still
    // verify clean when it comes back.
    let dev2 = Arc::new(VolatileDevice::new(after_fsync.clone()));
    dev2.set_syncing(false);
    let wal2 = Arc::new(Wal::open(wal_dir("durable-3")).expect("wal"));
    // The volume was left dirty by the power cut above, with no marker of ours in this fresh log
    // directory: mounting it again is an explicit override, not an accident (F-107).
    let vol2 = Volume::open_rw_with_policy(
        dev2.clone(),
        wal2.clone(),
        ferrite_core::volume::WritePolicy {
            allow_dirty: true,
            ..Default::default()
        },
    )
    .expect("open rw under override");
    let w3 = Writer::new(&vol2);
    w3.append("durable.bin", b" lost update")
        .expect("append onto volatile cache");
    vol2.sync().expect("fsync that the hardware ignored");
    let survived = dev2.powered_off();
    let vol3 = Volume::open(Arc::new(MemDevice::new(survived))).expect("remount after loss");
    let content = vol3.read_file("durable.bin").expect("read");
    assert_eq!(
        content, b"first version",
        "an unsynced write must not appear"
    );
    let lost = verify::verify_deep(&vol3);
    assert!(
        !lost.iter().any(verify::is_blocking),
        "a volume that lost an unflushed write must still be structurally sound: {lost:?}"
    );
    vol.close_clean().expect("clean unmount");
    vol2.close_clean().expect("clean unmount");
}

#[test]
fn t_408_fail_stop_readonly() {
    use ferrite_core::write::Writer;

    let mut bytes = image();
    let dev = Arc::new(MemDevice::new(bytes.clone()));
    let wal = Arc::new(Wal::open(wal_dir("failstop")).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let w = Writer::new(&vol);
    w.create_file("", "target.bin", b"hello fail-stop")
        .expect("create");
    w.append("target.bin", b"!")
        .expect("append before the fault");
    assert!(!vol.is_fail_stopped());

    // Corrupt the file's own record behind the handle's back: its signature is gone, so the next
    // mutation that loads it hits structural corruption mid-session.
    let entry = vol.lookup("target.bin").expect("lookup");
    let rec_off = vol.mft_record_offset(entry.record).expect("offset");
    bytes = dev.snapshot();
    bytes[rec_off as usize..rec_off as usize + 4].copy_from_slice(b"BAAD");
    dev.write_at(0, &bytes).expect("inject");

    let err = w.append("target.bin", b"more").expect_err("must refuse");
    assert_eq!(err.errno(), 5, "fail-stop is EIO: {err}");
    assert!(matches!(err, Error::Fault { .. }), "{err}");
    assert!(
        vol.is_fail_stopped(),
        "a corruption seen by a write must stop the handle"
    );
    let (code, detail) = vol.fault().expect("fault recorded");
    assert_eq!(
        code, "record magic is not FILE",
        "the surfaced code names the defect: {detail}"
    );

    // Every later write is refused up front, and writes nothing.
    let after_fault = dev.snapshot();
    for attempt in [
        w.create_file("", "other.bin", b"x").map(|_| ()),
        w.unlink("target.bin"),
        w.truncate("target.bin", 0),
    ] {
        let e = attempt.expect_err("fail-stopped handle must refuse writes");
        assert!(
            matches!(e, Error::Fault { .. }),
            "sticky fault, not a fresh error: {e}"
        );
        assert_eq!(e.errno(), 5);
    }
    assert_eq!(
        dev.snapshot(),
        after_fault,
        "a fail-stopped handle must not touch the disk"
    );

    // Reads still serve what is still trustworthy: the directory index and volume metadata.
    assert!(
        vol.lookup("target.bin").is_ok(),
        "lookup is a read and keeps working"
    );
    assert_eq!(
        vol.info().expect("info").label.as_deref(),
        Some("FerriteTest")
    );
}

/// A cheap order-sensitive digest, so "not one byte changed" is asserted without pulling in a
/// hashing crate.
fn digest(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01b3)
    }) ^ bytes.len() as u64
}

/// T-107: each hazard mounts read-only with its own reason code, a refused mount writes nothing
/// at all, and the explicit override mounts RW and records the decision.
#[test]
fn t_107_dirty_guards_mount_ro_no_write() {
    use ferrite_core::mkfs::Node;
    use ferrite_core::volume::Refusal;

    // Three volumes, one hazard each.
    let dirty_img = mkfs::build(&ImageOptions {
        dirty: true,
        ..ImageOptions::default()
    })
    .expect("dirty fixture");

    let busy_img = mkfs::build(&ImageOptions {
        busy_logfile: true,
        ..ImageOptions::default()
    })
    .expect("busy-logfile fixture");

    let hibernated_img = mkfs::build(&ImageOptions {
        tree: vec![Node::file("hiberfil.sys", "a sleeping Windows session")],
        ..ImageOptions::default()
    })
    .expect("hibernation fixture");

    let cases = [
        ("dirty", &dirty_img, Refusal::Dirty),
        ("busy", &busy_img, Refusal::BusyLogFile),
        ("hibernated", &hibernated_img, Refusal::Hibernated),
    ];

    let mut messages: Vec<String> = Vec::new();
    for (tag, img, reason) in &cases {
        let before = digest(img);
        let dev = Arc::new(MemDevice::new((*img).clone()));
        let wal = Arc::new(Wal::open(wal_dir(&format!("t107-{tag}"))).expect("wal"));

        let err = Volume::open_rw(dev.clone(), wal.clone())
            .err()
            .unwrap_or_else(|| panic!("{tag}: a hazard must not mount read-write"));
        let text = err.to_string();
        assert!(
            text.contains(reason.detail()),
            "{tag}: refusal must name its hazard ({:?}), got {text}",
            reason.code(),
        );
        messages.push(text);

        // Nothing was written: not a replay, not a dirty bit, not the session marker.
        assert_eq!(
            digest(&dev.snapshot()),
            before,
            "{tag}: a refused mount must not touch the image",
        );
        assert!(
            !wal.mounted(),
            "{tag}: a refused mount must not claim the volume"
        );
        assert_eq!(
            wal.pending().expect("pending"),
            0,
            "{tag}: a refused mount stages no transaction"
        );

        // Read-only still works: the hazard blocks writing, never reading.
        let ro = Volume::open(dev.clone()).expect("read-only mount");
        assert!(
            !ro.list("").expect("list").is_empty(),
            "{tag}: reading still works"
        );
        assert!(matches!(ro.set_dirty(true), Err(Error::ReadOnly)), "{tag}");
    }

    messages.sort();
    messages.dedup();
    assert_eq!(
        messages.len(),
        3,
        "each hazard gets its own reason: {messages:?}"
    );

    // The override mounts RW, says so in the session log, and the session is real.
    let dev = Arc::new(MemDevice::new(dirty_img.clone()));
    let wal = Arc::new(Wal::open(wal_dir("t107-override")).expect("wal"));
    let vol = Volume::open_rw_with_policy(
        dev.clone(),
        wal.clone(),
        WritePolicy {
            allow_dirty: true,
            ..Default::default()
        },
    )
    .expect("override mounts");
    {
        use ferrite_core::write::Writer;
        Writer::new(&vol)
            .create_file("", "after-override.txt", b"written under protest")
            .expect("write under override");
    }
    let log = wal.session_log().expect("session log");
    assert!(
        log.iter()
            .any(|l| l.contains("dirty-flag override accepted")),
        "the override must be logged: {log:?}"
    );
    vol.close_clean().expect("clean unmount");

    let after = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("reopen");
    assert!(
        !after.info().expect("info").dirty,
        "clean close clears the bit"
    );
    assert_eq!(
        after.read_file("after-override.txt").expect("read"),
        b"written under protest"
    );
}

/// T-616 / F-616: a loose commit puts the bytes on the device without a journal entry, and the next
/// ordinary commit makes everything before it durable in one flush.
///
/// This is the engine half of the NFS `UNSTABLE` write. The point is the pair: the loose write is
/// readable immediately (the client may read what it has not committed yet), and it is *not* in the
/// WAL, so a 4 KiB write costs a write instead of a prepare-flush-clear cycle.
#[test]
fn t_616_a_loose_write_is_visible_and_leaves_the_log_alone() {
    let dir = std::env::temp_dir().join(format!("ferrite-loose-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let wal_dir = dir.join("wal");

    let image = mkfs::build(&ImageOptions {
        size_bytes: 4 << 20,
        ..Default::default()
    })
    .expect("image");
    let dev = MemDevice::new(image);
    let wal = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(Arc::new(dev), wal).expect("open");

    // A durable create, so the file exists and the volume is dirty.
    ferrite_core::write::Writer::new(&vol)
        .create_file("/", "bit.bin", b"")
        .expect("create");

    let before = std::fs::read_dir(&wal_dir).expect("wal dir").count();
    let loose = ferrite_core::write::Writer::new_loose(&vol);
    loose
        .overwrite_at("/bit.bin", 0, b"quarter")
        .expect("loose write");
    loose
        .overwrite_at("/bit.bin", 7, b" more")
        .expect("loose write");

    // Visible to every reader through the volume, with no commit in between.
    assert_eq!(vol.read_file("/bit.bin").expect("read"), b"quarter more");
    assert_eq!(
        std::fs::read_dir(&wal_dir).expect("wal dir").count(),
        before,
        "a loose write must not leave anything in the log to clean up"
    );

    // One ordinary commit after it drains the log back to empty, and the volume verifies.
    ferrite_core::write::Writer::new(&vol)
        .overwrite_at("/bit.bin", 12, b"!")
        .expect("durable write");
    assert_eq!(
        std::fs::read_dir(&wal_dir).expect("wal dir").count(),
        before,
        "the durable commit leaves the log as empty as it found it"
    );
    assert_eq!(
        vol.wal()
            .expect("a writable volume has a log")
            .pending()
            .expect("pending"),
        0,
        "nothing is waiting to be replayed"
    );
    assert_eq!(vol.read_file("/bit.bin").expect("read"), b"quarter more!");
    vol.set_dirty(false).expect("close clean");
    assert!(
        vol.is_clean(),
        "a session that ends after a loose write is clean"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-623 / F-623: a commit creates no file and deletes no file.
///
/// Before the pool, every transaction created `<seq>.wal`, created `<seq>.ok` and unlinked both —
/// three directory operations and two directory barriers per commit, 1.85 ms of the 2.24 ms a durable
/// create cost on a file-backed volume. The log now lays its files out once and rewrites them, so a
/// commit touches nothing in the directory at all; recovery still rolls back what was never committed.
#[test]
fn t_623_a_commit_leaves_the_log_directory_untouched() {
    let dir = wal_dir("t623");
    let dev = Arc::new(MemDevice::new(image()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let device: &dyn BlockDevice = dev.as_ref();

    let listing = || -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("list")
            .map(|e| e.expect("entry").file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    };

    // The layout is built when the log opens, and never grows afterwards.
    let laid_out = listing();
    assert!(
        laid_out.iter().any(|n| n == "committed"),
        "the marker exists before any commit: {laid_out:?}"
    );
    assert!(
        laid_out.iter().filter(|n| n.starts_with("slot")).count() >= 8,
        "the slots exist before any commit: {laid_out:?}"
    );

    let baseline = vol.list("/").expect("list").len();
    for n in 0..50 {
        ferrite_core::write::Writer::new(&vol)
            .create_file("/", &format!("p{n:03}.bin"), b"x")
            .expect("create");
    }

    assert_eq!(
        listing(),
        laid_out,
        "fifty commits left the log directory exactly as it was"
    );
    assert_eq!(
        wal.pending().expect("pending"),
        0,
        "nothing waits for recovery"
    );

    // And the marker really is the record of those commits: rolling back nothing is a no-op, and
    // the volume still holds every file.
    let report = wal.replay(device).expect("replay");
    assert_eq!(
        report.rolled_back, 0,
        "committed transactions are not rolled back"
    );
    assert_eq!(
        vol.list("/").expect("list").len(),
        baseline + 50,
        "all files survive"
    );

    // A transaction that never commits is still undone: stage one, apply it by hand the way a crash
    // between prepare and mark would leave it, and let recovery put the bytes back.
    let before = dev.snapshot();
    let mut txn = wal.begin(device);
    let offset = 0x4000u64;
    let scrambled = vec![0x5Au8; 512];
    txn.write(offset, &scrambled).expect("stage");
    txn.prepare_for_test().expect("prepare");
    device
        .write_at(offset, &scrambled)
        .expect("apply like a crash");
    drop(txn);

    let report = wal.replay(device).expect("replay the crash");
    assert_eq!(
        report.rolled_back, 1,
        "the uncommitted transaction is undone"
    );
    assert_eq!(
        dev.snapshot(),
        before,
        "every byte the crashed transaction touched is back"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-624 (F-624): metadata a mount commits is promised only at `Volume::sync`, and a crash before
/// that promise rolls it back instead of leaving a repair to do.
///
/// NFSv3 says exactly what a create has to guarantee: nothing, until `COMMIT`. Paying a device
/// barrier per create made a folder copy cost 0.48 ms of promise it never asked for. The journal
/// record is still written and `fsync`ed first, so dropping the volume in this state is the same
/// crash the log already knows how to undo.
#[test]
fn t_624_metadata_is_promised_only_when_the_caller_says_so() {
    let dir = wal_dir("t624");
    let dev = Arc::new(MemDevice::new(image()));

    // (a) deferred creates that are never promised are rolled back, not repaired.
    let baseline = {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("open rw");
        let n = vol.list("/").expect("list").len();
        drop(vol);
        n
    };
    let created = {
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        vol.defer_metadata(true);
        for n in 0..3 {
            vol.create_file("/", &format!("never{n}.bin"), b"x")
                .expect("create");
        }
        assert_eq!(
            vol.list("/").expect("list").len(),
            baseline + 3,
            "all three are here"
        );
        assert!(
            wal.pending().expect("pending") > 0,
            "three commits wait for the promise"
        );
        // Dropped without `sync`: what a crash between the create and the client's COMMIT leaves.
        vol.list("/").expect("list").len()
    };
    assert_eq!(created, baseline + 3);

    let wal = Arc::new(Wal::open(&dir).expect("wal after the crash"));
    assert!(
        wal.pending().expect("pending") > 0,
        "the journal still explains the dirty volume"
    );
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw over the crash");
    assert_eq!(
        vol.list("/").expect("list").len(),
        baseline,
        "the unpromised creates were rolled back"
    );

    // (b) the same creates, promised, survive the same crash.
    for n in 0..3 {
        vol.create_file("/", &format!("kept{n}.bin"), b"y")
            .expect("create");
    }
    vol.sync().expect("promise");
    assert_eq!(
        wal.pending().expect("pending"),
        0,
        "the promise settled every commit"
    );
    drop(vol);

    let wal = Arc::new(Wal::open(&dir).expect("wal after the second crash"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let names: Vec<String> = vol
        .list("/")
        .expect("list")
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        names.len(),
        baseline + 3,
        "what was promised is still there: {names:?}"
    );
    assert!(
        (0..3).all(|n| names.iter().any(|k| *k == format!("kept{n}.bin"))),
        "the promised names are there: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.starts_with("never")),
        "and the unpromised ones are not: {names:?}"
    );

    // (c) a caller that never asks for deferral still gets a promise per mutation.
    vol.defer_metadata(false);
    vol.create_file("/", "durable.bin", b"z").expect("create");
    assert_eq!(
        wal.pending().expect("pending"),
        0,
        "an ordinary mutation is durable before it returns"
    );
    vol.close_clean().ok();
    let _ = std::fs::remove_dir_all(&dir);
}
