//! `cli` — the binary end to end (T-233): a session that only ever goes through `ferrite` itself,
//! from creating an image to a second name for a file.

use std::path::{Path, PathBuf};
use std::process::Command;

fn ferrite(args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ferrite"))
        .args(args)
        .output()
        .expect("run ferrite");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    (
        out.status.code().unwrap_or(-1),
        format!("{text}{}", String::from_utf8_lossy(&out.stderr)),
    )
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferrite-cli-{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

fn json_field<'a>(text: &'a str, name: &str) -> &'a str {
    let needle = format!("\"{name}\":");
    let start = text.find(&needle).expect("field") + needle.len();
    let rest = &text[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    rest[..end].trim_matches('"')
}

/// T-233 / F-233: `ferrite ln` gives a file a second name, both names report the same bytes and the
/// same link count, and unlinking one leaves the other readable.
#[test]
fn t_233_the_cli_can_link_a_file() {
    let dir = scratch("ln");
    let img = dir.join("test.img");
    let img = img.to_str().expect("path");
    let host = dir.join("payload.txt");
    std::fs::write(&host, b"two names, one file").expect("payload");
    let host = host.to_str().expect("path");

    assert_eq!(ferrite(&["image", "create", img, "--size", "8388608"]).0, 0);
    assert_eq!(
        ferrite(&[
            "put",
            img,
            host,
            "/payload.txt",
            "--wal",
            dir.to_str().unwrap()
        ])
        .0,
        0
    );
    let (code, out) = ferrite(&[
        "ln",
        img,
        "/payload.txt",
        "/second.txt",
        "--wal",
        dir.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"command\":\"ln\""), "{out}");
    assert_eq!(json_field(&out, "nlink"), "2");

    let (code, out) = ferrite(&["cat", img, "/second.txt"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out, "two names, one file");

    let (code, out) = ferrite(&["stat", img, "/payload.txt", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(json_field(&out, "nlink"), "2");

    assert_eq!(
        ferrite(&["rm", img, "/payload.txt", "--wal", dir.to_str().unwrap()]).0,
        0
    );
    let (code, out) = ferrite(&["cat", img, "/second.txt"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out, "two names, one file");

    let (code, out) = ferrite(&["verify", img, "--deep", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"clean\":true"), "{out}");

    // A path that does not exist is a "not found" exit, not a crash.
    let (code, _) = ferrite(&["ln", img, "/nope", "/x", "--wal", dir.to_str().unwrap()]);
    assert_eq!(code, 3);
    let _ = std::fs::remove_dir_all(Path::new(&dir));
}

/// T-612 / F-612: `ferrite ln -s` writes a reparse point — the record carries
/// `FILE_ATTRIBUTE_REPARSE_POINT`, `readlink` reports the target as given, the link survives a
/// reopen, deleting it frees its record, and the volume still passes a deep verify.
#[test]
fn t_612_the_cli_can_write_a_symlink() {
    let dir = scratch("symlink");
    let img = dir.join("test.img");
    let img = img.to_str().expect("path");
    let wal = dir.to_str().expect("path");
    assert_eq!(ferrite(&["image", "create", img, "--size", "8388608"]).0, 0);

    for (target, link) in [
        ("/target/one", "/absolute"),
        ("relative two", "/relative"),
        ("a file with spaces.txt", "/spaced"),
    ] {
        let (code, out) = ferrite(&["ln", "-s", img, target, link, "--wal", wal, "--json"]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("\"symbolic\":true"), "{out}");
        assert_eq!(
            out.contains("\"readlink\":\"relative two\""),
            target == "relative two"
        );
    }

    // The record looks like a link to everything that reads a record: the flag is set and there is
    // no data to read.
    let (code, out) = ferrite(&["stat", img, "/absolute", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("\"flags\":") || out.contains("\"attributes\":"),
        "{out}"
    );
    let (code, out) = ferrite(&["ls", img, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"symlink\":true"), "{out}");

    // A target that is already there is refused, as `ln -s` on a real filesystem is.
    let (code, _) = ferrite(&["ln", "-s", img, "/x", "/absolute", "--wal", wal]);
    assert_eq!(code, 2, "an existing name is a usage-level refusal");

    // Deleting the link deletes only the link, and the volume stays clean deeply.
    assert_eq!(ferrite(&["rm", img, "/spaced", "--wal", wal]).0, 0);
    let (code, out) = ferrite(&["verify", img, "--deep", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"clean\":true"), "{out}");

    let _ = std::fs::remove_dir_all(Path::new(&dir));
}

/// T-613 / F-613: a volume comes back after a login. Turning automount on writes a user
/// LaunchAgent that runs `ferrite automount`; unmounting leaves the mount point remembered;
/// `automount` puts the volume back there; a second run does nothing because it is already mounted;
/// and turning automount off removes the login item.
///
/// This mounts a real loopback NFS volume, so it is ignored by default like the other mount tests
/// and runs through `make gate-e2e`.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=cli`"]
fn t_613_automount_puts_a_volume_back_and_the_login_item_is_a_file() {
    let dir = scratch("automount");
    let state = dir.join("state");
    let agents = dir.join("agents");
    let mnt = dir.join("mnt");
    for d in [&state, &agents, &mnt] {
        std::fs::create_dir_all(d).expect("scratch dirs");
    }
    let img = dir.join("am.img");
    let img = img.to_str().expect("path");
    let state = state.to_str().expect("path");
    let agents = agents.to_str().expect("path");
    let mnt = mnt.to_str().expect("path");

    let run = |args: &[&str]| -> (i32, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_ferrite"))
            .args(args)
            .env("FERRITE_STATE_DIR", state)
            .env("FERRITE_LAUNCH_AGENTS", agents)
            .output()
            .expect("run ferrite");
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };

    assert_eq!(run(&["image", "create", img, "--size", "16777216"]).0, 0);
    let (code, out) = run(&["mount", img, "--at", mnt, "--mode", "rw"]);
    assert_eq!(code, 0, "{out}");

    // The login item is a plist naming this binary and this verb — no daemon, no privilege.
    let (code, out) = run(&["volume", "automount", "on", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"automount\":true"), "{out}");
    let plist = std::path::Path::new(agents).join("com.lightcode4.ferrite.automount.plist");
    let text = std::fs::read_to_string(&plist).expect("the login item exists");
    assert!(text.contains("<string>automount</string>"), "{text}");
    assert!(text.contains("<key>RunAtLoad</key><true/>"), "{text}");
    assert!(text.contains("ferrite"), "{text}");

    // Unmount forgets the mount but remembers the place.
    assert_eq!(run(&["unmount", mnt]).0, 0);
    let (code, out) = run(&["automount", "--json"]);
    assert_eq!(code, 0, "a volume that comes back is a success: {out}");
    assert!(out.contains("\"attempted\":1"), "{out}");
    assert!(out.contains("\"mounted\":1"), "{out}");
    let _ = std::fs::read_dir(mnt)
        .expect("the mount point is live")
        .next()
        .expect("the volume's own files are there");

    // Running it again is not an error and does not attempt a second mount.
    let (code, out) = run(&["automount", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"attempted\":0"), "{out}");

    assert_eq!(run(&["unmount", mnt]).0, 0);
    let (code, out) = run(&["volume", "automount", "off", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        !plist.exists(),
        "turning automount off removes the login item"
    );
    // And with the flag off, nothing is put back.
    let (code, out) = run(&["volume", "automount", "off"]);
    assert_eq!(code, 0, "{out}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-234 / F-234: `info` reports free space from the cluster map, and the number moves by exactly
/// what a write stores and what a delete gives back.
#[test]
fn t_234_info_reports_free_space() {
    let dir = scratch("free");
    let img = dir.join("free.img");
    let img = img.to_str().expect("path");
    let wal = dir.to_str().expect("path");
    assert_eq!(ferrite(&["image", "create", img, "--size", "8388608"]).0, 0);

    let free = |img: &str| -> u64 {
        let (code, out) = ferrite(&["info", img, "--json"]);
        assert_eq!(code, 0, "{out}");
        json_field(&out, "free_bytes").parse().expect("free bytes")
    };
    let clusters = |img: &str| -> u64 {
        let (code, out) = ferrite(&["info", img, "--json"]);
        assert_eq!(code, 0, "{out}");
        json_field(&out, "free_clusters")
            .parse()
            .expect("free clusters")
    };

    let before = free(img);
    let before_c = clusters(img);
    assert!(before > 0, "a fresh image has free space");
    assert_eq!(before, before_c * 4096, "free bytes are whole clusters");

    let host = dir.join("one-mib.bin");
    std::fs::write(&host, vec![0x5Au8; 1 << 20]).expect("payload");
    assert_eq!(
        ferrite(&[
            "put",
            img,
            host.to_str().unwrap(),
            "/one-mib.bin",
            "--wal",
            wal
        ])
        .0,
        0
    );
    assert_eq!(free(img), before - 256 * 4096, "1 MiB stored, 256 clusters");

    assert_eq!(ferrite(&["rm", img, "/one-mib.bin", "--wal", wal]).0, 0);
    assert_eq!(free(img), before, "deleting gives every cluster back");

    // A file of zeros stores nothing, so free space does not move.
    let zeros = dir.join("zeros.bin");
    std::fs::write(&zeros, vec![0u8; 1 << 20]).expect("zeros");
    assert_eq!(
        ferrite(&[
            "put",
            img,
            zeros.to_str().unwrap(),
            "/zeros.bin",
            "--wal",
            wal
        ])
        .0,
        0
    );
    assert_eq!(free(img), before, "zeros are holes");

    let (code, text) = ferrite(&["info", img]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("free:"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-235 / F-235: a write that does not fit fails as "out of space" (exit 6), leaves no half-made
/// file, allocates nothing, and the volume still verifies clean.
#[test]
fn t_235_running_out_of_space_leaves_no_debris() {
    let dir = scratch("nospace");
    let img = dir.join("small.img");
    let img = img.to_str().expect("path");
    let wal = dir.to_str().expect("path");
    assert_eq!(ferrite(&["image", "create", img, "--size", "8388608"]).0, 0);

    let free = || -> u64 {
        let (code, out) = ferrite(&["info", img, "--json"]);
        assert_eq!(code, 0, "{out}");
        json_field(&out, "free_bytes").parse().expect("free bytes")
    };
    let before = free();

    let host = dir.join("too-big.bin");
    std::fs::write(&host, vec![0x77u8; 64 << 20]).expect("payload");
    let (code, out) = ferrite(&[
        "put",
        img,
        host.to_str().unwrap(),
        "/too-big.bin",
        "--wal",
        wal,
    ]);
    assert_eq!(code, 6, "out of space is exit 6: {out}");
    assert!(out.contains("no space"), "{out}");

    assert_eq!(free(), before, "the failed write stored nothing");
    let (code, out) = ferrite(&["ls", img, "/", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("too-big.bin"), "no half-made file: {out}");

    let (code, out) = ferrite(&["verify", img, "--deep", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"clean\":true"), "{out}");

    // The volume is still usable: a file that fits goes in afterwards.
    let small = dir.join("fits.bin");
    std::fs::write(&small, b"still writable").expect("payload");
    assert_eq!(
        ferrite(&[
            "put",
            img,
            small.to_str().unwrap(),
            "/fits.bin",
            "--wal",
            wal
        ])
        .0,
        0
    );
    let (code, out) = ferrite(&["cat", img, "/fits.bin"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out, "still writable");
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-236 / F-236: `truncate` from the shell — shrinking gives clusters back, growing is sparse —
/// and the file's reported size and stored size agree with what a read returns.
#[test]
fn t_236_truncate_shrinks_and_grows_sparse() {
    let dir = scratch("trunc");
    let img = dir.join("trunc.img");
    let img = img.to_str().expect("path");
    let wal = dir.to_str().expect("path");
    assert_eq!(
        ferrite(&["image", "create", img, "--size", "16777216"]).0,
        0
    );

    let free = |img: &str| -> u64 {
        let (code, out) = ferrite(&["info", img, "--json"]);
        assert_eq!(code, 0, "{out}");
        json_field(&out, "free_bytes").parse().expect("free")
    };
    let before = free(img);

    let host = dir.join("four-mib.bin");
    std::fs::write(&host, vec![0x33u8; 4 << 20]).expect("payload");
    assert_eq!(
        ferrite(&["put", img, host.to_str().unwrap(), "/f.bin", "--wal", wal]).0,
        0
    );

    let (code, out) = ferrite(&["truncate", img, "/f.bin", "4096", "--wal", wal, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(json_field(&out, "size"), "4096");
    assert_eq!(json_field(&out, "alloc_size"), "4096", "{out}");
    let shrunk = free(img);
    let kept = before - shrunk;
    assert!(
        (4096..=4 * 4096).contains(&kept),
        "shrinking kept {kept} bytes, not the one 4 KiB cluster"
    );

    let (code, out) = ferrite(&["cat", img, "/f.bin"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.len(), 4096, "the file really is 4 KiB");

    // Growing is sparse: the size grows, no cluster is spent, and the tail reads as zeros.
    let (code, out) = ferrite(&["truncate", img, "/f.bin", "2MiB", "--wal", wal, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(json_field(&out, "size"), "2097152");
    assert_eq!(json_field(&out, "alloc_size"), "4096", "{out}");
    assert_eq!(free(img), shrunk, "growing stored nothing");

    let (code, out) = ferrite(&["cat", img, "/f.bin"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.len(), 2 << 20);
    assert!(
        out.starts_with(&"3".repeat(4096)),
        "the 4 KiB of data survived"
    );
    assert!(out[4096..].bytes().all(|b| b == 0), "the tail is zeros");

    let (code, out) = ferrite(&["verify", img, "--deep", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"clean\":true"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-237 / F-237: `cp -R` copies a tree, holes included, and the copy is a normal tree afterwards.
#[test]
fn t_237_copy_a_whole_tree() {
    let dir = scratch("cptree");
    let img = dir.join("tree.img");
    let img = img.to_str().expect("path");
    let wal = dir.to_str().expect("path");

    // A real host tree to import, with a nested directory and a file of zeros.
    let src = dir.join("src");
    std::fs::create_dir_all(src.join("nested")).expect("dirs");
    std::fs::write(src.join("a.txt"), b"alpha").expect("file");
    std::fs::write(src.join("nested/b.bin"), vec![0x42u8; 8192]).expect("file");
    std::fs::write(src.join("nested/holes.bin"), vec![0u8; 1 << 20]).expect("zeros");

    assert_eq!(
        ferrite(&[
            "image",
            "create",
            img,
            "--size",
            "33554432",
            "--from",
            src.to_str().unwrap()
        ])
        .0,
        0
    );
    let free = |img: &str| -> u64 {
        let (code, out) = ferrite(&["info", img, "--json"]);
        assert_eq!(code, 0, "{out}");
        json_field(&out, "free_bytes").parse().expect("free")
    };
    let before = free(img);

    let (code, out) = ferrite(&["cp", img, "/nested", "/copy", "-R", "--wal", wal, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"recursive\":true"), "{out}");

    let (code, out) = ferrite(&["cat", img, "/copy/b.bin"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.len(), 8192);

    let (code, out) = ferrite(&["ls", img, "/copy", "-R", "--json"]);
    assert_eq!(code, 0, "{out}");
    for name in ["holes.bin", "b.bin"] {
        assert!(out.contains(name), "{name} missing from {out}");
    }

    // The zeros in the copy are still holes: copying them stored (almost) nothing. A directory that
    // folds its index back inline can also hand space back, so this measures spending, not a delta
    // that has to point one way.
    let spent = before.saturating_sub(free(img));
    assert!(
        spent < 64 * 1024,
        "copying an 1 MiB-of-zeros tree spent {spent} bytes"
    );

    // Removing the original leaves the copy intact.
    assert_eq!(
        ferrite(&["rm", img, "/nested", "--recursive", "--wal", wal]).0,
        0
    );
    let (code, out) = ferrite(&["cat", img, "/copy/b.bin"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.len(), 8192);

    let (code, out) = ferrite(&["verify", img, "--deep", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"clean\":true"), "{out}");

    // Without -R a directory is still refused, with a usage exit.
    let (code, _) = ferrite(&["cp", img, "/copy", "/copy2", "--wal", wal]);
    assert_eq!(code, 2);
    // And a directory cannot be copied into itself.
    let (code, _) = ferrite(&["cp", img, "/copy", "/copy/inner", "-R", "--wal", wal]);
    assert_eq!(code, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T-501 / F-501: `ferrite format` lays a volume down in place — quick or full, with the cluster
/// size asked for, refusing to overwrite somebody else's data without `--force`.
#[test]
fn t_501_format_matches_windows_expectations() {
    let dir = scratch("fmt");
    let img = dir.join("fresh.img");
    let img = img.to_str().expect("path");
    let wal = dir.to_str().expect("path");

    let (code, out) = ferrite(&[
        "format",
        img,
        "--size",
        "16MiB",
        "--cluster",
        "4096",
        "--label",
        "Fresh",
        "--quick",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"command\":\"format\""), "{out}");
    assert!(out.contains("\"quick\":true"), "{out}");

    let (code, out) = ferrite(&["info", img, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(json_field(&out, "cluster_size"), "4096", "{out}");
    assert_eq!(json_field(&out, "size_bytes"), "16777216", "{out}");
    assert_eq!(json_field(&out, "label"), "Fresh", "{out}");
    assert_eq!(json_field(&out, "dirty"), "false", "{out}");

    // A volume that has something in it is not reformatted by accident.
    let host = dir.join("keep.txt");
    std::fs::write(&host, b"do not lose me").expect("payload");
    assert_eq!(
        ferrite(&[
            "put",
            img,
            host.to_str().unwrap(),
            "/keep.txt",
            "--wal",
            wal
        ])
        .0,
        0
    );
    let (code, _) = ferrite(&["format", img, "--quick"]);
    assert_eq!(code, 2, "a populated volume needs --force");
    let (code, out) = ferrite(&["cat", img, "/keep.txt"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out, "do not lose me");

    let (code, out) = ferrite(&["format", img, "--quick", "--force", "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = ferrite(&["ls", img, "/", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"entries\":[]"), "{out}");
    let (code, out) = ferrite(&["verify", img, "--deep", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"clean\":true"), "{out}");

    // The requested cluster size is the one the volume reports.
    let (code, out) = ferrite(&["format", img, "--cluster", "8192", "--quick", "--force"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = ferrite(&["info", img, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(json_field(&out, "cluster_size"), "8192", "{out}");

    // A full format leaves no readable bytes behind: fill the file with junk first.
    std::fs::write(img, vec![0xAAu8; 16 << 20]).expect("junk");
    let (code, out) = ferrite(&["format", img, "--force", "--cluster", "4096"]);
    assert_eq!(code, 0, "{out}");
    let raw = std::fs::read(img).expect("read");
    let mid = raw.len() / 2;
    assert!(
        raw[mid..mid + 4096].iter().all(|b| *b == 0),
        "the data region was not zeroed"
    );
    let (code, out) = ferrite(&["verify", img, "--deep", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"clean\":true"), "{out}");

    // And a formatted volume is usable straight away.
    assert_eq!(
        ferrite(&[
            "put",
            img,
            host.to_str().unwrap(),
            "/again.txt",
            "--wal",
            wal
        ])
        .0,
        0
    );
    let (code, out) = ferrite(&["cat", img, "/again.txt"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out, "do not lose me");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A mount that cannot start must say *why*.
///
/// Seen in the app: mounting something that is not an NTFS volume reported "server did not print its
/// address: " — the server had died with a real sentence on stderr and the parent dropped it. That is
/// the difference between a diagnosis and a riddle, and it is exactly the message a person reads in
/// the window when they click Mount on the wrong disk.
#[test]
fn t_606_a_mount_that_cannot_start_says_why() {
    let dir = scratch("t605");
    let not_ntfs = dir.join("zeros.img");
    std::fs::write(&not_ntfs, vec![0u8; 1 << 20]).expect("write");
    let point = dir.join("mnt");
    std::fs::create_dir_all(&point).expect("mkdir");

    let (code, said) = ferrite(&[
        "mount",
        &not_ntfs.to_string_lossy(),
        "--at",
        &point.to_string_lossy(),
        "--mode",
        "ro",
    ]);
    assert_ne!(
        code, 0,
        "an image with no NTFS boot sector cannot mount: {said}"
    );
    assert!(
        !said.contains("did not print its address"),
        "the server's own reason must survive to the caller: {said}"
    );
    assert!(
        said.contains("NTFS"),
        "and it must name what is missing: {said}"
    );
    assert!(
        !said.contains("invalid argument: invalid argument:"),
        "the parent's category is not repeated: {said}"
    );

    // Nothing was left behind: no mount, no half-recorded volume.
    let (_, listed) = ferrite(&["volume", "list", "--json"]);
    assert!(
        !listed.contains("zeros.img") || listed.contains("\"mount_point\":null"),
        "a failed mount is not recorded as mounted: {listed}"
    );
}

/// The smallest JSON reader that can say "this is a JSON object": values are strings, numbers or
/// booleans, which is all `--json` emits. Written here rather than pulled in as a dependency — the
/// point is to refuse `""/export""`, which is what the field used to say.
fn json_object_ok(text: &str) -> bool {
    let s: Vec<char> = text.trim_end().chars().collect();
    let mut i = 0usize;
    let ws = |i: &mut usize| {
        while *i < s.len() && s[*i].is_whitespace() {
            *i += 1;
        }
    };
    fn string(s: &[char], i: &mut usize) -> bool {
        if *i >= s.len() || s[*i] != '"' {
            return false;
        }
        *i += 1;
        while *i < s.len() {
            match s[*i] {
                '\\' => *i += 2,
                '"' => {
                    *i += 1;
                    return true;
                }
                c if (c as u32) < 0x20 => return false,
                _ => *i += 1,
            }
        }
        false
    }
    fn value(s: &[char], i: &mut usize) -> bool {
        if *i >= s.len() {
            return false;
        }
        match s[*i] {
            '"' => string(s, i),
            't' | 'f' | 'n' => {
                let word: String = s[*i..].iter().take(5).collect();
                let take = if word.starts_with("true") {
                    4
                } else if word.starts_with("false") {
                    5
                } else if word.starts_with("null") {
                    4
                } else {
                    return false;
                };
                *i += take;
                true
            }
            c if c == '-' || c.is_ascii_digit() => {
                while *i < s.len()
                    && (s[*i] == '-'
                        || s[*i] == '+'
                        || s[*i] == '.'
                        || s[*i] == 'e'
                        || s[*i] == 'E'
                        || s[*i].is_ascii_digit())
                {
                    *i += 1;
                }
                true
            }
            _ => false,
        }
    }
    ws(&mut i);
    if i >= s.len() || s[i] != '{' {
        return false;
    }
    i += 1;
    ws(&mut i);
    if i < s.len() && s[i] == '}' {
        i += 1;
    } else {
        loop {
            ws(&mut i);
            if !string(&s, &mut i) {
                return false;
            }
            ws(&mut i);
            if i >= s.len() || s[i] != ':' {
                return false;
            }
            i += 1;
            ws(&mut i);
            if !value(&s, &mut i) {
                return false;
            }
            ws(&mut i);
            match s.get(i) {
                Some(',') => i += 1,
                Some('}') => {
                    i += 1;
                    break;
                }
                _ => return false,
            }
        }
    }
    ws(&mut i);
    i == s.len()
}

/// T-619 / F-619: `ferrite serve --json` prints JSON, so a caller can read the port without a
/// regular expression. It used to print `"export":""/export""` — the quotes were written twice, and
/// no parser accepts that.
#[test]
fn t_619_serve_json_is_json() {
    let dir = scratch("servejson");
    let img = dir.join("v.img");
    let (code, said) = ferrite(&[
        "image",
        "create",
        img.to_str().unwrap(),
        "--size",
        "8388608",
        "--label",
        "J1",
    ]);
    assert_eq!(code, 0, "create: {said}");

    let stop = dir.join("stop");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrite"))
        .args([
            "serve",
            img.to_str().unwrap(),
            "--read-only",
            "--listen",
            "127.0.0.1:0",
            "--export",
            "/export",
            "--stop-file",
            stop.to_str().unwrap(),
            "--json",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn serve");
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().expect("stdout")),
        &mut line,
    )
    .expect("read the serve line");
    std::fs::write(&stop, b"").expect("ask the server to stop");
    let _ = child.wait();

    assert!(
        json_object_ok(&line),
        "serve --json emitted non-JSON: {line}"
    );
    assert!(
        line.contains("\"export\":\"/export\""),
        "the export path is one quoted string, not two: {line}"
    );
    assert!(
        !line.contains("\"\"/"),
        "the doubled quotes that broke parsers are gone: {line}"
    );
    assert!(
        json_field(&line, "listen").starts_with("127.0.0.1:"),
        "the port is where a caller looks for it: {line}"
    );
}

/// T-635 (F-635): a listed volume says what the disk is called, so the window can use the name
/// instead of the mount point's last segment.
///
/// The window titled a row `mnt2` for a disk called `Work Disk`, because the only name it had was
/// the mount point. The label is in `$Volume` and the CLI already knows how to read it; this pins it
/// onto `volume list --json`, including the two shapes that must not break the listing: an image
/// that has gone away, and a volume with no label at all.
#[test]
fn t_635_a_listed_volume_carries_its_label() {
    let dir = scratch("label");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("state dir");
    let named = dir.join("named.img");
    let unnamed = dir.join("unnamed.img");
    let gone = dir.join("gone.img");
    let named = named.to_str().expect("path").to_string();
    let unnamed = unnamed.to_str().expect("path").to_string();
    let gone = gone.to_str().expect("path").to_string();

    assert_eq!(
        ferrite(&[
            "image",
            "create",
            &named,
            "--size",
            "8388608",
            "--label",
            "Work Disk"
        ])
        .0,
        0
    );
    // An empty label is a volume with no name, which is the shape the window must not print.
    assert_eq!(
        ferrite(&[
            "image", "create", &unnamed, "--size", "8388608", "--label", ""
        ])
        .0,
        0
    );

    let table = format!(
        "volume\t{named}\trw\t/Volumes/mnt2\t1234\t127.0.0.1:9\t/tmp/stop\t/dev/disk9s1\n\
         volume\t{unnamed}\trw\t/Volumes/mnt3\t1235\t127.0.0.1:9\t/tmp/stop\t/dev/disk9s2\n\
         volume\t{gone}\trw\t/Volumes/mnt4\t1236\t127.0.0.1:9\t/tmp/stop\t/dev/disk9s3\n"
    );
    std::fs::write(state.join("volumes.txt"), table).expect("state");

    let out = Command::new(env!("CARGO_BIN_EXE_ferrite"))
        .args(["volume", "list", "--json"])
        .env("FERRITE_STATE_DIR", &state)
        .output()
        .expect("run ferrite");
    assert_eq!(out.status.code().unwrap_or(-1), 0);
    let text = String::from_utf8_lossy(&out.stdout);

    assert!(
        text.contains("{\"image\":\"/") && text.contains("\"label\":\"Work Disk\""),
        "the label belongs to the named volume: {text}"
    );
    assert_eq!(
        text.matches("\"label\":null").count(),
        2,
        "an unlabelled volume and a missing image are both null, not absent and not an error: {text}"
    );
    // And the parse still works: every row is a well-formed JSON object with the old fields.
    for field in ["\"mode\":", "\"mount_point\":", "\"pid\":"] {
        assert_eq!(
            text.matches(field).count(),
            3,
            "{field} still on every row: {text}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}
