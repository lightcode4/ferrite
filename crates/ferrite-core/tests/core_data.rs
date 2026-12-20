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

/// A directory that outgrows its inline index spills into `$INDEX_ALLOCATION`, still resolves
/// every name, and gives the clusters back when the entries go away.
#[test]
fn t_302_index_split_and_shrink() {
    let original = image();
    let dir = wal_dir("split");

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
    let created = 120usize;
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let w = Writer::new(&vol);

        for i in 0..created {
            let name = format!("entry-{i:04}.txt");
            let body = format!("body of {i}");
            w.create_file("", &name, body.as_bytes())
                .unwrap_or_else(|e| panic!("create {name} failed: {e}"));
        }

        let listed = vol.list("").expect("list after spill");
        assert_eq!(listed.len(), created + 1, "filler plus every created entry");
        for i in (0..created).step_by(7) {
            let name = format!("entry-{i:04}.txt");
            vol.lookup(&name).expect("lookup");
            assert_eq!(vol.read_file(&name).expect("read"), format!("body of {i}").as_bytes());
        }

        // A lookup that has to descend into the INDX chain, not just the root.
        assert!(vol.lookup("entry-0119.txt").is_ok());

        // Now take them all away again: the index must fold back to inline and free clusters.
        for i in 0..created {
            let name = format!("entry-{i:04}.txt");
            w.unlink(&name).unwrap_or_else(|e| panic!("unlink {name} failed: {e}"));
        }
        assert_eq!(vol.list("").expect("list after shrink").len(), 1);
        vol.close_clean().expect("clean unmount");
    }

    let after = dev.snapshot();
    let ro = Volume::open(Arc::new(MemDevice::new(after.clone()))).expect("remount");
    assert_eq!(ro.list("").expect("list").len(), 1);
    assert_eq!(used_clusters(&after), baseline, "index clusters must return to $Bitmap");
}
/// Refusals are refusals: they leave the volume untouched instead of half-applying.
#[test]
fn t_204_refusals_do_not_write() {
    let original = image();
    let dir = wal_dir("refuse");
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let w = Writer::new(&vol);

    let before = dev.snapshot();
    let err = w.unlink("filler").err().expect("non-empty unlink must fail");
    assert!(matches!(err, ferrite_core::Error::InvalidArg(_)), "got {err:?}");
    assert_eq!(dev.snapshot(), before, "a refused unlink must not touch the disk");

    let err = w.unlink("nope.txt").err().expect("missing unlink must fail");
    assert!(matches!(err, ferrite_core::Error::NotFound), "got {err:?}");
    assert_eq!(dev.snapshot(), before);

    w.create_file("", "dup.txt", b"first").expect("create");
    let after_first = dev.snapshot();
    let err = w.create_file("", "dup.txt", b"second").err().expect("duplicate must fail");
    assert!(matches!(err, ferrite_core::Error::InvalidArg(_)), "got {err:?}");
    assert_eq!(dev.snapshot(), after_first, "a refused create must not touch the disk");
    assert_eq!(vol.read_file("dup.txt").expect("read"), b"first");
}
