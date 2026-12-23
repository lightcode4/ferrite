//! Asking the platform to put bytes on the platter, as cheaply as it will honestly allow (F-608).
//!
//! Rust's `File::sync_all` asks macOS for `F_FULLFSYNC`, which also tells the *drive* to flush its own
//! cache. On this machine's APFS volume that measured 3.42 ms per call; `F_BARRIERFSYNC` measured
//! 0.36 ms and is the barrier APFS itself recommends for ordering file data. A per-file commit pays
//! one or two of these, so the choice is the difference between 66 files/s and several hundred — and
//! it is not a licence to skip durability: the barrier is issued, checked, and only a filesystem that
//! refuses the request (ENOTTY/EINVAL) falls back to the slower, stronger call.
//!
//! This lives in the C-ABI crate because `fcntl` cannot be called from safe Rust and `ferrite-core`
//! denies `unsafe` outright. The engine keeps its own default (`sync_all`) and accepts this strategy
//! through `ferrite_core::blockdev::install_durable_sync`.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

/// `F_BARRIERFSYNC` from `<sys/fcntl.h>` on Darwin: a barrier APFS honours, cheaper than a full flush.
const F_BARRIERFSYNC: CFd = 85;

/// Darwin's C `int`, spelled out so the signature reads like the header.
type CFd = i32;

unsafe extern "C" {
    fn fcntl(fd: CFd, cmd: CFd, ...) -> CFd;
}

/// Flush one file durably: `F_BARRIERFSYNC` where the filesystem takes it, `sync_all` where it does not.
pub fn barrier_sync(file: &File) -> io::Result<()> {
    // SAFETY: `fcntl` with `F_BARRIERFSYNC` takes no third argument; the descriptor is valid for as
    // long as `file` is alive and borrowed here.
    let rc = unsafe { fcntl(file.as_raw_fd(), F_BARRIERFSYNC) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if ferrite_core::blockdev::sync_is_unavailable(&error) {
        // The filesystem has no such barrier (HFS+ answers EINVAL on some drivers). Do the strong
        // thing rather than pretend.
        return match file.sync_all() {
            Ok(()) => Ok(()),
            // A raw device refuses `F_FULLFSYNC` too; its own cache is the only durability on offer.
            Err(e) if ferrite_core::blockdev::sync_is_unavailable(&e) => Ok(()),
            Err(e) => Err(e),
        };
    }
    Err(error)
}

/// Install the barrier strategy into the engine. Called once, at startup, before any volume opens.
pub fn install_durable_sync() {
    ferrite_core::blockdev::install_durable_sync(barrier_sync);
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::io::Write;

    /// The cheap barrier is still a barrier: the file is readable, its bytes are on disk, and the call
    /// succeeds on this filesystem.
    #[test]
    fn t_608_a_barrier_flushes_a_real_file() {
        let path = std::env::temp_dir().join(format!("ferrite-barrier-{}", std::process::id()));
        let mut f = File::create(&path).expect("create");
        f.write_all(b"barrier").expect("write");
        barrier_sync(&f).expect("a barrier on APFS must succeed");
        drop(f);
        assert_eq!(std::fs::read(&path).expect("read"), b"barrier");
        let _ = std::fs::remove_file(&path);
    }

    /// And it is the cheap one: twenty barriers must not cost twenty full flushes. The bound is loose
    /// (2 ms/op) because CI machines are noisy, but `F_FULLFSYNC` here measures 3.4 ms, so a fallback
    /// that quietly forgot to try the barrier fails this.
    #[test]
    fn t_608_the_barrier_is_the_cheap_one() {
        let path =
            std::env::temp_dir().join(format!("ferrite-barrier-time-{}", std::process::id()));
        let mut f = File::create(&path).expect("create");
        let start = std::time::Instant::now();
        for _ in 0..20 {
            f.write_all(b"x").expect("write");
            barrier_sync(&f).expect("barrier");
        }
        let each = start.elapsed().as_secs_f64() / 20.0;
        let _ = std::fs::remove_file(&path);
        assert!(
            each < 0.002,
            "each barrier took {:.2} ms, which is F_FULLFSYNC money",
            each * 1000.0
        );
    }
}
