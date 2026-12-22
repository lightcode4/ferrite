//! `appex` — the FSKit module is a well-formed app extension (T-109).
//!
//! `make appex` compiles the Swift sources, links the Rust engine, lays out the bundle and signs it.
//! That takes a toolchain and a target directory, so it is not what this test does. What this test
//! reads is the contract the bundle has to satisfy, all of which is checkable in the repository:
//!
//! * `Info.plist` declares the FSKit extension point, a principal class that exists in the sources,
//!   a `mount -t` name, and that it accepts block resources;
//! * the entitlement file asks for `com.apple.developer.fskit.fsmodule` and nothing else;
//! * the Swift sources implement the two halves FSKit actually calls — probing a resource and
//!   loading a volume — against FSKit's own types, not a lookalike;
//! * the Makefile target builds a *bundle* (not an executable), checks the plists, signs it and
//!   then verifies the signature, so a target that stopped doing any of that fails here.
//!
//! The loading half — a signed module actually being selected by `mount` — needs the restricted
//! entitlement, which only a paid team's provisioning profile can sign; it is tracked in
//! `PROGRESS.md` and is what `e2e_mount` will assert once a signed build exists.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// Crude but sufficient: the plist is ours, flat, and linted by `plutil` in the build.
fn plist_value<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let after = plist.split(&format!("<key>{key}</key>")).nth(1)?;
    let start = after.find('<')?;
    let open = &after[start..];
    if open.starts_with("<true/>") {
        return Some("true");
    }
    if open.starts_with("<false/>") {
        return Some("false");
    }
    let text = open.strip_prefix("<string>")?;
    text.split("</string>").next()
}

#[test]
fn t_109_fskit_module_bundle_declares_and_implements_the_extension() {
    let info = read("FerriteFSModule/Resources/Info.plist");
    let entitlements = read("FerriteFSModule/FerriteFSModule.entitlements");
    let sources = ["FerriteExtension", "FerriteFileSystem", "FerriteFSVolume"]
        .map(|name| read(&format!("FerriteFSModule/Sources/{name}.swift")))
        .join("\n");
    let makefile = read("Makefile");

    // 1. The bundle says what it is: an FSKit FSModule, reachable as `mount -t ferrite`, offered
    //    block devices (NTFS only ever lives on one).
    assert_eq!(
        plist_value(&info, "NSExtensionPointIdentifier"),
        Some("com.apple.fskit.fsmodule"),
        "the extension point is what makes macOS load this as a filesystem module"
    );
    assert_eq!(
        plist_value(&info, "CFBundlePackageType"),
        Some("XPC!"),
        "an app extension is a bundle, not an application"
    );
    assert_eq!(
        plist_value(&info, "FSSupportsBlockResources"),
        Some("true"),
        "without this FSKit never hands us a disk"
    );
    let short_name = plist_value(&info, "FSShortName").expect("FSShortName");
    assert!(
        short_name.chars().all(|c| c.is_ascii_lowercase()),
        "FSShortName is the `mount -t` token; {short_name:?} is not lowercase ASCII"
    );

    // 2. The principal class named in the plist is a real class in a source file, with the module
    //    prefix the plist promises (`FerriteFSModule.<Class>`), and it adopts the FSKit protocol.
    let principal = plist_value(&info, "NSExtensionPrincipalClass").expect("principal class");
    let (module, class) = principal.split_once('.').expect("Module.Class");
    assert_eq!(
        module, "FerriteFSModule",
        "the Swift module name is fixed by the build flags"
    );
    assert!(
        sources.contains(&format!("class {class}:")),
        "Info.plist names principal class {class}, which no source declares"
    );
    assert!(
        sources.contains("UnaryFileSystemExtension"),
        "the extension must adopt FSKit's UnaryFileSystemExtension"
    );

    // 3. The one entitlement FSKit demands, and no quiet extras that would widen what we ask for.
    assert_eq!(
        plist_value(&entitlements, "com.apple.developer.fskit.fsmodule"),
        Some("true"),
        "FSKit refuses to load a module without this entitlement"
    );
    assert_eq!(
        entitlements.matches("<key>").count(),
        1,
        "the module asks for exactly one entitlement; extra capability is not ours to request"
    );

    // 4. The two calls FSKit makes are implemented against FSKit's own types. Probing decides
    //    whether a resource is ours at all; loading decides whether we can serve it.
    for required in [
        "func probeResource(",
        "func loadResource(",
        "func unloadResource(",
        "FSProbeResult",
        "FSVolume.Operations",
        "FSDirectoryEntryPacker",
    ] {
        assert!(
            sources.contains(required),
            "the module never mentions {required:?}, so FSKit cannot use it"
        );
    }
    // Read-only is a decision, not an omission: a mutation that we cannot honour is refused with a
    // stable errno instead of half-succeeding.
    assert!(
        sources.contains("EOPNOTSUPP"),
        "the read-only surface must refuse mutations explicitly"
    );

    // 5. The build produces a bundle and proves it: link as a bundle, lint both plists, sign, then
    //    verify the signature. Dropping any step here is dropping the guarantee with it.
    let target = makefile
        .split("\nappex:")
        .nth(1)
        .and_then(|rest| rest.split("\nclean:").next())
        .expect("Makefile has an `appex` target");
    for required in [
        "-Xlinker -bundle",
        "plutil -lint",
        "codesign --force --sign",
        "codesign --verify",
        "-import-objc-header crates/ferrite-ffi/include/ferrite_ffi.h",
        "FerriteFSModule/Sources/*.swift",
    ] {
        assert!(
            target.contains(required),
            "`make appex` no longer contains {required:?}, so the bundle is no longer proven"
        );
    }
}
