//! `header` — the C header and the library describe the same ABI (T-243).
//!
//! Swift, and the FSKit extension on top of it, sees only `include/ferrite_ffi.h`. A function that
//! exists in the library but not in the header is invisible to every client; a declaration in the
//! header without a definition links nowhere. Both are drift, and both are caught here by reading
//! the two files instead of linking them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// `frt_*` names declared in the header (prototypes end in `);`).
fn declared(path: &Path) -> BTreeSet<String> {
    let text = std::fs::read_to_string(path).expect("header");
    let mut names = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("/*") || line.starts_with('*') || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.split("frt_").nth(1)
            && let Some(name) = rest.split('(').next()
        {
            names.insert(format!("frt_{name}"));
        }
    }
    names
}

/// `frt_*` functions actually exported: `pub unsafe extern "C" fn frt_...`.
fn exported() -> BTreeSet<String> {
    let text = std::fs::read_to_string(crate_root().join("src/lib.rs")).expect("lib.rs");
    let mut names = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(idx) = line.find("extern \"C\" fn frt_") {
            let rest = &line[idx + "extern \"C\" fn ".len()..];
            if let Some(name) = rest.split('(').next() {
                names.insert(name.to_string());
            }
        }
    }
    names
}

/// T-243: the header declares exactly the functions the library exports — no more, no fewer — and
/// it is a real C header (guarded, C++-safe, and honest about the errno values it produces).
#[test]
fn t_243_header_matches_the_library() {
    let header_path = crate_root().join("include/ferrite_ffi.h");
    let header = std::fs::read_to_string(&header_path).expect("header exists");

    assert!(
        header.contains("#ifndef FERRITE_FFI_H") && header.contains("#define FERRITE_FFI_H"),
        "the header needs an include guard"
    );
    assert!(
        header.contains("extern \"C\" {"),
        "the header must be usable from C++ too"
    );
    assert!(
        header.contains("typedef struct FrtVolume FrtVolume;"),
        "the handle must stay opaque"
    );

    let declared = declared(&header_path);
    let exported = exported();

    assert!(
        exported.len() >= 14,
        "the scan found only {} exports; it is not reading the library",
        exported.len()
    );

    let missing: Vec<&String> = exported.difference(&declared).collect();
    assert!(
        missing.is_empty(),
        "exported but not declared in the header (invisible to Swift): {missing:?}"
    );

    let phantom: Vec<&String> = declared.difference(&exported).collect();
    assert!(
        phantom.is_empty(),
        "declared in the header but never defined (links nowhere): {phantom:?}"
    );

    // The errno values the header promises must be the ones `Error::errno` produces; a mismatch
    // here would make every Swift error path lie.
    let error_rs = std::fs::read_to_string(crate_root().join("../ferrite-core/src/error.rs"))
        .expect("error.rs");
    for code in [2, 5, 16, 20, 22, 28, 30, 66, 102] {
        assert!(
            error_rs.contains(&format!("=> {code}")) || error_rs.contains(&format!("=> {code},")),
            "error.rs no longer maps anything to errno {code}, which the header promises"
        );
    }
}
