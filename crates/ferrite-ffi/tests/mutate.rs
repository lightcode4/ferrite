//! `ffi` — mutation verbs through the C ABI (T-240).

#![allow(unsafe_code)]

use std::ffi::{CStr, CString};
use std::ptr;

use ferrite_ffi::{FrtVolume, frt_close, frt_list, frt_mkdir, frt_open, frt_rename, frt_unlink};

fn cs(s: &str) -> CString {
    CString::new(s).expect("no NUL")
}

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

fn listing(vol: *mut FrtVolume, path: &str) -> String {
    let p = cs(path);
    let mut out: *mut std::ffi::c_char = ptr::null_mut();
    // SAFETY: live handle, valid string, writable slot.
    let rc = unsafe { frt_list(vol, p.as_ptr(), &mut out) };
    assert_eq!(rc, 0, "list {path}");
    // SAFETY: produced by `frt_list`.
    let text = unsafe { CStr::from_ptr(out) }
        .to_str()
        .expect("utf8")
        .to_string();
    // SAFETY: pair from `frt_list`.
    unsafe { ferrite_ffi::frt_free_string(out) };
    text
}

/// T-240 / F-240: the ABI can change the tree — mkdir, rename, unlink files, rmdir only when empty,
/// rm -R when asked — and the volume still verifies clean afterwards.
#[test]
fn t_240_the_abi_can_change_the_tree() {
    let dir = scratch("mutate");
    let img = dir.join("m.img");
    let img = img.to_str().expect("path");
    let opts = ferrite_core::mkfs::ImageOptions {
        tree: vec![ferrite_core::mkfs::Node::file("seed.txt", b"seed".to_vec())],
        ..Default::default()
    };
    ferrite_core::mkfs::build_sparse(img, &opts).expect("image");
    let wal = cs(dir.join("wal").to_str().expect("path"));
    let path = cs(img);
    let mut vol: *mut FrtVolume = ptr::null_mut();
    // SAFETY: valid pointers.
    assert_eq!(
        unsafe { frt_open(path.as_ptr(), 1, wal.as_ptr(), &mut vol) },
        0
    );

    let groove = cs("/groove");
    // SAFETY: live handle, valid string.
    assert_eq!(unsafe { frt_mkdir(vol, groove.as_ptr()) }, 0);
    let deep = cs("/groove/deep");
    assert_eq!(unsafe { frt_mkdir(vol, deep.as_ptr()) }, 0);
    assert!(listing(vol, "/groove").contains("deep"));

    // rmdir on a directory with something in it is ENOTEMPTY (66), and nothing is removed.
    assert_eq!(unsafe { frt_unlink(vol, groove.as_ptr(), 0) }, 66);
    assert!(listing(vol, "/groove").contains("deep"));

    // A rename moves the file into the new directory.
    let from = cs("/seed.txt");
    let to = cs("/groove/deep/seed.txt");
    // SAFETY: live handle, valid strings.
    assert_eq!(unsafe { frt_rename(vol, from.as_ptr(), to.as_ptr()) }, 0);
    assert!(!listing(vol, "/").contains("seed.txt"));
    assert!(listing(vol, "/groove/deep").contains("seed.txt"));

    // Unlinking a file is fine; the emptied directories then go, from the leaves up.
    assert_eq!(unsafe { frt_unlink(vol, to.as_ptr(), 0) }, 0);
    assert_eq!(unsafe { frt_unlink(vol, deep.as_ptr(), 0) }, 0);
    assert_eq!(unsafe { frt_unlink(vol, groove.as_ptr(), 0) }, 0);
    assert_eq!(listing(vol, "/"), "[]");

    // A recursive delete removes what would otherwise be refused.
    let tree = cs("/tree");
    assert_eq!(unsafe { frt_mkdir(vol, tree.as_ptr()) }, 0);
    let inner = cs("/tree/inner");
    assert_eq!(unsafe { frt_mkdir(vol, inner.as_ptr()) }, 0);
    assert_eq!(unsafe { frt_unlink(vol, tree.as_ptr(), 1) }, 0);
    assert_eq!(listing(vol, "/"), "[]");

    // A path that is not there is ENOENT, and a directory asked of `frt_mkdir` twice is EINVAL-free:
    // creating an existing name is refused (the engine's answer), never silently accepted.
    let missing = cs("/nope");
    assert_eq!(unsafe { frt_unlink(vol, missing.as_ptr(), 0) }, 2);
    let again = cs("/again");
    assert_eq!(unsafe { frt_mkdir(vol, again.as_ptr()) }, 0);
    assert_ne!(unsafe { frt_mkdir(vol, again.as_ptr()) }, 0);

    // SAFETY: live handle, consumed here.
    assert_eq!(unsafe { frt_close(vol) }, 0);

    let dev = std::sync::Arc::new(ferrite_core::blockdev::MemDevice::new(
        std::fs::read(img).expect("read image"),
    ));
    let findings = ferrite_core::verify::verify_device(dev);
    assert!(
        findings.is_empty(),
        "{:?}",
        findings
            .iter()
            .map(|f| (f.code, &f.detail))
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
