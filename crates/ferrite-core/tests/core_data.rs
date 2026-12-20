//! `core_data` — the mutation path: create, append, truncate, unlink (T-302 groundwork).

use std::sync::Arc;

use ferrite_core::blockdev::{BlockDevice, MemDevice};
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

/// Appending extends the run list in place, overwriting changes only its own region, `$MFT` grows
/// past its first extent when records run out, and `$Bitmap` still agrees with an independent
/// recount (T-302 / F-302).
#[test]
fn t_302_alloc_extend_overwrite() {
    let original = mkfs::build(&ImageOptions {
        mft_records: 32,
        tree: Vec::new(),
        ..ImageOptions::default()
    })
    .expect("image builds");

    let dir = wal_dir("extend");
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let mut model: Vec<u8> = Vec::new();

    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let w = Writer::new(&vol);

        // 10,000 records appended one at a time; each append may only touch its own clusters.
        let record = |i: u64| -> Vec<u8> {
            let mut r = vec![0u8; 40];
            r[0..8].copy_from_slice(&i.to_le_bytes());
            r[8..40].fill((i % 251) as u8);
            r
        };
        w.create_file("", "log.bin", &record(0)).expect("create log");
        model.extend_from_slice(&record(0));
        for i in 1..10_000u64 {
            let r = record(i);
            w.append("log.bin", &r).unwrap_or_else(|e| panic!("append {i} failed: {e}"));
            model.extend_from_slice(&r);
        }
        assert_eq!(vol.lookup("log.bin").expect("lookup").size, model.len() as u64);
        assert_eq!(vol.read_file("log.bin").expect("read all"), model);

        // Overwrite the middle in place: existing clusters, no reallocation.
        let patch: Vec<u8> = (0..4096u32).map(|i| (i % 97) as u8 ^ 0x5A).collect();
        let at = 200_000usize;
        w.overwrite_at("log.bin", at as u64, &patch).expect("overwrite middle");
        model[at..at + patch.len()].copy_from_slice(&patch);
        assert_eq!(vol.read_file("log.bin").expect("read after patch"), model);

        // Fill `$MFT` past its first extent: 32 slots, then growth.
        let before = vol.info().expect("info").record_capacity;
        for i in 0..40 {
            let name = format!("f{i:03}.bin");
            w.create_file("", &name, format!("payload {i}").as_bytes())
                .unwrap_or_else(|e| panic!("create {name} failed: {e}"));
        }
        let after = vol.info().expect("info").record_capacity;
        assert!(after > before, "$MFT should have grown: {before} -> {after}");
        for i in 0..40 {
            let name = format!("f{i:03}.bin");
            assert_eq!(
                vol.read_file(&name).expect("read grown file"),
                format!("payload {i}").as_bytes()
            );
        }

        // `$MFTMirr` holds records 0–3 verbatim.
        let mirror = vol.mft_mirror_offset();
        for n in 0..4u64 {
            let raw = vol.mft_record_raw(n).expect("record raw");
            let mut on_disk = vec![0u8; raw.len()];
            dev.read_at(mirror + n * raw.len() as u64, &mut on_disk).expect("read mirror");
            assert_eq!(on_disk, raw, "$MFTMirr record {n} must match $MFT");
        }
        vol.close_clean().expect("clean unmount");
    }

    // Remount read-only and recount `$Bitmap` independently from the records themselves.
    let after = dev.snapshot();
    let vol = Volume::open(Arc::new(MemDevice::new(after.clone()))).expect("remount");
    let bm = vol.bitmap_stream().expect("bitmap");
    let info = vol.info().expect("info");
    let counted = (0..info.cluster_count)
        .filter(|l| bm[(*l / 8) as usize] & (1 << (*l % 8)) != 0)
        .count() as u64;

    let mut recounted = 0u64;
    for n in 0..info.record_capacity {
        let Ok(rec) = vol.record(n) else { continue };
        if !rec.in_use() {
            continue;
        }
        for a in rec.attributes().expect("attributes") {
            if let ferrite_core::attr::Value::NonResident(nr) = &a.value {
                recounted += ferrite_core::runlist::total_clusters(&nr.runs);
            }
        }
    }
    assert_eq!(counted, recounted, "$Bitmap must match a recount from the records");
    assert_eq!(vol.read_file("log.bin").expect("read after remount"), model);
    assert!(vol.verify_basic().is_empty(), "{:?}", vol.verify_basic());
}

/// `truncate` up allocates nothing and reads as zeros; `truncate` down gives clusters back;
/// bytes past valid-data-length read as zeros even when their clusters still hold old data
/// (T-305 / F-305).
#[test]
fn t_305_size_vs_vdl() {
    let original = image();
    let dir = wal_dir("vdl");
    let used = |bytes: &[u8]| -> u64 {
        let vol = Volume::open(Arc::new(MemDevice::new(bytes.to_vec()))).expect("open ro");
        let bm = vol.bitmap_stream().expect("bitmap");
        let info = vol.info().expect("info");
        (0..info.cluster_count)
            .filter(|l| bm[(*l / 8) as usize] & (1 << (*l % 8)) != 0)
            .count() as u64
    };
    let baseline = used(&original);

    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let w = Writer::new(&vol);
        let cs = vol.cluster_size() as u64;

        let body: Vec<u8> = (0..3 * cs as u32).map(|i| (i % 251) as u8).collect();
        w.create_file("", "sparse.bin", &body).expect("create");
        assert_eq!(used(&dev.snapshot()), baseline + 3, "three clusters of content");

        // Grow by 1 GiB: size moves, nothing is allocated, the gap reads as zeros.
        w.truncate("sparse.bin", 1 << 30).expect("grow sparse");
        assert_eq!(vol.lookup("sparse.bin").expect("lookup").size, 1 << 30);
        assert_eq!(used(&dev.snapshot()), baseline + 3, "sparse growth must not allocate");
        let rec = vol.record(vol.lookup("sparse.bin").expect("lookup").record).expect("record");
        let hole = vol.read_record_range(&rec, 512 << 20, 4096).expect("read hole");
        assert!(hole.iter().all(|b| *b == 0), "the hole reads as zeros");
        assert_eq!(vol.read_record_range(&rec, 0, 4096).expect("head"), &body[..4096]);

        // Shrink below the allocated extent: the tail's clusters go back to `$Bitmap`.
        w.truncate("sparse.bin", 5000).expect("shrink");
        assert_eq!(vol.lookup("sparse.bin").expect("lookup").size, 5000);
        assert_eq!(used(&dev.snapshot()), baseline + 2, "one cluster returned");
        assert_eq!(vol.read_file("sparse.bin").expect("read shrunk"), &body[..5000]);

        // Grow again without writing: the second cluster still holds the old bytes, but they are
        // past valid-data-length, so they must read as zeros.
        w.truncate("sparse.bin", 3 * cs).expect("grow again");
        let mut expected = body[..5000].to_vec();
        expected.resize(3 * cs as usize, 0);
        assert_eq!(vol.read_file("sparse.bin").expect("read past VDL"), expected);
        assert_eq!(used(&dev.snapshot()), baseline + 2, "growing again allocates nothing");
        vol.close_clean().expect("clean unmount");
    }

    let after = dev.snapshot();
    let vol = Volume::open(Arc::new(MemDevice::new(after.clone()))).expect("remount");
    assert_eq!(vol.lookup("sparse.bin").expect("lookup after remount").size, 3 * 4096);
    assert!(vol.verify_basic().is_empty(), "{:?}", vol.verify_basic());
}

/// A compressed file refuses writes by default and leaves the volume untouched; with the
/// decompress-on-write policy the write lands and the stream becomes plain (T-304 / F-304).
#[test]
fn t_304_compressed_write_policy() {
    let payload = "compressed payload;".repeat(100);
    let original = mkfs::build(&ImageOptions {
        tree: vec![mkfs::Node::file("packed.bin", payload.clone()).compressed()],
        ..ImageOptions::default()
    })
    .expect("image builds");

    // Default policy: a refusal, not a half-write.
    let dir = wal_dir("compressed-refuse");
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let w = Writer::new(&vol);
        let before = dev.snapshot();
        let err = w.append("packed.bin", b"x").err().expect("append must be refused");
        assert!(
            matches!(err, ferrite_core::Error::Unsupported(_)),
            "expected EOPNOTSUPP, got {err:?}"
        );
        let err = w.truncate("packed.bin", 10).err().expect("truncate must be refused");
        assert!(matches!(err, ferrite_core::Error::Unsupported(_)), "got {err:?}");
        assert_eq!(dev.snapshot(), before, "a refused write must not touch the disk");
    }

    // Opt in: the write lands, and the file is no longer compressed.
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&wal_dir("compressed-allow")).expect("wal"));
    let vol = Volume::open_rw_with_policy(
        dev.clone(),
        wal.clone(),
        ferrite_core::volume::WritePolicy { decompress_on_write: true, ..Default::default() },
    )
    .expect("open rw with policy");
    let w = Writer::new(&vol);
    w.append("packed.bin", b"x").expect("allowed write");
    let mut expected = payload.clone().into_bytes();
    expected.push(b'x');
    assert_eq!(vol.read_file("packed.bin").expect("read"), expected);
    let rec = vol.record(vol.lookup("packed.bin").expect("lookup").record).expect("record");
    assert!(
        !rec.data_attr().expect("data").expect("some").is_compressed(),
        "the stream must be plain after a decompress-on-write"
    );
    vol.close_clean().expect("clean unmount");
}
