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
