//! `fs_attrs` — what `stat` sees: timestamps at full fidelity, ownership, modes, and the
//! macOS metadata that has to survive a round trip through NTFS.
//!
//! Everything here is checked on disk, not through a cache: the point of the suite is that the
//! values a Finder window shows are the values Windows will show.

use std::sync::Arc;

use ferrite_core::blockdev::MemDevice;
use ferrite_core::mkfs::{self, ImageOptions, FIXTURE_FILETIME};
use ferrite_core::txn::Wal;
use ferrite_core::Volume;

mod support;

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

/// T-207 / F-207: `birthtime` is the NTFS creation stamp; `utimensat` writes mtime at 100 ns
/// resolution and it survives a remount; reading a file does not touch its atime on disk.
#[test]
fn t_207_timestamps_full_fidelity() {
    let original = image();
    let dir = wal_dir("times");

    // The fixture stamps every record with a known creation time.
    {
        let vol = Volume::open(Arc::new(MemDevice::new(original.clone()))).expect("open ro");
        let rec = vol.record(vol.lookup("hello.txt").expect("lookup").record).expect("record");
        let times = vol.times(&rec).expect("times");
        assert_eq!(times.created, FIXTURE_FILETIME, "birthtime comes from $STANDARD_INFORMATION");
        assert_eq!(times.modified, FIXTURE_FILETIME);
        assert_eq!(times.accessed, FIXTURE_FILETIME);
    }

    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let rec = vol.record(vol.lookup("hello.txt").expect("lookup").record).expect("record");
        let before = vol.times(&rec).expect("times");

        // A value that only survives if nothing truncates to seconds or milliseconds.
        let precise = 133_000_000_000_000_001u64;
        let touched = before.patched_with(Some(precise), Some(precise + 7));
        vol.set_times("hello.txt", touched).expect("utimensat");

        let rec = vol.record(vol.lookup("hello.txt").expect("lookup").record).expect("record");
        let after = vol.times(&rec).expect("times");
        assert_eq!(after.modified, precise, "mtime keeps 100 ns precision");
        assert_eq!(after.accessed, precise + 7);
        assert_eq!(after.created, before.created, "utimensat must not rewrite birthtime");

        // Reads must not bump atime on disk: ten of them, then compare the raw record.
        let raw_before = vol.mft_record_raw(rec.number).expect("raw");
        for _ in 0..10 {
            let _ = vol.read_file("hello.txt").expect("read");
        }
        let raw_after = vol.mft_record_raw(rec.number).expect("raw");
        assert_eq!(
            support::sha256(&raw_before),
            support::sha256(&raw_after),
            "reading a file must not write to its record"
        );
        vol.set_dirty(false).expect("clean unmount");
    }

    // Remount cold: the stamps are on disk, in both the record and its directory entry.
    let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
    let rec = vol.record(vol.lookup("hello.txt").expect("lookup").record).expect("record");
    let times = vol.times(&rec).expect("times");
    assert_eq!(times.modified, 133_000_000_000_000_001);
    assert_eq!(times.created, FIXTURE_FILETIME);
    let fn_attr = rec.attr(ferrite_core::attr::ATTR_FILE_NAME).expect("attr").expect("some");
    let fn_value = vol.attr_bytes(&fn_attr).expect("value");
    let listed = u64::from_le_bytes(fn_value[0x10..0x18].try_into().expect("mtime"));
    assert_eq!(listed, times.modified, "the directory entry shows the same mtime");
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "a volume with edited times must still verify clean"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
