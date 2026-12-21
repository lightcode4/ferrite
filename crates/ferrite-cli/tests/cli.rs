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
