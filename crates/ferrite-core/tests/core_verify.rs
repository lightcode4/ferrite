//! `core_verify` — structural verification (T-405) and the scoped repair that follows it.

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::verify::{self, Class};

fn image() -> Vec<u8> {
    let payload = "0123456789abcdef".repeat(600); // 9,600 ASCII bytes
    let tree = vec![
        Node::file("notes.txt", "hello verifier"),
        Node::file("big.bin", payload),
        Node::dir(
            "sub",
            vec![
                Node::file("inner.txt", "inner"),
                Node::file("deep.bin", "x".repeat(3_000)),
            ],
        ),
    ];
    mkfs::build(&ImageOptions {
        mft_records: 64,
        tree,
        ..ImageOptions::default()
    })
    .expect("image builds")
}

fn open(bytes: &[u8]) -> Volume {
    Volume::open(Arc::new(MemDevice::new(bytes.to_vec()))).expect("open ro")
}

fn codes(bytes: &[u8]) -> Vec<u32> {
    verify::verify_device(Arc::new(MemDevice::new(bytes.to_vec())))
        .iter()
        .map(|f| f.code)
        .collect()
}

fn classes(bytes: &[u8]) -> Vec<Class> {
    verify::verify_device(Arc::new(MemDevice::new(bytes.to_vec())))
        .iter()
        .map(|f| f.class)
        .collect()
}

/// Offset of the first attribute of `type_code` inside an unfixed record image.
fn attr_offset(raw: &[u8], type_code: u32) -> usize {
    let start = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let used = u32::from_le_bytes(raw[0x18..0x1C].try_into().expect("used")) as usize;
    let mut pos = start;
    while pos + 8 <= used {
        let t = u32::from_le_bytes(raw[pos..pos + 4].try_into().expect("type"));
        if t == 0xFFFF_FFFF {
            break;
        }
        if t == type_code {
            return pos;
        }
        pos += u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().expect("len")) as usize;
    }
    panic!("attribute {type_code:#x} not found");
}

/// The fixup array means a record's bytes on disk differ from its logical bytes at sector ends;
/// patching a value deep inside a record is still safe because records here are one attribute
/// stream and we only touch bytes far from the sector boundary.
fn record_bytes_at(bytes: &[u8], offset: u64, len: usize) -> Vec<u8> {
    bytes[offset as usize..offset as usize + len].to_vec()
}

fn write_at(bytes: &mut [u8], offset: u64, data: &[u8]) {
    bytes[offset as usize..offset as usize + data.len()].copy_from_slice(data);
}

/// A clean volume reports nothing, and verification never writes (T-405).
#[test]
fn t_405_verify_reports_all_defects() {
    let clean = image();
    let before = clean.clone();
    let findings = verify::verify_device(Arc::new(MemDevice::new(clean.clone())));
    assert!(
        findings.is_empty(),
        "clean image must be clean: {:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    assert_eq!(clean, before, "verification must not modify the image");

    // 1. Boot signature gone: the volume cannot even be opened, and that is still a finding.
    let mut bad = clean.clone();
    bad[510] = 0;
    assert!(
        codes(&bad).contains(&verify::BOOT_SIGNATURE),
        "{:?}",
        codes(&bad)
    );
    assert_eq!(classes(&bad)[0], Class::Boot);

    // 2. `$UpCase` damaged: ASCII stops folding, so lookups would silently go case-sensitive.
    let vol = open(&clean);
    let up = vol.record(10).expect("$UpCase record");
    let up_attr = up.attr(0x80).expect("attr").expect("$UpCase $DATA");
    let up_lcn = match &up_attr.value {
        ferrite_core::attr::Value::NonResident(nr) => nr.runs[0].lcn.expect("upcase lcn"),
        _ => panic!("$UpCase should be non-resident"),
    };
    let mut bad = clean.clone();
    let up_off = up_lcn * vol.cluster_size() as u64;
    write_at(&mut bad, up_off, &vec![0u8; 512]);
    let got = codes(&bad);
    assert!(
        got.contains(&verify::UPCASE_FOLD),
        "upcase lcn={up_lcn}: {got:?}"
    );

    // 3. A run list that no longer covers the size it declares.
    let big = vol.lookup("big.bin").expect("big.bin");
    let rec_off = vol.mft_record_offset(big.record).expect("record offset");
    let raw = record_bytes_at(&clean, rec_off, vol.record_size() as usize);
    let data_at = attr_offset(&raw, 0x80);
    let mut bad = clean.clone();
    let size_field = rec_off + data_at as u64 + 0x30;
    write_at(&mut bad, size_field, &(1u64 << 31).to_le_bytes());
    assert!(
        codes(&bad).contains(&verify::RUNS_SHORT),
        "{:?}",
        codes(&bad)
    );
    assert!(classes(&bad).contains(&Class::Runlist));

    // 4. `$Bitmap` claims a cluster nobody owns.
    let runs = vol.bitmap_runs().expect("bitmap runs");
    let bm_lcn = runs[0].lcn.expect("bitmap lcn");
    let info = vol.info().expect("info");
    let last = info.cluster_count - 1;
    let mut bad = clean.clone();
    let byte = bm_lcn * vol.cluster_size() as u64 + last / 8;
    let bit = 1u8 << (last % 8);
    write_at(&mut bad, byte, &[bit]);
    assert!(
        codes(&bad).contains(&verify::BITMAP_LEAK),
        "{:?}",
        codes(&bad)
    );

    // 5. An in-use record no directory lists: a copy of a real record in a free slot.
    let mut bad = clean.clone();
    let notes = vol.lookup("notes.txt").expect("notes.txt");
    let notes_off = vol.mft_record_offset(notes.record).expect("notes offset");
    let notes_raw = record_bytes_at(&clean, notes_off, vol.record_size() as usize);
    let mut free_slot = None;
    for n in 16..info.record_capacity {
        let off = vol.mft_record_offset(n).expect("slot offset");
        if &clean[off as usize..off as usize + 4] != b"FILE" {
            free_slot = Some((n, off));
            break;
        }
    }
    let (slot, slot_off) = free_slot.expect("a free record slot");
    let mut orphan = notes_raw.clone();
    // Point its `$FILE_NAME` at a record that does not exist, so nothing can claim it.
    let fn_at = attr_offset(&orphan, 0x30);
    let val_at = fn_at + u16::from_le_bytes([orphan[fn_at + 0x14], orphan[fn_at + 0x15]]) as usize;
    orphan[val_at..val_at + 8].copy_from_slice(&((1u64 << 48) | 0xFFFF_FFFFu64).to_le_bytes());
    write_at(&mut bad, slot_off, &orphan);
    let found = codes(&bad);
    assert!(
        found.contains(&verify::RECORD_ORPHANED),
        "slot {slot}: {found:?}"
    );
}

/// The run-list checker on its own: dense runs pass, and each defect class is named (T-405).
#[test]
fn run_check_names_each_defect() {
    use ferrite_core::runlist::DataRun;
    let run = |vcn, lcn, length| DataRun {
        vcn,
        lcn: Some(lcn),
        length,
    };
    let cs = 4096u64;

    // Dense, in range, and its size fits: clean.
    assert!(
        verify::check_runs(&[run(0, 10, 2), run(2, 20, 1)], 100, 3 * cs, 3 * cs, cs).is_empty()
    );

    // A gap in the VCN numbering.
    let gaps = verify::check_runs(&[run(0, 10, 1), run(5, 20, 1)], 100, 2 * cs, 2 * cs, cs);
    assert!(gaps.iter().any(|f| f.code == verify::RUNS_NOT_DENSE));

    // A run past the volume end.
    let past = verify::check_runs(&[run(0, 99, 5)], 100, 5 * cs, 5 * cs, cs);
    assert!(past.iter().any(|f| f.code == verify::RUNS_OUT_OF_RANGE));

    // A declared size the runs cannot hold.
    let short = verify::check_runs(&[run(0, 10, 1)], 100, cs, 1 << 20, cs);
    assert!(short.iter().any(|f| f.code == verify::RUNS_SHORT));
    assert!(short.iter().all(|f| f.class == Class::Runlist));
}

/// Repair reconciles `$Bitmap` with record ownership — three leaks and two double-frees — and
/// refuses outright when the records themselves disagree (T-406 / F-406).
#[test]
fn t_406_bitmap_repair_scoped() {
    use ferrite_core::repair;
    use ferrite_core::txn::Wal;

    let clean = image();
    let dir = std::env::temp_dir().join(format!("ferrite-repair-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let dev = Arc::new(MemDevice::new(clean.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let info = vol.info().expect("info");
        let runs = vol.bitmap_runs().expect("bitmap runs");
        let bm_lcn = runs[0].lcn.expect("bitmap lcn");
        let cs = vol.cluster_size() as u64;

        // Pick five free clusters: three become leaks, two we clear even though a record owns
        // them (double-frees).
        let bits = vol.bitmap_stream().expect("bitmap");
        let free: Vec<u64> = (0..info.cluster_count)
            .filter(|l| bits[(l / 8) as usize] & (1 << (l % 8)) == 0)
            .collect();
        assert!(free.len() > 10, "fixture needs free clusters");
        let leaks = &free[0..3];

        // A cluster owned by a user file, for the free-side injection.
        let big = vol.lookup("big.bin").expect("big.bin");
        let rec = vol.record(big.record).expect("record");
        let owned = match &rec.data_attr().expect("data").expect("some").value {
            ferrite_core::attr::Value::NonResident(nr) => nr.runs[0].lcn.expect("lcn"),
            _ => panic!("big.bin should be non-resident"),
        };

        let mut bytes = clean.clone();
        let touch = |bytes: &mut [u8], l: u64, on: bool| {
            let byte = bm_lcn * cs + l / 8;
            let mask = 1u8 << (l % 8);
            if on {
                bytes[byte as usize] |= mask;
            } else {
                bytes[byte as usize] &= !mask;
            }
        };
        for l in leaks {
            touch(&mut bytes, *l, true);
        }
        touch(&mut bytes, owned, false);
        touch(&mut bytes, owned + 1, false);
        dev.write_at(0, &bytes).ok();
        drop(vol);
    }

    // The injected state is exactly what verify reports: five bitmap findings.
    let broken = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(broken.clone())));
    let bitmap_only: Vec<_> = findings
        .iter()
        .filter(|f| f.class == Class::Bitmap)
        .collect();
    assert_eq!(
        bitmap_only.len(),
        5,
        "three leaks and two double-frees: {:?}",
        findings
            .iter()
            .map(|f| (&f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    // Repair under a writable handle.
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let report = repair::repair_bitmap(&vol).expect("repair runs");
    assert!(
        report.refused.is_none(),
        "must not refuse: {:?}",
        report.refused
    );
    assert_eq!(report.changes.len(), 5, "{:?}", report.changes);
    assert_eq!(report.changes.iter().filter(|c| c.now_used).count(), 2);
    assert_eq!(report.changes.iter().filter(|c| !c.now_used).count(), 3);
    vol.close_clean().expect("clean unmount");

    // After repair the volume verifies clean and the file still reads.
    let fixed = dev.snapshot();
    let vol = Volume::open(Arc::new(MemDevice::new(fixed.clone()))).expect("remount");
    let after = verify::verify_deep(&vol);
    assert!(
        after.is_empty(),
        "{:?}",
        after
            .iter()
            .map(|f| (&f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    assert_eq!(vol.read_file("big.bin").expect("read big.bin").len(), 9_600);

    // A structurally broken volume is refused, not "repaired".
    let vol = open(&clean);
    let big = vol.lookup("big.bin").expect("big.bin");
    let rec_off = vol.mft_record_offset(big.record).expect("offset");
    let mut raw = record_bytes_at(&clean, rec_off, vol.record_size() as usize);
    let data_at = attr_offset(&raw, 0x80);
    let mut broken = clean.clone();
    write_at(
        &mut broken,
        rec_off + data_at as u64 + 0x30,
        &(1u64 << 33).to_le_bytes(),
    );
    raw.clear();

    let dev = Arc::new(MemDevice::new(broken));
    let wal_dir =
        std::env::temp_dir().join(format!("ferrite-repair-refuse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&wal_dir);
    let wal = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let before = dev.snapshot();
    let report = repair::repair_bitmap(&vol).expect("repair runs");
    assert!(
        report.refused.is_some(),
        "a broken run list must stop repair"
    );
    assert!(report.changes.is_empty(), "a refusal must change nothing");
    assert_eq!(dev.snapshot(), before, "a refusal must not write");
}

/// T-502 / F-502: `ferrite image create --size 8GiB` writes a sparse image — megabytes on disk,
/// gigabytes of capacity — that mounts read-write, takes data, and verifies.
#[test]
fn t_502_image_create_sparse() {
    use ferrite_core::blockdev::FileDevice;
    use std::os::unix::fs::MetadataExt;

    let path = std::env::temp_dir().join(format!("ferrite-sparse-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let opts = mkfs::ImageOptions {
        size_bytes: 8 * 1024 * 1024 * 1024,
        cluster_size: 4096,
        ..Default::default()
    };
    mkfs::build_sparse(&path, &opts).expect("sparse image");

    let meta = std::fs::metadata(&path).expect("metadata");
    assert_eq!(
        meta.len(),
        8 * 1024 * 1024 * 1024,
        "the image declares its full size"
    );
    assert!(
        meta.blocks() * 512 < 32 * 1024 * 1024,
        "8 GiB of declared capacity should cost megabytes on disk, not {} bytes",
        meta.blocks() * 512
    );

    let dir = std::env::temp_dir().join(format!("ferrite-sparse-wal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let dev: Arc<dyn BlockDevice> =
            Arc::new(FileDevice::open_read_write(&path).expect("open rw"));
        let wal = Arc::new(ferrite_core::txn::Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("mount rw");
        let info = vol.info().expect("info");
        assert_eq!(info.size_bytes, 8 * 1024 * 1024 * 1024);
        assert_eq!(
            info.cluster_count,
            2 * 1024 * 1024,
            "capacity is reported in clusters"
        );
        assert!(!info.read_only);

        let payload: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let w = ferrite_core::write::Writer::new(&vol);
        w.create_file("", "mib.bin", &payload).expect("write 1 MiB");
        assert_eq!(vol.read_file("mib.bin").expect("read"), payload);
        let findings = ferrite_core::verify::verify_deep(&vol);
        assert!(
            findings.is_empty(),
            "{:?}",
            findings.iter().map(|f| &f.code).collect::<Vec<_>>()
        );
        vol.set_dirty(false).expect("clean unmount");
    }

    let grown = std::fs::metadata(&path).expect("metadata").blocks() * 512;
    assert!(
        grown < 64 * 1024 * 1024,
        "1 MiB of data should not balloon the image: {grown}"
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-504 / F-504: the `--json` surface is a contract — one versioned envelope per command, a
/// documented exit code per outcome, and the same envelope on the failure path.
#[test]
fn t_504_cli_json_contract() {
    use std::process::Command;

    // The harness exports this only when the binary is built for the test; build it if not.
    let bin = std::env::var("CARGO_BIN_EXE_ferrite").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/debug/ferrite").to_string()
    });
    let tmp = std::env::temp_dir().join(format!("ferrite-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let image = tmp.join("cli.img");
    let image_s = image.to_string_lossy().to_string();

    let run = |args: &[&str]| -> (i32, String, String) {
        let out = Command::new(&bin)
            .args(args)
            .output()
            .expect("spawn ferrite");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    // 0: `image create --json` reports what it built.
    let (code, out, err) = run(&["image", "create", &image_s, "--size", "8MiB", "--json"]);
    assert_eq!(code, 0, "image create failed: {err}");
    assert!(out.contains("\"schema\":1"), "{out}");
    assert!(out.contains("\"command\":\"image create\""), "{out}");
    assert!(out.contains("\"size_bytes\":8388608"), "{out}");
    assert!(image.exists());

    // 0: `info --json` reports the geometry under the same envelope.
    let (code, out, err) = run(&["info", &image_s, "--json"]);
    assert_eq!(code, 0, "info failed: {err}");
    assert!(
        out.contains("\"schema\":1") && out.contains("\"command\":\"info\""),
        "{out}"
    );
    assert!(out.contains("\"cluster_size\":4096"), "{out}");
    assert!(out.contains("\"bytes_per_sector\":512"), "{out}");

    // 0: `ls --json` wraps the entries in an object, not a bare array.
    let (code, out, _) = run(&["ls", &image_s, "--json"]);
    assert_eq!(code, 0);
    assert!(
        out.trim_start().starts_with('{'),
        "ls must emit an object: {out}"
    );
    assert!(out.contains("\"entries\":["), "{out}");
    assert!(out.contains("\"hello.txt\""), "{out}");

    // 0: `cat --json` carries the text payload.
    let (code, out, _) = run(&["cat", &image_s, "hello.txt", "--json"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("\"command\":\"cat\"") && out.contains("\"binary\":false"),
        "{out}"
    );
    assert!(out.contains("hello from ferrite"), "{out}");

    // The version is on every envelope, so a script can refuse an unfamiliar one.
    for args in [
        vec!["info", image_s.as_str(), "--json"],
        vec!["ls", image_s.as_str(), "--json"],
        vec!["verify", image_s.as_str(), "--json"],
        vec!["verify", image_s.as_str(), "--deep", "--json"],
    ] {
        let (_, out, _) = run(&args);
        assert!(out.contains("\"schema\":1"), "{args:?} -> {out}");
    }
    let (code, out, _) = run(&["verify", &image_s, "--deep", "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains("\"clean\":true"), "{out}");

    // 3: a missing path is a not-found, and with --json the code is in the envelope on stderr.
    let (code, _, err) = run(&["cat", &image_s, "nope.txt", "--json"]);
    assert_eq!(code, 3, "missing file exit code: {err}");
    assert!(
        err.contains("\"schema\":1") && err.contains("\"code\":3"),
        "{err}"
    );

    // 2: usage errors are distinguishable from not-found and from refusal.
    let (code, _, _) = run(&["ls"]);
    assert_eq!(code, 2, "missing argument is a usage error");

    // 5: a volume that cannot be opened is a refusal, not a crash.
    let bad = tmp.join("bad.img");
    std::fs::write(&bad, vec![0u8; 8192]).expect("write junk");
    let (code, _, err) = run(&["info", &bad.to_string_lossy(), "--json"]);
    assert_eq!(code, 5, "corrupt volume exit code: {err}");
    assert!(err.contains("\"schema\":1"), "{err}");

    // 3: `rollback` with no checkpoint says so rather than inventing one.
    let (code, _, _) = run(&[
        "rollback",
        &image_s,
        "--wal",
        &tmp.join("wal").to_string_lossy(),
    ]);
    assert_eq!(code, 3, "no checkpoint is a not-found");

    let _ = std::fs::remove_dir_all(&tmp);
}

/// T-505 / F-505: `ferrite diag` writes a real zip that describes the volume and nothing else —
/// no file contents, no user paths, no credentials — and it is small enough to email.
#[test]
fn t_505_diag_bundle_redacted() {
    use std::process::Command;

    let bin = std::env::var("CARGO_BIN_EXE_ferrite").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/debug/ferrite").to_string()
    });
    let tmp = std::env::temp_dir().join(format!("ferrite-diag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("temp dir");

    let image = tmp.join("diag.img");
    ferrite_core::mkfs::build_sparse(&image, &ferrite_core::mkfs::ImageOptions::default())
        .expect("image");
    let image_s = image.to_string_lossy().to_string();

    // A session log that is everything a support bundle must not leak: a person's path, a token,
    // a password, and a private-key banner.
    let wal = tmp.join("wal");
    std::fs::create_dir_all(&wal).expect("wal dir");
    std::fs::write(
        wal.join("session.log"),
        "2026-01-01 open /Volumes/FerriteTest ro\n\
         2026-01-01 set_times /Users/alice/Desktop/secret-project/notes.txt\n\
         export AWS_SECRET=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n\
         Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig\n\
         -----BEGIN RSA PRIVATE KEY-----\n\
         2026-01-01 close clean\n",
    )
    .expect("log");

    let out = tmp.join("bundle.zip");
    let res = Command::new(&bin)
        .args([
            "diag",
            &image_s,
            "--wal",
            &wal.to_string_lossy(),
            "-o",
            &out.to_string_lossy(),
            "--json",
        ])
        .output()
        .expect("spawn ferrite diag");
    assert!(
        res.status.success(),
        "diag failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(stdout.contains("\"command\":\"diag\""), "{stdout}");
    assert!(
        stdout.contains("\"version.txt\"") && stdout.contains("\"decisions.log\""),
        "{stdout}"
    );

    let zip = std::fs::read(&out).expect("bundle exists");
    assert_eq!(
        &zip[0..4],
        &0x0403_4b50u32.to_le_bytes(),
        "starts with a local file header"
    );
    assert_eq!(
        &zip[zip.len() - 22..zip.len() - 18],
        &0x0605_4b50u32.to_le_bytes(),
        "EOCD present"
    );
    let entries = u16::from_le_bytes([zip[zip.len() - 12], zip[zip.len() - 11]]);
    assert_eq!(entries, 3, "version, volume, decisions");

    let text = String::from_utf8_lossy(&zip);
    // The facts we want are there.
    assert!(text.contains("volume.txt"), "geometry entry present");
    assert!(text.contains("cluster:"), "geometry reported");
    assert!(
        text.contains("2026-01-01 close clean"),
        "harmless log lines survive"
    );
    // The facts we must never ship are not.
    for needle in [
        "alice",
        "secret-project",
        "wJalrXUtnFEMI",
        "eyJhbGciOiJIUzI1NiJ9",
        "PRIVATE KEY",
        "Bear",
    ] {
        assert!(!text.contains(needle), "bundle leaked {needle:?}");
    }
    // And it is diagnostics, not data: the fixture's file contents never appear.
    assert!(
        !text.contains("hello from ferrite"),
        "bundle must not carry file contents"
    );
    assert!(zip.len() < 64 * 1024, "bundle is {} bytes", zip.len());

    let _ = std::fs::remove_dir_all(&tmp);
}

/// T-214 / F-214: a corrupt directory index is named, not just noticed.
///
/// `chkdsk` calls these index errors; without the check a lost name is a mystery, because the
/// record is fine and only the index lies. Each defect is injected into the root's `$INDEX_ROOT`
/// bytes directly, the way a bad sector or a foreign writer would leave it.
#[test]
fn t_214_index_defects_are_named() {
    let build = || {
        mkfs::build(&ImageOptions {
            mft_records: 64,
            tree: vec![
                Node::file("aaa.txt", "first"),
                Node::file("bbb.txt", "second"),
                Node::dir("zzz", vec![]),
            ],
            ..ImageOptions::default()
        })
        .expect("image builds")
    };

    // A clean image reports no index findings at all.
    let clean = build();
    let found = codes(&clean);
    assert!(
        found.iter().all(|c| !(0x7000..0x8000).contains(c)),
        "clean image reports index defects: {found:x?}"
    );

    // Where the root directory's index lives, in device bytes, and where its first key starts.
    let (value_at, entry0, entry0_len) = {
        let vol = open(&clean);
        let info = vol.info().expect("info");
        let rec_off = info.mft_lcn * (info.cluster_size as u64) + 5 * 1024;
        let raw = vol.mft_record_raw(5).expect("root record");
        let mut pos = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
        loop {
            let t = u32::from_le_bytes(raw[pos..pos + 4].try_into().expect("type"));
            let len = u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().expect("len")) as usize;
            if t == 0x90 {
                let value_off = u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
                let value_rel = pos + value_off;
                let hdr = value_rel + 0x10;
                let entries_off =
                    u32::from_le_bytes(raw[hdr..hdr + 4].try_into().expect("entries")) as usize;
                let entry0 = value_rel + 0x10 + entries_off;
                let entry0_len = u16::from_le_bytes([raw[entry0 + 8], raw[entry0 + 9]]) as usize;
                break (
                    rec_off + value_rel as u64,
                    rec_off + entry0 as u64,
                    entry0_len,
                );
            }
            pos += len;
        }
    };
    assert!(
        entry0_len >= 0x58,
        "keys here are longer than a bare header"
    );

    let patch = |at: u64, bytes: &[u8]| {
        let mut img = build();
        img[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
        img
    };

    // 1. An entry that names a record which is not in use.
    let dangling = patch(entry0, &900u64.to_le_bytes());
    let found = codes(&dangling);
    assert!(
        found.contains(&verify::INDEX_DANGLING),
        "a dangling key must be reported: {found:x?}"
    );

    // 2. The same name twice: the second key is rewritten to spell the first one's name.
    let second = entry0 + entry0_len as u64;
    let mut units = Vec::new();
    for u in "aaa.txt".encode_utf16() {
        units.extend_from_slice(&u.to_le_bytes());
    }
    let duplicate = patch(second + 0x52, &units);
    let found = codes(&duplicate);
    assert!(
        found.contains(&verify::INDEX_DUPLICATE_NAME),
        "a repeated name must be reported: {found:x?}"
    );
    assert!(
        found.contains(&verify::INDEX_NAME_MISMATCH),
        "a key the record does not carry must be reported: {found:x?}"
    );

    // 3. The same bytes, but two keys swapped: the index is out of order.
    let key_len = units.len();
    let a = second + 0x52;
    let b = a + (entry0_len as u64);
    let mut swapped = build();
    let (left, right) = (a as usize, b as usize);
    let l: Vec<u8> = swapped[left..left + key_len].to_vec();
    let r: Vec<u8> = swapped[right..right + key_len].to_vec();
    swapped[left..left + key_len].copy_from_slice(&r);
    swapped[right..right + key_len].copy_from_slice(&l);
    let found = codes(&swapped);
    assert!(
        found.contains(&verify::INDEX_UNSORTED),
        "keys out of order must be reported: {found:x?}"
    );

    // The value offset is only used to prove the walk found a real index, not an empty one.
    assert!(value_at > 0);
}

/// T-215 / F-215: a corrupt directory index is rebuilt from the records that name it.
///
/// The index is the only thing rewritten. Keys come from the records' own `$FILE_NAME`, so a
/// dangling key, a duplicated name and an out-of-order block all disappear in one commit per
/// directory, and an orphaned record is re-listed rather than "repaired".
#[test]
fn t_215_index_repair_rebuilds_from_records() {
    use ferrite_core::repair;
    use ferrite_core::txn::Wal;

    let build = || {
        mkfs::build(&ImageOptions {
            mft_records: 64,
            tree: vec![
                Node::file("aaa.txt", "first"),
                Node::file("bbb.txt", "second"),
                Node::dir("zzz", vec![Node::file("inner.txt", "inner")]),
            ],
            ..ImageOptions::default()
        })
        .expect("image builds")
    };

    // Corrupt two ways at once: a key pointing at a free slot and a repeated name. Both are
    // index-class defects; the record layer is untouched.
    let broken = {
        let clean = build();
        let (entry0, entry0_len) = {
            let vol = open(&clean);
            let info = vol.info().expect("info");
            let rec_off = info.mft_lcn * (info.cluster_size as u64) + 5 * 1024;
            let raw = vol.mft_record_raw(5).expect("root record");
            let mut pos = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
            loop {
                let t = u32::from_le_bytes(raw[pos..pos + 4].try_into().expect("type"));
                let len =
                    u32::from_le_bytes(raw[pos + 4..pos + 8].try_into().expect("len")) as usize;
                if t == 0x90 {
                    let value_off = u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
                    let value_rel = pos + value_off;
                    let entries_off = u32::from_le_bytes(
                        raw[value_rel + 0x10..value_rel + 0x14]
                            .try_into()
                            .expect("entries"),
                    ) as usize;
                    let entry0 = rec_off + (value_rel + 0x10 + entries_off) as u64;
                    let entry0_len = u16::from_le_bytes([
                        raw[(value_rel + 0x10 + entries_off) + 8],
                        raw[(value_rel + 0x10 + entries_off) + 9],
                    ]) as usize;
                    break (entry0, entry0_len);
                }
                pos += len;
            }
        };

        let mut img = clean;
        // 1. `aaa.txt` now names record 900, which is not in use.
        img[entry0 as usize..entry0 as usize + 8].copy_from_slice(&900u64.to_le_bytes());
        // 2. The second key is renamed to repeat the first name.
        let second = entry0 + entry0_len as u64;
        let mut units = Vec::new();
        for u in "aaa.txt".encode_utf16() {
            units.extend_from_slice(&u.to_le_bytes());
        }
        img[second as usize + 0x52..second as usize + 0x52 + units.len()].copy_from_slice(&units);
        img
    };

    let findings = verify::verify_device(Arc::new(MemDevice::new(broken.clone())));
    assert!(
        findings.iter().any(|f| f.code == verify::INDEX_DANGLING),
        "fixture must be corrupt: {:?}",
        findings.iter().map(|f| f.code).collect::<Vec<_>>()
    );
    assert!(
        findings
            .iter()
            .all(|f| f.class == Class::Index || f.code == verify::RECORD_ORPHANED),
        "fixture must break only the index layer: {:?}",
        findings
            .iter()
            .map(|f| (&f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    // Repair under a writable handle.
    let dir = std::env::temp_dir().join(format!("ferrite-index-repair-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dev = Arc::new(MemDevice::new(broken.clone()));
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    {
        let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
        let report = repair::repair_indexes(&vol).expect("repair runs");
        assert!(
            report.refused.is_none(),
            "must not refuse: {:?}",
            report.refused
        );
        assert_eq!(report.rebuilt.len(), 1, "{:?}", report.rebuilt);
        assert_eq!(report.rebuilt[0].0, 5, "the root's index was rebuilt");
        assert_eq!(report.rebuilt[0].1, 3, "three keys, one per name");
        assert!(
            report.findings_after.is_empty(),
            "nothing may survive: {:?}",
            report.findings_after
        );

        // The directory says what the records say, and the data is where it was.
        let names: Vec<String> = vol
            .list("/")
            .expect("list")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["aaa.txt", "bbb.txt", "zzz"], "{names:?}");
        assert_eq!(vol.read_file("aaa.txt").expect("read aaa"), b"first");
        assert_eq!(vol.read_file("bbb.txt").expect("read bbb"), b"second");
        assert_eq!(
            vol.read_file("zzz/inner.txt").expect("read inner"),
            b"inner"
        );
        vol.close_clean().expect("clean close");
    }

    // The repair is durable: a fresh read-only mount verifies clean.
    let after = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(after.clone())));
    assert!(
        findings.is_empty(),
        "repaired volume must verify clean: {:?}",
        findings
            .iter()
            .map(|f| (&f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    // A defect outside the index scope is refused: repair never rebuilds from bad records.
    let mut leaked = after;
    {
        let vol = open(&leaked);
        let cs = vol.cluster_size() as u64;
        let bm_lcn = vol.bitmap_runs().expect("bitmap runs")[0].lcn.expect("lcn");
        let mut bits = vol.bitmap_stream().expect("bitmap");
        let l = (0..bits.len() as u64 * 8)
            .find(|l| bits[(*l / 8) as usize] & (1 << (l % 8)) == 0)
            .expect("a free cluster");
        bits[(l / 8) as usize] |= 1 << (l % 8);
        drop(vol);
        let dev = MemDevice::new(leaked.clone());
        dev.write_at(bm_lcn * cs, &bits).expect("flip a bit");
        leaked = dev.snapshot();
    }
    let dev = Arc::new(MemDevice::new(leaked));
    let vol = Volume::open_rw(dev, Arc::new(Wal::open(&dir).expect("wal"))).expect("open rw");
    let report = repair::repair_indexes(&vol).expect("repair runs");
    let reason = report
        .refused
        .expect("a bitmap leak is outside index scope");
    assert!(reason.contains("bitmap"), "{reason}");
    assert!(report.rebuilt.is_empty(), "a refusal rebuilds nothing");
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-216 / F-216: the CLI can write, not only read.
///
/// `mkdir`, `put`, `rm` and `mv` each go through one transaction and then verify clean, so the
/// shell is a usable way to build and change an image without the FSKit extension.
#[test]
fn t_216_cli_write_verbs() {
    use std::process::Command;

    let bin = std::env::var("CARGO_BIN_EXE_ferrite").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/debug/ferrite").to_string()
    });
    let tmp = std::env::temp_dir().join(format!("ferrite-write-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let image = tmp.join("w.img");
    let image_s = image.to_string_lossy().to_string();
    let host = tmp.join("host.txt");
    std::fs::write(&host, b"ferrite writes").expect("host file");
    let host_s = host.to_string_lossy().to_string();

    let run = |args: &[&str]| -> (i32, String, String) {
        let out = Command::new(&bin)
            .args(args)
            .output()
            .expect("spawn ferrite");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    let (code, out, err) = run(&["image", "create", &image_s, "--size", "8MiB", "--json"]);
    assert_eq!(code, 0, "image create failed: {err}");
    assert!(out.contains("\"schema\":1"), "{out}");

    // mkdir /archive, then put a host file inside it.
    let (code, out, err) = run(&["mkdir", &image_s, "/archive", "--json"]);
    assert_eq!(code, 0, "mkdir failed: {err}");
    assert!(out.contains("\"command\":\"mkdir\""), "{out}");

    let (code, out, err) = run(&["put", &image_s, &host_s, "/archive/note.txt", "--json"]);
    assert_eq!(code, 0, "put failed: {err}");
    assert!(out.contains("\"bytes\":14"), "{out}");

    // The read side sees exactly that.
    let (code, out, err) = run(&["cat", &image_s, "/archive/note.txt"]);
    assert_eq!(code, 0, "cat failed: {err}");
    assert_eq!(out, "ferrite writes");

    // A second put replaces the contents rather than appending to them.
    std::fs::write(&host, b"replaced").expect("host rewrite");
    let (code, _, err) = run(&["put", &image_s, &host_s, "/archive/note.txt"]);
    assert_eq!(code, 0, "put again failed: {err}");
    let (code, out, _) = run(&["cat", &image_s, "/archive/note.txt"]);
    assert_eq!(code, 0);
    assert_eq!(out, "replaced");

    // mv renames within the directory, and across directories it moves.
    let (code, _, err) = run(&["mv", &image_s, "/archive/note.txt", "/archive/moved.txt"]);
    assert_eq!(code, 0, "mv failed: {err}");
    let (code, _, _) = run(&["cat", &image_s, "/archive/moved.txt"]);
    assert_eq!(code, 0);

    // rm refuses a directory without --recursive, and removes the tree with it.
    let (code, _, _) = run(&["rm", &image_s, "/archive"]);
    assert_eq!(code, 2, "a directory needs --recursive");
    let (code, _, err) = run(&["rm", &image_s, "/archive", "--recursive", "--json"]);
    assert_eq!(code, 0, "rm failed: {err}");
    let (code, _, _) = run(&["ls", &image_s, "/archive"]);
    assert_eq!(code, 3, "the directory must be gone");

    // Everything we did verifies clean, and the volume is still writable afterwards.
    let (code, out, err) = run(&["verify", &image_s, "--deep", "--json"]);
    assert_eq!(code, 0, "verify failed: {err}");
    assert!(out.contains("\"findings\":[]"), "{out}");
    let (code, _, err) = run(&["mkdir", &image_s, "/after"]);
    assert_eq!(code, 0, "still writable: {err}");

    // A duplicate name is a usage error, not a silent second entry.
    let (code, _, _) = run(&["mkdir", &image_s, "/after"]);
    assert_eq!(code, 2, "duplicate mkdir must be refused");

    let _ = std::fs::remove_dir_all(&tmp);
}

/// T-217 / F-217: `ls` walks, bounds, and shows columns.
///
/// A recursive listing is one connection to the volume and comes back in index order; `--depth`
/// bounds the walk, `--long` adds the columns an operator asks for, and the JSON form carries the
/// path of every row so a script never has to rebuild it.
#[test]
fn t_217_ls_recursive_and_long() {
    use std::process::Command;

    let bin = std::env::var("CARGO_BIN_EXE_ferrite").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/debug/ferrite").to_string()
    });
    let tmp = std::env::temp_dir().join(format!("ferrite-ls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let image = tmp.join("ls.img");
    let image_s = image.to_string_lossy().to_string();

    let run = |args: &[&str]| -> (i32, String, String) {
        let out = Command::new(&bin)
            .args(args)
            .output()
            .expect("spawn ferrite");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    let (code, _, err) = run(&["image", "create", &image_s, "--size", "8MiB"]);
    assert_eq!(code, 0, "image create failed: {err}");

    // Flat: the demo tree has nine top-level names.
    let (code, flat, err) = run(&["ls", &image_s]);
    assert_eq!(code, 0, "ls failed: {err}");
    assert_eq!(flat.lines().count(), 9, "{flat}");

    // Recursive: the walk reaches `many/file089.txt` and `docs/spec.md`.
    let (code, deep, err) = run(&["ls", &image_s, "-R"]);
    assert_eq!(code, 0, "ls -R failed: {err}");
    assert!(deep.lines().count() > 95, "{}", deep.lines().count());
    assert!(
        deep.contains("/many/file089.txt"),
        "{}",
        &deep[..200.min(deep.len())]
    );
    assert!(deep.contains("/docs/spec.md"));

    // Depth 1 stops at the top level, so nothing nested appears.
    let (code, shallow, err) = run(&["ls", &image_s, "-R", "--depth", "1"]);
    assert_eq!(code, 0, "ls --depth failed: {err}");
    assert_eq!(shallow.lines().count(), 9, "{shallow}");
    assert!(!shallow.contains("file089.txt"));

    // Subtree listing: `ls img docs` lists inside that directory by bare name.
    let (code, docs, err) = run(&["ls", &image_s, "/docs"]);
    assert_eq!(code, 0, "ls /docs failed: {err}");
    assert!(
        docs.contains("spec.md") && docs.contains("notes.txt"),
        "{docs}"
    );

    // Long form: one line per entry with size, link count, record and mtime columns.
    let (code, long, err) = run(&["ls", &image_s, "-l", "/docs"]);
    assert_eq!(code, 0, "ls -l failed: {err}");
    let first = long.lines().next().unwrap_or_default();
    assert_eq!(first.split_whitespace().count(), 6, "{first}");
    assert!(first.starts_with('-'), "{first}");

    // JSON carries the path of every row and the depth it was found at.
    let (code, js, err) = run(&["ls", &image_s, "-R", "--json"]);
    assert_eq!(code, 0, "ls --json failed: {err}");
    assert!(js.contains("\"path\":\"/docs/spec.md\""), "{js}");
    assert!(js.contains("\"level\":2"), "{js}");

    // A missing directory is still not-found, not an empty listing.
    let (code, _, _) = run(&["ls", &image_s, "/nope"]);
    assert_eq!(code, 3);

    let _ = std::fs::remove_dir_all(&tmp);
}

/// T-218 / F-218: extract, inspect and duplicate — the rest of the file-manager verbs.
///
/// `get` returns bytes identical to what `cat` shows, `stat` reports the record's own numbers
/// (including link count and xattr names) under the same JSON envelope, and `cp` duplicates a
/// file inside the volume while refusing directories.
#[test]
fn t_218_cli_get_stat_cp() {
    use std::process::Command;

    let bin = std::env::var("CARGO_BIN_EXE_ferrite").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/debug/ferrite").to_string()
    });
    let tmp = std::env::temp_dir().join(format!("ferrite-getstat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let image = tmp.join("g.img");
    let image_s = image.to_string_lossy().to_string();
    let out = tmp.join("out.bin");
    let out_s = out.to_string_lossy().to_string();

    let run = |args: &[&str]| -> (i32, String, String) {
        let o = Command::new(&bin)
            .args(args)
            .output()
            .expect("spawn ferrite");
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).to_string(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        )
    };

    let (code, _, err) = run(&["image", "create", &image_s, "--size", "8MiB"]);
    assert_eq!(code, 0, "image create failed: {err}");

    // get: the host file matches what cat prints, byte for byte.
    let (code, cat, err) = run(&["cat", &image_s, "/hello.txt"]);
    assert_eq!(code, 0, "cat failed: {err}");
    let (code, _, err) = run(&["get", &image_s, "/hello.txt", &out_s]);
    assert_eq!(code, 0, "get failed: {err}");
    let fetched = std::fs::read_to_string(&out).expect("host file");
    assert_eq!(fetched, cat, "get must return the same bytes cat shows");
    assert_eq!(fetched, "hello from ferrite\n");

    // stat: the record's own numbers, and the same envelope as every other command.
    let (code, st, err) = run(&["stat", &image_s, "/hello.txt", "--json"]);
    assert_eq!(code, 0, "stat failed: {err}");
    assert!(st.contains("\"schema\":1"), "{st}");
    assert!(st.contains("\"command\":\"stat\""), "{st}");
    assert!(st.contains("\"size\":19"), "{st}");
    assert!(st.contains("\"nlink\":1"), "{st}");
    assert!(st.contains("\"xattrs\":[]"), "{st}");
    assert!(st.contains("\"record\":"), "{st}");

    // A directory stats as one, and a long name still parses.
    let (code, dst, err) = run(&["stat", &image_s, "/docs", "--json"]);
    assert_eq!(code, 0, "stat /docs failed: {err}");
    assert!(dst.contains("\"dir\":true"), "{dst}");

    // cp within the volume: a new name, same bytes, and both records survive.
    let (code, _, err) = run(&["cp", &image_s, "/hello.txt", "/copies/hello.txt"]);
    assert_eq!(code, 3, "cp into a missing directory is not-found: {err}");
    let (code, cp, err) = run(&["cp", &image_s, "/hello.txt", "/hello-copy.txt", "--json"]);
    assert_eq!(code, 0, "cp failed: {err}");
    assert!(cp.contains("\"bytes\":19"), "{cp}");
    let (code, a, _) = run(&["cat", &image_s, "/hello.txt"]);
    let (code2, b, _) = run(&["cat", &image_s, "/hello-copy.txt"]);
    assert_eq!((code, code2), (0, 0));
    assert_eq!(a, b);

    // cp onto an existing file replaces its contents instead of adding a second name.
    let (code, _, err) = run(&["cp", &image_s, "/hello.txt", "/hello-copy.txt"]);
    assert_eq!(code, 0, "cp replace failed: {err}");
    let (_, listed, _) = run(&["ls", &image_s]);
    assert_eq!(
        listed.matches("hello-copy.txt").count(),
        1,
        "one name, not two: {listed}"
    );

    // cp refuses a directory source, and get reports a missing name as not-found.
    let (code, _, _) = run(&["cp", &image_s, "/docs", "/docs2"]);
    assert_eq!(code, 2);
    let (code, _, _) = run(&["get", &image_s, "/missing.txt", &out_s]);
    assert_eq!(code, 3);

    // Nothing this feature did left the volume inconsistent.
    let (code, verify, err) = run(&["verify", &image_s, "--deep", "--json"]);
    assert_eq!(code, 0, "verify failed: {err}");
    assert!(verify.contains("\"findings\":[]"), "{verify}");

    let _ = std::fs::remove_dir_all(&tmp);
}

/// T-220 / F-220: `$MFT` speaks for its own slots in `$BITMAP`, and verify checks the claim.
///
/// The record allocator reads the map before scanning records, every commit that claims or
/// releases a slot rewrites it together with the `$MFTMirr` copy, and a flipped bit is named as
/// `MFT_BITMAP_MISMATCH` rather than silently trusted.
#[test]
fn t_220_mft_bitmap_tracks_its_slots() {
    use ferrite_core::attr::Value;
    use ferrite_core::txn::Wal;

    fn bits_of(vol: &Volume) -> Vec<u8> {
        let rec = vol.record(0).expect("record 0");
        match &rec.attr(0xb0).expect("attr lookup").expect("$BITMAP").value {
            Value::Resident(v) => v.to_vec(),
            Value::NonResident(_) => panic!("$MFT's $BITMAP must be resident"),
        }
    }
    fn set(bits: &[u8], n: u64) -> bool {
        bits[(n / 8) as usize] >> (n % 8) & 1 == 1
    }
    /// Where record 0's `$BITMAP` value starts in the raw image.
    fn bitmap_value_at(bytes: &[u8]) -> u64 {
        let vol = open(bytes);
        let info = vol.info().expect("info");
        let rec_off = info.mft_lcn * info.cluster_size as u64;
        let raw = record_bytes_at(bytes, rec_off, vol.record_size() as usize);
        let pos = attr_offset(&raw, 0xb0);
        let value_rel = u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
        rec_off + (pos + value_rel) as u64
    }

    let clean = mkfs::build(&ImageOptions {
        mft_records: 32,
        tree: Vec::new(),
        ..ImageOptions::default()
    })
    .expect("image builds");
    let dev = Arc::new(MemDevice::new(clean));
    let dir = std::env::temp_dir().join(format!(
        "ferrite-mftmap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let wal = Arc::new(Wal::open(&dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal).expect("open rw");

    // A fresh image names slots 0..15 (the system records) and nothing else.
    let capacity = vol.info().expect("info").record_capacity;
    let fresh = bits_of(&vol);
    assert_eq!(
        fresh.len() as u64,
        capacity.div_ceil(8),
        "{capacity} slots need that many bytes"
    );
    for n in 0..capacity {
        assert_eq!(set(&fresh, n), n < 16, "fresh bit {n} is wrong");
    }

    // Creating names the slots it hands out, in one transaction each.
    for i in 0..5 {
        let number = vol
            .create_file("/", &format!("f{i}.txt"), b"x")
            .expect("create");
        assert_eq!(number, 16 + i as u64);
        let bits = bits_of(&vol);
        for n in 0..capacity {
            assert_eq!(
                set(&bits, n),
                n <= number,
                "after create {i}, bit {n} is wrong"
            );
        }
    }

    // Unlinking clears them, and the next create reuses the lowest free slot — the map is the
    // allocator, not a log of what happened.
    vol.unlink("/f1.txt").expect("unlink");
    vol.unlink("/f3.txt").expect("unlink");
    let after = bits_of(&vol);
    assert!(
        !set(&after, 17) && !set(&after, 19),
        "unlink must clear bits"
    );
    assert_eq!(vol.create_file("/", "g0.txt", b"y").expect("create"), 17);
    assert_eq!(vol.create_file("/", "g1.txt", b"y").expect("create"), 19);

    // Everything above agrees with the verifier, and `$MFTMirr` carries the same record 0.
    let good = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(good.clone())));
    assert!(
        !findings
            .iter()
            .any(|f| f.code == verify::MFT_BITMAP_MISMATCH),
        "clean volume must not report a bitmap mismatch: {:?}",
        findings.iter().map(|f| f.code).collect::<Vec<_>>()
    );
    let mirror = {
        let mut buf = vec![0u8; vol.record_size() as usize];
        dev.read_at(vol.mft_mirror_offset(), &mut buf)
            .expect("mirror");
        buf
    };
    assert_eq!(
        mirror,
        record_bytes_at(
            &good,
            vol.mft_record_offset(0).expect("offset"),
            vol.record_size() as usize
        ),
        "$MFTMirr record 0 must match"
    );

    // A bit set for a slot no record occupies is named, and so is a used slot marked free.
    let value_at = bitmap_value_at(&good);
    let mut stray = good.clone();
    stray[(value_at + 25 / 8) as usize] |= 1 << (25 % 8);
    let findings = verify::verify_device(Arc::new(MemDevice::new(stray.clone())));
    let hit = findings
        .iter()
        .find(|f| f.code == verify::MFT_BITMAP_MISMATCH)
        .unwrap_or_else(|| panic!("stray bit 25 must be reported: {findings:?}"));
    assert!(
        hit.detail.contains("25"),
        "detail names the slot: {}",
        hit.detail
    );
    assert_eq!(hit.class, Class::Record);

    let mut missing = good.clone();
    missing[(value_at + 16 / 8) as usize] &= !(1 << (16 % 8));
    let findings = verify::verify_device(Arc::new(MemDevice::new(missing)));
    assert!(
        findings
            .iter()
            .any(|f| f.code == verify::MFT_BITMAP_MISMATCH && f.detail.contains("16")),
        "a used slot marked free must be reported: {findings:?}"
    );

    // Growing `$MFT` extends the map's coverage, and the slots it adds are free by construction.
    for i in 0..(capacity + 8) {
        vol.create_file("/", &format!("h{i}.txt"), b"z")
            .expect("create after growth");
    }
    assert!(
        vol.info().expect("info").record_capacity > capacity,
        "$MFT must have grown past {capacity}"
    );
    let grown = dev.snapshot();
    let vol2 = open(&grown);
    let covered = bits_of(&vol2).len() as u64 * 8;
    assert!(
        covered >= vol2.info().expect("info").record_capacity,
        "the map must cover the grown $MFT ({covered})"
    );
    let findings = verify::verify_device(Arc::new(MemDevice::new(grown)));
    assert!(
        !findings
            .iter()
            .any(|f| f.code == verify::MFT_BITMAP_MISMATCH),
        "grown volume must verify: {findings:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-221 / F-221: `ferrite repair --mft-bitmap` rewrites `$MFT`'s own record map to say exactly
/// what the records say, in one transaction with its mirror, and refuses when a record is wrong.
#[test]
fn t_221_repair_mft_bitmap_from_the_records() {
    use ferrite_core::repair;
    use ferrite_core::txn::Wal;

    let clean = image();
    let vol = open(&clean);
    let info = vol.info().expect("info");
    let capacity = info.record_capacity;
    let rec_size = vol.record_size() as usize;
    let rec_off = info.mft_lcn * info.cluster_size as u64;

    // Where record 0's resident `$BITMAP` value lives on disk.
    let raw = record_bytes_at(&clean, rec_off, rec_size);
    let pos = attr_offset(&raw, 0xb0);
    let value_rel = u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
    let value_at = rec_off + (pos + value_rel) as u64;

    let mut used: Vec<u64> = Vec::new();
    for n in 0..capacity {
        if vol.record(n).is_ok_and(|r| r.in_use()) {
            used.push(n);
        }
    }
    let lost = *used
        .iter()
        .filter(|n| **n >= 16)
        .min()
        .expect("a user slot");
    let stray = (16..capacity)
        .find(|n| !used.contains(n))
        .expect("a free slot");
    drop(vol);

    // The mirror carries a copy of record 0, so a map lie is written to both copies — anything
    // else would be a mirror defect, which is a different finding.
    let mirror_value_at = {
        let vol = open(&clean);
        vol.mft_mirror_offset() + (pos + value_rel) as u64
    };
    let flip = |bytes: &mut Vec<u8>, slot: u64, on: bool| {
        for base in [value_at, mirror_value_at] {
            let off = base + slot / 8;
            let mask = 1u8 << (slot % 8);
            let cur = bytes[off as usize];
            bytes[off as usize] = if on { cur | mask } else { cur & !mask };
        }
    };

    // Two lies in the map: a bit for a free slot, and no bit for a used one.
    let mut broken = clean.clone();
    flip(&mut broken, stray, true);
    flip(&mut broken, lost, false);

    let findings = verify::verify_device(Arc::new(MemDevice::new(broken.clone())));
    let map: Vec<_> = findings
        .iter()
        .filter(|f| f.code == verify::MFT_BITMAP_MISMATCH)
        .collect();
    assert_eq!(
        map.len(),
        2,
        "one stray and one cleared bit: {:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    assert!(map.iter().any(|f| f.detail.contains(&stray.to_string())));
    assert!(map.iter().any(|f| f.detail.contains(&lost.to_string())));

    let dev = Arc::new(MemDevice::new(broken));
    let wal_dir = std::env::temp_dir().join(format!(
        "ferrite-mft-map-repair-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&wal_dir);
    let wal = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let report = repair::repair_mft_bitmap(&vol).expect("repair runs");
    assert!(report.refused.is_none(), "{:?}", report.refused);
    assert_eq!(report.changes.len(), 2, "{:?}", report.changes);
    assert_eq!(
        report
            .changes
            .iter()
            .find(|c| c.slot == stray)
            .map(|c| c.now_used),
        Some(false),
        "the stray bit is cleared"
    );
    assert_eq!(
        report
            .changes
            .iter()
            .find(|c| c.slot == lost)
            .map(|c| c.now_used),
        Some(true),
        "the used slot is named again"
    );
    assert!(
        report.findings_after.is_empty(),
        "{:?}",
        report.findings_after
    );
    vol.close_clean().expect("clean unmount");

    // The repaired image verifies clean, the mirror agrees, and the data still reads.
    let fixed = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(fixed.clone())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    let mirror_at = {
        let vol = open(&fixed);
        vol.mft_mirror_offset()
    };
    assert_eq!(
        record_bytes_at(&fixed, rec_off, rec_size),
        record_bytes_at(&fixed, mirror_at, rec_size),
        "$MFTMirr record 0 must match"
    );
    let vol = open(&fixed);
    assert_eq!(
        vol.read_file("/big.bin").expect("read big.bin").len(),
        9_600
    );
    assert!(vol.record(lost).expect("record").in_use());
    drop(vol);

    // A second run has nothing to do.
    let wal2 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal2).expect("open rw");
    let report = repair::repair_mft_bitmap(&vol).expect("repair runs");
    assert!(report.changes.is_empty(), "{:?}", report.changes);
    vol.close_clean().expect("clean unmount");

    // A record-layer defect is a refusal, not a rewrite: never bless damage with a fresh map.
    let mut worse = clean.clone();
    flip(&mut worse, stray, true);
    let big = {
        let vol = open(&clean);
        let big = vol.lookup("/big.bin").expect("big.bin");
        (
            vol.mft_record_offset(big.record).expect("offset"),
            big.record,
        )
    };
    let raw = record_bytes_at(&worse, big.0, rec_size);
    let data_at = attr_offset(&raw, 0x80);
    write_at(
        &mut worse,
        big.0 + data_at as u64 + 0x30,
        &(1u64 << 33).to_le_bytes(),
    );

    let dev = Arc::new(MemDevice::new(worse));
    let wal3 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal3).expect("open rw");
    let before = dev.snapshot();
    let report = repair::repair_mft_bitmap(&vol).expect("repair runs");
    assert!(report.refused.is_some(), "a broken run list must stop it");
    assert!(report.changes.is_empty(), "a refusal must change nothing");
    assert_eq!(dev.snapshot(), before, "a refusal must not write");
    vol.close_clean().expect("clean unmount");
    let _ = std::fs::remove_dir_all(&wal_dir);
}

/// T-222 / F-222: `ferrite repair --mirror` copies `$MFT` records 0–3 back over `$MFTMirr`, so a
/// stale backup stops blocking the repairs that come after it.
#[test]
fn t_222_repair_rewrites_the_mirror_from_the_mft() {
    use ferrite_core::repair;
    use ferrite_core::txn::Wal;

    let clean = image();
    let (mirror_at, rec_size) = {
        let vol = open(&clean);
        (vol.mft_mirror_offset(), vol.record_size() as u64)
    };

    // A stale backup: slots 0 and 2 carry different bytes.
    let mut broken = clean.clone();
    write_at(&mut broken, mirror_at, b"JUNK");
    write_at(&mut broken, mirror_at + 2 * rec_size, b"JUNK");

    let findings = verify::verify_device(Arc::new(MemDevice::new(broken.clone())));
    let stale: Vec<_> = findings
        .iter()
        .filter(|f| f.code == verify::RECORD_MIRROR_MISMATCH)
        .collect();
    assert_eq!(
        stale.len(),
        2,
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    let dev = Arc::new(MemDevice::new(broken));
    let wal_dir = std::env::temp_dir().join(format!(
        "ferrite-mirror-repair-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&wal_dir);
    let wal = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let report = repair::repair_mft_mirror(&vol).expect("repair runs");
    assert!(report.refused.is_none(), "{:?}", report.refused);
    assert_eq!(report.repaired, vec![0, 2], "{:?}", report.repaired);
    assert!(
        report.findings_after.is_empty(),
        "{:?}",
        report.findings_after
    );
    vol.close_clean().expect("clean unmount");

    // Byte-for-byte the mirror now equals the source records.
    let fixed = dev.snapshot();
    for n in 0..4u64 {
        let src = {
            let vol = open(&fixed);
            vol.mft_record_raw(n).expect("raw")
        };
        assert_eq!(
            record_bytes_at(&fixed, mirror_at + n * rec_size, rec_size as usize),
            src,
            "mirror slot {n} must match"
        );
    }
    let findings = verify::verify_device(Arc::new(MemDevice::new(fixed.clone())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    // A second run has nothing to do.
    let wal2 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal2).expect("open rw");
    let report = repair::repair_mft_mirror(&vol).expect("repair runs");
    assert!(report.repaired.is_empty(), "{:?}", report.repaired);
    vol.close_clean().expect("clean unmount");

    // The mirror repair is what unblocks the record-map repair: a map lie shows up twice (both
    // copies) until the backup is stale, and once the mirror is fresh the map repair can act.
    let vol = open(&clean);
    let info = vol.info().expect("info");
    let capacity = info.record_capacity;
    let rec_off = info.mft_lcn * info.cluster_size as u64;
    let raw = record_bytes_at(&clean, rec_off, vol.record_size() as usize);
    let pos = attr_offset(&raw, 0xb0);
    let value_rel = u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
    let stray = (16..capacity)
        .find(|n| vol.record(*n).map_or(true, |r| !r.in_use()))
        .expect("a free slot");
    drop(vol);

    let mut lying = clean.clone();
    write_at(&mut lying, mirror_at, b"JUNK");
    let at = rec_off + (pos + value_rel) as u64 + stray / 8;
    let mask = 1u8 << (stray % 8);
    lying[at as usize] |= mask; // only $MFT's copy lies; the mirror stays stale

    let dev = Arc::new(MemDevice::new(lying));
    let wal3 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal3).expect("open rw");
    let map = repair::repair_mft_bitmap(&vol).expect("map repair runs");
    assert!(
        map.refused.is_some(),
        "a stale mirror must stop the map repair"
    );
    let mirror = repair::repair_mft_mirror(&vol).expect("mirror repair runs");
    assert_eq!(mirror.repaired, vec![0], "{:?}", mirror.repaired);
    let map = repair::repair_mft_bitmap(&vol).expect("map repair runs again");
    assert!(map.refused.is_none(), "{:?}", map.refused);
    assert_eq!(map.changes.len(), 1, "{:?}", map.changes);
    vol.close_clean().expect("clean unmount");

    // A source record that is not a record is refused, not copied over the backup. (Record 0
    // itself cannot be the example: without it there is no volume to open in the first place.)
    let logfile_at = {
        let vol = open(&clean);
        vol.mft_record_offset(2).expect("$LogFile offset")
    };
    let mut headless = clean.clone();
    write_at(&mut headless, logfile_at, b"JUNK");
    let dev = Arc::new(MemDevice::new(headless));
    let wal4 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal4).expect("open rw");
    let before = dev.snapshot();
    let report = repair::repair_mft_mirror(&vol).expect("repair runs");
    assert!(report.refused.is_some(), "$MFT record 2 is not a record");
    assert!(report.repaired.is_empty());
    assert_eq!(dev.snapshot(), before, "a refusal must not write");
    vol.close_clean().expect("clean unmount");
    let _ = std::fs::remove_dir_all(&wal_dir);
}

/// T-223 / F-223: a table too large for a resident map keeps `$MFT`'s `$BITMAP` in clusters, and
/// every path — allocation, verification, repair — reads and writes that stream.
#[test]
fn t_223_mft_bitmap_in_clusters() {
    use ferrite_core::repair;
    use ferrite_core::txn::Wal;

    let big = {
        let payload = "0123456789abcdef".repeat(600);
        ferrite_core::mkfs::build(&ferrite_core::mkfs::ImageOptions {
            mft_records: 4_000,
            tree: vec![
                ferrite_core::mkfs::Node::file("notes.txt", "hello verifier"),
                ferrite_core::mkfs::Node::file("big.bin", payload),
            ],
            ..ferrite_core::mkfs::ImageOptions::default()
        })
        .expect("image builds")
    };

    let vol = open(&big);
    let info = vol.info().expect("info");
    let capacity = info.record_capacity;
    assert!(
        capacity.div_ceil(8) > 480,
        "{capacity} slots must not fit a resident map"
    );
    let mft_record = vol.record(0).expect("$MFT");
    let map_attr = mft_record
        .attr(0xb0)
        .expect("attr")
        .expect("$MFT has a $BITMAP");
    assert!(
        matches!(map_attr.value, ferrite_core::attr::Value::NonResident(_)),
        "a large table's map lives in clusters"
    );
    let runs = match &map_attr.value {
        ferrite_core::attr::Value::NonResident(nr) => nr.runs.clone(),
        _ => unreachable!(),
    };
    assert!(!runs.is_empty() && runs.iter().all(|r| r.lcn.is_some()));
    let map_bytes = vol.attr_bytes(&map_attr).expect("map bytes");
    assert_eq!(map_bytes.len() as u64, capacity.div_ceil(8));

    let cs = info.cluster_size as u64;
    let map_at = runs[0].lcn.expect("mapped") * cs;
    let mut used: Vec<u64> = Vec::new();
    for n in 0..capacity {
        if vol.record(n).is_ok_and(|r| r.in_use()) {
            used.push(n);
        }
    }
    assert!(used.iter().all(|n| *n < 16 + 2), "{used:?}");
    for n in &used {
        let byte = map_bytes[(n / 8) as usize];
        assert!(byte & (1 << (n % 8)) != 0, "bit {n} names its record");
    }
    drop(vol);

    let findings = verify::verify_device(Arc::new(MemDevice::new(big.clone())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    // Allocation goes through the map: the lowest free slot is handed out, and its bit moves.
    let dev = Arc::new(MemDevice::new(big.clone()));
    let wal_dir = std::env::temp_dir().join(format!(
        "ferrite-cluster-map-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&wal_dir);
    let wal = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let base = *used.iter().max().expect("a used slot") + 1;
    let mut made = Vec::new();
    for i in 0..3 {
        made.push(
            vol.create_file("/", &format!("c{i}.txt"), b"x")
                .expect("create"),
        );
    }
    made.sort();
    assert_eq!(made, vec![base, base + 1, base + 2], "slots in order");

    let map_of = |vol: &Volume| -> Vec<u8> {
        let rec = vol.record(0).expect("$MFT");
        let attr = rec.attr(0xb0).expect("attr").expect("$BITMAP");
        vol.attr_bytes(&attr).expect("map bytes")
    };
    let bits = map_of(&vol);
    for n in &made {
        assert!(
            bits[(n / 8) as usize] & (1 << (n % 8)) != 0,
            "bit {n} is set"
        );
    }

    vol.unlink("/c1.txt").expect("unlink");
    let bits = map_of(&vol);
    assert_eq!(
        bits[((base + 1) / 8) as usize] & (1 << ((base + 1) % 8)),
        0,
        "freed"
    );
    assert_eq!(
        vol.create_file("/", "again.txt", b"y").expect("create"),
        base + 1,
        "the cleared slot is the next one handed out"
    );

    // The record still names the same clusters: writes never moved the map.
    let rec = vol.record(0).expect("$MFT");
    let attr = rec.attr(0xb0).expect("attr").expect("$BITMAP");
    match &attr.value {
        ferrite_core::attr::Value::NonResident(nr) => {
            assert_eq!(nr.runs.len(), runs.len());
            assert_eq!(nr.runs[0].lcn, runs[0].lcn);
        }
        _ => panic!("the map must stay non-resident"),
    }
    vol.close_clean().expect("clean unmount");

    let after = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(after.clone())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    // A stray bit in the cluster stream is a finding, and the map repair clears it there too.
    let stray = capacity - 1; // far above anything this image has used
    let mut lying = after.clone();
    lying[(map_at + stray / 8) as usize] |= 1u8 << (stray % 8);
    let codes: Vec<u32> = verify::verify_device(Arc::new(MemDevice::new(lying.clone())))
        .iter()
        .map(|f| f.code)
        .collect();
    assert_eq!(codes, vec![verify::MFT_BITMAP_MISMATCH], "{codes:?}");

    let dev = Arc::new(MemDevice::new(lying));
    let wal2 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal2).expect("open rw");
    let report = repair::repair_mft_bitmap(&vol).expect("repair runs");
    assert!(report.refused.is_none(), "{:?}", report.refused);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].slot, stray);
    assert!(!report.changes[0].now_used);
    assert!(
        report.findings_after.is_empty(),
        "{:?}",
        report.findings_after
    );
    vol.close_clean().expect("clean unmount");

    let fixed = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(fixed)));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&wal_dir);
}

/// T-224 / F-224: when `$MFT` grows, a cluster-stream record map grows with it — its run list and
/// value extend so the added slots are named, instead of the tail falling back to record scans.
#[test]
fn t_224_the_map_grows_with_the_table() {
    use ferrite_core::mkfs::{self, ImageOptions, Node};
    use ferrite_core::txn::Wal;

    let big = mkfs::build(&ImageOptions {
        size_bytes: 16 << 20,
        mft_records: 3_830,
        tree: vec![Node::file("notes.txt", "hello")],
        ..ImageOptions::default()
    })
    .expect("image builds");

    let before = {
        let vol = open(&big);
        let info = vol.info().expect("info");
        let rec = vol.record(0).expect("$MFT");
        let attr = rec.attr(0xb0).expect("attr").expect("$BITMAP");
        let (size, clusters) = match &attr.value {
            ferrite_core::attr::Value::NonResident(nr) => (
                nr.data_size,
                ferrite_core::runlist::total_clusters(&nr.runs),
            ),
            _ => panic!("a large table keeps its map in clusters"),
        };
        (info.record_capacity, size, clusters)
    };
    assert!(before.1 > 480, "map already needs clusters: {before:?}");

    let dev = Arc::new(MemDevice::new(big));
    let wal_dir = std::env::temp_dir().join(format!(
        "ferrite-map-growth-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&wal_dir);
    let wal = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");

    // Fill the table until it grows. The files are spread over directories: a single directory
    // stresses the index, and this test is about the map.
    let mut made = 0u64;
    let mut capacity = before.0;
    let mut dirs = 0u32;
    let mut last_path = String::new();
    while capacity == before.0 {
        let dir = format!("/d{dirs:02}");
        vol.create_dir("/", &format!("d{dirs:02}")).expect("mkdir");
        for i in 0..100 {
            let name = format!("f{i:03}.txt");
            vol.create_file(&dir, &name, b"x").expect("create");
            last_path = format!("{dir}/{name}");
            made += 1;
        }
        dirs += 1;
        assert!(made < before.0 + 4_096, "the table must grow");
        capacity = vol.info().expect("info").record_capacity;
    }
    assert!(capacity > before.0, "{capacity} > {}", before.0);

    // The map grew to name every slot in the new table.
    let rec = vol.record(0).expect("$MFT");
    let attr = rec.attr(0xb0).expect("attr").expect("$BITMAP");
    let (size, clusters) = match &attr.value {
        ferrite_core::attr::Value::NonResident(nr) => (
            nr.data_size,
            ferrite_core::runlist::total_clusters(&nr.runs),
        ),
        _ => panic!("the map must stay in clusters"),
    };
    assert_eq!(size, capacity.div_ceil(8), "the map names every slot");
    assert!(size > before.1, "the value grew with the table");
    assert!(
        clusters >= before.2 && clusters * 4096 >= size,
        "{clusters} clusters cover {size} bytes"
    );
    let last_record = vol.lookup(&last_path).expect("lookup").record;
    drop(attr);

    // The newest record is readable through the same handle, and the volume is sound.
    assert_eq!(vol.read_file(&last_path).expect("read newest"), b"x");
    vol.close_clean().expect("clean unmount");
    let after = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(after.clone())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    // The grown slots are ordinary slots: free the newest, and the map hands it back out.
    let wal2 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let dev2 = Arc::new(MemDevice::new(after));
    let vol = Volume::open_rw(dev2.clone(), wal2).expect("open rw again");
    vol.unlink(&last_path).expect("unlink the newest file");
    let again = vol.create_file("/", "reuse.txt", b"y").expect("create");
    assert_eq!(again, last_record, "the freed slot is the lowest free one");
    assert_eq!(
        vol.read_file("/reuse.txt").expect("read").len(),
        1,
        "the reused slot holds the new file"
    );
    vol.close_clean().expect("clean unmount");
    let _ = std::fs::remove_dir_all(&wal_dir);
}

/// T-225 / F-225: `ferrite repair --all` fixes a volume with defects in several layers, in the
/// order their dependencies demand, and reports anything it cannot fix instead of claiming success.
#[test]
fn t_225_repair_all_orders_the_repairs() {
    use ferrite_core::attr::Value;
    use ferrite_core::repair;
    use ferrite_core::txn::Wal;

    let clean = image();
    let (mirror_at, rec_size, cluster_at, cluster_count) = {
        let vol = open(&clean);
        let info = vol.info().expect("info");
        let bitmap = vol.bitmap_runs().expect("bitmap runs");
        let first = bitmap
            .iter()
            .find_map(|r| r.lcn)
            .expect("a mapped $Bitmap run");
        (
            vol.mft_mirror_offset(),
            vol.record_size() as u64,
            first * info.cluster_size as u64,
            info.cluster_count,
        )
    };

    // Three defects at once: a stale mirror slot, a cluster marked used that nothing owns, and a
    // stray slot bit in `$MFT`'s own map.
    let mut broken = clean.clone();
    write_at(&mut broken, mirror_at + rec_size, b"JUNK");

    let free_cluster = cluster_count - 1;
    let bit_off = cluster_at + free_cluster / 8;
    broken[bit_off as usize] |= 1u8 << (free_cluster % 8);

    let (map_at, stray) = {
        let vol = open(&broken);
        let info = vol.info().expect("info");
        let rec_off = info.mft_lcn * info.cluster_size as u64;
        let raw = record_bytes_at(&broken, rec_off, vol.record_size() as usize);
        let pos = attr_offset(&raw, 0xb0);
        let value_rel = u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
        let mut stray = None;
        for n in 16..info.record_capacity {
            if vol.record(n).map_or(true, |r| !r.in_use()) {
                stray = Some(n);
                break;
            }
        }
        (
            rec_off + (pos + value_rel) as u64,
            stray.expect("a free slot"),
        )
    };
    broken[(map_at + stray / 8) as usize] |= 1u8 << (stray % 8);

    let before: Vec<u32> = verify::verify_device(Arc::new(MemDevice::new(broken.clone())))
        .iter()
        .map(|f| f.code)
        .collect();
    for code in [
        verify::RECORD_MIRROR_MISMATCH,
        verify::BITMAP_LEAK,
        verify::MFT_BITMAP_MISMATCH,
    ] {
        assert!(
            before.contains(&code),
            "{code:#06x} must be present: {before:?}"
        );
    }

    let dev = Arc::new(MemDevice::new(broken));
    let wal_dir = std::env::temp_dir().join(format!(
        "ferrite-repair-all-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&wal_dir);
    let wal = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let report = repair::repair_all(&vol).expect("repair runs");
    assert!(report.left.is_empty(), "{:?}", report.left);
    let stages: Vec<&str> = report.stages.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(stages.first(), Some(&"mirror"), "the backup goes first");
    assert!(stages.contains(&"mft-map"), "{stages:?}");
    assert!(stages.contains(&"bitmap"), "{stages:?}");
    vol.close_clean().expect("clean unmount");

    // Afterwards the volume verifies clean and the tree is intact.
    let fixed = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(fixed.clone())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    let vol = open(&fixed);
    assert_eq!(
        vol.read_file("/big.bin").expect("read big.bin").len(),
        9_600
    );
    let rec = vol.record(0).expect("$MFT");
    let attr = rec.attr(0xb0).expect("attr").expect("$BITMAP");
    match &attr.value {
        Value::Resident(_) => {}
        Value::NonResident(_) => panic!("small table keeps a resident map"),
    }
    drop(attr);
    drop(vol);

    // A second pass has nothing to do; a volume it cannot fix is reported, not "repaired".
    let wal2 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal2).expect("open rw");
    let report = repair::repair_all(&vol).expect("repair runs");
    assert!(report.stages.is_empty(), "{:?}", report.stages);
    assert!(report.left.is_empty());
    vol.close_clean().expect("clean unmount");

    // A record-layer defect outside every repair's scope stays reported as left behind.
    let rec_off = {
        let vol = open(&clean);
        let big = vol.lookup("/big.bin").expect("big.bin");
        vol.mft_record_offset(big.record).expect("offset")
    };
    let mut unfixable = clean.clone();
    let raw = record_bytes_at(&unfixable, rec_off, rec_size as usize);
    let data_at = attr_offset(&raw, 0x80);
    write_at(
        &mut unfixable,
        rec_off + data_at as u64 + 0x30,
        &(1u64 << 33).to_le_bytes(),
    );
    let dev = Arc::new(MemDevice::new(unfixable));
    let wal3 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal3).expect("open rw");
    let report = repair::repair_all(&vol).expect("repair runs");
    assert!(
        !report.left.is_empty(),
        "an out-of-scope defect must be reported as left"
    );
    assert!(
        report.left.iter().any(|f| f.contains("0x30")),
        "a run-list finding stays reported: {:?}",
        report.left
    );
    vol.close_clean().expect("clean unmount");
    let _ = std::fs::remove_dir_all(&wal_dir);
}

/// T-228 / F-228: a directory whose key carries the wrong size is reported, and rebuilding the
/// index from the records puts the true size back.
#[test]
fn t_228_a_stale_key_is_reported_and_rebuilt() {
    use ferrite_core::repair;
    use ferrite_core::txn::Wal;

    let clean = image();
    let (root_off, rec_size) = {
        let vol = open(&clean);
        (
            vol.mft_record_offset(5).expect("root offset"),
            vol.record_size() as usize,
        )
    };
    let raw = record_bytes_at(&clean, root_off, rec_size);
    let pos = attr_offset(&raw, 0x90);
    let value_rel = u16::from_le_bytes([raw[pos + 0x14], raw[pos + 0x15]]) as usize;
    let value_at = root_off + (pos + value_rel) as u64;

    // Find the key for "notes.txt" by its name units, and step back to its start.
    let units: Vec<u8> = "notes.txt"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let value_len = u32::from_le_bytes([
        raw[pos + 0x10],
        raw[pos + 0x11],
        raw[pos + 0x12],
        raw[pos + 0x13],
    ]) as usize;
    let value = record_bytes_at(&clean, value_at, value_len.max(0x200));
    let name_at = value
        .windows(units.len())
        .position(|w| w == units.as_slice())
        .expect("the key for notes.txt");
    assert!(name_at >= 0x42, "a key precedes its name");
    let key_at = name_at - 0x42;
    let size_field = value_at + (key_at + 0x30) as u64;

    let mut broken = clean.clone();
    write_at(&mut broken, size_field, &12_345u64.to_le_bytes());
    let findings = verify::verify_device(Arc::new(MemDevice::new(broken.clone())));
    let stale: Vec<_> = findings
        .iter()
        .filter(|f| f.code == verify::INDEX_KEY_STALE)
        .collect();
    assert_eq!(
        stale.len(),
        1,
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    assert!(stale[0].detail.contains("12345"), "{}", stale[0].detail);

    let dev = Arc::new(MemDevice::new(broken));
    let wal_dir = std::env::temp_dir().join(format!(
        "ferrite-stale-key-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&wal_dir);
    let wal = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal.clone()).expect("open rw");
    let report = repair::repair_indexes(&vol).expect("repair runs");
    assert!(report.refused.is_none(), "{:?}", report.refused);
    assert_eq!(report.rebuilt.len(), 1, "{:?}", report.rebuilt);
    vol.close_clean().expect("clean unmount");

    let fixed = dev.snapshot();
    let findings = verify::verify_device(Arc::new(MemDevice::new(fixed.clone())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );

    // Writes keep the key fresh: an append changes the size, and verify still agrees.
    let wal2 = Arc::new(Wal::open(&wal_dir).expect("wal"));
    let vol = Volume::open_rw(dev.clone(), wal2).expect("open rw");
    vol.append("/notes.txt", b" more").expect("append");
    vol.close_clean().expect("clean unmount");
    let findings = verify::verify_device(Arc::new(MemDevice::new(dev.snapshot())));
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    let vol = open(&dev.snapshot());
    assert_eq!(
        vol.read_file("/notes.txt").expect("read"),
        b"hello verifier more"
    );
    let _ = std::fs::remove_dir_all(&wal_dir);
}

/// T-636 (F-636): a journal an outside program destroyed can be replaced, and only then.
///
/// Measured on this Mac: `diskutil image attach` writes exactly `0xFF` over a Ferrite volume's whole
/// `$LogFile` extent — macOS does it on purpose, so Windows is forced to replay and repair. The
/// volume then refuses read-write here as well, correctly, and until now the only way back was a
/// Windows machine. The reset is narrow: the volume must verify clean without its journal, the log's
/// bytes must all be the same one byte, and what is written back is exactly what `mkfs` writes.
#[test]
fn t_636_a_destroyed_journal_can_be_replaced_and_only_then() {
    use ferrite_core::journal;
    use ferrite_core::repair;
    use ferrite_core::txn::Wal;

    let clean = image();

    // Where `$LogFile`'s clusters are, found through the engine rather than assumed.
    let (log_at, log_len) = {
        let vol = open(&clean);
        let rec = vol.record(2).expect("$LogFile");
        let attr = rec.attr(0x80).expect("attr").expect("$DATA");
        let ferrite_core::attr::Value::NonResident(nr) = &attr.value else {
            panic!("$LogFile must be non-resident");
        };
        let cs = vol.cluster_size() as u64;
        let first = nr.runs.first().expect("a run").lcn.expect("a real cluster");
        assert_eq!(nr.runs.len(), 1, "a fresh volume keeps its log in one run");
        (first * cs, nr.data_size)
    };

    let wal = |tag: &str| {
        let dir = std::env::temp_dir().join(format!(
            "ferrite-log-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Arc::new(Wal::open(&dir).expect("wal"))
    };
    let past_the_log = || ferrite_core::volume::WritePolicy {
        allow_busy_logfile: true,
        ..Default::default()
    };

    // What macOS leaves behind: the whole extent one repeated byte.
    let clobbered = |fill: u8| {
        let mut bytes = clean.clone();
        for b in &mut bytes[log_at as usize..(log_at + log_len) as usize] {
            *b = fill;
        }
        bytes
    };

    // 1. Such a volume refuses read-write, and says which of its parts is the problem.
    let dead = clobbered(0xFF);
    let refusal = Volume::open_rw(Arc::new(MemDevice::new(dead.clone())), wal("refuse"))
        .err()
        .expect("a destroyed journal must refuse a writable open");
    assert!(
        refusal.to_string().contains("LogFile"),
        "the refusal names the journal: {refusal}"
    );
    let findings = verify::verify_device(Arc::new(MemDevice::new(dead.clone())));
    assert!(
        findings.iter().any(|f| f.code == verify::JOURNAL_BUSY),
        "and the verifier says the same: {findings:?}"
    );

    // 2. A log that still has structure is somebody's records: refused, and the byte is named.
    let mut mixed = dead.clone();
    mixed[log_at as usize + 40] = 0x00;
    let vol = Volume::open_rw_with_policy(
        Arc::new(MemDevice::new(mixed)),
        wal("mixed"),
        past_the_log(),
    )
    .expect("open past the log");
    let report = repair::reset_logfile(&vol).expect("repair runs");
    assert!(
        report
            .refused
            .as_deref()
            .is_some_and(|r| r.contains("not the")),
        "a partly destroyed log is refused: {:?}",
        report.refused
    );
    assert_eq!(report.bytes, 0, "and nothing was written");
    drop(vol);

    // 3. The real thing: replace it, then the volume is writable again, and it verifies clean.
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(dead.clone()));
    let vol =
        Volume::open_rw_with_policy(dev.clone(), wal("reset"), past_the_log()).expect("open past");
    let report = repair::reset_logfile(&vol).expect("repair runs");
    assert_eq!(report.refused, None, "the reset was allowed");
    assert_eq!(
        report.was_filled_with,
        Some(0xFF),
        "it says what it replaced"
    );
    assert_eq!(report.bytes, log_len, "the whole stream, not a prefix");
    assert!(
        report.findings_after.is_empty(),
        "{:?}",
        report.findings_after
    );
    assert_eq!(
        vol.info().expect("info").journal,
        journal::State::Empty,
        "and the volume now has the clean log mkfs writes"
    );
    vol.close_clean().expect("clean unmount");

    // A fresh handle — with the default policy, the one that refused in step 1 — can write.
    let vol = Volume::open_rw(dev.clone(), wal("after")).expect("writable again");
    vol.create_file(
        "/",
        "after-reset.txt",
        b"written after the journal was replaced",
    )
    .expect("write");
    vol.close_clean().expect("clean unmount");
    let vol = Volume::open(dev.clone()).expect("reopen");
    assert_eq!(
        vol.read_file("/after-reset.txt").expect("read"),
        b"written after the journal was replaced"
    );
    assert!(
        verify::verify_deep(&vol).is_empty(),
        "and it still verifies clean"
    );
}
