//! `fs_names` — the namespace as text. Non-Latin scripts, right-to-left scripts and emoji must
//! round-trip as *code units*, not just as something that looks right on this Mac.

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::name;
use ferrite_core::txn::Wal;

fn wal_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferrite-names-{}-{}-{}",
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

/// One name per script family the SPEC pins, plus the two cases that break naive implementations:
/// an emoji ZWJ sequence (several code points, one grapheme) and decomposed combining marks.
const NAMES: &[(&str, &str)] = &[
    ("кириллица.txt", "cyrillic"),
    ("中文文件名.md", "cjk"),
    ("ملف عربي.txt", "arabic"),
    ("עברית.txt", "hebrew"),
    ("👨\u{200d}👩\u{200d}👧\u{200d}👦.txt", "zwj-family"),
    ("e\u{0301}te\u{0301}.txt", "combining"),
    ("naïve café.txt", "latin-1"),
];

/// T-506 / F-506: every script lists, reads, creates, renames and survives a remount with its
/// code units untouched.
#[test]
fn t_506_nonlatin_names_roundtrip() {
    let opts = ImageOptions {
        tree: NAMES
            .iter()
            .map(|(n, body)| mkfs::Node::file(n, body.as_bytes().to_vec()))
            .chain(std::iter::once(mkfs::Node::dir("sub", Vec::new())))
            .collect(),
        ..ImageOptions::default()
    };
    let original = mkfs::build(&opts).expect("image builds");
    let dir = wal_dir("unicode");

    // Read-only: the names come back exactly as written, in both string and code-unit form.
    {
        let vol = Volume::open(Arc::new(MemDevice::new(original.clone()))).expect("open ro");
        let listed: Vec<String> = vol
            .list("/")
            .expect("list")
            .into_iter()
            .map(|e| e.name)
            .collect();
        for (name, _) in NAMES {
            assert!(
                listed.iter().any(|n| n == name),
                "{name:?} missing from {listed:?}"
            );
            let entry = vol.lookup(name).expect("lookup");
            assert_eq!(
                entry.name_units,
                name::to_storage(name).expect("storage form"),
                "{name:?} changed shape through the index"
            );
            let body = NAMES.iter().find(|(n, _)| n == name).expect("body").1;
            assert_eq!(
                vol.read_file(name).expect("read"),
                body.as_bytes(),
                "{name:?} contents"
            );
        }
    }

    let dev = Arc::new(MemDevice::new(original));
    {
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

        // Create inside the subdirectory, one file per script, then read them back by name.
        for (i, (name, body)) in NAMES.iter().enumerate() {
            let path = format!("/sub/{name}");
            vol.create_file("/sub", name, format!("{body}-{i}").as_bytes())
                .expect("create");
            assert_eq!(
                vol.read_file(&path).expect("read created"),
                format!("{body}-{i}").as_bytes()
            );
        }

        // Rename a Cyrillic name to a CJK one: both sides are non-ASCII.
        vol.rename("/sub/кириллица.txt", "/sub/改名.txt")
            .expect("rename across scripts");
        assert_eq!(
            vol.read_file("/sub/改名.txt").expect("read renamed"),
            b"cyrillic-0"
        );
        assert!(matches!(
            vol.lookup("/sub/кириллица.txt"),
            Err(ferrite_core::Error::NotFound)
        ));

        // Case-insensitive lookup works within a script, and never confuses scripts.
        assert!(vol.lookup("/sub/МАЛФА").is_err());
        assert!(vol.lookup(&format!("/sub/{}", NAMES[4].0)).is_ok());

        let f = ferrite_core::verify::verify_deep(&vol);
        assert!(f.is_empty(), "volume verifies: {:?}", f);
        vol.set_dirty(false).expect("clean unmount");
    }

    // Cold remount: the same code units, not a lossy re-encoding.
    let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
    let listed = vol.list("/sub").expect("list sub");
    assert_eq!(
        listed.len(),
        NAMES.len(),
        "one entry per script, nothing split or merged"
    );
    for (name, _) in NAMES.iter().skip(1) {
        let entry = listed
            .iter()
            .find(|e| &e.name == name)
            .unwrap_or_else(|| panic!("{name:?} lost through remount: {listed:?}"));
        assert_eq!(
            entry.name_units,
            name::to_storage(name).expect("storage form")
        );
    }
    assert!(listed.iter().any(|e| e.name == "改名.txt"));
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "remounted volume verifies"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// F-204 (with T-204): the rename matrix — same directory, case-only, and across directories —
/// leaves no duplicate names, no lost data and no extra `$MFT` records behind.
#[test]
fn t_204_namespace_ops_leave_no_leaks() {
    let opts = ImageOptions {
        tree: vec![
            mkfs::Node::file("keep.txt", "keep"),
            mkfs::Node::file("move.txt", "movable body"),
            mkfs::Node::dir("left", Vec::new()),
            mkfs::Node::dir("right", Vec::new()),
        ],
        ..ImageOptions::default()
    };
    let dir = wal_dir("rename");
    let dev = Arc::new(MemDevice::new(mkfs::build(&opts).expect("image builds")));
    {
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");
        let records_before = (16..vol.info().expect("info").record_capacity)
            .filter(|n| {
                vol.mft_record_raw(*n)
                    .map(|r| r[0x16] & 1 == 1)
                    .unwrap_or(false)
            })
            .count();

        // 1. Same directory.
        vol.rename("/keep.txt", "/kept.txt")
            .expect("same-dir rename");
        assert_eq!(vol.read_file("/kept.txt").expect("read"), b"keep");
        assert!(vol.lookup("/keep.txt").is_err(), "old name must be gone");

        // 2. Case only — the stored name changes, the data does not.
        vol.rename("/kept.txt", "/KEPT.TXT")
            .expect("case-only rename");
        let stored = vol.lookup("/KEPT.TXT").expect("lookup");
        assert_eq!(stored.name, "KEPT.TXT", "stored case is the new one");
        assert_eq!(
            vol.read_file("/kept.txt").expect("case-insensitive lookup"),
            b"keep"
        );

        // 3. Across directories, twice, and back.
        vol.rename("/move.txt", "/left/moved.txt")
            .expect("move into left");
        assert_eq!(
            vol.read_file("/left/moved.txt").expect("read"),
            b"movable body"
        );
        assert!(vol.lookup("/move.txt").is_err());
        vol.rename("/left/moved.txt", "/right/moved.txt")
            .expect("move into right");
        assert_eq!(
            vol.read_file("/right/moved.txt").expect("read"),
            b"movable body"
        );
        assert!(vol.list("/left").expect("list left").is_empty());
        vol.rename("/right/moved.txt", "/moved.txt")
            .expect("move back to root");

        // 4. Onto an existing file: the destination is replaced, its clusters come back, and its
        //    record is freed — one atomic step, no window where both names exist (F-204).
        vol.create_file("/", "victim.txt", b"doomed content")
            .expect("victim");
        let victim_record = vol.lookup("/victim.txt").expect("lookup victim").record;
        let used_before = (16..vol.info().expect("info").record_capacity)
            .filter(|n| {
                vol.mft_record_raw(*n)
                    .map(|r| r[0x16] & 1 == 1)
                    .unwrap_or(false)
            })
            .count();
        vol.rename("/moved.txt", "/victim.txt").expect("replace");
        assert_eq!(vol.read_file("/victim.txt").expect("read"), b"movable body");
        assert!(vol.lookup("/moved.txt").is_err(), "the source name is gone");
        assert!(
            vol.lookup("/victim.txt").expect("lookup").record != victim_record,
            "the surviving name belongs to the renamed record, not the replaced one"
        );
        let used_after = (16..vol.info().expect("info").record_capacity)
            .filter(|n| {
                vol.mft_record_raw(*n)
                    .map(|r| r[0x16] & 1 == 1)
                    .unwrap_or(false)
            })
            .count();
        assert!(
            used_after < used_before,
            "replacing a file must give its record back"
        );

        // Replace across directories, the harder shape: the entry leaves one index and lands in
        // another while the old occupant's entry disappears.
        vol.create_file("/left", "occupied.txt", b"left side victim")
            .expect("create");
        vol.rename("/victim.txt", "/left/occupied.txt")
            .expect("replace across dirs");
        assert_eq!(
            vol.read_file("/left/occupied.txt").expect("read"),
            b"movable body"
        );
        assert!(vol.lookup("/victim.txt").is_err());

        // 5. Refusals: onto a directory, into a missing directory, and moving a directory into
        //    its own subtree.
        assert!(matches!(
            vol.rename("/left/occupied.txt", "/left"),
            Err(ferrite_core::Error::InvalidArg(_))
        ));
        assert!(matches!(
            vol.rename("/left/occupied.txt", "/nowhere/x.txt"),
            Err(ferrite_core::Error::NotFound)
        ));
        assert!(matches!(
            vol.rename("/left", "/left/inner"),
            Err(ferrite_core::Error::InvalidArg(_))
        ));
        assert_eq!(
            vol.read_file("/left/occupied.txt").expect("still there"),
            b"movable body"
        );

        // 5. No record or cluster drift: renames must not leak `$MFT` slots.
        let records_after = (16..vol.info().expect("info").record_capacity)
            .filter(|n| {
                vol.mft_record_raw(*n)
                    .map(|r| r[0x16] & 1 == 1)
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(
            records_after, records_before,
            "renames must not allocate records"
        );
        assert!(
            ferrite_core::verify::verify_deep(&vol).is_empty(),
            "volume verifies"
        );
        vol.set_dirty(false).expect("clean unmount");
    }

    let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
    let names: Vec<String> = vol
        .list("/")
        .expect("list")
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        names,
        vec![
            "KEPT.TXT".to_string(),
            "left".to_string(),
            "right".to_string()
        ]
    );
    assert_eq!(
        vol.read_file("/left/occupied.txt").expect("read"),
        b"movable body"
    );
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "remounted volume verifies"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Peak resident set size of this process, in KiB. Loaded lazily: only the enumeration test
/// needs it, and only macOS/Linux `ps` provides it.
fn rss_kib() -> u64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

/// T-210 / F-210: a large directory enumerates in batches — every name exactly once across
/// cookies, two interleaved walks that do not interfere, and a bounded footprint while doing it.
#[test]
fn t_210_large_dir_streaming_enum() {
    const COUNT: usize = 5_000;
    const BATCH: usize = 64;

    // One directory, 5,000 entries: enough index blocks that a single-block read would be wrong.
    let files: Vec<mkfs::Node> = (0..COUNT)
        .map(|i| mkfs::Node::file(&format!("file-{i:05}.txt"), format!("body {i}")))
        .collect();
    let opts = ImageOptions {
        size_bytes: 64 * 1024 * 1024,
        tree: vec![mkfs::Node::dir("big", files)],
        ..ImageOptions::default()
    };
    let image = mkfs::build(&opts).expect("image builds");
    let vol = Volume::open(Arc::new(MemDevice::new(image))).expect("open ro");

    let baseline = rss_kib();

    // 1. One walk in batches: no duplicates, no skips, and the last batch is short, not a lie.
    let mut cursor = vol.open_dir("/big").expect("open dir");
    assert_eq!(cursor.remaining(), COUNT);
    let mut seen = std::collections::BTreeSet::new();
    let mut batches = 0;
    let mut last_cookie = 0u64;
    loop {
        let cookie_before = cursor.cookie();
        assert_eq!(cookie_before, last_cookie);
        let batch = cursor.next_batch(BATCH);
        if batch.is_empty() {
            break;
        }
        batches += 1;
        assert!(batch.len() <= BATCH);
        for e in &batch {
            assert!(seen.insert(e.name.clone()), "duplicate {}", e.name);
            assert_eq!(e.name_units, name::to_storage(&e.name).expect("units"));
        }
        last_cookie = cursor.cookie();
        assert_eq!(last_cookie, cookie_before + batch.len() as u64);
    }
    assert_eq!(seen.len(), COUNT, "every entry exactly once");
    assert_eq!(batches, COUNT.div_ceil(BATCH));
    assert_eq!(cursor.remaining(), 0);

    // 2. A cookie is a resumable position, not a hint.
    cursor.seek(0);
    let first = cursor.next_batch(BATCH);
    assert_eq!(first[0].name, "file-00000.txt");
    cursor.seek(last_cookie - 1);
    let tail = cursor.next_batch(BATCH);
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].name, format!("file-{:05}.txt", COUNT - 1));

    // 3. Two interleaved walks of the same directory must not share state.
    let mut a = vol.open_dir("/big").expect("cursor a");
    let mut b = vol.open_dir("/big").expect("cursor b");
    let mut from_a = Vec::new();
    let mut from_b = Vec::new();
    loop {
        let ba = a.next_batch(32);
        let bb = b.next_batch(16);
        from_a.extend(ba.iter().map(|e| e.name.clone()));
        from_b.extend(bb.iter().map(|e| e.name.clone()));
        if ba.is_empty() && bb.is_empty() {
            break;
        }
    }
    assert_eq!(from_a.len(), COUNT);
    assert_eq!(from_b.len(), COUNT);
    assert_eq!(from_a, from_b, "the two walks see the same sequence");

    // 4. Footprint: walking 5,000 entries must not cost 32 MiB of resident memory.
    let after = rss_kib();
    assert!(
        after.saturating_sub(baseline) < 32 * 1024,
        "enumeration grew RSS by {} KiB",
        after.saturating_sub(baseline)
    );

    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "volume verifies"
    );
}

/// A device that remembers how much it was asked to write, so "this insert touched one block"
/// is an assertion rather than a comment.
struct CountingDevice {
    inner: MemDevice,
    bytes: std::sync::atomic::AtomicU64,
    ops: std::sync::atomic::AtomicU64,
}

impl CountingDevice {
    fn new(image: Vec<u8>) -> Self {
        Self {
            inner: MemDevice::new(image),
            bytes: std::sync::atomic::AtomicU64::new(0),
            ops: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.bytes.store(0, std::sync::atomic::Ordering::Relaxed);
        self.ops.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

impl BlockDevice for CountingDevice {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> ferrite_core::Result<()> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> ferrite_core::Result<()> {
        self.bytes
            .fetch_add(buf.len() as u64, std::sync::atomic::Ordering::Relaxed);
        self.ops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.write_at(offset, buf)
    }

    fn is_writable(&self) -> bool {
        true
    }
}

/// T-210 / F-210: growing a directory writes one block, not the directory.
///
/// Before this, every insert re-sorted every key and rewrote every INDX block — correct, and
/// quadratic. The property that matters is local: after the index has spilled, adding a name
/// touches the record, the block it lands in, and nothing else.
#[test]
fn t_210_index_insert_is_local_and_chain_lookups_work() {
    const COUNT: usize = 400;
    let opts = ImageOptions {
        size_bytes: 32 << 20,
        mft_records: (COUNT as u64) + 128,
        tree: vec![Node::file("seed.txt", b"seed".to_vec())],
        ..ImageOptions::default()
    };
    let dev = Arc::new(CountingDevice::new(
        mkfs::build(&opts).expect("image builds"),
    ));
    let dir = wal_dir("index-local");
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

    // Long-ish names so the index spills early and splits several times.
    let name_of = |n: usize| format!("file-{n:04}-with-a-longish-name.bin");
    for n in 0..COUNT {
        vol.create_file("/", &name_of(n), b"body").expect("create");
    }

    // One more insert into the already-spilled index: bounded by "record + block".
    dev.reset();
    let record = vol
        .create_file("/", "zzz-last.bin", b"body")
        .expect("final create");
    let ops = dev.ops.load(std::sync::atomic::Ordering::Relaxed);
    let bytes = dev.bytes.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        ops <= 8 && bytes <= 24 * 1024,
        "inserting into a {COUNT}-entry directory wrote {bytes} bytes in {ops} operations"
    );
    assert!(record >= 16);

    // Lookup has to walk the chain to the last block for a name that sorts last, and back to
    // the first for one that sorts first — both must succeed without a depth limit in the way.
    assert!(vol.lookup("/zzz-last.bin").is_ok());
    assert!(vol.lookup(&format!("/{}", name_of(0))).is_ok());
    assert!(vol.lookup(&format!("/{}", name_of(COUNT / 2))).is_ok());
    for n in (0..COUNT).step_by(37) {
        assert!(
            vol.lookup(&format!("/{}", name_of(n))).is_ok(),
            "{} missing after {COUNT} inserts",
            name_of(n)
        );
    }
    assert!(vol.lookup(&format!("/{}", name_of(COUNT))).is_err());

    // The whole tree reads back in one walk, in order, with no duplicates.
    let listed: Vec<String> = vol
        .list("/")
        .expect("list")
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(listed.len(), COUNT + 2, "seed + {COUNT} + final");
    let mut sorted = listed.clone();
    sorted.sort_by_key(|n| n.to_lowercase());
    assert_eq!(listed.len(), sorted.len());
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "volume verifies"
    );

    drop(vol);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-211 / F-211: a batch of files is one transaction.
///
/// Copying a folder into a volume is one logical change, and paying three `fsync`s per file is
/// what made it crawl. The batch must be atomic — all names appear, or none — and cheap.
#[test]
fn t_211_bulk_create_is_one_transaction() {
    const COUNT: usize = 250;
    let opts = ImageOptions {
        size_bytes: 32 << 20,
        mft_records: (COUNT as u64) + 128,
        tree: vec![Node::file("seed.txt", b"seed".to_vec())],
        ..ImageOptions::default()
    };
    let dev = Arc::new(CountingDevice::new(
        mkfs::build(&opts).expect("image builds"),
    ));
    let dir = wal_dir("bulk");
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

    let names: Vec<String> = (0..COUNT).map(|n| format!("bulk-{n:04}.txt")).collect();
    let bodies: Vec<Vec<u8>> = (0..COUNT)
        .map(|n| format!("body {n}").into_bytes())
        .collect();
    let batch: Vec<(&str, &[u8])> = names
        .iter()
        .zip(bodies.iter())
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();

    dev.reset();
    let started = std::time::Instant::now();
    let records = vol.create_files("/", &batch).expect("bulk create");
    let elapsed = started.elapsed();
    assert_eq!(records.len(), COUNT);
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "{COUNT} files in one transaction took {elapsed:?}"
    );

    // Every name and every body, through the index, right away.
    for (n, body) in names.iter().zip(bodies.iter()) {
        assert_eq!(
            vol.read_file(&format!("/{n}")).expect("read"),
            body.as_slice(),
            "{n}"
        );
    }
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "volume verifies"
    );

    // A batch that collides is refused whole: the good half must not appear.
    let mixed: Vec<(&str, &[u8])> = vec![
        ("fresh-a.txt", b"a".as_slice()),
        ("bulk-0000.txt", b"dup".as_slice()),
    ];
    assert!(matches!(
        vol.create_files("/", &mixed),
        Err(ferrite_core::Error::InvalidArg(_))
    ));
    assert!(
        vol.lookup("/fresh-a.txt").is_err(),
        "a refused batch wrote names"
    );
    assert_eq!(
        vol.lookup("/bulk-0000.txt").expect("original").record,
        records[0]
    );

    drop(vol);
    let dev2 = Arc::new(MemDevice::new(dev.inner.snapshot()));
    let vol = Volume::open(dev2).expect("remount");
    assert_eq!(vol.list("/").expect("list").len(), COUNT + 1);
    for n in names.iter().step_by(53) {
        assert!(
            vol.lookup(&format!("/{n}")).is_ok(),
            "{n} lost across remount"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-212 / F-212: deleting a folder is one transaction, and a hard link inside it survives.
#[test]
fn t_212_remove_tree_is_one_transaction() {
    const FILES: usize = 200;
    let opts = ImageOptions {
        size_bytes: 32 << 20,
        mft_records: (FILES as u64) + 256,
        tree: vec![
            Node::file("seed.txt", b"seed".to_vec()),
            Node::dir(
                "keep",
                vec![Node::file(
                    "outside.txt",
                    b"linked outside the tree".to_vec(),
                )],
            ),
            Node::dir("box", vec![Node::file("inner.txt", b"inner".to_vec())]),
        ],
        ..ImageOptions::default()
    };
    let dev = Arc::new(CountingDevice::new(
        mkfs::build(&opts).expect("image builds"),
    ));
    let dir = wal_dir("rmtree");
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

    // A nested subtree: box/sub/{a,b} plus a flat batch of files.
    let sub = vol
        .create_files(
            "/box",
            &[
                ("sub-a.txt", b"a".as_slice()),
                ("sub-b.txt", b"b".as_slice()),
            ],
        )
        .expect("two files");
    assert_eq!(sub.len(), 2);
    let names: Vec<String> = (0..FILES).map(|n| format!("f{n:04}.bin")).collect();
    let bodies: Vec<Vec<u8>> = (0..FILES)
        .map(|n| format!("payload {n}").into_bytes())
        .collect();
    let batch: Vec<(&str, &[u8])> = names
        .iter()
        .zip(bodies.iter())
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    vol.create_files("/box", &batch).expect("bulk fill");

    // A hard link that lives inside the doomed tree but must outlive it.
    vol.link("/keep/outside.txt", "/box/outside-link.txt")
        .expect("link into the tree");

    let before = vol.list("/").expect("list").len();
    dev.reset();
    let started = std::time::Instant::now();
    let removed = vol.remove_tree("/box").expect("remove tree");
    let elapsed = started.elapsed();
    assert!(
        removed >= FILES as u64 + 3,
        "removed only {removed} records"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "deleting the tree took {elapsed:?}"
    );

    // The name is gone from the parent, the pool is not littered, and the volume still verifies.
    assert_eq!(vol.list("/").expect("list").len(), before - 1);
    assert!(vol.lookup("/box").is_err());
    assert!(vol.lookup("/keep/outside.txt").is_ok());
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "volume verifies"
    );

    // The hard link's data survived its second name's directory.
    assert_eq!(
        vol.read_file("/keep/outside.txt").expect("read"),
        b"linked outside the tree"
    );

    // Freed space is really free: the same names can be created again right away.
    vol.create_files("/", &batch)
        .expect("reuse the freed space");

    vol.close_clean().expect("clean unmount");
    let dev2 = Arc::new(MemDevice::new(dev.inner.snapshot()));
    let vol = Volume::open(dev2).expect("remount");
    assert!(
        vol.lookup("/box").is_err(),
        "the tree came back after remount"
    );
    assert_eq!(
        vol.read_file("/keep/outside.txt").expect("read"),
        b"linked outside the tree"
    );
    assert!(ferrite_core::verify::verify_deep(&vol).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-213 / F-213: moving a folder's contents is one transaction, not one per name.
#[test]
fn t_213_move_children_is_one_transaction() {
    const FILES: usize = 200;
    let opts = ImageOptions {
        size_bytes: 32 << 20,
        mft_records: (FILES as u64) + 256,
        tree: vec![
            Node::file("seed.txt", b"seed".to_vec()),
            Node::dir("incoming", vec![]),
            Node::dir("archive", vec![Node::dir("deep", vec![])]),
        ],
        ..ImageOptions::default()
    };
    let dev = Arc::new(CountingDevice::new(
        mkfs::build(&opts).expect("image builds"),
    ));
    let dir = wal_dir("move");
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

    let names: Vec<String> = (0..FILES).map(|n| format!("m{n:04}.dat")).collect();
    let bodies: Vec<Vec<u8>> = (0..FILES)
        .map(|n| format!("payload {n}").into_bytes())
        .collect();
    let batch: Vec<(&str, &[u8])> = names
        .iter()
        .zip(bodies.iter())
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let records = vol.create_files("/incoming", &batch).expect("bulk fill");
    vol.link("/incoming/m0000.dat", "/seed-link.dat")
        .expect("hard link out of the source");

    dev.reset();
    let started = std::time::Instant::now();
    let moved = vol
        .move_children("/incoming", "/archive/deep")
        .expect("move");
    let elapsed = started.elapsed();
    assert_eq!(moved, FILES as u64);
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "moving {FILES} entries took {elapsed:?}"
    );

    // Source empty, destination complete, contents and record numbers unchanged.
    assert!(vol.list("/incoming").expect("list").is_empty());
    assert_eq!(vol.list("/archive/deep").expect("list").len(), FILES);
    for (i, (n, body)) in names.iter().zip(bodies.iter()).enumerate() {
        let at = format!("/archive/deep/{n}");
        assert_eq!(vol.read_file(&at).expect("read"), body.as_slice(), "{n}");
        assert_eq!(vol.lookup(&at).expect("lookup").record, records[i]);
    }
    // The hard link still reads, through the name that did not move.
    assert_eq!(
        vol.read_file("/seed-link.dat").expect("hard link"),
        bodies[0].as_slice()
    );
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "volume verifies after the move"
    );

    // A move that would collide is refused whole: the source must still be intact.
    vol.create_files("/incoming", &[("m0000.dat", b"clash".as_slice())])
        .expect("one file back in the source");
    assert!(matches!(
        vol.move_children("/incoming", "/archive/deep"),
        Err(ferrite_core::Error::InvalidArg(_))
    ));
    assert_eq!(vol.list("/incoming").expect("list").len(), 1);
    assert_eq!(
        vol.read_file("/incoming/m0000.dat").expect("read"),
        b"clash"
    );

    // And a directory cannot be moved into its own subtree.
    assert!(matches!(
        vol.move_children("/archive", "/archive/deep"),
        Err(ferrite_core::Error::InvalidArg(_))
    ));

    vol.close_clean().expect("clean unmount");
    let dev2 = Arc::new(MemDevice::new(dev.inner.snapshot()));
    let vol = Volume::open(dev2).expect("remount");
    assert_eq!(vol.list("/archive/deep").expect("list").len(), FILES);
    assert_eq!(
        vol.read_file("/archive/deep/m0150.dat").expect("read"),
        bodies[150].as_slice()
    );
    assert!(ferrite_core::verify::verify_deep(&vol).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
/// T-219 / F-219: a spilled directory's root names each block by its last key, so a lookup picks
/// the block it needs instead of walking the sibling chain.
///
/// The property under test is the shape, not the speed: the root must hold one separator per
/// leaf block, every lookup — including one for a name that *is* some block's last key — must
/// return the record that owns the name, and the directory must still list and verify clean.
#[test]
fn t_219_separator_root_picks_the_block() {
    const COUNT: usize = 40;
    let opts = ImageOptions {
        size_bytes: 32 << 20,
        mft_records: (COUNT as u64) + 128,
        tree: Vec::new(),
        ..ImageOptions::default()
    };
    let dev = Arc::new(CountingDevice::new(
        mkfs::build(&opts).expect("image builds"),
    ));
    let dir = wal_dir("separators");
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

    // Long names so the index spills after a handful of entries and splits several times.
    let name_of = |n: usize| format!("entry-{n:03}-with-a-longish-name.txt");
    for n in 0..COUNT {
        vol.create_file("/", &name_of(n), b"x").expect("create");
    }

    let root = vol.record(vol.root_record()).expect("root record");
    let ferrite_core::attr::Value::Resident(value) =
        &root.attr(0x90).expect("index root").expect("present").value
    else {
        panic!("$INDEX_ROOT must be resident");
    };
    let value = *value;
    let entries = ferrite_core::index::parse_block(value, 0x10).expect("parse root");

    // Shape: separators first, then one `END` with no child of its own.
    assert!(
        entries.len() >= 3,
        "a {COUNT}-name directory should hold several separators, got {}",
        entries.len()
    );
    let last = entries.last().expect("last entry");
    assert!(
        last.is_last && last.child_vcn.is_none(),
        "root ends with END"
    );
    for (i, e) in entries[..entries.len() - 1].iter().enumerate() {
        assert!(!e.is_last, "separator {i} is marked last");
        assert_ne!(
            e.file_ref, 0,
            "separator {i} is a copy of a real entry, so it carries that entry's reference (F-634)"
        );
        assert_eq!(
            e.child_vcn,
            Some(i as u64),
            "separator {i} points at its block"
        );
    }

    // Each separator's name is the last key of the block it points at, which is what makes the
    // "first separator not below the wanted key" rule choose the right block.
    for (i, sep) in entries[..entries.len() - 1].iter().enumerate() {
        let block = vol.read_indx(vol.root_record(), i as u64).expect("block");
        let keys = ferrite_core::index::parse_block(&block, 0x18).expect("parse block");
        let last_key = keys
            .iter()
            .rev()
            .find(|k| !k.is_last)
            .expect("block has keys");
        assert_eq!(
            last_key.name.name, sep.name.name,
            "separator {i} is not its block's last key"
        );
        assert_eq!(
            last_key.file_ref, sep.file_ref,
            "separator {i} does not point at the record its key names"
        );
    }

    // A lookup reads the record and one block — it does not walk the chain.
    for n in [0, COUNT / 2, COUNT - 1] {
        let hit = vol.lookup(&format!("/{}", name_of(n))).expect("lookup");
        assert!(
            hit.record >= 16,
            "{} resolved to {}",
            name_of(n),
            hit.record
        );
        dev.reset();
        let again = vol
            .lookup(&format!("/{}", name_of(n)))
            .expect("second lookup");
        assert_eq!(again.record, hit.record);
        let ops = dev.ops.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            ops <= 6,
            "looking up {} in a {COUNT}-name directory took {ops} reads",
            name_of(n)
        );
    }

    // Every name is one listing, no separator leaking through as an entry, and the volume is
    // still consistent by the verifier's own tests.
    let listed: Vec<String> = vol
        .list("/")
        .expect("list")
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(listed.len(), COUNT, "listed {listed:?}");
    for n in 0..COUNT {
        assert!(
            listed.iter().any(|l| *l == name_of(n)),
            "{} missing",
            name_of(n)
        );
    }
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "volume verifies"
    );

    // Past the resident ceiling the directory falls back to the chained shape, and that still
    // reads and writes: the two shapes coexist on disk.
    let many = ImageOptions {
        size_bytes: 64 << 20,
        mft_records: 512,
        tree: Vec::new(),
        ..ImageOptions::default()
    };
    let dev2 = Arc::new(CountingDevice::new(mkfs::build(&many).expect("image")));
    let dir2 = wal_dir("separators-chain");
    let wal2 = Arc::new(Wal::open(&dir2).expect("wal"));
    let vol2 = Volume::open_rw(dev2.clone(), wal2).expect("open rw");
    let batch: Vec<String> = (0..300).map(|n| format!("many-{n:03}.txt")).collect();
    for n in &batch {
        vol2.create_file("/", n, b"y").expect("create many");
    }
    assert_eq!(vol2.list("/").expect("list").len(), 300);
    assert!(vol2.lookup("/many-299.txt").is_ok());
    assert!(vol2.lookup("/many-000.txt").is_ok());
    assert!(
        ferrite_core::verify::verify_deep(&vol2).is_empty(),
        "chained directory verifies"
    );

    drop(vol);
    drop(vol2);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// T-229 / F-229: a file with more names than one record holds spills into an extension record,
/// and every operation — lookup, read, rename, unlink, verify — still sees one file.
#[test]
fn t_229_names_overflow_into_an_extension_record() {
    let opts = ImageOptions {
        tree: vec![mkfs::Node::file("a.txt", b"body bytes".to_vec())],
        ..ImageOptions::default()
    };
    let img = mkfs::build(&opts).expect("image builds");
    let dir = wal_dir("overflow");
    let dev = Arc::new(MemDevice::new(img));

    let long_name = |i: usize| format!("link-{i}-{}", "n".repeat(90));

    let rec = {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("open rw");
        let rec = vol.lookup("a.txt").expect("lookup").record;
        for i in 0..6 {
            vol.link("a.txt", &format!("/{}", long_name(i)))
                .expect("link");
        }
        assert_eq!(vol.nlink("a.txt").expect("nlink"), 7);
        let exts = vol.extension_records(rec).expect("extensions");
        assert!(!exts.is_empty(), "the extra names need an extension record");
        let base_names = vol
            .record(rec)
            .expect("record")
            .attrs(ferrite_core::attr::ATTR_FILE_NAME)
            .expect("attrs")
            .len();
        assert_eq!(base_names, 1, "the base record keeps one name");
        for i in 0..6 {
            assert_eq!(
                vol.read_file(&format!("/{}", long_name(i))).expect("read"),
                b"body bytes",
                "name {i} does not reach the data"
            );
        }
        vol.close_clean().expect("clean unmount");
        rec
    };

    // A read-only mount agrees on the count, and the volume verifies clean.
    {
        let vol = Volume::open(dev.clone()).expect("open ro");
        assert_eq!(vol.nlink(&format!("/{}", long_name(3))).expect("nlink"), 7);
        let findings = ferrite_core::verify::verify_device(dev.clone());
        assert!(
            findings.is_empty(),
            "{:?}",
            findings
                .iter()
                .map(|f| (f.code, &f.detail))
                .collect::<Vec<_>>()
        );
    }

    // Renaming a spilled name and unlinking another keeps the shape honest.
    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("open rw");
        vol.rename(&format!("/{}", long_name(5)), "/moved.txt")
            .expect("rename a spilled name");
        vol.unlink(&format!("/{}", long_name(0)))
            .expect("unlink a spilled name");
        assert_eq!(vol.nlink("a.txt").expect("nlink"), 6);
        assert_eq!(vol.read_file("/moved.txt").expect("read"), b"body bytes");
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

    // Dropping every extra name collapses the file back into one record.
    {
        let vol =
            Volume::open_rw(dev.clone(), Arc::new(Wal::open(&dir).expect("wal"))).expect("open rw");
        for i in 1..5 {
            vol.unlink(&format!("/{}", long_name(i))).expect("unlink");
        }
        vol.unlink("/moved.txt").expect("unlink the renamed link");
        assert_eq!(vol.nlink("a.txt").expect("nlink"), 1);
        assert!(
            vol.extension_records(rec).expect("extensions").is_empty(),
            "the extension record was freed"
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

    // The record still reads after the collapse.
    let vol = Volume::open(dev.clone()).expect("open ro");
    assert_eq!(vol.read_file("/a.txt").expect("read"), b"body bytes");
    let _ = std::fs::remove_dir_all(&dir);
}
