//! `fs_attrs` — what `stat` sees: timestamps at full fidelity, ownership, modes, and the
//! macOS metadata that has to survive a round trip through NTFS.
//!
//! Everything here is checked on disk, not through a cache: the point of the suite is that the
//! values a Finder window shows are the values Windows will show.

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::MemDevice;
use ferrite_core::mkfs::{self, FIXTURE_FILETIME, ImageOptions};
use ferrite_core::txn::Wal;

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
        let rec = vol
            .record(vol.lookup("hello.txt").expect("lookup").record)
            .expect("record");
        let times = vol.times(&rec).expect("times");
        assert_eq!(
            times.created, FIXTURE_FILETIME,
            "birthtime comes from $STANDARD_INFORMATION"
        );
        assert_eq!(times.modified, FIXTURE_FILETIME);
        assert_eq!(times.accessed, FIXTURE_FILETIME);
    }

    let dev = Arc::new(MemDevice::new(original.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let rec = vol
            .record(vol.lookup("hello.txt").expect("lookup").record)
            .expect("record");
        let before = vol.times(&rec).expect("times");

        // A value that only survives if nothing truncates to seconds or milliseconds.
        let precise = 133_000_000_000_000_001u64;
        let touched = before.patched_with(Some(precise), Some(precise + 7));
        vol.set_times("hello.txt", touched).expect("utimensat");

        let rec = vol
            .record(vol.lookup("hello.txt").expect("lookup").record)
            .expect("record");
        let after = vol.times(&rec).expect("times");
        assert_eq!(after.modified, precise, "mtime keeps 100 ns precision");
        assert_eq!(after.accessed, precise + 7);
        assert_eq!(
            after.created, before.created,
            "utimensat must not rewrite birthtime"
        );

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
    let rec = vol
        .record(vol.lookup("hello.txt").expect("lookup").record)
        .expect("record");
    let times = vol.times(&rec).expect("times");
    assert_eq!(times.modified, 133_000_000_000_000_001);
    assert_eq!(times.created, FIXTURE_FILETIME);
    let fn_attr = rec
        .attr(ferrite_core::attr::ATTR_FILE_NAME)
        .expect("attr")
        .expect("some");
    let fn_value = vol.attr_bytes(&fn_attr).expect("value");
    let listed = u64::from_le_bytes(fn_value[0x10..0x18].try_into().expect("mtime"));
    assert_eq!(
        listed, times.modified,
        "the directory entry shows the same mtime"
    );
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "a volume with edited times must still verify clean"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A fresh read-write volume, plus the WAL directory that has to be cleaned up afterwards.
fn rw_volume() -> (Arc<MemDevice>, Arc<Wal>, std::path::PathBuf) {
    let dev = Arc::new(MemDevice::new(image()));
    let dir = wal_dir("xattr");
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    (dev, wal, dir)
}

/// T-209 / F-209: an xattr is an alternate `$DATA` stream — resident when it fits in the record,
/// clusters of its own when it does not — and the two forms convert cleanly in both directions.
#[test]
fn t_209_xattr_stream_mapping() {
    let (dev, wal, dir) = rw_volume();
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");

        // Small values live inside the record: no clusters, nothing to free.
        vol.set_xattr("hello.txt", "user.comment", b"first")
            .expect("set xattr");
        assert_eq!(
            vol.get_xattr("hello.txt", "user.comment").expect("get"),
            b"first"
        );
        assert_eq!(
            vol.list_xattrs("hello.txt").expect("list"),
            vec!["user.comment".to_string()]
        );
        assert_eq!(
            vol.read_file("hello.txt").expect("contents").as_slice(),
            b"hello from ferrite\n"
        );

        // A second one coexists, and the unnamed `$DATA` never shows up as a stream.
        vol.set_xattr("hello.txt", "com.apple.quarantine", b"0081;0000;Safari;")
            .expect("set 2");
        let mut listed = vol.list_xattrs("hello.txt").expect("list");
        listed.sort();
        assert_eq!(
            listed,
            vec![
                "com.apple.quarantine".to_string(),
                "user.comment".to_string()
            ]
        );

        // 64 KiB forces the non-resident form; every byte has to come back.
        let big: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
        vol.set_xattr("hello.txt", "user.blob", &big)
            .expect("set big");
        assert_eq!(
            vol.get_xattr("hello.txt", "user.blob").expect("get big"),
            big
        );
        assert_eq!(
            vol.read_file("hello.txt").expect("contents").as_slice(),
            b"hello from ferrite\n"
        );

        // Overwriting a non-resident stream with a tiny value gives its clusters back: the bitmap
        // must not leak the ones the big value held.
        vol.set_xattr("hello.txt", "user.blob", b"shrunk")
            .expect("shrink");
        assert_eq!(
            vol.get_xattr("hello.txt", "user.blob").expect("get"),
            b"shrunk"
        );

        // And back up again, into a different allocation.
        vol.set_xattr("hello.txt", "user.blob", &big)
            .expect("regrow");
        assert_eq!(
            vol.get_xattr("hello.txt", "user.blob")
                .expect("get regrown"),
            big
        );

        // Deleting returns everything.
        vol.remove_xattr("hello.txt", "user.blob").expect("rm");
        assert!(matches!(
            vol.get_xattr("hello.txt", "user.blob"),
            Err(ferrite_core::Error::NotFound)
        ));
        assert!(matches!(
            vol.remove_xattr("hello.txt", "user.blob"),
            Err(ferrite_core::Error::NotFound)
        ));

        // Names macOS can send that we must refuse — cleanly, without touching the record.
        let entry = vol.lookup("hello.txt").expect("lookup");
        let raw_before = vol.mft_record_raw(entry.record).expect("raw");
        for name in [
            "",
            "with/slash",
            "with\\backslash",
            "with:colon",
            "$MFT",
            "a\u{0}b",
        ] {
            match vol.set_xattr("hello.txt", name, b"x") {
                Err(ferrite_core::Error::InvalidArg(_)) => {}
                other => panic!("{name:?} should be InvalidArg, got {other:?}"),
            }
        }
        let too_long = "u".repeat(256);
        assert!(matches!(
            vol.set_xattr("hello.txt", &too_long, b"x"),
            Err(ferrite_core::Error::InvalidArg(_))
        ));
        assert!(matches!(
            vol.set_xattr(
                "hello.txt",
                "user.huge",
                &vec![0u8; ferrite_core::fs::XATTR_MAX_VALUE + 1]
            ),
            Err(ferrite_core::Error::InvalidArg(_))
        ));
        assert!(matches!(
            vol.set_xattr("nope.txt", "user.comment", b"x"),
            Err(ferrite_core::Error::NotFound)
        ));
        assert_eq!(
            vol.list_xattrs("hello.txt").expect("list").len(),
            2,
            "none of those landed"
        );
        let raw_after = vol.mft_record_raw(entry.record).expect("raw");
        assert_eq!(
            support::sha256(&raw_before),
            support::sha256(&raw_after),
            "a refused xattr must not touch the record"
        );

        assert!(
            ferrite_core::verify::verify_deep(&vol).is_empty(),
            "stream churn must leave $Bitmap and the records consistent"
        );
        vol.set_dirty(false).expect("clean unmount");
    }

    // Cold remount: the surviving stream is on disk, and the deleted one is gone.
    let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
    assert_eq!(
        vol.get_xattr("hello.txt", "user.comment").expect("get"),
        b"first"
    );
    let mut listed = vol.list_xattrs("hello.txt").expect("list");
    listed.sort();
    assert_eq!(
        listed,
        vec![
            "com.apple.quarantine".to_string(),
            "user.comment".to_string()
        ]
    );
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "remounted volume verifies"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-208 / F-208: the Finder round-trip — `com.apple.FinderInfo` (32 bytes), resource fork, and
/// quarantine survive a remount byte for byte, and the file's own data is untouched by them.
#[test]
fn t_208_finder_metadata_roundtrip() {
    let (dev, wal, dir) = rw_volume();

    // The Finder's type/creator block: 'TEXT' 'ttxt', plus a label and window position.
    let mut finder_info = [0u8; 32];
    finder_info[0..4].copy_from_slice(b"TEXT");
    finder_info[4..8].copy_from_slice(b"ttxt");
    finder_info[9] = 4; // green label
    finder_info[16..18].copy_from_slice(&120u16.to_be_bytes());
    finder_info[18..20].copy_from_slice(&80u16.to_be_bytes());

    // A resource fork is just another stream, and on macOS it can be tens of kilobytes.
    let resource: Vec<u8> = (0..40_000u32).map(|i| (i * 7 % 256) as u8).collect();

    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        vol.set_xattr("hello.txt", "com.apple.FinderInfo", &finder_info)
            .expect("finderinfo");
        vol.set_xattr("hello.txt", "com.apple.ResourceFork", &resource)
            .expect("rsrc");
        vol.set_xattr(
            "hello.txt",
            "com.apple.quarantine",
            b"0081;65a1f0c2;Safari;F5A1B2C3-0000-4000-8000-000000000001",
        )
        .expect("quarantine");

        // Writing the metadata did not disturb the file's contents or its timestamps.
        assert_eq!(
            vol.read_file("hello.txt").expect("contents").as_slice(),
            b"hello from ferrite\n"
        );
        let rec = vol
            .record(vol.lookup("hello.txt").expect("lookup").record)
            .expect("record");
        assert_eq!(vol.times(&rec).expect("times").created, FIXTURE_FILETIME);
        assert!(
            ferrite_core::verify::verify_deep(&vol).is_empty(),
            "volume verifies"
        );
        vol.set_dirty(false).expect("clean unmount");
    }

    // What a Finder window does next: mount cold and read the metadata back.
    let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
    assert_eq!(
        vol.get_xattr("hello.txt", "com.apple.FinderInfo")
            .expect("finderinfo"),
        finder_info
    );
    assert_eq!(
        vol.get_xattr("hello.txt", "com.apple.ResourceFork")
            .expect("rsrc"),
        resource
    );
    assert_eq!(
        vol.get_xattr("hello.txt", "com.apple.quarantine")
            .expect("quarantine"),
        b"0081;65a1f0c2;Safari;F5A1B2C3-0000-4000-8000-000000000001"
    );
    assert_eq!(
        vol.read_file("hello.txt").expect("contents").as_slice(),
        b"hello from ferrite\n"
    );

    // The same attributes listed on another file must not leak across records.
    assert!(vol.list_xattrs("hello.txt").expect("list").len() == 3);
    assert!(
        vol.list_xattrs("dir").is_err() || vol.list_xattrs("dir").expect("list dir").is_empty()
    );

    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "metadata survives verify"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-205 / F-205: links as macOS sees them — symlinks and junctions resolve to their recorded
/// target, hard links share one record (and one inode number), and an unknown reparse point is an
/// opaque file rather than a broken link.
#[test]
fn t_205_links_and_junctions() {
    // A fixture with one of each: a symlink, a junction, a cloud placeholder, and a plain file
    // that will gain a hard link at run time.
    let opts = ImageOptions {
        tree: vec![
            mkfs::Node::file("hello.txt", "hello from ferrite\n"),
            mkfs::Node::symlink("link.txt", "hello.txt"),
            mkfs::Node::symlink("deep.txt", "dir/nested.txt"),
            mkfs::Node::junction("junction", "C:/Users/Public"),
            mkfs::Node::opaque_reparse("cloud.placeholder", 0x9000_001A, b"cloud-tag-payload"),
            mkfs::Node::dir("dir", vec![mkfs::Node::file("nested.txt", "nested\n")]),
        ],
        ..ImageOptions::default()
    };
    let original = mkfs::build(&opts).expect("image builds");
    let dir = wal_dir("links");

    {
        let vol = Volume::open(Arc::new(MemDevice::new(original.clone()))).expect("open ro");

        // Symlink: readlink returns exactly what the reparse point recorded.
        assert!(vol.is_symlink("link.txt").expect("lstat"));
        assert_eq!(vol.read_link("link.txt").expect("readlink"), "hello.txt");
        assert_eq!(
            vol.read_link("deep.txt").expect("readlink"),
            "dir/nested.txt"
        );
        assert!(!vol.is_symlink("hello.txt").expect("lstat"));
        assert!(matches!(
            vol.read_link("hello.txt"),
            Err(ferrite_core::Error::Unsupported(_))
        ));

        // Junction: also a symlink, with its target shown as a POSIX path.
        assert!(vol.is_symlink("junction").expect("lstat junction"));
        assert_eq!(
            vol.read_link("junction").expect("readlink"),
            "C:/Users/Public"
        );

        // A reparse tag we do not model is an opaque file, not a dangling link.
        assert!(!vol.is_symlink("cloud.placeholder").expect("lstat cloud"));
        assert!(matches!(
            vol.read_link("cloud.placeholder"),
            Err(ferrite_core::Error::Unsupported(_))
        ));
        // ...and it is still a normal, listable entry with its own size.
        assert!(
            vol.list("/")
                .expect("list")
                .iter()
                .any(|e| e.name == "cloud.placeholder")
        );
    }

    // Hard links are created, so this half needs a writable volume.
    let dev = Arc::new(MemDevice::new(original));
    {
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

        assert_eq!(vol.nlink("hello.txt").expect("nlink"), 1);
        let inode = vol.lookup("hello.txt").expect("lookup").record;
        vol.link("hello.txt", "/hard.txt").expect("ln");
        assert_eq!(vol.nlink("hello.txt").expect("nlink"), 2);
        assert_eq!(
            vol.nlink("hard.txt").expect("nlink"),
            2,
            "both names report the same count"
        );

        // One record, one inode number, one set of contents.
        assert_eq!(
            vol.lookup("hard.txt").expect("lookup").record,
            inode,
            "same MFT record"
        );
        assert_eq!(
            vol.read_file("hard.txt").expect("read"),
            b"hello from ferrite\n"
        );

        // Writing through one name is visible through the other.
        {
            let w = ferrite_core::write::Writer::new(&vol);
            w.overwrite_at("hard.txt", 0, b"HELLO")
                .expect("write through link");
        }
        assert_eq!(
            vol.read_file("hello.txt").expect("read"),
            b"HELLO from ferrite\n"
        );

        // A third link, then remove the first two: the data must outlive them.
        vol.link("hello.txt", "/dir/third.txt").expect("ln 2");
        assert_eq!(vol.nlink("hello.txt").expect("nlink"), 3);
        // T-618: the count asked for by record equals the count asked for by path. A caller that
        // already holds an entry (every NFS attribute reply) must not have to walk the path again,
        // and the shortcut must not answer differently.
        let base = vol.lookup("hello.txt").expect("lookup").record;
        assert_eq!(vol.nlink_of(base).expect("nlink_of"), 3);
        assert_eq!(
            vol.nlink_of(vol.lookup("dir/third.txt").expect("lookup").record)
                .expect("nlink_of"),
            3,
            "every name of one inode reports the same count, by record"
        );
        vol.unlink("hello.txt").expect("rm 1");
        vol.unlink("hard.txt").expect("rm 2");
        assert_eq!(vol.nlink("dir/third.txt").expect("nlink"), 1);
        assert_eq!(
            vol.nlink_of(vol.lookup("dir/third.txt").expect("lookup").record)
                .expect("nlink_of"),
            1,
            "and the shortcut follows the count down as links are removed"
        );
        assert_eq!(
            vol.read_file("dir/third.txt").expect("read"),
            b"HELLO from ferrite\n"
        );
        assert!(matches!(
            vol.read_file("hello.txt"),
            Err(ferrite_core::Error::NotFound)
        ));

        // Linking a directory, or onto an existing name, is refused rather than half-done.
        assert!(matches!(
            vol.link("dir", "/dirlink"),
            Err(ferrite_core::Error::InvalidArg(_))
        ));
        assert!(matches!(
            vol.link("dir/third.txt", "/link.txt"),
            Err(ferrite_core::Error::InvalidArg(_))
        ));

        assert!(
            ferrite_core::verify::verify_deep(&vol).is_empty(),
            "link churn must leave $Bitmap and the records consistent"
        );
        vol.set_dirty(false).expect("clean unmount");
    }

    // Cold remount: the surviving name is on disk, the removed ones are gone, links still resolve.
    let vol = Volume::open(Arc::new(MemDevice::new(dev.snapshot()))).expect("remount");
    assert_eq!(
        vol.read_file("dir/third.txt").expect("read"),
        b"HELLO from ferrite\n"
    );
    assert_eq!(vol.nlink("dir/third.txt").expect("nlink"), 1);
    assert_eq!(vol.read_link("link.txt").expect("readlink"), "hello.txt");
    assert!(vol.is_symlink("junction").expect("lstat"));
    assert!(
        ferrite_core::verify::verify_deep(&vol).is_empty(),
        "remounted volume verifies"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
