//! `ferrite-nfs` — a loopback NFSv3 server over the Ferrite engine.
//!
//! Why this exists instead of the signed FSKit module we already build: see
//! `docs/adr/0005-loopback-nfs-instead-of-a-signed-module.md`. Short version — the module needs a
//! restricted entitlement and a paid Apple team, and without it the module builds, signs and cannot
//! load. NFSv3 over loopback needs no entitlement, no kernel extension and no reboot, and macOS
//! already has the client.
//!
//! The layering, bottom up:
//!
//! | module | what it owns |
//! |---|---|
//! | `xdr` | encoding, and the refusal of any length that outruns the buffer |
//! | `rpc` | record marking, call parsing, `AUTH_UNIX`, denial replies |
//! | `handles` | 12-byte file handles, generations, rename and delete tracking |
//! | `nfs` | the NFSv3 procedures, answered from `ferrite-core` |
//! | `mount` | the MOUNT program: one export, one root handle |
//! | `server` | TCP, one thread per connection, one mutex over the engine |
//!
//! Nothing here reads a device or a clock directly; every fact comes from the engine, which is what
//! keeps the whole thing testable without root and without a mounted volume.

pub mod handles;
pub mod mount;
pub mod nfs;
pub mod rpc;
pub mod server;
pub mod xdr;

pub use handles::HandleTable;
pub use nfs::State;
pub use server::{MOUNT_PROGRAM, MOUNT_VERSION, NFS_PROGRAM, NFS_VERSION, Server};

/// The `NAME_MAX` we advertise, and the one the engine actually accepts.
pub const NAME_MAX: u32 = 255;
