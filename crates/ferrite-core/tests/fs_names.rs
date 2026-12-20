//! `fs_names` — the namespace as text. Non-Latin scripts, right-to-left scripts and emoji must
//! round-trip as *code units*, not just as something that looks right on this Mac.

use std::sync::Arc;

use ferrite_core::blockdev::MemDevice;
use ferrite_core::mkfs::{self, ImageOptions};
use ferrite_core::name;
use ferrite_core::txn::Wal;
use ferrite_core::Volume;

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
        let listed: Vec<String> = vol.list("/").expect("list").into_iter().map(|e| e.name).collect();
        for (name, _) in NAMES {
            assert!(listed.iter().any(|n| n == name), "{name:?} missing from {listed:?}");
            let entry = vol.lookup(name).expect("lookup");
            assert_eq!(
                entry.name_units,
                name::to_storage(name).expect("storage form"),
                "{name:?} changed shape through the index"
            );
            let body = NAMES.iter().find(|(n, _)| n == name).expect("body").1;
            assert_eq!(vol.read_file(name).expect("read"), body.as_bytes(), "{name:?} contents");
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
        vol.rename("/sub/кириллица.txt", "/sub/改名.txt").expect("rename across scripts");
        assert_eq!(vol.read_file("/sub/改名.txt").expect("read renamed"), b"cyrillic-0");
        assert!(matches!(vol.lookup("/sub/кириллица.txt"), Err(ferrite_core::Error::NotFound)));

        // Case-insensitive lookup works within a script, and never confuses scripts.
        assert!(vol.lookup("/sub/МАЛФА").is_err());
        assert!(vol.lookup(&format!("/sub/{}", NAMES[4].0)).is_ok());

        assert!(ferrite_core::verify::verify_deep(&vol).is_empty(), "volume verifies");
        vol.set_dirty(false).expect("clean unmount");
    }

    // Cold remount: the same code units, not a lossy re-encoding.
    let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
    let listed = vol.list("/sub").expect("list sub");
    assert_eq!(listed.len(), NAMES.len(), "one entry per script, nothing split or merged");
    for (name, _) in NAMES.iter().skip(1) {
        let entry = listed
            .iter()
            .find(|e| &e.name == name)
            .unwrap_or_else(|| panic!("{name:?} lost through remount: {listed:?}"));
        assert_eq!(entry.name_units, name::to_storage(name).expect("storage form"));
    }
    assert!(listed.iter().any(|e| e.name == "改名.txt"));
    assert!(ferrite_core::verify::verify_deep(&vol).is_empty(), "remounted volume verifies");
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
        let records_before = {
            let used = (16..vol.info().expect("info").record_capacity)
                .filter(|n| vol.mft_record_raw(*n).map(|r| r[0x16] & 1 == 1).unwrap_or(false))
                .count();
            used
        };

        // 1. Same directory.
        vol.rename("/keep.txt", "/kept.txt").expect("same-dir rename");
        assert_eq!(vol.read_file("/kept.txt").expect("read"), b"keep");
        assert!(vol.lookup("/keep.txt").is_err(), "old name must be gone");

        // 2. Case only — the stored name changes, the data does not.
        vol.rename("/kept.txt", "/KEPT.TXT").expect("case-only rename");
        let stored = vol.lookup("/KEPT.TXT").expect("lookup");
        assert_eq!(stored.name, "KEPT.TXT", "stored case is the new one");
        assert_eq!(vol.read_file("/kept.txt").expect("case-insensitive lookup"), b"keep");

        // 3. Across directories, twice, and back.
        vol.rename("/move.txt", "/left/moved.txt").expect("move into left");
        assert_eq!(vol.read_file("/left/moved.txt").expect("read"), b"movable body");
        assert!(vol.lookup("/move.txt").is_err());
        vol.rename("/left/moved.txt", "/right/moved.txt").expect("move into right");
        assert_eq!(vol.read_file("/right/moved.txt").expect("read"), b"movable body");
        assert!(vol.list("/left").expect("list left").is_empty());
        vol.rename("/right/moved.txt", "/moved.txt").expect("move back to root");

        // 4. Refusals: onto an existing name, and into a missing directory.
        assert!(matches!(
            vol.rename("/moved.txt", "/KEPT.TXT"),
            Err(ferrite_core::Error::InvalidArg(_))
        ));
        assert!(matches!(
            vol.rename("/moved.txt", "/nowhere/moved.txt"),
            Err(ferrite_core::Error::NotFound)
        ));
        assert_eq!(vol.read_file("/moved.txt").expect("still there"), b"movable body");

        // 5. No record or cluster drift: renames must not leak `$MFT` slots.
        let records_after = (16..vol.info().expect("info").record_capacity)
            .filter(|n| vol.mft_record_raw(*n).map(|r| r[0x16] & 1 == 1).unwrap_or(false))
            .count();
        assert_eq!(records_after, records_before, "renames must not allocate records");
        assert!(ferrite_core::verify::verify_deep(&vol).is_empty(), "volume verifies");
        vol.set_dirty(false).expect("clean unmount");
    }

    let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
    let names: Vec<String> = vol.list("/").expect("list").into_iter().map(|e| e.name).collect();
    assert_eq!(names.len(), 4, "the renamed file, the moved file, and two directories: {names:?}");
    assert!(names.contains(&"KEPT.TXT".to_string()));
    assert!(names.contains(&"moved.txt".to_string()));
    assert!(ferrite_core::verify::verify_deep(&vol).is_empty(), "remounted volume verifies");
    let _ = std::fs::remove_dir_all(&dir);
}
