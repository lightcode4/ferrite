//! `ffi` — resumable enumeration through the C ABI (T-241).

#![allow(unsafe_code)]

use std::ffi::{CStr, CString};
use std::ptr;

use ferrite_ffi::{FrtVolume, frt_close, frt_open, frt_readdir};

fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferrite-ffi-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

/// T-241 / F-241: a 250-entry directory is enumerated in batches of 40 through cookies, every name
/// arrives exactly once, and the cookie is a position that can be replayed.
#[test]
fn t_241_readdir_resumes_from_a_cookie() {
    let dir = scratch("readdir");
    let img = dir.join("many.img");
    let img = img.to_str().expect("path");

    let tree: Vec<_> = (0..250)
        .map(|i| ferrite_core::mkfs::Node::file(&format!("f{i:03}.txt"), b"x".to_vec()))
        .collect();
    let opts = ferrite_core::mkfs::ImageOptions {
        size_bytes: 32 << 20,
        tree,
        ..Default::default()
    };
    ferrite_core::mkfs::build_sparse(img, &opts).expect("image");

    let path = CString::new(img).expect("path");
    let mut vol: *mut FrtVolume = ptr::null_mut();
    // SAFETY: valid pointers.
    assert_eq!(
        unsafe { frt_open(path.as_ptr(), 0, ptr::null(), &mut vol) },
        0
    );

    let root = CString::new("/").expect("root");
    let mut seen: Vec<String> = Vec::new();
    let mut cookie = 0u64;
    let mut batches = 0;
    loop {
        let mut json: *mut std::ffi::c_char = ptr::null_mut();
        let mut next = 0u64;
        // SAFETY: live handle, valid string, writable out slots.
        let rc = unsafe { frt_readdir(vol, root.as_ptr(), cookie, 40, &mut json, &mut next) };
        assert_eq!(rc, 0, "readdir at {cookie}");
        // SAFETY: produced by `frt_readdir`.
        let text = unsafe { CStr::from_ptr(json) }
            .to_str()
            .expect("utf8")
            .to_string();
        // SAFETY: pair from `frt_readdir`.
        unsafe { ferrite_ffi::frt_free_string(json) };
        batches += 1;
        assert!(batches < 20, "the cookie never advanced: {text}");

        if text == "[]" {
            assert_eq!(next, cookie, "an empty batch does not move the cookie");
            break;
        }
        for chunk in text.split("{\"name\":\"").skip(1) {
            let name = chunk.split('"').next().expect("name").to_string();
            seen.push(name);
        }
        assert!(next > cookie, "the cookie advanced: {cookie} -> {next}");
        cookie = next;
    }

    assert_eq!(
        batches, 8,
        "250 entries in batches of 40 is 7 batches plus empty"
    );
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 250, "every name exactly once: {}", seen.len());
    assert_eq!(seen.first().map(String::as_str), Some("f000.txt"));
    assert_eq!(seen.last().map(String::as_str), Some("f249.txt"));

    // Replaying an old cookie reproduces the same batch: the cookie is a position, not a promise.
    let mut first: *mut std::ffi::c_char = ptr::null_mut();
    let mut first_next = 0u64;
    // SAFETY: as above.
    assert_eq!(
        unsafe { frt_readdir(vol, root.as_ptr(), 0, 3, &mut first, &mut first_next) },
        0
    );
    // SAFETY: produced by `frt_readdir`.
    let a = unsafe { CStr::from_ptr(first) }
        .to_str()
        .expect("utf8")
        .to_string();
    // SAFETY: pair from `frt_readdir`.
    unsafe { ferrite_ffi::frt_free_string(first) };
    let mut again: *mut std::ffi::c_char = ptr::null_mut();
    let mut again_next = 0u64;
    assert_eq!(
        unsafe { frt_readdir(vol, root.as_ptr(), 0, 3, &mut again, &mut again_next) },
        0
    );
    // SAFETY: produced by `frt_readdir`.
    let b = unsafe { CStr::from_ptr(again) }
        .to_str()
        .expect("utf8")
        .to_string();
    unsafe { ferrite_ffi::frt_free_string(again) };
    assert_eq!(a, b);
    assert_eq!(first_next, again_next);

    // A file is ENOTDIR (20), not an empty listing.
    let file = CString::new("/f000.txt").expect("path");
    let mut json: *mut std::ffi::c_char = ptr::null_mut();
    let mut cookie_out = 0u64;
    // SAFETY: as above.
    let rc = unsafe { frt_readdir(vol, file.as_ptr(), 0, 10, &mut json, &mut cookie_out) };
    assert_eq!(rc, 20);

    // SAFETY: live handle, consumed here.
    assert_eq!(unsafe { frt_close(vol) }, 0);
    let _ = std::fs::remove_dir_all(&dir);
}
