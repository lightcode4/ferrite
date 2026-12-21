//! `ffi` — space accounting and resizing through the C ABI (T-242).

#![allow(unsafe_code)]

use std::ffi::{CStr, CString};
use std::ptr;

use ferrite_ffi::{FrtVolume, frt_close, frt_open, frt_read, frt_statfs, frt_truncate};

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

fn field(json: &str, name: &str) -> u64 {
    let needle = format!("\"{name}\":");
    let start = json.find(&needle).expect("field") + needle.len();
    let rest = &json[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    match rest[..end].trim() {
        "true" => 1,
        "false" => 0,
        n => n.parse().expect("number"),
    }
}

/// T-242 / F-242: `frt_statfs` reports the numbers `statfs` needs and they move with the data, and
/// `frt_truncate` resizes a file with a sparse tail that reads back as zeros.
#[test]
fn t_242_statfs_and_truncate() {
    let dir = scratch("statfs");
    let img = dir.join("s.img");
    let img = img.to_str().expect("path");
    let opts = ferrite_core::mkfs::ImageOptions {
        size_bytes: 16 << 20,
        tree: vec![ferrite_core::mkfs::Node::file(
            "data.bin",
            vec![0x91u8; 64 * 1024],
        )],
        ..Default::default()
    };
    ferrite_core::mkfs::build_sparse(img, &opts).expect("image");
    let wal = CString::new(dir.join("wal").to_str().expect("path")).expect("wal");
    let path = CString::new(img).expect("path");
    let mut vol: *mut FrtVolume = ptr::null_mut();
    // SAFETY: valid pointers.
    assert_eq!(
        unsafe { frt_open(path.as_ptr(), 1, wal.as_ptr(), &mut vol) },
        0
    );

    let statfs = |vol: *mut FrtVolume| -> String {
        let mut json: *mut std::ffi::c_char = ptr::null_mut();
        // SAFETY: live handle, writable slot.
        assert_eq!(unsafe { frt_statfs(vol, &mut json) }, 0);
        // SAFETY: produced by `frt_statfs`.
        let text = unsafe { CStr::from_ptr(json) }
            .to_str()
            .expect("utf8")
            .to_string();
        unsafe { ferrite_ffi::frt_free_string(json) };
        text
    };

    let first = statfs(vol);
    let free_clusters = field(&first, "free_clusters");
    let cluster_size = field(&first, "cluster_size");
    assert_eq!(cluster_size, 4096, "{first}");
    assert_eq!(field(&first, "free_bytes"), free_clusters * 4096, "{first}");
    assert_eq!(field(&first, "read_only"), 0, "{first}");
    assert!(free_clusters > 0);

    // Truncating the fixture file down to nothing gives its clusters back.
    let data = CString::new("/data.bin").expect("path");
    // SAFETY: live handle, valid string.
    assert_eq!(unsafe { frt_truncate(vol, data.as_ptr(), 0) }, 0);
    let after = statfs(vol);
    assert!(
        field(&after, "free_bytes") > field(&first, "free_bytes"),
        "freeing clusters moves statfs: {first} -> {after}"
    );
    let freed = field(&after, "free_clusters") - free_clusters;
    assert!(freed >= 16, "64 KiB is 16 clusters, got {freed}");

    // Growing is sparse: the size grows, statfs does not move, and the tail reads as zeros.
    let before_grow = statfs(vol);
    // SAFETY: live handle, valid string.
    assert_eq!(unsafe { frt_truncate(vol, data.as_ptr(), 1 << 20) }, 0);
    assert_eq!(statfs(vol), before_grow, "growing stored nothing");

    let mut buf: *mut u8 = ptr::null_mut();
    let mut len = 0usize;
    // SAFETY: live handle, valid string, writable out slots.
    assert_eq!(
        unsafe { frt_read(vol, data.as_ptr(), &mut buf, &mut len) },
        0
    );
    // SAFETY: pair from `frt_read`.
    let bytes = unsafe { std::slice::from_raw_parts(buf, len) }.to_vec();
    unsafe { ferrite_ffi::frt_free_bytes(buf, len) };
    assert_eq!(bytes.len(), 1 << 20);
    assert!(bytes.iter().all(|b| *b == 0), "the tail is zeros");

    // A read-only mount says so.
    // SAFETY: live handle, consumed here.
    assert_eq!(unsafe { frt_close(vol) }, 0);
    let mut ro: *mut FrtVolume = ptr::null_mut();
    assert_eq!(
        unsafe { frt_open(path.as_ptr(), 0, ptr::null(), &mut ro) },
        0
    );
    assert_eq!(field(&statfs(ro), "read_only"), 1);
    // SAFETY: live handle, consumed here.
    assert_eq!(unsafe { frt_close(ro) }, 0);

    let findings = ferrite_core::verify::verify_device(std::sync::Arc::new(
        ferrite_core::blockdev::MemDevice::new(std::fs::read(img).expect("read image")),
    ));
    assert!(findings.iter().all(|f| f.code != 0x3003), "{findings:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
