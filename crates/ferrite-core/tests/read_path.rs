//! Integration tests over generated images — the Part 1 gate (`core_*` / `fs_names` suites).
//!
//! Fixtures are built in memory by `mkfs` and written to a temp file, so nothing binary is
//! committed and the whole suite runs on Linux CI.

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, FileDevice};
use ferrite_core::mkfs::{self, ImageOptions, Node};

struct Fixture {
    path: std::path::PathBuf,
    bytes: Vec<u8>,
}

impl Fixture {
    fn build(opts: ImageOptions) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let bytes = mkfs::build(&opts).expect("image builds");
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ferrite-test-{}-{}-{}.img",
            std::process::id(),
            seq,
            bytes.len() as u64
        ));
        std::fs::write(&path, &bytes).expect("write fixture");
        Self { path, bytes }
    }

    fn open(&self) -> Volume {
        let dev: Arc<dyn BlockDevice> =
            Arc::new(FileDevice::open_read_only(&self.path).expect("open fixture"));
        Volume::open(dev).expect("mount fixture")
    }

    fn on_disk(&self) -> Vec<u8> {
        std::fs::read(&self.path).expect("read fixture")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn demo() -> Fixture {
    Fixture::build(ImageOptions::default())
}

/// T-101: an image mounts read-only, lists the fixture tree, and file bytes come back intact.
#[test]
fn t_101_ro_mount_lists_and_reads_fixture() {
    let fx = demo();
    let vol = fx.open();

    let info = vol.info().expect("volume info");
    assert_eq!(info.cluster_size, 4096);
    assert_eq!(info.mft_record_size, 1024);
    assert!(!info.dirty, "fresh fixture must not be dirty");
    assert_eq!(info.label.as_deref(), Some("FerriteTest"));

    let root = vol.list("").expect("list root");
    let names: Vec<&str> = root.iter().map(|e| e.name.as_str()).collect();
    for expected in ["hello.txt", "readme.TXT", "docs", "many", "emptydir"] {
        assert!(
            names.contains(&expected),
            "root listing missing {expected}: {names:?}"
        );
    }

    assert_eq!(
        vol.read_file("hello.txt").expect("read hello"),
        b"hello from ferrite\n"
    );
    assert_eq!(vol.read_file("empty.bin").expect("read empty"), b"");
    assert_eq!(
        vol.read_file("docs/spec.md").expect("read nested"),
        b"# spec\n"
    );
    assert_eq!(
        vol.read_file("12:30 notes.txt").expect("colon name"),
        b"colon in name\n",
    );

    // Nothing wrote to the fixture (INV: Part 1 is read-only).
    assert_eq!(fx.on_disk(), fx.bytes, "mount must not modify the image");
}

/// T-201: lookup is case-insensitive through the volume's `$UpCase`, storage keeps original case.
#[test]
fn t_201_case_fold_uses_volume_upcase() {
    let fx = demo();
    let vol = fx.open();

    let lower = vol.lookup("readme.txt").expect("lowercase lookup");
    let upper = vol.lookup("README.TXT").expect("uppercase lookup");
    assert_eq!(lower.record, upper.record, "one file, two spellings");
    assert_eq!(lower.name, "readme.TXT", "stored case is preserved");
    assert_eq!(
        vol.read_file("ReAdMe.TxT").expect("mixed"),
        b"case is storage-only\n"
    );
}

/// T-202: NFC and NFD spellings are distinct files, and neither is rewritten.
#[test]
fn t_202_no_unicode_normalization() {
    let fx = demo();
    let vol = fx.open();

    let root = vol.list("").expect("list");
    let nfc = root
        .iter()
        .find(|e| e.name_units == "caf\u{00E9}.txt".encode_utf16().collect::<Vec<_>>());
    let nfd = root
        .iter()
        .find(|e| e.name_units == "cafe\u{0301}.txt".encode_utf16().collect::<Vec<_>>());
    assert!(
        nfc.is_some(),
        "NFC entry must exist with its exact code units"
    );
    assert!(
        nfd.is_some(),
        "NFD entry must exist with its exact code units"
    );
    assert_ne!(
        nfc.map(|e| e.record),
        nfd.map(|e| e.record),
        "must not be merged"
    );
}

/// T-203: 255 UTF-16 units is the ceiling; 256 and illegal characters are refused by the name
/// policy before anything is written. `:` is stored escaped and comes back as `:`.
#[test]
fn t_203_name_limits_and_illegals() {
    let long = format!("{}.txt", "n".repeat(251)); // 251 + 4 = 255 units
    assert_eq!(long.encode_utf16().count(), 255);
    let tree = vec![
        Node::file(&long, "long name body"),
        Node::file("12:30 notes.txt", "colon"),
    ];
    let fx = Fixture::build(ImageOptions {
        tree,
        ..ImageOptions::default()
    });
    let vol = fx.open();

    let entry = vol.lookup(&long).expect("255-unit name must resolve");
    assert_eq!(entry.name, long);
    assert_eq!(vol.read_file(&long).expect("read"), b"long name body");

    // 256 units is rejected by the name policy, not by the builder or the disk.
    let too_long = format!("{}.txt", "n".repeat(252));
    assert_eq!(too_long.encode_utf16().count(), 256);
    let err = vol
        .lookup(&too_long)
        .expect_err("256 units must be refused");
    assert!(
        matches!(err, ferrite_core::Error::InvalidArg(_)),
        "expected InvalidArg, got {err:?}",
    );

    // Illegal characters are refused by the name policy itself. At the path layer `/` is a
    // separator ("a/b" is a traversal, not a name), so the policy is what must reject it.
    use ferrite_core::name;
    for bad in ["a/b", "a\0b", ""] {
        let err = name::to_storage(bad).expect_err("name policy must refuse");
        assert!(
            matches!(err, ferrite_core::Error::InvalidArg(_)),
            "{bad:?} -> {err:?}"
        );
    }
    assert!(matches!(
        vol.lookup("a\0b"),
        Err(ferrite_core::Error::InvalidArg(_))
    ));

    // `:` is escaped in storage and decoded on the way out (see also T-101).
    let colon = vol.lookup("12:30 notes.txt").expect("colon name");
    assert_eq!(colon.name, "12:30 notes.txt");
    assert!(
        colon.name_units.contains(&0xF022),
        "colon must be stored as the private-use escape, got {:?}",
        colon.name_units,
    );
}

/// T-506: Cyrillic, CJK, Arabic, Hebrew, emoji (incl. ZWJ) and combining marks survive untouched.
#[test]
fn t_506_nonlatin_names_roundtrip() {
    let names = [
        "Привет.txt",
        "文件.txt",
        "ملف.txt",
        "קובץ.txt",
        "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}.txt",
        "e\u{0301}\u{0328}tude.txt",
        "混合 Mixed 文件.txt",
    ];
    let tree: Vec<Node> = names
        .iter()
        .map(|n| Node::file(n, format!("body of {n}\n")))
        .collect();
    let fx = Fixture::build(ImageOptions {
        tree,
        ..ImageOptions::default()
    });

    let vol = fx.open();
    for n in names {
        let entry = vol.lookup(n).unwrap_or_else(|e| panic!("lookup {n}: {e}"));
        assert_eq!(entry.name, n, "displayed name must match the input");
        assert_eq!(
            entry.name_units,
            n.encode_utf16().collect::<Vec<u16>>(),
            "stored code units must be unchanged for {n}",
        );
        assert_eq!(
            vol.read_file(n).expect("read"),
            format!("body of {n}\n").into_bytes(),
            "content for {n}",
        );
    }

    let listed: Vec<String> = vol
        .list("")
        .expect("list")
        .into_iter()
        .map(|e| e.name)
        .collect();
    for n in names {
        assert!(
            listed.iter().any(|l| l == n),
            "listing must include {n}: {listed:?}"
        );
    }

    // A remount must show the same bytes: nothing was normalized in between.
    let vol2 = fx.open();
    for n in names {
        let entry = vol2.lookup(n).expect("lookup after remount");
        assert_eq!(entry.name_units, n.encode_utf16().collect::<Vec<u16>>());
    }
}

/// T-206: ownership is presentation-only, and the NTFS read-only attribute maps to 0444.
#[test]
fn t_206_ownership_and_mode_mapping() {
    use ferrite_core::fs::{MountOptions, PosixAttrs};

    let tree = vec![
        Node::file("rw.txt", "rw"),
        Node::file("ro.txt", "ro").readonly(),
        Node::dir("sub", vec![Node::file("inner.txt", "inner")]),
    ];
    let fx = Fixture::build(ImageOptions {
        tree,
        ..ImageOptions::default()
    });
    let vol = fx.open();

    let default = MountOptions::default();
    assert_eq!(
        vol.lookup("rw.txt").expect("rw").posix(&default).mode,
        0o644
    );
    assert_eq!(
        vol.lookup("ro.txt").expect("ro").posix(&default).mode,
        0o444
    );
    assert_eq!(vol.lookup("sub").expect("sub").posix(&default).mode, 0o755);
    assert_eq!(
        vol.lookup("sub/inner.txt")
            .expect("inner")
            .posix(&default)
            .mode,
        0o644
    );

    // `-o owner=501:20` changes what is reported, not what is on disk.
    let owner = MountOptions::owner(501, 20);
    let entry = vol.lookup("rw.txt").expect("rw");
    assert_eq!(
        entry.posix(&owner),
        PosixAttrs {
            uid: 501,
            gid: 20,
            mode: 0o644
        },
    );

    // A mode override does not resurrect write permission on a read-only file.
    let wide = MountOptions {
        file_mode: 0o666,
        ..MountOptions::owner(501, 20)
    };
    assert_eq!(vol.lookup("rw.txt").expect("rw").posix(&wide).mode, 0o666);
    assert_eq!(vol.lookup("ro.txt").expect("ro").posix(&wide).mode, 0o444);
}

/// T-210: a 2,000-entry directory is walked as a stream — one index block at a time — and a
/// damaged tail block yields an error only after everything before it has been delivered.
#[test]
fn t_210_large_dir_walk_reads_every_entry() {
    let names: Vec<String> = (0..2000).map(|i| format!("entry-{i:04}.dat")).collect();
    let tree = vec![Node::dir(
        "big",
        names.iter().map(|n| Node::file(n, "x")).collect(),
    )];
    let fx = Fixture::build(ImageOptions {
        tree,
        ..ImageOptions::default()
    });

    let vol = fx.open();
    let big = vol.lookup("big").expect("big dir");
    let iter = vol.read_dir(big.record).expect("stream big dir");

    let mut seen = 0usize;
    let mut first: Option<String> = None;
    for entry in iter {
        let entry = entry.expect("walk");
        if first.is_none() {
            first = Some(entry.name.clone());
        }
        seen += 1;
    }
    assert_eq!(seen, 2000, "every entry must be enumerated");
    assert!(
        first.is_some_and(|n| names.contains(&n)),
        "first entry must be a real name"
    );

    // Same tree through the eager API, for cross-checking.
    let listed = vol.list("big").expect("list big");
    assert_eq!(listed.len(), 2000);
    let unique: std::collections::BTreeSet<&str> = listed.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(unique.len(), 2000, "no entry may be delivered twice");

    // Laziness: break the last INDX block in the image and walk again. A streaming walker
    // returns the earlier blocks' entries, then one error; an eager one fails immediately.
    let mut bytes = fx.on_disk();
    let magics: Vec<usize> = bytes
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"INDX")
        .map(|(i, _)| i)
        .collect();
    assert!(
        magics.len() > 3,
        "2000 entries must span several INDX blocks"
    );
    let last = *magics.last().expect("indx block");
    for b in &mut bytes[last..last + 16] {
        *b ^= 0xFF;
    }

    let broken_path = fx.path.with_extension("broken.img");
    std::fs::write(&broken_path, &bytes).expect("write broken image");
    let dev: Arc<dyn BlockDevice> =
        Arc::new(FileDevice::open_read_only(&broken_path).expect("open broken"));
    let broken = Volume::open(dev).expect("mount broken fixture");
    let mut oks = 0usize;
    let mut errs = 0usize;
    for entry in broken.read_dir(big.record).expect("stream broken dir") {
        match entry {
            Ok(_) => oks += 1,
            Err(_) => {
                errs += 1;
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&broken_path);
    assert!(
        oks > 0,
        "entries before the damaged block must still be delivered"
    );
    assert_eq!(errs, 1, "the walk must stop on the damaged block");
}

/// T-301: sparse file holes read as zeros; extents are followed, not flattened.
#[test]
fn t_301_extents_and_sparse_read() {
    let tree = vec![Node::file("sparse.bin", "TAIL").sparse()];
    let fx = Fixture::build(ImageOptions {
        tree,
        ..ImageOptions::default()
    });
    let vol = fx.open();

    let data = vol.read_file("sparse.bin").expect("read sparse");
    assert_eq!(data.len(), 2 * 4096 + 4, "2-cluster hole then the data");
    assert!(
        data[..2 * 4096].iter().all(|b| *b == 0),
        "hole must be zeros"
    );
    assert_eq!(&data[2 * 4096..], b"TAIL");
}

/// T-302 groundwork: a fragmented run list reads back in the right order.
#[test]
fn t_302_fragmented_file_reads_in_order() {
    let payload = "abcdefghij".repeat(1000); // 10 KB, split across two runs
    let tree = vec![Node::file("frag.bin", payload.clone()).fragmented()];
    let fx = Fixture::build(ImageOptions {
        tree,
        ..ImageOptions::default()
    });
    let vol = fx.open();

    let data = vol.read_file("frag.bin").expect("read fragmented");
    assert_eq!(data, payload.as_bytes());
}

/// T-303: an LZNT1-compressed attribute is decompressed on read.
#[test]
fn t_303_lznt1_read() {
    let payload = "compressed payload;".repeat(100);
    let tree = vec![Node::file("packed.bin", payload.clone()).compressed()];
    let fx = Fixture::build(ImageOptions {
        tree,
        ..ImageOptions::default()
    });
    let vol = fx.open();

    let data = vol.read_file("packed.bin").expect("read compressed");
    assert_eq!(data, payload.as_bytes());
}

/// T-107 groundwork: dirty flag and non-empty `$LogFile` are detected, and nothing is written.
#[test]
fn t_107_busy_volume_is_reported_as_unclean() {
    let fx = Fixture::build(ImageOptions {
        busy_logfile: true,
        dirty: true,
        tree: vec![Node::file("a.txt", "a")],
        ..ImageOptions::default()
    });
    let before = fx.on_disk();
    let vol = fx.open();

    let info = vol.info().expect("info");
    assert!(
        info.dirty,
        "dirty flag must be read from $VOLUME_INFORMATION"
    );
    assert!(info.logfile_size > 0, "$LogFile size must be visible");
    assert!(!vol.is_clean());
    let findings = vol.verify_basic();
    assert!(
        findings
            .iter()
            .any(|(code, _)| *code == 0x3001 || *code == 0x3004),
        "verify must flag a $LogFile it cannot use: {findings:?}",
    );
    assert_eq!(
        fx.on_disk(),
        before,
        "verification must not modify the image"
    );
}

/// T-405 groundwork: a corrupted boot signature is refused, not guessed at.
#[test]
fn t_405_corrupt_boot_signature_is_refused() {
    let fx = demo();
    let mut bytes = fx.on_disk();
    bytes[510] = 0; // break 0xAA55
    let path = fx.path.with_extension("bad.img");
    std::fs::write(&path, &bytes).expect("write corrupt");
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_read_only(&path).expect("open"));
    let err = Volume::open(dev).err().expect("must not mount");
    assert!(
        matches!(err, ferrite_core::Error::Corrupt(_)),
        "got {err:?}"
    );
    let _ = std::fs::remove_file(&path);
}

/// Every fixture we build must also describe itself consistently.
#[test]
fn mkfs_reports_geometry_it_wrote() {
    let fx = demo();
    let vol = fx.open();
    let info = vol.info().expect("info");
    assert_eq!(info.size_bytes, fx.bytes.len() as u64);
    assert_eq!(
        info.cluster_count * info.cluster_size as u64,
        info.size_bytes
    );
    assert!(info.record_capacity >= 16);
    assert!(
        vol.verify_basic().iter().all(|(code, _)| *code < 0x2000),
        "system records must all be readable"
    );
}

/// A device has no length of its own: `st_size` is 0 for every block device, so the only size that
/// can be trusted is the one the volume writes about itself in sector 0 (F-604).
#[test]
fn a_device_declares_its_own_length() {
    let fx = demo();
    let first_sector = &fx.bytes[..512];

    assert_eq!(
        ferrite_core::blockdev::declared_length(first_sector).expect("a real boot sector"),
        fx.bytes.len() as u64,
        "the BPB's sector count times the sector size is the image's size"
    );

    // A disk that is not NTFS is refused by name, not guessed at.
    let mut other = first_sector.to_vec();
    other[3..11].copy_from_slice(b"NOTNTFS ");
    let err = ferrite_core::blockdev::declared_length(&other).expect_err("not NTFS");
    assert!(
        err.to_string().contains("NTFS signature"),
        "the refusal names what is missing: {err}"
    );

    // A truncated read is refused too: no size is better than a wrong one.
    assert!(ferrite_core::blockdev::declared_length(&first_sector[..100]).is_err());
}
