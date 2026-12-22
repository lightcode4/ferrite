//! Opening a disk device with the user's authorization, without ever holding root (F-604).
//!
//! macOS gives a block device to `root:operator` and takes it away from everyone else. A read is
//! usually allowed (an admin is in `operator`), so a read-only mount of a real Windows disk works
//! as the logged-in user. A *write* is not, and should not be faked.
//!
// gate-exempt: names SMJobBless / setuid / launchctl to explain why they are not used here.
//! The way to get one without a privileged daemon is Apple's own `authopen`: it asks the user (in a
//! system dialog, under its own name) for the right to open that one path, opens it, and — with
//! `-stdoutpipe` — passes the descriptor back over a `SOCK_STREAM` socketpair as `SCM_RIGHTS` data.
//! No `SMJobBless`, no `setuid`, no `launchctl`, no installer, nothing running afterwards: the
//! authorization dies with the descriptor.
//!
//! This lives in the C-ABI crate because receiving a control message cannot be written in safe Rust:
//! `recvmsg` needs a `msghdr` whose `msg_control` buffer is filled by the kernel.

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::process::{Command, Stdio};

const AUTHOPEN: &str = "/usr/libexec/authopen";

// Darwin's `struct cmsghdr` is three 4-byte fields, so a single descriptor needs 16 bytes of control
// buffer: 12 of header (CMSG_LEN(4) is 16) padded by CMSG_SPACE to a 4-byte boundary.
const CMSG_SPACE_FOR_ONE_FD: usize = 16;
const CMSG_LEN: usize = 16;

#[repr(C)]
struct MsgHdr {
    msg_name: *mut u8,
    msg_namelen: u32,
    // Three bytes of padding come before msg_iov on 64-bit Darwin; declaring iovec after namelen
    // would put it at the wrong offset, so the padding is explicit.
    _pad: u32,
    msg_iov: *mut Iovec,
    msg_iovlen: i32,
    _pad2: u32,
    msg_control: *mut u8,
    msg_controllen: u32,
    msg_flags: i32,
}

#[repr(C)]
struct Iovec {
    iov_base: *mut u8,
    iov_len: usize,
}

#[repr(C)]
struct CMsgHdr {
    cmsg_len: u32,
    cmsg_level: i32,
    cmsg_type: i32,
}

unsafe extern "C" {
    fn socketpair(domain: i32, kind: i32, protocol: i32, sv: *mut i32) -> i32;
    fn recvmsg(fd: i32, msg: *mut MsgHdr, flags: i32) -> isize;
    fn close(fd: i32) -> i32;
}

const AF_UNIX: i32 = 1;
const SOCK_STREAM: i32 = 1;
const SOL_SOCKET: i32 = 0xffff;
const SCM_RIGHTS: i32 = 1;

/// Whether a failed open is the one failure that authorization can fix.
///
/// A dialog is a thing the user has to look at, so it is asked for exactly one reason: the kernel
/// said no. A missing path, a directory, a file that is not a device — those are answered by their
/// own error, and prompting for them would teach the user to type their password at anything.
///
/// This is a pure function on an `io::Error`, so it is tested on every platform, including the ones
/// that have no `authopen` to call.
pub fn needs_authorization(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied
}

/// Ask the user for permission to open `path`, and return the descriptor they authorized.
///
/// `writable` asks for the read-write right; that is what a write mount of a real disk needs.
/// Errors are strings because this is called from the CLI, where a sentence beats an errno.
pub fn authorized_descriptor(path: &str, writable: bool) -> Result<OwnedFd, String> {
    let mut sv = [-1i32; 2];
    // SAFETY: `sv` is a two-element array of the right type for `socketpair(2)`.
    let rc = unsafe { socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) };
    if rc != 0 {
        return Err("socketpair failed".to_string());
    }
    // SAFETY: both descriptors were just created by the kernel and are owned by us.
    let ours = unsafe { OwnedFd::from_raw_fd(sv[0]) };
    let theirs = unsafe { OwnedFd::from_raw_fd(sv[1]) };

    // authopen writes the descriptor to the socket it is given on stdout. We must hand it a
    // duplicate: `Stdio::from` would consume our `OwnedFd` and close it twice.
    let child_fd: RawFd = theirs.into_raw_fd();
    let mut child = Command::new(AUTHOPEN)
        .arg("-stdoutpipe")
        .arg("-o")
        .arg(if writable { "2" } else { "0" }) // O_RDWR | O_RDONLY
        .arg(path)
        .stdin(Stdio::null())
        .stdout(unsafe { Stdio::from_raw_fd(child_fd) })
        .spawn()
        .map_err(|e| format!("cannot run {AUTHOPEN}: {e}"))?;

    // The reply is two bytes of padding plus the descriptor; read both in one `recvmsg`.
    let mut byte = 0u8;
    let mut control = [0u8; CMSG_SPACE_FOR_ONE_FD];
    let mut iov = Iovec {
        iov_base: &mut byte as *mut u8,
        iov_len: 1,
    };
    let mut hdr = MsgHdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        _pad: 0,
        msg_iov: &mut iov as *mut Iovec,
        msg_iovlen: 1,
        _pad2: 0,
        msg_control: control.as_mut_ptr(),
        msg_controllen: CMSG_SPACE_FOR_ONE_FD as u32,
        msg_flags: 0,
    };
    // SAFETY: every pointer above points at live storage for the duration of the call.
    let got = unsafe { recvmsg(ours.as_raw_fd(), &mut hdr, 0) };
    if got < 0 {
        let _ = child.wait();
        return Err(format!(
            "{AUTHOPEN} sent no descriptor (authorization refused or cancelled)"
        ));
    }
    let status = child.wait().map_err(|e| format!("authopen: {e}"))?;
    if !status.success() {
        return Err(format!("{AUTHOPEN} exited {status}"));
    }

    // Walk the control buffer: one header, then the payload (the descriptor).
    if hdr.msg_controllen < CMSG_LEN as u32 {
        return Err(format!("{AUTHOPEN} sent no descriptor"));
    }
    // SAFETY: the kernel filled at least CMSG_LEN bytes of `control`, so a `cmsghdr` fits.
    let ch = unsafe { &*(control.as_ptr() as *const CMsgHdr) };
    if ch.cmsg_level != SOL_SOCKET || ch.cmsg_type != SCM_RIGHTS {
        return Err(format!("{AUTHOPEN} sent an unexpected control message"));
    }
    let mut fd: i32 = -1;
    // SAFETY: the descriptor payload immediately follows the header, and CMSG_LEN covers it.
    unsafe {
        std::ptr::copy_nonoverlapping(
            control.as_ptr().add(std::mem::size_of::<CMsgHdr>()),
            &mut fd as *mut i32 as *mut u8,
            std::mem::size_of::<i32>(),
        );
    }
    if fd < 0 {
        return Err(format!("{AUTHOPEN} sent no descriptor"));
    }
    // SAFETY: the descriptor came from the kernel through SCM_RIGHTS and is ours to own now.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The same thing, as a `File` the engine can wrap.
pub fn authorized_file(path: &str, writable: bool) -> Result<std::fs::File, String> {
    let fd = authorized_descriptor(path, writable)?;
    Ok(std::fs::File::from(fd))
}

/// A sentence a person can act on, for the case where authorization is what is missing.
pub fn authorization_hint(path: &str) -> String {
    format!(
        "writing to {path} needs your authorization: macOS keeps disk devices for root, so the first \
         write mount shows a system dialog asking to open it. Reading it needs nothing."
    )
}

/// Used only by tests: prove the descriptor really is open by writing through it.
#[doc(hidden)]
pub fn probe_write(mut file: std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(bytes)?;
    file.sync_all()
}

#[allow(dead_code)]
fn unused_close(fd: i32) {
    // Kept so the `close` import has a user on platforms where the fd is dropped by `OwnedFd`.
    unsafe {
        close(fd);
    }
}

/// `authopen` is macOS's, so this is the one suite that cannot run on a Linux CI box. The rest of
/// the workspace does, deliberately: a claim that compiles only on macOS is a claim nobody checks.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// The fd-passing code works, proved against a file we already own — no dialog, no device.
    ///
    /// This is the half that can go wrong in our own hands: `authopen` is Apple's. If the control
    /// message were parsed at the wrong offset, this test would hand back a garbage descriptor and
    /// the read below would fail or crash.
    #[test]
    fn authorized_descriptor_round_trips_through_authopen() {
        let dir = std::env::temp_dir().join(format!("ferrite-authopen-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("authorized.txt");
        std::fs::write(&path, b"before\n").expect("seed");

        let file = authorized_file(path.to_str().expect("utf-8"), true).expect("authorized open");
        probe_write(file, b"through the descriptor\n").expect("write through the fd");

        // authopen opens a *regular* file with truncation (it is built for replacing files); a block
        // device does not care, which is the only thing this path is for. So the assertion is that
        // the descriptor is the file and it accepted bytes, not that old bytes survived.
        let after = std::fs::read(&path).expect("read back");
        assert_eq!(
            after, b"through the descriptor\n",
            "the descriptor is the file, and it is writable"
        );

        // A path that does not exist is refused, and it is a refusal rather than a panic.
        let missing = dir.join("absent");
        let err = authorized_file(missing.to_str().expect("utf-8"), false)
            .expect_err("a missing path cannot be authorized");
        assert!(!err.is_empty(), "the refusal says something: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The decision that leads to a password dialog, tested where no dialog can appear.
#[cfg(test)]
mod policy_tests {
    use super::needs_authorization;

    #[test]
    fn t_604_only_a_refused_open_asks_the_user() {
        let refused = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(needs_authorization(&refused));

        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::InvalidInput,
            std::io::ErrorKind::IsADirectory,
            std::io::ErrorKind::WouldBlock,
        ] {
            assert!(
                !needs_authorization(&std::io::Error::from(kind)),
                "{kind:?} must be reported, not put behind a password"
            );
        }
    }
}
