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

/// T-604 / F-604: mounting a Ferrite volume asks for no privilege at all.
///
/// The design goal is that the loopback NFS path (ADR-0005) needs neither root nor an authorized
/// helper: `ferrite mount` runs as the user who typed it. That is a property of the code, so it can
/// be checked from the repository — no escalation API anywhere in what we ship, no setuid binary, and
/// the only privileged surface left is the helper's policy, which refuses by default (T-111).
#[test]
fn t_604_mount_needs_no_privilege() {
    let root = repo_root();
    let mut files = Vec::new();
    shipped_files(&root, &mut files);
    assert!(files.len() > 10, "the scan is looking at the repository");

    // Every one of these would be a way to ask the system for more power than the user gave us.
    let escalated: [(&str, &str); 5] = [
        ("SMJobBless", "installing a privileged helper at build time"),
        ("AuthorizationCreate", "the Authorization Services prompt"),
        ("setuid", "changing the user a process runs as"),
        ("sudo", "shelling out to sudo"),
        (
            "launchctl load",
            "loading a daemon instead of asking the user",
        ),
    ];
    // A test that asserts the *absence* of these names has to write them down. It says so with a
    // marker, and only files carrying the marker are exempt; everything else is still scanned.
    const MARKER: &str = "gate-exempt: names ";
    for file in &files {
        // This file names the patterns it forbids, so it is the one place they are allowed to appear.
        if file.ends_with("tests/gate.rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        if text.contains(MARKER) {
            continue;
        }
        for (needle, why) in escalated {
            assert!(
                !text.contains(needle),
                "{} contains {needle}: {why}",
                file.display()
            );
        }
    }

    // A setuid build of our own binary would be the same privilege grab wearing a different hat.
    let bin = root.join("target/debug/ferrite");
    if let Ok(meta) = std::fs::metadata(&bin) {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            meta.mode() & 0o4000,
            0,
            "target/debug/ferrite is setuid; mounting must not need it"
        );
        assert_ne!(meta.uid(), 0, "the test binary is owned by root");
    }

    // And the mount path itself: the CLI talks to `/sbin/mount` and `/sbin/umount` directly, as the
    // calling user.
    let mounts = std::fs::read_to_string(root.join("crates/ferrite-cli/src/mounts.rs"))
        .expect("the mount bookkeeping module");
    assert!(
        mounts.contains("\"/sbin/mount\"") && mounts.contains("\"/sbin/umount\""),
        "the mount path goes through the stock tools, not a daemon"
    );
}

/// T-602 / F-602: the release says what it is, and never claims what it cannot do here.
///
/// Without the Apple Developer Program there is no Developer ID, no notarization and no App Store
/// profile, so a build cannot be any of those things. What it *can* do is be honest about it, in a
/// file the test can read: two builds of the same tree cannot disagree with the documentation if the
/// documentation is checked like code.
#[test]
fn t_602_the_release_states_what_it_cannot_do() {
    let root = repo_root();
    let release = std::fs::read_to_string(root.join("RELEASE.md")).expect("RELEASE.md");

    // It has to name the three things a signature buys, and say plainly that this build lacks them.
    for (claim, why) in [
        (
            "com.apple.developer.fskit.fsmodule",
            "the restricted entitlement",
        ),
        ("Developer ID", "the certificate notarization needs"),
        ("notarization", "what a Developer ID buys"),
        ("App Store", "distribution that needs a profile"),
        ("ad-hoc", "the signature this build actually has"),
    ] {
        assert!(
            release.contains(claim),
            "RELEASE.md does not mention {claim} ({why})"
        );
    }

    // And nothing we ship may pretend otherwise: no notarization step, no stapler, anywhere in the
    // tree we build from.
    let mut files = Vec::new();
    shipped_files(&root, &mut files);
    for file in &files {
        if file.ends_with("tests/gate.rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        for tool in ["notarytool", "xcrun stapler"] {
            assert!(
                !text.contains(tool),
                "{} claims to notarize ({tool}) without a Developer ID",
                file.display()
            );
        }
        // `--timestamp` is fine only as `--timestamp=none`, which is how a build says it has no
        // Developer ID to timestamp with.
        assert!(
            !text.contains("--timestamp") || text.contains("--timestamp=none"),
            "{} asks for a trusted timestamp it cannot have",
            file.display()
        );
    }

    // What the plist promises and what the binary asks for must be the same number. They were not:
    // the app shipped claiming 15.4 while every copy of it carried `minos 27.0`, which is a build
    // that cannot launch on the systems it advertises.
    let makefile_text = std::fs::read_to_string(root.join("Makefile")).expect("Makefile");
    let target = makefile_text
        .lines()
        .find_map(|l| l.strip_prefix("MACOS_MIN ?= "))
        .map(str::trim)
        .expect("the Makefile states a deployment target");
    for plist in [
        "apps/Ferrite/Resources/Info.plist",
        "FerriteFSModule/Resources/Info.plist",
    ] {
        let text = std::fs::read_to_string(root.join(plist)).expect("Info.plist");
        let promised = text
            .split("<key>LSMinimumSystemVersion</key>")
            .nth(1)
            .and_then(|rest| rest.split("<string>").nth(1))
            .and_then(|rest| rest.split("</string>").next())
            .map(str::trim)
            .expect("LSMinimumSystemVersion");
        assert_eq!(
            promised, target,
            "{plist} promises {promised} but the build targets {target}"
        );
    }

    // The same number must reach the Rust half, or its objects are compiled for the SDK's version
    // and the linker warns that they are newer than the plists promise.
    assert!(
        makefile_text.contains("export MACOSX_DEPLOYMENT_TARGET = $(MACOS_MIN)"),
        "the Rust objects must promise the same macOS as the plists"
    );

    // The app we do build is signed ad-hoc, which is what the file says.
    let makefile = std::fs::read_to_string(root.join("Makefile")).expect("Makefile");
    assert!(
        makefile.contains("codesign --force --sign -"),
        "the app is expected to be signed ad-hoc"
    );
}
