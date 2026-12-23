//! Ferrite — our own NTFS engine, `ferrite-core`.
//!
//! Part 1 scope: read-only. Boot sector, `$MFT`, attribute/runlist parsing, `$UpCase`,
//! directory index traversal, file reads (including sparse and LZNT1-compressed data),
//! and an image builder used for fixtures (`mkfs`).
//!
//! Anything that needs Apple frameworks (FSKit, DiskArbitration, errno mapping) lives in
//! `ferrite-bridge` / the app, never here — see `AGENTS.md` §3.

pub mod attr;
pub mod blockdev;
pub mod boot;
pub mod campaign;
pub mod checkpoint;
pub mod diag;
pub mod error;
pub mod fs;
pub mod host;
pub mod index;
pub mod journal;
pub mod lznt1;
pub mod mft;
pub mod name;
pub mod repair;
pub mod reparse;
pub mod runlist;
pub mod txn;
pub mod upcase;
pub mod verify;
pub mod volume;
pub mod write;

pub mod mkfs;

pub use error::{Error, Result};
pub use volume::{Refusal, Volume, VolumeInfo, WritePolicy};
