//! One error enum for the whole engine (AGENTS.md §7). The bridge maps it to errno exactly once.

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    /// Underlying device I/O failed.
    Io(io::Error),
    /// On-disk structure is invalid. The string is a stable code used by diagnostics (F-505).
    Corrupt(&'static str),
    /// Path or record does not exist.
    NotFound,
    /// Expected a directory, got a file (or the reverse).
    NotDir,
    /// `rmdir` on a directory that still has entries (F-240).
    NotEmpty,
    /// Caller supplied something invalid (name, size, geometry).
    InvalidArg(String),
    /// Volume is mounted read-only.
    ReadOnly,
    /// The volume has no free cluster left for this write (F-235). Distinct from `InvalidArg`
    /// because it is not the caller's mistake and needs its own exit code and errno.
    NoSpace,
    /// Well-formed request we deliberately do not support in this build.
    Unsupported(&'static str),
    /// Policy refusal: the volume is readable but we will not mount it this way (F-403).
    Refused(&'static str),
    /// Fail-stop (INV-5): the handle hit an inconsistency and is now read-only. Carries the
    /// diagnostic code that tripped it, so the bridge and `ferrite verify` can report the same id.
    Fault { code: &'static str, detail: String },
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "i/o error: {e}"),
            Error::Corrupt(code) => write!(f, "corrupt volume: {code}"),
            Error::NotFound => write!(f, "not found"),
            Error::NotDir => write!(f, "not a directory"),
            Error::NotEmpty => write!(f, "directory is not empty"),
            Error::InvalidArg(m) => write!(f, "invalid argument: {m}"),
            Error::ReadOnly => write!(f, "volume is read-only"),
            Error::NoSpace => write!(f, "no space left on the volume"),
            Error::Unsupported(w) => write!(f, "unsupported: {w}"),
            Error::Refused(w) => write!(f, "refused: {w}"),
            Error::Fault { code, detail } => write!(f, "fail-stop [{code}]: {detail}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// POSIX errno mapping used by the bridge and the CLI's exit-code contract (T-504).
impl Error {
    pub fn errno(&self) -> i32 {
        match self {
            Error::Io(e) => e.raw_os_error().unwrap_or(5),
            Error::Corrupt(_) => 5,       // EIO
            Error::NotFound => 2,         // ENOENT
            Error::NotDir => 20,          // ENOTDIR
            Error::NotEmpty => 66,        // ENOTEMPTY (macOS and Linux agree)
            Error::InvalidArg(_) => 22,   // EINVAL
            Error::ReadOnly => 30,        // EROFS
            Error::NoSpace => 28,         // ENOSPC
            Error::Unsupported(_) => 102, // EOPNOTSUPP on macOS
            Error::Refused(_) => 16,      // EBUSY
            Error::Fault { .. } => 5,     // EIO
        }
    }
}
