//! `dist` — uninstall removes everything of ours and nothing else (T-114).
//!
//! An uninstaller is judged by what it leaves behind and by what it takes that it should not. The
//! script is run against a synthetic root: some of our files, one journal directory with a pending
//! transaction, and two things that must survive — a user's own document and an unrelated
//! preference file. Then it runs again, because the second run is the one people actually perform.

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root")
        .to_path_buf()
}

fn script() -> PathBuf {
    repo_root().join("scripts/uninstall.sh")
}

fn run(root: &Path, extra: &[&str]) -> (i32, String) {
    let out = Command::new("/bin/sh")
        .arg(script())
        .arg("--root")
        .arg(root)
        .args(extra)
        .output()
        .expect("run uninstall.sh");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn touch(path: &Path) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir -p");
    std::fs::write(path, b"x").expect("write");
}

fn fixture(root: &Path) {
    // Ours.
    touch(&root.join("Applications/Ferrite.app/Contents/Info.plist"));
    std::fs::create_dir_all(root.join("Library/Application Support/Ferrite/wal/disk4s1"))
        .expect("wal dir");
    std::fs::write(
        root.join("Library/Application Support/Ferrite/wal/disk4s1/0001.wal"),
        b"pending",
    )
    .expect("wal file");
    touch(&root.join("Library/Caches/com.lightcode4.ferrite/blob"));
    touch(&root.join("Library/Preferences/com.lightcode4.ferrite.plist"));
    touch(&root.join("Library/LaunchAgents/com.lightcode4.ferrite.helper.plist"));

    // Not ours, and must survive.
    touch(&root.join("Documents/thesis.tex"));
    touch(&root.join("Library/Preferences/com.apple.finder.plist"));
}

#[test]
fn t_114_uninstall_leaves_nothing_of_ours() {
    let tmp = std::env::temp_dir().join(format!("ferrite-uninstall-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    fixture(&tmp);

    // A dry run must report, and change nothing.
    let (code, out) = run(&tmp, &["--json", "--dry-run"]);
    assert_eq!(code, 0, "dry run exits 0: {out}");
    assert!(out.contains("\"dry_run\":true"), "dry run says so: {out}");
    assert!(
        out.contains("would_remove"),
        "dry run lists the paths: {out}"
    );
    assert!(
        tmp.join("Applications/Ferrite.app/Contents/Info.plist")
            .exists(),
        "a dry run removes nothing"
    );

    let (code, out) = run(&tmp, &["--json"]);
    assert_eq!(code, 0, "uninstall exits 0: {out}");
    assert!(
        out.contains("\"removed\":5"),
        "all five of our paths are removed: {out}"
    );

    for ours in [
        "Applications/Ferrite.app",
        "Library/Application Support/Ferrite",
        "Library/Caches/com.lightcode4.ferrite",
        "Library/Preferences/com.lightcode4.ferrite.plist",
        "Library/LaunchAgents/com.lightcode4.ferrite.helper.plist",
    ] {
        assert!(!tmp.join(ours).exists(), "{ours} is gone");
    }

    for other in [
        "Documents/thesis.tex",
        "Library/Preferences/com.apple.finder.plist",
    ] {
        assert!(tmp.join(other).exists(), "{other} is untouched");
    }

    // The journal directory held a pending transaction; uninstalling must not resurrect or keep it.
    assert!(
        !tmp.join("Library/Application Support/Ferrite/wal/disk4s1/0001.wal")
            .exists(),
        "a pending journal does not survive the uninstall"
    );

    // Second run: nothing left, exit 0, nothing claimed.
    let (code, out) = run(&tmp, &["--json"]);
    assert_eq!(code, 0, "a second uninstall exits 0: {out}");
    assert!(
        out.contains("\"removed\":0"),
        "a second uninstall removes nothing: {out}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn t_114b_uninstall_refuses_to_guess() {
    // A missing root is not an error — there is simply nothing of ours to remove — but an unknown
    // argument is, because a typo must not turn into "remove nothing and report success".
    let tmp = std::env::temp_dir().join(format!("ferrite-uninstall-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("tmp");

    let (code, out) = run(&tmp, &["--json"]);
    assert_eq!(code, 0, "an empty root is a no-op: {out}");
    assert!(out.contains("\"removed\":0"));

    let bad = Command::new("/bin/sh")
        .arg(script())
        .arg("--root")
        .arg(&tmp)
        .arg("--force-everything")
        .output()
        .expect("run");
    assert_eq!(
        bad.status.code(),
        Some(2),
        "an unknown flag is a usage error"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
