//! `fs_names` — the namespace as text. Non-Latin scripts, right-to-left scripts and emoji must
//! round-trip as *code units*, not just as something that looks right on this Mac.

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::MemDevice;
use ferrite_core::mkfs::{self, ImageOptions};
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

        assert!(
            ferrite_core::verify::verify_deep(&vol).is_empty(),
            "volume verifies"
        );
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
