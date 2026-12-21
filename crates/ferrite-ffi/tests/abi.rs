//! `ffi` — the C ABI as the Swift side sees it (T-239): raw pointers, errno statuses, buffers that
//! the caller frees. Nothing here uses `ferrite_core` types directly; that is the point.

#![allow(unsafe_code)]

use std::ffi::{CStr, CString};
use std::ptr;

use ferrite_ffi::{
    FrtVolume, frt_close, frt_free_bytes, frt_free_string, frt_list, frt_open, frt_read, frt_stat,
    frt_write,
};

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

/// T-239 / F-239: through the C ABI alone — open read-only, list, stat, read, a missing path
/// reporting ENOENT, close; then a writable handle that writes a file, reads it back, and closes
/// clean.
#[test]
fn t_239_the_c_abi_works_like_a_caller() {
    let dir = scratch("abi");
    let img = dir.join("abi.img");
    let img = img.to_str().expect("path");
    let opts = ferrite_core::mkfs::ImageOptions {
        tree: vec![ferrite_core::mkfs::Node::file(
            "hello.txt",
            b"from the ABI".to_vec(),
        )],
        ..Default::default()
    };
    ferrite_core::mkfs::build_sparse(img, &opts).expect("image");

    let path = cs(img);
    let mut vol: *mut FrtVolume = ptr::null_mut();
    // SAFETY: all pointers are valid for the duration of the call.
    let rc = unsafe { frt_open(path.as_ptr(), 0, ptr::null(), &mut vol) };
    assert_eq!(rc, 0, "open read-only");
    assert!(!vol.is_null());

    let root = cs("/");
    let mut listing: *mut std::ffi::c_char = ptr::null_mut();
    // SAFETY: live handle, valid string, writable out slot.
    let rc = unsafe { frt_list(vol, root.as_ptr(), &mut listing) };
    assert_eq!(rc, 0, "list");
    // SAFETY: `frt_list` produced a NUL-terminated string.
    let listed = unsafe { CStr::from_ptr(listing) }
        .to_str()
        .expect("utf8")
        .to_string();
    unsafe { frt_free_string(listing) };
    assert!(listed.contains("\"hello.txt\""), "{listed}");
    assert!(listed.contains("\"dir\":false"), "{listed}");

    let hello = cs("/hello.txt");
    let mut stat: *mut std::ffi::c_char = ptr::null_mut();
    // SAFETY: as above.
    let rc = unsafe { frt_stat(vol, hello.as_ptr(), &mut stat) };
    assert_eq!(rc, 0, "stat");
    // SAFETY: produced by `frt_stat`.
    let stat_json = unsafe { CStr::from_ptr(stat) }
        .to_str()
        .expect("utf8")
        .to_string();
    unsafe { frt_free_string(stat) };
    assert!(stat_json.contains("\"size\":12"), "{stat_json}");

    let mut buf: *mut u8 = ptr::null_mut();
    let mut len = 0usize;
    // SAFETY: as above.
    let rc = unsafe { frt_read(vol, hello.as_ptr(), &mut buf, &mut len) };
    assert_eq!(rc, 0, "read");
    // SAFETY: `frt_read` handed out `len` bytes at `buf`.
    let bytes = unsafe { std::slice::from_raw_parts(buf, len) }.to_vec();
    unsafe { frt_free_bytes(buf, len) };
    assert_eq!(bytes, b"from the ABI");

    // A path that is not there is ENOENT (2), not a crash and not a panic.
    let missing = cs("/nope.txt");
    let mut nothing: *mut u8 = ptr::null_mut();
    let mut zero = 0usize;
    // SAFETY: as above.
    let rc = unsafe { frt_read(vol, missing.as_ptr(), &mut nothing, &mut zero) };
    assert_eq!(rc, 2, "ENOENT");
    assert!(nothing.is_null(), "nothing was written on failure");

    // A null handle is EINVAL (22) rather than a dereference.
    // SAFETY: a null handle is exactly what this check is about.
    assert_eq!(
        unsafe { frt_list(ptr::null_mut(), root.as_ptr(), &mut listing) },
        22
    );

    // SAFETY: the handle is live and is consumed here.
    assert_eq!(unsafe { frt_close(vol) }, 0);

    // Writable: the same file can be replaced through the ABI and read back.
    let wal = dir.join("wal");
    let wal = cs(wal.to_str().expect("path"));
    let mut rw: *mut FrtVolume = ptr::null_mut();
    // SAFETY: valid pointers.
    let rc = unsafe { frt_open(path.as_ptr(), 1, wal.as_ptr(), &mut rw) };
    assert_eq!(rc, 0, "open read-write");
    let new = cs("/written.txt");
    let payload = b"written through C";
    // SAFETY: `payload` is readable for its length.
    let rc = unsafe { frt_write(rw, new.as_ptr(), payload.as_ptr(), payload.len()) };
    assert_eq!(rc, 0, "write");
    let mut back: *mut u8 = ptr::null_mut();
    let mut back_len = 0usize;
    // SAFETY: as above.
    let rc = unsafe { frt_read(rw, new.as_ptr(), &mut back, &mut back_len) };
    assert_eq!(rc, 0, "read back");
    // SAFETY: pair from `frt_read`.
    let got = unsafe { std::slice::from_raw_parts(back, back_len) }.to_vec();
    unsafe { frt_free_bytes(back, back_len) };
    assert_eq!(got, payload);
    // SAFETY: live handle, consumed here.
    assert_eq!(unsafe { frt_close(rw) }, 0);

    let _ = std::fs::remove_dir_all(&dir);
}
