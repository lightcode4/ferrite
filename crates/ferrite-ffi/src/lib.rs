//! `ferrite-ffi` — the C ABI the FSKit extension calls.
//!
//! The Rust engine stays Rust; this crate is the only place allowed to say `unsafe` (AGENTS.md §7).
//! The contract is deliberately small and total:
//!
//! - Every function returns an `int32_t` status: `0` on success, otherwise a POSIX errno
//!   (`2` ENOENT, `20` ENOTDIR, `22` EINVAL, `28` ENOSPC, `30` EROFS, `45` EOPNOTSUPP, `5` EIO).
//! - Out parameters are only written on success.
//! - Handles, strings and buffers handed out here are owned by the caller after the call and are
//!   released with `frt_free_string` / `frt_free_bytes`. Nothing else may free them.
//! - A null handle or a null path is `EINVAL`, never a crash.
//!
//! This file is thin on purpose: every decision lives in `ferrite-core`, so the Swift side and the
//! CLI can never disagree about what a volume means.

#![allow(unsafe_code)]

pub mod barrier;
pub mod device_open;

use std::ffi::{CStr, CString, c_char};
use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::txn::Wal;

/// A mounted volume plus the journal it writes through. Opaque to C.
pub struct FrtVolume {
    vol: Volume,
    _wal: Option<Arc<Wal>>,
}

fn errno_of(e: &ferrite_core::Error) -> i32 {
    e.errno()
}

unsafe fn c_str<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller promises a NUL-terminated string; we only borrow it for this call.
    unsafe { CStr::from_ptr(p) }.to_str().ok()
}

/// Open `path` as a volume. `writable != 0` opens for writing, journalled into `wal_dir`
/// (required in that case). On success `*out` holds a handle for `frt_close`.
///
/// # Safety
/// `path` and `wal_dir` must be NUL-terminated C strings (or null), and `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_open(
    path: *const c_char,
    writable: i32,
    wal_dir: *const c_char,
    out: *mut *mut FrtVolume,
) -> i32 {
    if out.is_null() {
        return 22;
    }
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    let file = if writable == 0 {
        ferrite_core::blockdev::FileDevice::open_read_only(path)
    } else {
        ferrite_core::blockdev::FileDevice::open_read_write(path)
    };
    let file = match file {
        Ok(f) => f,
        Err(e) => return errno_of(&e),
    };
    let dev = Arc::new(file);
    let handle = if writable == 0 {
        match Volume::open(dev) {
            Ok(vol) => FrtVolume { vol, _wal: None },
            Err(e) => return errno_of(&e),
        }
    } else {
        let Some(dir) = (unsafe { c_str(wal_dir) }) else {
            return 22;
        };
        let wal = match Wal::open(std::path::Path::new(dir)) {
            Ok(w) => Arc::new(w),
            Err(e) => return errno_of(&e),
        };
        match Volume::open_rw(dev, wal.clone()) {
            Ok(vol) => FrtVolume {
                vol,
                _wal: Some(wal),
            },
            Err(e) => return errno_of(&e),
        }
    };
    // SAFETY: `out` was checked for null and the caller owns the slot.
    unsafe { *out = Box::into_raw(Box::new(handle)) };
    0
}

/// Close a handle and flush a clean unmount. Null is a no-op success.
///
/// # Safety
/// `h` must come from `frt_open` and must not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_close(h: *mut FrtVolume) -> i32 {
    if h.is_null() {
        return 0;
    }
    // SAFETY: the pointer came from `Box::into_raw` in `frt_open` and is consumed exactly once.
    let handle = unsafe { Box::from_raw(h) };
    match handle.vol.close_clean() {
        Ok(()) => 0,
        Err(e) => errno_of(&e),
    }
}

/// List a directory as JSON: `[{"name":"a.txt","dir":false,"size":5}, ...]`.
///
/// # Safety
/// `h` must be a live handle, `path` a C string, `out_json` writable; free the result with
/// `frt_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_list(
    h: *mut FrtVolume,
    path: *const c_char,
    out_json: *mut *mut c_char,
) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    if out_json.is_null() {
        return 22;
    }
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    match vol.vol.list(path) {
        Ok(entries) => {
            let mut out = String::from("[");
            for (i, e) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"name\":\"{}\",\"dir\":{},\"size\":{},\"record\":{}}}",
                    escape(&e.name),
                    e.is_dir,
                    e.size,
                    e.record
                ));
            }
            out.push(']');
            match CString::new(out) {
                Ok(s) => {
                    // SAFETY: checked non-null; ownership passes to the caller.
                    unsafe { *out_json = s.into_raw() };
                    0
                }
                Err(_) => 22,
            }
        }
        Err(e) => errno_of(&e),
    }
}

/// Read a whole file. On success `*out_ptr`/`*out_len` describe a buffer owned by the caller.
///
/// # Safety
/// `h` must be a live handle, `path` a C string, and both out parameters writable; free the buffer
/// with `frt_free_bytes`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_read(
    h: *mut FrtVolume,
    path: *const c_char,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    if out_ptr.is_null() || out_len.is_null() {
        return 22;
    }
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    match vol.vol.read_file(path) {
        Ok(mut bytes) => {
            let len = bytes.len();
            let ptr = bytes.as_mut_ptr();
            std::mem::forget(bytes);
            // SAFETY: both pointers were checked; ownership passes to the caller.
            unsafe {
                *out_ptr = ptr;
                *out_len = len;
            }
            0
        }
        Err(e) => errno_of(&e),
    }
}

/// Create or replace a file with `len` bytes from `data`.
///
/// # Safety
/// `h` must be a live writable handle, `path` a C string, and `data` must point at `len` readable
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_write(
    h: *mut FrtVolume,
    path: *const c_char,
    data: *const u8,
    len: usize,
) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    if data.is_null() && len > 0 {
        return 22;
    }
    // SAFETY: the caller promises `len` readable bytes at `data`.
    let bytes = if len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
    };
    let (parent, name) = match path.rsplit_once('/') {
        Some(("", n)) => ("/".to_string(), n.to_string()),
        Some((p, n)) => (p.to_string(), n.to_string()),
        None => return 22,
    };
    match vol.vol.lookup(path) {
        Ok(e) if e.is_dir => 20,
        Ok(_) => {
            if let Err(e) = vol.vol.truncate(path, 0) {
                return errno_of(&e);
            }
            if !bytes.is_empty() {
                if let Err(e) = vol.vol.append(path, &bytes) {
                    return errno_of(&e);
                }
            }
            0
        }
        Err(_) => match vol.vol.create_file(&parent, &name, &bytes) {
            Ok(_) => 0,
            Err(e) => errno_of(&e),
        },
    }
}

/// Create a directory at `path`.
///
/// # Safety
/// `h` must be a live writable handle and `path` a NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_mkdir(h: *mut FrtVolume, path: *const c_char) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    let (parent, name) = match path.rsplit_once('/') {
        Some(("", n)) => ("/".to_string(), n.to_string()),
        Some((p, n)) => (p.to_string(), n.to_string()),
        None => return 22,
    };
    match vol.vol.create_dir(&parent, &name) {
        Ok(_) => 0,
        Err(e) => errno_of(&e),
    }
}

/// Remove `path`; `recursive != 0` removes a whole tree.
///
/// # Safety
/// `h` must be a live writable handle and `path` a NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_unlink(h: *mut FrtVolume, path: *const c_char, recursive: i32) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    let is_dir = match vol.vol.lookup(path) {
        Ok(e) => e.is_dir,
        Err(e) => return errno_of(&e),
    };
    let result = if is_dir {
        if recursive != 0 {
            vol.vol.remove_tree(path).map(|_| ())
        } else {
            vol.vol.remove_dir(path)
        }
    } else {
        vol.vol.unlink(path)
    };
    match result {
        Ok(()) => 0,
        Err(e) => errno_of(&e),
    }
}

/// Rename or move `from` to `to`, replacing an existing file at the destination.
///
/// # Safety
/// `h` must be a live writable handle and both paths NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_rename(
    h: *mut FrtVolume,
    from: *const c_char,
    to: *const c_char,
) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    let (Some(from), Some(to)) = (unsafe { c_str(from) }, unsafe { c_str(to) }) else {
        return 22;
    };
    match vol.vol.rename(from, to) {
        Ok(()) => 0,
        Err(e) => errno_of(&e),
    }
}

/// Read one batch of a directory: at most `max` entries starting at `cookie_in`, written to
/// `out_json` as `[{"name":…,"dir":…,"size":…,"record":…}, …]`, with `*out_cookie` set to the
/// cookie that resumes after the batch (F-241).
///
/// Stateless on purpose: the caller keeps the cookie, so an interrupted enumeration costs nothing
/// and a stale cookie is a new read rather than a dangling handle. An empty batch means the
/// directory ended, and the cookie does not move.
///
/// # Safety
/// `h` must be a live handle, `path` a C string, and the three out parameters writable; free the
/// JSON with `frt_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_readdir(
    h: *mut FrtVolume,
    path: *const c_char,
    cookie_in: u64,
    max: usize,
    out_json: *mut *mut c_char,
    out_cookie: *mut u64,
) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    if out_json.is_null() || out_cookie.is_null() {
        return 22;
    }
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    let mut cursor = match vol.vol.open_dir(path) {
        Ok(c) => c,
        Err(e) => return errno_of(&e),
    };
    cursor.seek(cookie_in);
    let batch = cursor.next_batch(max.max(1));
    let cookie = cursor.cookie();
    let mut out = String::from("[");
    for (i, e) in batch.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"name\":\"{}\",\"dir\":{},\"size\":{},\"record\":{}}}",
            escape(&e.name),
            e.is_dir,
            e.size,
            e.record
        ));
    }
    out.push(']');
    match CString::new(out) {
        Ok(text) => {
            // SAFETY: both pointers were checked; ownership of the string passes to the caller.
            unsafe {
                *out_json = text.into_raw();
                *out_cookie = cookie;
            }
            0
        }
        Err(_) => 22,
    }
}

/// Free space and geometry as JSON, the numbers `statfs` needs (F-242).
///
/// # Safety
/// `h` must be a live handle and `out_json` writable; free the result with `frt_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_statfs(h: *mut FrtVolume, out_json: *mut *mut c_char) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    if out_json.is_null() {
        return 22;
    }
    match vol.vol.info() {
        Ok(info) => {
            let json = format!(
                "{{\"cluster_size\":{},\"cluster_count\":{},\"free_clusters\":{},\"free_bytes\":{},\"size_bytes\":{},\"read_only\":{}}}",
                info.cluster_size,
                info.cluster_count,
                info.free_clusters,
                info.free_bytes,
                info.size_bytes,
                info.read_only
            );
            match CString::new(json) {
                Ok(text) => {
                    // SAFETY: checked non-null; ownership passes to the caller.
                    unsafe { *out_json = text.into_raw() };
                    0
                }
                Err(_) => 22,
            }
        }
        Err(e) => errno_of(&e),
    }
}

/// Set a file's length — `setattr` with a new size (F-242). Growing is sparse.
///
/// # Safety
/// `h` must be a live writable handle and `path` a NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_truncate(h: *mut FrtVolume, path: *const c_char, size: u64) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    match vol.vol.truncate(path, size) {
        Ok(()) => 0,
        Err(e) => errno_of(&e),
    }
}

/// Free a string from `frt_list`.
///
/// # Safety
/// `s` must come from this crate and must not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_free_string(s: *mut c_char) {
    if s.is_null() {
        return;
    }
    // SAFETY: produced by `CString::into_raw` in this crate.
    drop(unsafe { CString::from_raw(s) });
}

/// Free a buffer from `frt_read`.
///
/// # Safety
/// `p`/`len` must come from `frt_read` and must not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_free_bytes(p: *mut u8, len: usize) {
    if p.is_null() {
        return;
    }
    // SAFETY: the pointer and length are exactly the pair handed out by `frt_read`.
    drop(unsafe { Vec::from_raw_parts(p, len, len) });
}

unsafe fn handle<'a>(h: *mut FrtVolume) -> Option<&'a FrtVolume> {
    if h.is_null() {
        None
    } else {
        // SAFETY: the caller promises the handle is live (from `frt_open`, not yet closed).
        Some(unsafe { &*h })
    }
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Serialise a JSON-encoded listing of one path's metadata, used by `frt_stat`.
///
/// # Safety
/// `h` must be a live handle, `path` a C string, `out_json` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn frt_stat(
    h: *mut FrtVolume,
    path: *const c_char,
    out_json: *mut *mut c_char,
) -> i32 {
    let Some(vol) = (unsafe { handle(h) }) else {
        return 22;
    };
    if out_json.is_null() {
        return 22;
    }
    let Some(path) = (unsafe { c_str(path) }) else {
        return 22;
    };
    match vol.vol.lookup(path) {
        Ok(e) => {
            let json = format!(
                "{{\"name\":\"{}\",\"dir\":{},\"size\":{},\"alloc_size\":{},\"record\":{},\"nlink\":{}}}",
                escape(&e.name),
                e.is_dir,
                e.size,
                e.alloc_size,
                e.record,
                vol.vol.nlink(path).unwrap_or(1)
            );
            match CString::new(json) {
                Ok(s) => {
                    // SAFETY: checked non-null; ownership passes to the caller.
                    unsafe { *out_json = s.into_raw() };
                    0
                }
                Err(_) => 22,
            }
        }
        Err(e) => errno_of(&e),
    }
}
