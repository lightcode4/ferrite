//! T-116 / F-116 and T-118 / F-627: the distributable is an archive that tells the truth and can be checked.
//!
//! `scripts/dist.sh` is the only way a build leaves this repository. There is no Developer ID, so
//! the archive cannot be notarized, cannot carry the FSKit entitlement and cannot go in the App
//! Store — and it must not claim any of that. What it *can* do is be verifiable: every file covered
//! by a checksum, an installer that refuses a tampered tree and never asks for a password, and a
//! README that names the limits before the user hits them.
//!
//! Marked `#[ignore]` because it runs a release build. Run it alone:
//!   cargo test -p ferrite-cli --test dist -- --ignored --test-threads=1

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

fn run(dir: &Path, program: &str, args: &[&str]) -> (bool, String) {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("{program} {args:?}: {e}"));
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ferrite-dist-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

#[test]
#[ignore = "builds the release CLI, the app and the extension"]
fn t_116_dist_is_an_honest_archive() {
    let root = repo_root();
    let out = scratch("out");

    let (ok, said) = run(
        &root,
        "./scripts/dist.sh",
        &["--out", out.to_str().expect("utf-8")],
    );
    assert!(ok, "dist failed: {said}");

    // One archive, one checksum beside it, nothing half-written.
    let mut zips: Vec<PathBuf> = std::fs::read_dir(&out)
        .expect("dist output")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "zip"))
        .collect();
    assert_eq!(zips.len(), 1, "exactly one archive: {zips:?}");
    let zip = zips.pop().expect("the archive");
    let name = zip.file_stem().expect("stem").to_string_lossy().to_string();
    assert!(
        name.starts_with("Ferrite-") && name.contains("macos-universal"),
        "the archive is named for what it is: {name}"
    );
    let side = out.join(format!("{name}.zip.sha256"));
    let side_text = std::fs::read_to_string(&side).expect("the archive checksum");
    assert!(
        side_text.contains(&name)
            && side_text
                .split_whitespace()
                .next()
                .is_some_and(|h| h.len() == 64),
        "the checksum file names the archive and carries a sha256: {side_text}"
    );

    // Unpack it the way a user would, then check every file we asked them to trust.
    let unpacked = scratch("unpacked");
    let (ok, said) = run(
        &unpacked,
        "ditto",
        &["-x", "-k", zip.to_str().expect("utf-8"), "."],
    );
    assert!(ok, "ditto -x failed: {said}");
    let stage = unpacked.join(&name);
    for entry in [
        "ferrite",
        "Ferrite.app",
        "Ferrite.appex",
        "install.sh",
        "README.txt",
        "RELEASE.md",
        "SHA256SUMS",
    ] {
        assert!(
            stage.join(entry).exists(),
            "{entry} is missing from the archive"
        );
    }
    let (ok, said) = run(&stage, "shasum", &["-a", "256", "-c", "SHA256SUMS"]);
    assert!(ok, "checksums do not verify after unpacking: {said}");
    assert!(!said.contains("FAILED"), "a checksum failed: {said}");

    // No AppleDouble litter: `ditto` writes `._name` beside every file unless told not to, and an
    // archive full of them looks, to the person unpacking it, like something went wrong.
    let (_, listing) = run(&stage, "find", &[".", "-name", "._*"]);
    assert!(
        listing.trim().is_empty(),
        "the archive carries AppleDouble files: {listing}"
    );

    // Both architectures, in the same file (F-626): an arm64-only archive does not start on the
    // Intel Macs that have the most NTFS drives attached.
    let (_, said) = run(&stage, "lipo", &["-info", "ferrite"]);
    assert!(
        said.contains("x86_64") && said.contains("arm64"),
        "the shipped binary is not universal: {said}"
    );
    let (_, said) = run(
        &stage,
        "lipo",
        &["-info", "Ferrite.app/Contents/MacOS/Ferrite"],
    );
    assert!(
        said.contains("x86_64") && said.contains("arm64"),
        "the shipped app is not universal: {said}"
    );

    // The CLI works without a toolchain beside it.
    let (ok, said) = run(&stage, "./ferrite", &["info", "/nonexistent.img", "--json"]);
    assert!(
        !said.is_empty(),
        "the release binary produced no output at all"
    );
    let _ = ok; // a missing file is an error, and it is the *engine's* error, not a dyld failure
    assert!(
        !said.contains("dyld") && !said.contains("Library not loaded"),
        "the release binary needs a library from the build tree: {said}"
    );

    // Both bundles keep a signature that verifies, and it is ad-hoc — which is all we can have.
    for bundle in ["Ferrite.app", "Ferrite.appex"] {
        let (ok, _) = run(&stage, "codesign", &["--verify", "--strict", bundle]);
        assert!(ok, "{bundle} does not verify");
        let (ok, said) = run(&stage, "codesign", &["-dv", bundle]);
        assert!(ok, "codesign -dv {bundle}: {said}");
        assert!(
            said.contains("adhoc"),
            "{bundle} is not ad-hoc signed; nothing else is possible here: {said}"
        );
    }

    // The installer offers a dry run that touches nothing, and never reaches for privilege.
    let home = scratch("home");
    let (ok, said) = run(
        &stage,
        "./install.sh",
        &[
            "--dry-run",
            "--apps",
            home.join("Applications").to_str().expect("utf-8"),
            "--bin",
            home.join("bin").to_str().expect("utf-8"),
        ],
    );
    assert!(ok, "install --dry-run failed: {said}");
    assert!(
        said.contains("would run"),
        "the dry run says nothing: {said}"
    );
    let mut left: Vec<PathBuf> = std::fs::read_dir(&home)
        .expect("home")
        .flatten()
        .map(|e| e.path())
        .collect();
    assert!(left.is_empty(), "the dry run created {left:?}");
    left.clear();
    // gate-exempt: names the escalation commands to assert they are absent from the archive.
    for script in ["install.sh", "ferrite"] {
        let body = std::fs::read_to_string(stage.join(script)).unwrap_or_default();
        for forbidden in ["sudo", "SMJobBless", "launchctl"] {
            assert!(
                !body.contains(forbidden),
                "{script} asks for privilege ({forbidden})"
            );
        }
    }

    // And the words match the archive: limits named up front, no claim of notarization.
    let readme = std::fs::read_to_string(stage.join("README.txt")).expect("README");
    for claim in [
        "ad-hoc",
        "not notarized",
        "will not load",
        "without a kernel extension",
    ] {
        assert!(readme.contains(claim), "README does not say {claim:?}");
    }

    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&unpacked);
    let _ = std::fs::remove_dir_all(&home);
}

/// T-614 / F-614: the disk image is the same build, in the shape a Mac user expects — it mounts,
/// it carries the app, the CLI and a drag target, its checksums match its contents, and nothing in
/// it claims to be signed by anyone.
#[test]
#[ignore = "builds the release CLI, the app and the extension, then a disk image"]
fn t_614_the_disk_image_is_the_same_build() {
    let root = repo_root();
    let out = scratch("dmg");
    let (ok, said) = run(
        &root,
        "./scripts/dmg.sh",
        &["--out", out.to_str().expect("utf-8")],
    );
    assert!(ok, "dmg failed: {said}");

    let mut images: Vec<PathBuf> = std::fs::read_dir(&out)
        .expect("dmg output")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "dmg"))
        .collect();
    assert_eq!(images.len(), 1, "exactly one image: {images:?}");
    let dmg = images.pop().expect("the image");
    let name = dmg.file_stem().expect("stem").to_string_lossy().to_string();
    assert!(
        name.starts_with("Ferrite-") && name.contains("macos-universal"),
        "the image is named for what it is: {name}"
    );

    // The sidecar checksum is over the image we are about to mount.
    let side = std::fs::read_to_string(out.join(format!("{name}.dmg.sha256")))
        .expect("the image checksum");
    assert!(
        side.contains(&name)
            && side
                .split_whitespace()
                .next()
                .is_some_and(|h| h.len() == 64),
        "the checksum names the image and carries a sha256: {side}"
    );
    let (ok, said) = run(
        &out,
        "shasum",
        &["-a", "256", "-c", &format!("{name}.dmg.sha256")],
    );
    assert!(ok, "the image checksum does not verify: {said}");

    // `hdiutil verify` is Apple's own check of the image's structure, not ours.
    let (ok, said) = run(&out, "hdiutil", &["verify", dmg.to_str().expect("utf-8")]);
    assert!(ok, "hdiutil verify failed: {said}");

    // Mount it the way Finder does, look, and leave nothing attached.
    let mount = scratch("dmg-mnt");
    let (ok, said) = run(
        &root,
        "hdiutil",
        &[
            "attach",
            "-nobrowse",
            "-readonly",
            "-mountpoint",
            mount.to_str().expect("utf-8"),
            dmg.to_str().expect("utf-8"),
        ],
    );
    assert!(ok, "the image does not mount: {said}");
    let check = || -> Result<(), String> {
        for entry in ["Ferrite.app", "Ferrite.appex", "ferrite", "README.txt"] {
            if !mount.join(entry).exists() {
                return Err(format!("{entry} is missing from the image"));
            }
        }
        let target = std::fs::read_link(mount.join("Applications"))
            .map_err(|e| format!("no drag target: {e}"))?;
        if target != Path::new("/Applications") {
            return Err(format!("the drag target points at {}", target.display()));
        }
        Ok(())
    };
    let verdict = check();
    let _ = run(
        &root,
        "hdiutil",
        &["detach", mount.to_str().expect("utf-8"), "-force"],
    );
    verdict.expect("the image is what it claims");

    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&mount);
}

/// T-615 / F-615: the Homebrew formula is real Ruby, names this repository, and its `test do` block
/// calls verbs that exist. A formula whose smoke test names a command we do not have fails for
/// everyone who installs it, after the build.
#[test]
fn t_615_the_formula_names_verbs_that_exist() {
    let root = repo_root();
    let formula = root.join("Formula/ferrite.rb");
    let text = std::fs::read_to_string(&formula).expect("the formula is in the tree");

    let (ok, said) = run(&root, "ruby", &["-c", formula.to_str().expect("utf-8")]);
    assert!(ok, "the formula is not valid Ruby: {said}");

    assert!(
        text.contains("class Ferrite < Formula"),
        "the formula defines Ferrite"
    );
    assert!(
        text.contains("github.com/lightcode4/ferrite"),
        "the formula points at this repository"
    );
    // Either a stable URL with a checksum the generator computed, or `head` and no invented hash.
    let has_head = text.contains("head \"https://github.com/lightcode4/ferrite.git\"");
    let has_stable = text.contains("sha256 \"") && !text.contains("sha256 \"0000");
    assert!(
        has_head || has_stable,
        "the formula must be installable: a head URL, or a stable URL with a real checksum"
    );
    assert!(
        !text.contains("sha256 \"000"),
        "a placeholder checksum would break for every user who tries it"
    );

    // Every command in the test block, and the crate path, exist in this tree.
    for verb in ["image", "create", "info", "verify"] {
        assert!(
            text.contains(&format!("\"{verb}\"")) || text.contains(&format!("ferrite {verb}")),
            "the formula does not exercise `{verb}`"
        );
    }
    assert!(
        root.join("crates/ferrite-cli/Cargo.toml").exists(),
        "the formula installs from a crate path that is not here"
    );

    // And the generator exists and is executable, because that is what a release runs.
    let generator = root.join("scripts/brew-formula.sh");
    assert!(generator.exists(), "scripts/brew-formula.sh is missing");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&generator)
        .expect("metadata")
        .permissions()
        .mode();
    assert!(mode & 0o111 != 0, "the generator is not executable");
}

/// F-627: the dormant extension is in the archive, and it is built for both architectures.
///
/// It cannot load — an ad-hoc identity cannot carry `com.apple.developer.fskit.fsmodule` — but a thin
/// slice here is a second lie of the same kind the archive already refuses: a build step that quietly
/// followed the host. The link failure that started this was an Intel runner trying to put an
/// `x86_64` static library inside an `arm64` bundle, so the bundle is built twice and joined, and
/// this test reads the joined file rather than trusting `Makefile` to have done it.
#[test]
#[ignore = "builds the release CLI, the app and the extension"]
fn t_627_the_extension_in_the_archive_is_universal() {
    let root = repo_root();
    let out = scratch("appex-out");
    let (ok, said) = run(
        &root,
        "./scripts/dist.sh",
        &["--out", out.to_str().expect("utf-8")],
    );
    assert!(ok, "dist failed: {said}");

    let zip = std::fs::read_dir(&out)
        .expect("dist output")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "zip"))
        .expect("the archive");
    let name = zip.file_stem().expect("stem").to_string_lossy().to_string();

    let unpacked = scratch("appex-unpacked");
    let (ok, said) = run(
        &unpacked,
        "ditto",
        &["-x", "-k", zip.to_str().expect("utf-8"), "."],
    );
    assert!(ok, "ditto -x failed: {said}");
    let stage = unpacked.join(&name);
    let binary = "Ferrite.appex/Contents/MacOS/FerriteFSModule";

    let (ok, said) = run(&stage, "lipo", &["-info", binary]);
    assert!(ok, "lipo cannot read {binary}: {said}");
    assert!(
        said.contains("x86_64") && said.contains("arm64"),
        "the shipped extension is one architecture: {said}"
    );

    // It still links against FSKit and still carries the class the system looks for, on both slices.
    let (ok, said) = run(&stage, "otool", &["-L", binary]);
    assert!(ok, "otool failed: {said}");
    assert!(
        said.contains("FSKit.framework"),
        "the extension no longer links FSKit: {said}"
    );
    let (ok, said) = run(&stage, "nm", &[binary]);
    assert!(ok, "nm failed: {said}");
    assert!(
        said.contains("_TtC15FerriteFSModule16FerriteExtension"),
        "the extension class is gone: {said}"
    );

    // An ad-hoc signature: it verifies, and it does not pretend to carry the entitlement it cannot.
    let (ok, said) = run(
        &stage,
        "codesign",
        &["--verify", "--strict", "Ferrite.appex"],
    );
    assert!(ok, "the extension's signature does not verify: {said}");
    let (_, said) = run(
        &stage,
        "codesign",
        &["-d", "--entitlements", ":-", "Ferrite.appex"],
    );
    assert!(
        !said.contains("com.apple.developer.fskit.fsmodule"),
        "an ad-hoc signature cannot carry the FSKit entitlement, so it must not claim it: {said}"
    );
}
