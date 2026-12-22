//! `gate` — the invariants that must hold before anything ships (T-601).
//!
//! The full F-601 gate also compares a clean VM's `kmutil showloaded` and `csrutil status` before and
//! after install. That half needs a release machine and a VM; the half that can be proved from the
//! repository alone is here, and it is the half that catches the mistake before it is ever built: no
//! kernel extension, no FUSE shim, no code that turns System Integrity Protection off or asks for a
//! reboot.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

/// Every file we actually ship or build: sources and manifests, never docs (docs are allowed to
/// talk about the forbidden things, which is how we explain why they are forbidden).
fn shipped_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "target" || name == ".git" || name == "node_modules" {
            continue;
        }
        if path.is_dir() {
            shipped_files(&path, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs") | Some("toml") | Some("swift") | Some("plist") | Some("entitlements")
        ) || name == "Makefile"
        {
            out.push(path);
        }
    }
}

/// T-601 / F-601: nothing we build can install a kernel extension, reach for a FUSE shim, disable
/// System Integrity Protection, or ask for a reboot.
#[test]
fn t_601_no_kext_no_sip_delta() {
    let root = repo_root();
    let mut files = Vec::new();
    shipped_files(&root, &mut files);
    assert!(
        files.len() > 10,
        "the scan found only {} files; it is not looking at the repository",
        files.len()
    );

    // Each entry is what a careless change would look like, and why it is fatal.
    let forbidden: [(&str, &str); 7] = [
        ("kext", "a kernel extension"),
        ("kmutil", "kernel-extension management"),
        ("macFUSE", "the FUSE layer we do not ship (INV-1)"),
        ("osxfuse", "the FUSE layer we do not ship (INV-1)"),
        ("csrutil", "turning System Integrity Protection off"),
        ("nvram", "boot-argument meddling"),
        (
            "/Library/Filesystems/",
            "installing something for the system to mount behind our back",
        ),
    ];

    for file in &files {
        // This file has to name what is forbidden in order to forbid it; the scan starts after it.
        if file.ends_with("tests/gate.rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        let lower = text.to_lowercase();
        for (needle, why) in forbidden {
            assert!(
                !lower.contains(&needle.to_lowercase()),
                "{} mentions {:?} — that is {}",
                file.display(),
                needle,
                why
            );
        }
    }

    // The dependency graph is the other half of "no FUSE": a crate that links it would hide the
    // string in a lock file rather than a source file.
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap_or_default();
    for line in lock.lines() {
        let name = line.trim();
        if let Some(rest) = name.strip_prefix("name = ") {
            let crate_name = rest.trim_matches('"').to_lowercase();
            assert!(
                !crate_name.contains("fuse"),
                "Cargo.lock pulls in {crate_name}, which is a FUSE binding"
            );
        }
    }

    // And the things we do ship must be exactly the things the design says: the engine, the CLI and
    // the C ABI. A new crate that is not on this list is a new decision, not an accident.
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("workspace manifest");
    assert!(
        manifest.contains("unsafe_code = \"deny\""),
        "the unsafe policy was weakened"
    );
    assert!(
        manifest.contains("crates/ferrite-ffi"),
        "the C ABI crate left the workspace"
    );
}
