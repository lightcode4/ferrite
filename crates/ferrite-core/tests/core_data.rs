//! `core_data` — the mutation path: create, append, truncate, unlink (T-302 groundwork).

use std::sync::Arc;

use ferrite_core::blockdev::MemDevice;
use ferrite_core::mkfs::{self, ImageOptions};
use ferrite_core::txn::Wal;
use ferrite_core::write::Writer;
use ferrite_core::Volume;

fn wal_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferrite-wr-{}-{}-{}",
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

/// An image whose root directory still holds its index inline, so v1's insert path applies.
///
/// The `filler` directory exists to give `$MFT` room: record capacity follows the number of
/// records the builder wrote, and a write test needs free slots to allocate.
fn image() -> Vec<u8> {
    let filler: Vec<ferrite_core::mkfs::Node> = (0..40)
        .map(|i| ferrite_core::mkfs::Node::file(&format!("f{i:03}.dat"), "x"))
        .collect();
    mkfs::build(&ImageOptions {
        tree: vec![ferrite_core::mkfs::Node::dir("filler", filler)],
        ..ImageOptions::default()
    })
    .expect("image builds")
}

/// A create/append/truncate/unlink cycle survives a remount, and free-space accounting returns
/// to its starting point after the last unlink.
#[test]
fn t_302_mutations_roundtrip_and_free_space_returns() {
    let original = image();
    let dir = wal_dir("cycle");

    let used_clusters = |bytes: &[u8]| -> u64 {
        let vol = Volume::open(Arc::new(MemDevice::new(bytes.to_vec()))).expect("open ro");
        let bm = vol.bitmap_stream().expect("bitmap");
        let info = vol.info().expect("info");
        (0..info.cluster_count)
            .filter(|l| bm[(*l / 8) as usize] & (1 << (*l % 8)) != 0)
            .count() as u64
    };
    let baseline = used_clusters(&original);

    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let w = Writer::new(&vol);

        // Small file: resident data.
        w.create_file("", "notes.txt", b"hello ferrite").expect("create small");
        assert_eq!(vol.read_file("notes.txt").expect("read small"), b"hello ferrite");

        // Large file: clusters, and a name that sorts after the first.
        let big: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        w.create_file("", "big.bin", &big).expect("create big");
        assert_eq!(vol.read_file("big.bin").expect("read big"), big);

        // Names resolve through the directory index, not just through our own cache.
        let names: Vec<String> = vol.list("").expect("list").into_iter().map(|e| e.name).collect();
        assert!(names.contains(&"notes.txt".to_string()));
        assert!(names.contains(&"big.bin".to_string()));

        // Grow and shrink.
        w.append("notes.txt", b"!").expect("append");
        assert_eq!(vol.read_file("notes.txt").expect("read"), b"hello ferrite!");
        w.truncate("notes.txt", 5).expect("truncate");
        assert_eq!(vol.read_file("notes.txt").expect("read"), b"hello");

        // Unlink releases the clusters it owned.
        w.unlink("big.bin").expect("unlink big");
        assert!(vol.lookup("big.bin").is_err(), "the name must be gone");
        assert_eq!(vol.list("").expect("list").len(), 2, "filler plus notes.txt");

        vol.close_clean().expect("clean unmount");
    }

    // Everything above is on disk: a fresh read-only mount agrees.
    let after = dev.snapshot();
    let ro = Volume::open(Arc::new(MemDevice::new(after.clone()))).expect("remount");
    assert_eq!(ro.read_file("notes.txt").expect("read after remount"), b"hello");
    assert!(ro.lookup("big.bin").is_err());

    // The small file is resident, so the cluster count returns to where it started.
    assert_eq!(used_clusters(&after), baseline, "freed clusters must return to $Bitmap");
}

/// A create that cannot fit in the directory's inline index is refused, not half-applied.
#[test]
fn t_302_index_overflow_is_refused_without_writing() {
    let original = image();
    let dir = wal_dir("overflow");
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let w = Writer::new(&vol);

    // Fill the root's inline index until one more entry cannot fit.
    let mut created = 0usize;
    loop {
        let name = format!("f{created:04}.txt");
        match w.create_file("", &name, b"x") {
            Ok(_) => created += 1,
            Err(ferrite_core::Error::Unsupported(_) | ferrite_core::Error::InvalidArg(_)) => break,
            Err(e) => panic!("unexpected failure on {name}: {e}"),
        }
        if created > 200 {
            panic!("builder should have run out of room long before 200 entries");
        }
    }
    assert!(created > 0);

    // The refusal left the volume consistent: everything created still reads back.
    for i in 0..created {
        let name = format!("f{i:04}.txt");
        assert_eq!(vol.read_file(&name).expect("read back"), b"x", "lost {name}");
    }
    assert_eq!(vol.list("").expect("list").len(), created + 1, "filler plus what we created");
}
