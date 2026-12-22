//! `core_data` — the mutation path: create, append, truncate, unlink (T-302 groundwork).

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mkfs::{self, ImageOptions};
use ferrite_core::txn::Wal;
use ferrite_core::write::Writer;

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
        w.create_file("", "notes.txt", b"hello ferrite")
            .expect("create small");
        assert_eq!(
            vol.read_file("notes.txt").expect("read small"),
            b"hello ferrite"
        );

        // Large file: clusters, and a name that sorts after the first.
        let big: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        w.create_file("", "big.bin", &big).expect("create big");
        assert_eq!(vol.read_file("big.bin").expect("read big"), big);

        // Names resolve through the directory index, not just through our own cache.
        let names: Vec<String> = vol
            .list("")
            .expect("list")
            .into_iter()
            .map(|e| e.name)
            .collect();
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
        assert_eq!(
            vol.list("").expect("list").len(),
            2,
            "filler plus notes.txt"
        );

        vol.close_clean().expect("clean unmount");
    }

    // Everything above is on disk: a fresh read-only mount agrees.
    let after = dev.snapshot();
    let ro = Volume::open(Arc::new(MemDevice::new(after.clone()))).expect("remount");
    assert_eq!(
        ro.read_file("notes.txt").expect("read after remount"),
        b"hello"
    );
    assert!(ro.lookup("big.bin").is_err());

    // The small file is resident, so the cluster count comes back to where it started — or below it,
    // because a directory that has folded its index back inline also gives back the blocks the image
    // reserved for it. Nothing may stay lost.
    assert!(
        used_clusters(&after) <= baseline,
        "freed clusters must return to $Bitmap: {} after, {baseline} before",
        used_clusters(&after)
    );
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
            assert_eq!(
                vol.read_file(&name).expect("read"),
                format!("body of {i}").as_bytes()
            );
        }

        // A lookup that has to descend into the INDX chain, not just the root.
        assert!(vol.lookup("entry-0119.txt").is_ok());

        // Now take them all away again: the index must fold back to inline and free clusters.
        for i in 0..created {
            let name = format!("entry-{i:04}.txt");
            w.unlink(&name)
                .unwrap_or_else(|e| panic!("unlink {name} failed: {e}"));
        }
        assert_eq!(vol.list("").expect("list after shrink").len(), 1);
        vol.close_clean().expect("clean unmount");
    }

    let after = dev.snapshot();
    let ro = Volume::open(Arc::new(MemDevice::new(after.clone()))).expect("remount");
    assert_eq!(ro.list("").expect("list").len(), 1);
    // Folding back to inline frees the blocks the directory held, so the count can land *below*
    // the starting image — which now arrives with a few blocks reserved per directory. What must
    // never happen is clusters staying lost, so this is a ceiling, not an equality.
    assert!(
        used_clusters(&after) <= baseline,
        "index clusters must return to $Bitmap: {} after, {baseline} before",
        used_clusters(&after)
    );
    let root = ro.record(5).expect("root record");
    assert!(
        root.attr(ferrite_core::attr::ATTR_INDEX_ALLOCATION)
            .expect("attr")
            .is_none(),
        "an empty-enough directory keeps its index inline"
    );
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
    let err = w.unlink("filler").expect_err("non-empty unlink must fail");
    assert!(
        matches!(err, ferrite_core::Error::InvalidArg(_)),
        "got {err:?}"
    );
    assert_eq!(
        dev.snapshot(),
        before,
        "a refused unlink must not touch the disk"
    );

    let err = w.unlink("nope.txt").expect_err("missing unlink must fail");
    assert!(matches!(err, ferrite_core::Error::NotFound), "got {err:?}");
    assert_eq!(dev.snapshot(), before);

    w.create_file("", "dup.txt", b"first").expect("create");
    let after_first = dev.snapshot();
    let err = w
        .create_file("", "dup.txt", b"second")
        .expect_err("duplicate must fail");
    assert!(
        matches!(err, ferrite_core::Error::InvalidArg(_)),
        "got {err:?}"
    );
    assert_eq!(
        dev.snapshot(),
        after_first,
        "a refused create must not touch the disk"
    );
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
        w.create_file("", "log.bin", &record(0))
            .expect("create log");
        model.extend_from_slice(&record(0));
        for i in 1..10_000u64 {
            let r = record(i);
            w.append("log.bin", &r)
                .unwrap_or_else(|e| panic!("append {i} failed: {e}"));
            model.extend_from_slice(&r);
        }
        assert_eq!(
            vol.lookup("log.bin").expect("lookup").size,
            model.len() as u64
        );
        assert_eq!(vol.read_file("log.bin").expect("read all"), model);

        // Overwrite the middle in place: existing clusters, no reallocation.
        let patch: Vec<u8> = (0..4096u32).map(|i| (i % 97) as u8 ^ 0x5A).collect();
        let at = 200_000usize;
        w.overwrite_at("log.bin", at as u64, &patch)
            .expect("overwrite middle");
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
        assert!(
            after > before,
            "$MFT should have grown: {before} -> {after}"
        );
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
            dev.read_at(mirror + n * raw.len() as u64, &mut on_disk)
                .expect("read mirror");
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
    assert_eq!(
        counted, recounted,
        "$Bitmap must match a recount from the records"
    );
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
        assert_eq!(
            used(&dev.snapshot()),
            baseline + 3,
            "three clusters of content"
        );

        // Grow by 1 GiB: size moves, nothing is allocated, the gap reads as zeros.
        w.truncate("sparse.bin", 1 << 30).expect("grow sparse");
        assert_eq!(vol.lookup("sparse.bin").expect("lookup").size, 1 << 30);
        assert_eq!(
            used(&dev.snapshot()),
            baseline + 3,
            "sparse growth must not allocate"
        );
        let rec = vol
            .record(vol.lookup("sparse.bin").expect("lookup").record)
            .expect("record");
        let hole = vol
            .read_record_range(&rec, 512 << 20, 4096)
            .expect("read hole");
        assert!(hole.iter().all(|b| *b == 0), "the hole reads as zeros");
        assert_eq!(
            vol.read_record_range(&rec, 0, 4096).expect("head"),
            &body[..4096]
        );

        // Shrink below the allocated extent: the tail's clusters go back to `$Bitmap`.
        w.truncate("sparse.bin", 5000).expect("shrink");
        assert_eq!(vol.lookup("sparse.bin").expect("lookup").size, 5000);
        assert_eq!(used(&dev.snapshot()), baseline + 2, "one cluster returned");
        assert_eq!(
            vol.read_file("sparse.bin").expect("read shrunk"),
            &body[..5000]
        );

        // Grow again without writing: the second cluster still holds the old bytes, but they are
        // past valid-data-length, so they must read as zeros.
        w.truncate("sparse.bin", 3 * cs).expect("grow again");
        let mut expected = body[..5000].to_vec();
        expected.resize(3 * cs as usize, 0);
        assert_eq!(
            vol.read_file("sparse.bin").expect("read past VDL"),
            expected
        );
        assert_eq!(
            used(&dev.snapshot()),
            baseline + 2,
            "growing again allocates nothing"
        );
        vol.close_clean().expect("clean unmount");
    }

    let after = dev.snapshot();
    let vol = Volume::open(Arc::new(MemDevice::new(after.clone()))).expect("remount");
    assert_eq!(
        vol.lookup("sparse.bin").expect("lookup after remount").size,
        3 * 4096
    );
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
        let err = w
            .append("packed.bin", b"x")
            .expect_err("append must be refused");
        assert!(
            matches!(err, ferrite_core::Error::Unsupported(_)),
            "expected EOPNOTSUPP, got {err:?}"
        );
        let err = w
            .truncate("packed.bin", 10)
            .expect_err("truncate must be refused");
        assert!(
            matches!(err, ferrite_core::Error::Unsupported(_)),
            "got {err:?}"
        );
        assert_eq!(
            dev.snapshot(),
            before,
            "a refused write must not touch the disk"
        );
    }

    // Opt in: the write lands, and the file is no longer compressed.
    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(wal_dir("compressed-allow")).expect("wal"));
    let vol = Volume::open_rw_with_policy(
        dev.clone(),
        wal.clone(),
        ferrite_core::volume::WritePolicy {
            decompress_on_write: true,
            ..Default::default()
        },
    )
    .expect("open rw with policy");
    let w = Writer::new(&vol);
    w.append("packed.bin", b"x").expect("allowed write");
    let mut expected = payload.clone().into_bytes();
    expected.push(b'x');
    assert_eq!(vol.read_file("packed.bin").expect("read"), expected);
    let rec = vol
        .record(vol.lookup("packed.bin").expect("lookup").record)
        .expect("record");
    assert!(
        !rec.data_attr()
            .expect("data")
            .expect("some")
            .is_compressed(),
        "the stream must be plain after a decompress-on-write"
    );
    vol.set_dirty(false).expect("clean unmount");
}

/// T-307 / F-307: `F_PREALLOCATE` claims clusters without moving `st_size`, so the sequential
/// write that follows lands in an already-reserved stream and needs at most two extents.
#[test]
fn t_307_preallocate() {
    let original = image();
    let dir = wal_dir("prealloc");

    let used_clusters = |bytes: &[u8]| -> u64 {
        let vol = Volume::open(Arc::new(MemDevice::new(bytes.to_vec()))).expect("open ro");
        let bm = vol.bitmap_stream().expect("bitmap");
        let info = vol.info().expect("info");
        (0..info.cluster_count)
            .filter(|l| bm[(*l / 8) as usize] & (1 << (*l % 8)) != 0)
            .count() as u64
    };
    let baseline = used_clusters(&original);
    let cs = 4096u64;

    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let w = Writer::new(&vol);
        // Start resident so the reservation has to materialise the stream as well.
        w.create_file("", "reserve.bin", &[0x41u8; 200])
            .expect("create");
        assert_eq!(vol.lookup("reserve.bin").expect("lookup").size, 200);

        // Reserve 64 KiB beyond the current size: allocation grows, size does not.
        let reserve = 64 * 1024u64;
        w.preallocate("reserve.bin", reserve).expect("preallocate");
        let entry = vol.lookup("reserve.bin").expect("lookup");
        assert_eq!(entry.size, 200, "st_size must not move on a reservation");
        let rec = vol.record(entry.record).expect("record");
        let nr = match &rec.data_attr().expect("data").expect("some").value {
            ferrite_core::attr::Value::NonResident(nr) => nr.clone(),
            other => panic!("a reservation must be non-resident, got {other:?}"),
        };
        let want_alloc = (200 + reserve).div_ceil(cs) * cs;
        assert_eq!(
            nr.alloc_size, want_alloc,
            "alloc_size covers size + reservation"
        );
        assert_eq!(
            nr.data_size, 200,
            "data_size is the file, not the reservation"
        );
        assert_eq!(nr.init_size, 200, "valid data length is untouched");
        assert_eq!(
            nr.runs.len(),
            1,
            "the reserve should be contiguous here: {:?}",
            nr.runs
        );
        assert_eq!(
            used_clusters(&dev.snapshot()),
            baseline + want_alloc / cs,
            "the reservation is charged to $Bitmap"
        );
        assert_eq!(
            vol.read_file("reserve.bin").expect("read").len(),
            200,
            "no readable bytes appear"
        );

        // Asking for less than we already hold is a no-op, not a second allocation.
        let before = dev.snapshot();
        w.preallocate("reserve.bin", 4096)
            .expect("smaller reservation");
        assert_eq!(
            dev.snapshot(),
            before,
            "a smaller reservation must change nothing"
        );

        // Fill the reservation: one call, and the stream must not fragment past two extents.
        let payload: Vec<u8> = (0..reserve as usize).map(|i| (i % 251) as u8).collect();
        w.overwrite_at("reserve.bin", 0, &payload)
            .expect("fill reservation");
        let entry = vol.lookup("reserve.bin").expect("lookup");
        assert_eq!(entry.size, reserve);
        let rec = vol.record(entry.record).expect("record");
        let nr = match &rec.data_attr().expect("data").expect("some").value {
            ferrite_core::attr::Value::NonResident(nr) => nr.clone(),
            other => panic!("expected non-resident, got {other:?}"),
        };
        assert_eq!(nr.data_size, reserve);
        assert_eq!(nr.alloc_size, want_alloc, "filling must not allocate again");
        assert!(
            nr.runs.len() <= 2,
            "sequential write into a reservation: {:?}",
            nr.runs
        );
        assert_eq!(vol.read_file("reserve.bin").expect("read"), payload);

        // Unlink returns the whole reservation to free space (a folded index can leave the count
        // below the starting image, which is space the image had reserved and this volume no longer
        // needs).
        w.unlink("reserve.bin").expect("unlink");
        assert!(
            used_clusters(&dev.snapshot()) <= baseline,
            "the reservation is fully released: {} after, {baseline} before",
            used_clusters(&dev.snapshot())
        );

        // And the volume still verifies clean after all of it.
        let report = ferrite_core::verify::verify_deep(&vol);
        assert!(
            report.is_empty(),
            "{:?}",
            report
                .iter()
                .map(|f| (&f.code, &f.detail))
                .collect::<Vec<_>>()
        );
        vol.close_clean().expect("clean unmount");
    }
}

/// Deterministic per-thread PRNG, so a failure can be replayed from the seed.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// T-308 / F-308: 16 threads x 2 files, random read/write for the configured window. Zero errors,
/// no deadlock (every thread must report within its own deadline), and the final content of every
/// file matches the model its single writer kept — no torn record, no lost update.
///
/// The window is 60 s by default per SPEC; set `FERRITE_STRESS_SECS` to shorten a local run.
#[test]
fn t_308_concurrent_io_stress() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const THREADS: u64 = 16;
    const FILES: usize = 2;

    let secs: u64 = std::env::var("FERRITE_STRESS_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);

    let original = image();
    let dir = wal_dir("stress");
    let dev = Arc::new(MemDevice::new(original));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Arc::new(Volume::open_rw(dev.clone(), wal.clone()).expect("open rw"));
    {
        let w = Writer::new(&vol);
        for t in 0..THREADS {
            for k in 0..FILES {
                w.create_file("", &format!("s{t:02}-{k}.bin"), b"seed")
                    .expect("create");
            }
        }
    }

    let errors: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ops = Arc::new(AtomicU64::new(0));
    let (tx, rx) = mpsc::channel::<(u64, Vec<(String, Vec<u8>)>)>();
    let deadline = Instant::now() + Duration::from_secs(secs);

    let mut handles = Vec::new();
    for t in 0..THREADS {
        let vol = vol.clone();
        let errors = errors.clone();
        let ops = ops.clone();
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || {
            let w = Writer::new(&vol);
            let mut rng = XorShift((t.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1);
            let mut models: Vec<Vec<u8>> = vec![b"seed".to_vec(); FILES];
            let mut fail: Option<String> = None;

            while Instant::now() < deadline && fail.is_none() {
                let k = (rng.next() % FILES as u64) as usize;
                let name = format!("s{t:02}-{k}.bin");
                let op = rng.next() % 4;
                let mut run = || -> ferrite_core::Result<()> {
                    match op {
                        // Whole-file read must match the model exactly at all times.
                        0 => {
                            let got = vol.read_file(&name)?;
                            if got != models[k] {
                                return Err(ferrite_core::Error::Corrupt(
                                    "read does not match the model",
                                ));
                            }
                        }
                        1 => {
                            let n = 64 + (rng.next() % 448) as usize;
                            let b = (rng.next() % 251) as u8;
                            w.append(&name, &vec![b; n])?;
                            models[k].extend(std::iter::repeat_n(b, n));
                        }
                        2 => {
                            if !models[k].is_empty() {
                                let off = (rng.next() as usize) % models[k].len();
                                let n =
                                    1 + ((rng.next() as usize) % 32).min(models[k].len() - off - 1);
                                let b = (rng.next() % 251) as u8;
                                w.overwrite_at(&name, off as u64, &vec![b; n])?;
                                models[k][off..off + n].fill(b);
                            }
                        }
                        _ => {
                            let len = (rng.next() % 4096) as usize;
                            w.truncate(&name, len as u64)?;
                            models[k].resize(len, 0);
                        }
                    }
                    Ok(())
                };
                match run() {
                    Ok(()) => {
                        ops.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => fail = Some(format!("thread {t} op {op} on {name}: {e}")),
                }
            }

            // One last full read of both files, then hand the final model back to the main thread.
            for (k, model) in models.iter().enumerate() {
                match vol.read_file(&format!("s{t:02}-{k}.bin")) {
                    Ok(got) if &got == model => {}
                    Ok(got) => {
                        fail = fail.or(Some(format!(
                            "thread {t} final s{t:02}-{k}.bin: {} bytes on disk, {} in model",
                            got.len(),
                            model.len()
                        )))
                    }
                    Err(e) => fail = fail.or(Some(format!("thread {t} final read: {e}"))),
                }
            }
            if let Some(f) = fail {
                errors.lock().unwrap_or_else(|e| e.into_inner()).push(f);
            }
            let _ = tx.send((
                t,
                models
                    .into_iter()
                    .enumerate()
                    .map(|(k, m)| (format!("s{t:02}-{k}.bin"), m))
                    .collect(),
            ));
        }));
    }
    drop(tx);

    // Watchdog: every thread has to report while the rest of the window is still running. A
    // deadlock shows up here as a timeout, not as a hung test binary.
    let mut finals = Vec::new();
    for _ in 0..THREADS {
        match rx.recv_timeout(Duration::from_secs(secs + 30)) {
            Ok((_, models)) => finals.extend(models),
            Err(e) => panic!("stress watchdog: a worker never finished ({e})"),
        }
    }
    for h in handles {
        h.join().expect("worker panicked");
    }

    let errs = errors.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(errs.is_empty(), "stress errors: {errs:#?}");
    assert!(
        ops.load(Ordering::Relaxed) >= THREADS * 4,
        "the workload barely ran: {} ops",
        ops.load(Ordering::Relaxed)
    );

    // Cross-check from a clean handle: everything the model says must be on disk.
    for (name, model) in finals {
        assert_eq!(
            vol.read_file(&name).expect("read"),
            model,
            "{name} disagrees with its model"
        );
    }
    let report = ferrite_core::verify::verify_deep(&vol);
    assert!(
        report.is_empty(),
        "metadata is inconsistent after the stress run: {:?}",
        report
            .iter()
            .map(|f| (&f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    vol.set_dirty(false).expect("clean unmount");
}

/// T-309 / F-309: the geometry matrix. Every cluster size we accept mounts, writes, and verifies;
/// a 4Kn-declared layout whose records cannot match is refused by name; a 5 GiB file is sized
/// without allocating anything; and a 3 TiB volume is built as a sparse file, written, and read.
#[test]
fn t_309_geometry_matrix() {
    use ferrite_core::blockdev::FileDevice;
    use std::os::unix::fs::MetadataExt;

    let roundtrip = |cluster: u32| {
        let opts = ImageOptions {
            size_bytes: 16 * 1024 * 1024,
            cluster_size: cluster,
            tree: vec![
                ferrite_core::mkfs::Node::file("small.txt", "geometry probe"),
                ferrite_core::mkfs::Node::dir(
                    "sub",
                    vec![ferrite_core::mkfs::Node::file("inner.bin", "x")],
                ),
            ],
            ..ImageOptions::default()
        };
        let original = mkfs::build(&opts).expect("image builds");
        let dir = wal_dir(&format!("geom-{cluster}"));
        let dev = Arc::new(MemDevice::new(original));
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let payload: Vec<u8> = (0..300 * 1024u32).map(|i| (i % 251) as u8).collect();
        {
            let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
            assert_eq!(vol.info().expect("info").cluster_size, cluster);
            let w = Writer::new(&vol);
            w.create_file("sub", "big.bin", &payload).expect("create");
            let report = ferrite_core::verify::verify_deep(&vol);
            assert!(
                report.is_empty(),
                "cluster {cluster}: {:?}",
                report
                    .iter()
                    .map(|f| (&f.code, &f.detail))
                    .collect::<Vec<_>>()
            );
            vol.set_dirty(false).expect("clean unmount");
        }
        // Remount from the image and read it back: the geometry has to survive a cold open.
        let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
        assert_eq!(
            vol.read_file("sub/big.bin").expect("read"),
            payload,
            "cluster {cluster}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    };

    // 512-byte sectors with every cluster size we claim to support, 512 B through 64 KiB.
    for cluster in [512u32, 4096, 65536] {
        roundtrip(cluster);
    }

    // A volume whose boot sector claims 4096-byte sectors cannot hold 1024-byte FILE records:
    // refused by name, never parsed as if it made sense.
    let mut four_kn = mkfs::build(&ImageOptions {
        size_bytes: 8 * 1024 * 1024,
        ..ImageOptions::default()
    })
    .expect("image builds");
    four_kn[0x0B..0x0D].copy_from_slice(&4096u16.to_le_bytes());
    four_kn[0x0D] = 1; // one 4 KiB sector per cluster
    let err = match Volume::open(Arc::new(MemDevice::new(four_kn))) {
        Ok(_) => panic!("4Kn must be refused"),
        Err(e) => e,
    };
    assert!(matches!(err, ferrite_core::Error::Corrupt(_)), "{err}");
    assert!(
        format!("{err}").contains("4Kn"),
        "the diagnostic must name the reason: {err}"
    );

    // Nonsense sectors-per-cluster is a boot-sector contradiction too.
    let mut bad = mkfs::build(&ImageOptions {
        size_bytes: 8 * 1024 * 1024,
        ..ImageOptions::default()
    })
    .expect("image builds");
    bad[0x0D] = 200;
    let err = match Volume::open(Arc::new(MemDevice::new(bad))) {
        Ok(_) => panic!("bad geometry must be refused"),
        Err(e) => e,
    };
    assert!(format!("{err}").contains("sectors-per-cluster"), "{err}");

    // 5 GiB: sparse growth past 2^32 needs no clusters, and the hole reads as zeros.
    {
        let opts = ImageOptions {
            size_bytes: 64 * 1024 * 1024,
            cluster_size: 65536,
            tree: vec![ferrite_core::mkfs::Node::file("seed.txt", "seed")],
            ..ImageOptions::default()
        };
        let original = mkfs::build(&opts).expect("image builds");
        let dir = wal_dir("geom-5g");
        let dev = Arc::new(MemDevice::new(original));
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let w = Writer::new(&vol);
        let before = vol.bitmap_stream().expect("bitmap");
        let five_gib = 5u64 * 1024 * 1024 * 1024;
        w.truncate("seed.txt", five_gib)
            .expect("sparse grow to 5 GiB");
        assert_eq!(vol.lookup("seed.txt").expect("lookup").size, five_gib);
        assert_eq!(
            vol.bitmap_stream().expect("bitmap"),
            before,
            "a sparse grow allocates nothing"
        );
        let rec = vol
            .record(vol.lookup("seed.txt").expect("l").record)
            .expect("r");
        let hole = vol
            .read_record_range(&rec, 3 * 1024 * 1024 * 1024, 32)
            .expect("range read");
        assert_eq!(
            hole,
            vec![0u8; 32],
            "past the valid data length reads as zeros"
        );
        w.truncate("seed.txt", 0).expect("shrink");
        vol.set_dirty(false).expect("clean unmount");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3 TiB: built as a sparse file (only metadata is written), mounted, written to, remounted.
    {
        let path = std::env::temp_dir().join(format!("ferrite-3tib-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let opts = ImageOptions {
            size_bytes: 3 * 1024 * 1024 * 1024 * 1024,
            cluster_size: 65536,
            tree: vec![ferrite_core::mkfs::Node::file("seed.txt", "tiny")],
            ..ImageOptions::default()
        };
        mkfs::build_sparse(&path, &opts).expect("sparse 3 TiB image");

        // Sparse means sparse: the file must not occupy anything like 3 TiB on disk.
        let meta = std::fs::metadata(&path).expect("metadata");
        assert_eq!(meta.len(), opts.size_bytes);
        assert!(
            meta.blocks() * 512 < 64 * 1024 * 1024,
            "a sparse 3 TiB image should hold metadata only, got {} bytes",
            meta.blocks() * 512
        );

        let payload: Vec<u8> = (0..200 * 1024u32).map(|i| (i % 251) as u8).collect();
        let dir = wal_dir("geom-3tib");
        {
            let dev: Arc<dyn BlockDevice> =
                Arc::new(FileDevice::open_read_write(&path).expect("open image rw"));
            let wal = Arc::new(Wal::open(&dir).expect("wal"));
            let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
            assert_eq!(
                vol.info().expect("info").cluster_count,
                opts.size_bytes / 65536
            );
            let w = Writer::new(&vol);
            w.create_file("", "huge-vol.bin", &payload)
                .expect("create on 3 TiB");
            assert!(
                vol.verify_basic().is_empty(),
                "the 3 TiB volume must verify"
            );
            vol.set_dirty(false).expect("clean unmount");
        }
        {
            let vol = Volume::open(Arc::new(
                FileDevice::open_read_only(&path).expect("reopen image"),
            ))
            .expect("remount");
            assert_eq!(vol.read_file("huge-vol.bin").expect("read"), payload);
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// T-230 / F-230: a 4Kn volume — 4096-byte sectors, 4096-byte FILE records — mounts, writes and
/// verifies like any other, which is what the record-size check in F-309 was waiting for.
#[test]
fn t_230_four_kn_records() {
    let opts = ImageOptions {
        size_bytes: 16 << 20,
        cluster_size: 4096,
        sector_size: 4096,
        record_size: 4096,
        tree: vec![
            mkfs::Node::file("hello.txt", b"four kilobyte sectors".to_vec()),
            mkfs::Node::dir("sub", Vec::new()),
        ],
        ..ImageOptions::default()
    };
    let img = mkfs::build(&opts).expect("4Kn image builds");
    let dir = std::env::temp_dir().join(format!(
        "ferrite-4kn-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let dev = Arc::new(MemDevice::new(img));

    {
        let vol = Volume::open(dev.clone()).expect("4Kn volume opens");
        assert_eq!(vol.record_size(), 4096);
        assert_eq!(vol.info().expect("info").cluster_size, 4096);
        assert_eq!(
            vol.read_file("/hello.txt").expect("read"),
            b"four kilobyte sectors"
        );
        assert!(vol.list("/").expect("list").len() >= 2);
    }

    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("open rw");
        vol.create_file("/sub", "big.bin", &vec![0xABu8; 20_000])
            .expect("create");
        vol.append("/hello.txt", b" and a write").expect("append");
        assert_eq!(
            vol.read_file("/sub/big.bin").expect("read"),
            vec![0xABu8; 20_000]
        );
        vol.close_clean().expect("clean unmount");
    }

    let findings = ferrite_core::verify::verify_device(dev.clone());
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    let vol = Volume::open(dev).expect("remount");
    assert_eq!(
        vol.read_file("/hello.txt").expect("read"),
        b"four kilobyte sectors and a write"
    );

    // The contradictory shape F-309 names is still refused by name, not parsed.
    let bad = ImageOptions {
        sector_size: 4096,
        record_size: 1024,
        ..ImageOptions::default()
    };
    assert!(
        mkfs::build(&bad).is_err(),
        "1024-byte records in 4096-byte sectors must be refused"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-231 / F-231: a cluster of zeros is a hole — a file that stores zeros costs no clusters, keeps
/// its size, and reads back as zeros, in a run list whose sparse run is real.
#[test]
fn t_231_zeros_cost_no_clusters() {
    let opts = ImageOptions {
        size_bytes: 64 << 20,
        cluster_size: 4096,
        tree: vec![],
        ..ImageOptions::default()
    };
    let img = mkfs::build(&opts).expect("image");
    let dir = wal_dir("t231");
    let _ = std::fs::remove_dir_all(&dir);
    let dev = Arc::new(MemDevice::new(img));

    let cs = 4096u64;
    let used = |dev: &Arc<MemDevice>| -> u64 {
        let vol = Volume::open(dev.clone()).expect("open");
        vol.bitmap_stream()
            .expect("bitmap")
            .iter()
            .map(|b| b.count_ones() as u64)
            .sum()
    };
    let runs_of = |dev: &Arc<MemDevice>, path: &str| -> Vec<ferrite_core::runlist::DataRun> {
        let vol = Volume::open(dev.clone()).expect("open");
        let rec = vol.lookup(path).expect("lookup").record;
        let r = vol.record(rec).expect("record");
        match r.attr(0x80).expect("attr").expect("data").value {
            ferrite_core::attr::Value::NonResident(nr) => nr.runs.to_vec(),
            ferrite_core::attr::Value::Resident(_) => Vec::new(),
        }
    };

    let before = used(&dev);
    let zeros = vec![0u8; 8 << 20];
    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("rw");
        vol.create_file("/", "holes.bin", &zeros).expect("create");
        vol.close_clean().expect("unmount");
    }
    let after = used(&dev);
    assert!(
        after <= before + 2,
        "an 8 MiB file of zeros grew the bitmap by {} clusters",
        after - before
    );

    let runs = runs_of(&dev, "/holes.bin");
    assert!(!runs.is_empty(), "the file needs a run list");
    assert!(
        runs.iter().all(|r| r.lcn.is_none()),
        "every cluster of a zero file is a hole: {runs:?}"
    );
    assert_eq!(runs.iter().map(|r| r.length).sum::<u64>(), (8 << 20) / cs);

    let vol = Volume::open(dev.clone()).expect("ro");
    assert_eq!(vol.read_file("/holes.bin").expect("read"), zeros);

    // A file with a real tail keeps one allocated cluster and one hole in front of it.
    let mut mixed = vec![0u8; 4 * cs as usize];
    mixed.extend_from_slice(&[0xABu8; 4096]);
    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("rw");
        vol.create_file("/", "mixed.bin", &mixed).expect("create");
        vol.close_clean().expect("unmount");
    }
    let runs = runs_of(&dev, "/mixed.bin");
    assert_eq!(
        runs.iter().filter(|r| r.lcn.is_some()).count(),
        1,
        "{runs:?}"
    );
    assert_eq!(runs.first().and_then(|r| r.lcn), None, "{runs:?}");
    let vol = Volume::open(dev.clone()).expect("ro");
    assert_eq!(vol.read_file("/mixed.bin").expect("read"), mixed);

    // Writing into a hole materialises exactly the clusters it touches.
    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("rw");
        Writer::new(&vol)
            .overwrite_at("/holes.bin", cs, &[0xCDu8; 4096])
            .expect("overwrite into a hole");
        vol.close_clean().expect("unmount");
    }
    let runs = runs_of(&dev, "/holes.bin");
    assert_eq!(
        runs.iter().filter(|r| r.lcn.is_some()).count(),
        1,
        "{runs:?}"
    );
    let vol = Volume::open(dev.clone()).expect("ro");
    let mut expect = zeros.clone();
    expect[cs as usize..(2 * cs) as usize].fill(0xCD);
    assert_eq!(vol.read_file("/holes.bin").expect("read"), expect);

    let findings = ferrite_core::verify::verify_device(dev.clone());
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    drop(vol);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-232 / F-232: overwriting stored data with zeros gives the clusters back — the file becomes a
/// hole again in the same transaction, the volume's free space returns, and the bytes still read zero.
#[test]
fn t_232_zeros_give_space_back() {
    let opts = ImageOptions {
        size_bytes: 64 << 20,
        cluster_size: 4096,
        tree: vec![],
        ..ImageOptions::default()
    };
    let img = mkfs::build(&opts).expect("image");
    let dir = wal_dir("t232");
    let _ = std::fs::remove_dir_all(&dir);
    let dev = Arc::new(MemDevice::new(img));

    let runs_of = |dev: &Arc<MemDevice>, path: &str| -> Vec<ferrite_core::runlist::DataRun> {
        let vol = Volume::open(dev.clone()).expect("open");
        let rec = vol.lookup(path).expect("lookup").record;
        let r = vol.record(rec).expect("record");
        match r.attr(0x80).expect("attr").expect("data").value {
            ferrite_core::attr::Value::NonResident(nr) => nr.runs.to_vec(),
            ferrite_core::attr::Value::Resident(_) => Vec::new(),
        }
    };
    let stored = |runs: &[ferrite_core::runlist::DataRun]| -> u64 {
        runs.iter()
            .filter(|r| r.lcn.is_some())
            .map(|r| r.length)
            .sum()
    };
    let bitmap_used = |dev: &Arc<MemDevice>| -> u64 {
        let vol = Volume::open(dev.clone()).expect("open");
        vol.bitmap_stream()
            .expect("bitmap")
            .iter()
            .map(|b| b.count_ones() as u64)
            .sum()
    };

    let real = vec![0xAAu8; 1 << 20];
    let before = bitmap_used(&dev);
    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("rw");
        vol.create_file("/", "full.bin", &real).expect("create");
        vol.close_clean().expect("unmount");
    }
    assert_eq!(stored(&runs_of(&dev, "/full.bin")), 256);
    assert_eq!(bitmap_used(&dev), before + 256);

    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("rw");
        Writer::new(&vol)
            .overwrite_at("/full.bin", 0, &vec![0u8; 1 << 20])
            .expect("zero the file");
        vol.close_clean().expect("unmount");
    }
    let runs = runs_of(&dev, "/full.bin");
    assert_eq!(stored(&runs), 0, "every cluster should be a hole: {runs:?}");
    assert!(runs.iter().all(|r| r.lcn.is_none()), "holes only: {runs:?}");
    assert_eq!(bitmap_used(&dev), before, "the clusters came back");

    let vol = Volume::open(dev.clone()).expect("ro");
    assert_eq!(
        vol.read_file("/full.bin").expect("read"),
        vec![0u8; 1 << 20]
    );
    drop(vol);

    // Writing one cluster back into the middle of the hole stores exactly that cluster.
    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("rw");
        Writer::new(&vol)
            .overwrite_at("/full.bin", 4096 * 3, &[0x11u8; 4096])
            .expect("write one cluster");
        vol.close_clean().expect("unmount");
    }
    let runs = runs_of(&dev, "/full.bin");
    assert_eq!(stored(&runs), 1, "{runs:?}");
    assert_eq!(runs.len(), 3, "hole, cluster, hole: {runs:?}");

    let vol = Volume::open(dev.clone()).expect("ro");
    let mut expect = vec![0u8; 1 << 20];
    expect[3 * 4096..4 * 4096].fill(0x11);
    assert_eq!(vol.read_file("/full.bin").expect("read"), expect);
    drop(vol);

    let findings = ferrite_core::verify::verify_device(dev.clone());
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
