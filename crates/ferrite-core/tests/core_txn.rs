//! `core_txn` — the write path: WAL protocol, dirty flag, and the crash-state invariant.
//!
//! Every mutation in the engine is staged in a `Txn` and only becomes visible after the log
//! says so (INV-2/INV-3). These tests interrupt the transaction at the only place that matters —
//! between "log prepared" and "log committed" — and check that the volume is still the old one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mkfs::{self, ImageOptions};
use ferrite_core::txn::{ReplayReport, Wal};
use ferrite_core::volume::WritePolicy;
use ferrite_core::{Error, Result, Volume};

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
        Self { inner: MemDevice::new(bytes), writes: AtomicUsize::new(0), fail_after }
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
        let err = vol.set_dirty(true).err().expect("apply must fail");
        assert!(matches!(err, Error::Io(_)), "expected I/O failure, got {err:?}");
    }
    // Reopen: the log still holds the before-image, so the volume is the old one again.
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    assert!(!vol.info().expect("info").dirty, "interrupted mutation must leave the old state");
    assert_eq!(dev.snapshot(), original, "the volume must be byte-identical to its before-state");

    // (b) committed: the after-image is on disk and the log is empty.
    let dir = wal_dir("t401-commit");
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    vol.set_dirty(true).expect("commit");
    assert!(vol.info().expect("info").dirty);
    drop(vol);
    let after = dev.snapshot();
    assert_ne!(after, original, "commit must change exactly the record it staged");
    assert_eq!(
        std::fs::read_dir(&dir).expect("list wal").count(),
        0,
        "a committed transaction leaves no log behind",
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
    assert!(!Volume::open(dev.clone()).expect("open ro").info().expect("info").dirty, "fixture starts clean");

    // First write sets it.
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    vol.set_dirty(true).expect("set dirty");
    assert!(vol.info().expect("info").dirty);
    drop(vol);

    // A reader that never saw our handle still sees it: the bit is on disk.
    let reader = Volume::open(dev.clone()).expect("reopen ro");
    assert!(reader.info().expect("info").dirty, "crash must leave the dirty flag set");
    assert!(!reader.is_clean());
    drop(reader);

    // Clean unmount clears it, and clearing is idempotent.
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");
    vol.close_clean().expect("clean unmount");
    let reader = Volume::open(dev.clone()).expect("reopen ro");
    assert!(!reader.info().expect("info").dirty, "clean unmount must clear the flag");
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
    assert!(ckpt.ensure(&vol).expect("checkpoint"), "first session must write one");
    assert!(!ckpt.ensure(&vol).expect("checkpoint"), "a second call must not rewrite it");

    vol.set_dirty(true).expect("first write");

    // Damage that bypasses the log entirely: a boot sector full of 0xFF.
    dev.write_at(0, &[0xFFu8; 512]).expect("smash");
    drop(vol);
    assert!(Volume::open(dev.clone()).is_err(), "a smashed boot sector must not mount");

    let report = ckpt.restore(dev.as_ref()).expect("rollback");
    assert!(report.boot_bytes > 0 && report.mft_bytes > 0 && report.bitmap_bytes > 0);
    assert_eq!(dev.snapshot(), original, "rollback must reproduce the pre-session metadata");

    let vol = Volume::open(dev.clone()).expect("mount after rollback");
    assert!(vol.verify_basic().is_empty(), "a rolled-back volume must verify clean: {:?}", vol.verify_basic());
    assert!(!vol.info().expect("info").dirty, "rollback also reverts the dirty flag");
}

/// T-403: content in `$LogFile` means Windows owes us a replay. We refuse to write, the override
/// is recorded in the session log, and not one byte of `$LogFile` is ever touched.
#[test]
fn t_403_logfile_guard_never_truncates() {
    use ferrite_core::attr::{Value, ATTR_DATA};

    let img = mkfs::build(&ImageOptions { busy_logfile: true, ..ImageOptions::default() })
        .expect("busy fixture builds");

    // Locate the logfile's extents from the read-only view so we can hash exactly them.
    let ro = Volume::open(Arc::new(MemDevice::new(img.clone()))).expect("open ro");
    let info = ro.info().expect("info");
    assert!(info.logfile_size > 0, "fixture must have a non-empty $LogFile");
    let cs = info.cluster_size as u64;
    let rec = ro.record(2).expect("$LogFile record");
    let data = rec.attr(ATTR_DATA).expect("attr").expect("$LogFile has $DATA");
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
            assert!(reason.contains("$LogFile"), "reason must name the logfile: {reason}");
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
        WritePolicy { allow_busy_logfile: true, ..WritePolicy::default() },
    )
    .expect("override mounts");
    vol.set_dirty(true).expect("first write");
    drop(vol);

    let lines = wal.session_log().expect("session log");
    assert!(
        lines.iter().any(|l| l.contains("logfile override")),
        "the override must be in the session log: {lines:?}",
    );

    let after = dev.snapshot();
    assert_eq!(logfile_bytes(&after), before, "$LogFile bytes must be untouched");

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
