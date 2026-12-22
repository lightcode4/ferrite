//! The MOUNT program (100005, version 3). Small, and entirely about handing out the root handle.
//!
//! `MNT` is the one procedure a mount actually needs. `UMNT` is answered `OK` without doing
//! anything, because the mount is shared: two clients mounting the same export must not punch a
//! hole for each other, and the server's lifetime is the process's, not a client's.

use crate::nfs::State;
use crate::rpc::AUTH_UNIX;
use crate::xdr::{Reader, Writer};

pub const MNTPATHLEN: usize = 1024;

pub const MNT3_OK: u32 = 0;
pub const MNT3ERR_PERM: u32 = 1;
pub const MNT3ERR_NOENT: u32 = 2;
pub const MNT3ERR_ACCES: u32 = 13;
pub const MNT3ERR_NOTDIR: u32 = 20;
pub const MNT3ERR_INVAL: u32 = 22;
pub const MNT3ERR_NAMETOOLONG: u32 = 63;
pub const MNT3ERR_NOTSUPP: u32 = 10004;
pub const MNT3ERR_SERVERFAULT: u32 = 10006;

impl State {
    /// Dispatch one MOUNT procedure.
    pub fn mount(&mut self, procedure: u32, args: &[u8]) -> Vec<u8> {
        let mut r = Reader::new(args);
        match procedure {
            0 => crate::xdr::code(MNT3_OK),
            1 => {
                let path = r.string().unwrap_or_default();
                self.mnt(&path)
            }
            2 => {
                // DUMP: we do not track clients, and an empty list is truthful.
                let mut w = Writer::with_capacity(8);
                w.bool(false);
                w.bytes
            }
            3 => crate::xdr::code(MNT3_OK), // UMNT: nothing to undo, see above

            4 => {
                let _dir = r.string();
                let mut w = Writer::with_capacity(8);
                w.bool(false);
                w.bytes
            }
            5 => crate::xdr::code(MNT3_OK), // UMNTALL
            _ => crate::xdr::code(MNT3ERR_NOTSUPP),
        }
    }

    fn mnt(&mut self, path: &str) -> Vec<u8> {
        let mut w = Writer::with_capacity(64);
        if path.len() > MNTPATHLEN {
            return crate::xdr::code(MNT3ERR_NAMETOOLONG);
        }
        // Only the export itself is mountable. Accepting any path would let a client mount a
        // subtree and then walk up with "..", which the engine would resolve.
        if path != self.export {
            return crate::xdr::code(MNT3ERR_NOENT);
        }
        let root = self.volume.root_record();
        let handle = self.handles.intern("/", root);
        w.u32(MNT3_OK).opaque(&handle);
        w.u32(1).u32(AUTH_UNIX);
        w.bytes
    }
}
