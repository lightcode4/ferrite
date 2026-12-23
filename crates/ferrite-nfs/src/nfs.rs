//! The NFSv3 program (100003, version 3), answered from the Ferrite engine.
//!
//! Shape of every handler: resolve the handle, ask the engine, encode a status plus the attributes
//! the reply shape demands. Two rules are structural rather than remembered:
//!
//! - A read-only mount refuses every mutating procedure *before* the engine is called, so a bug in
//!   the engine cannot become a write through a read-only mount.
//! - Errors become NFS status codes through one function, `status_of`, so `NOTDIR` vs `NOENT` is
//!   decided in a single place and a new error variant cannot be forgotten in one handler.

use ferrite_core::fs::{Entry, MountOptions, filetime_to_unix};
use ferrite_core::{Error, Volume};

use crate::handles::{HANDLE_LEN, HandleTable};
use crate::xdr::{Reader, Writer};

// Status codes (RFC 1813 §2.2).
pub const NFS3_OK: u32 = 0;
pub const NFS3ERR_PERM: u32 = 1;
pub const NFS3ERR_NOENT: u32 = 2;
pub const NFS3ERR_IO: u32 = 5;
pub const NFS3ERR_ACCES: u32 = 13;
pub const NFS3ERR_EXIST: u32 = 17;
pub const NFS3ERR_NOTDIR: u32 = 20;
pub const NFS3ERR_ISDIR: u32 = 21;
pub const NFS3ERR_INVAL: u32 = 22;
pub const NFS3ERR_FBIG: u32 = 27;
pub const NFS3ERR_NOSPC: u32 = 28;
pub const NFS3ERR_ROFS: u32 = 30;
pub const NFS3ERR_NAMETOOLONG: u32 = 63;
pub const NFS3ERR_NOTEMPTY: u32 = 66;
pub const NFS3ERR_STALE: u32 = 70;
pub const NFS3ERR_BADHANDLE: u32 = 10001;
pub const NFS3ERR_NOT_SYNC: u32 = 10002;
pub const NFS3ERR_BAD_COOKIE: u32 = 10003;
pub const NFS3ERR_NOTSUPP: u32 = 10004;
pub const NFS3ERR_TOOSMALL: u32 = 10005;
pub const NFS3ERR_SERVERFAULT: u32 = 10006;

// File types.
const NF3REG: u32 = 1;
const NF3DIR: u32 = 2;
const NF3LNK: u32 = 5;

/// Largest single READ/WRITE we advertise; the client will not ask for more.
pub const MAX_IO: u32 = 128 * 1024;

/// The named `$DATA` stream that keeps a sidecar's bytes on the file it belongs to (F-622).
///
/// `AFP_AfpInfo` is the name Apple's own NTFS driver uses for Finder metadata, so a disk written here
/// carries tags to a Mac that mounts it through NTFS-3G or Paragon, and Windows shows one file.
pub const SIDECAR_STREAM: &str = "AFP_AfpInfo";

/// Everything a request needs: the engine, how to present it, and the handle table.
pub struct State {
    pub volume: Volume,
    pub options: MountOptions,
    pub handles: HandleTable,
    pub read_only: bool,
    /// Shown as `fsid`, and it keeps two mounts of the same image distinct to the client.
    pub serial: u64,
    /// Where the volume is mounted, used only to name the export in `MOUNT` replies.
    pub export: String,
    /// AppleDouble sidecars the client created in this session (`._name`), by path.
    ///
    /// macOS writes one beside every file it creates, because NFSv3 has no extended attributes; see
    /// `sidecar_of`. They are answered here instead of being made into files, so a folder copy
    /// creates one NTFS file per file instead of two, and Windows never sees `._` junk (F-621).
    pub sidecars: std::collections::HashSet<String>,
    /// Sidecar bytes the client has written but not yet committed, by sidecar path (F-622).
    pub pending: std::collections::HashMap<String, Vec<u8>>,
}

impl State {
    /// End of session: flush the journal and clear the dirty flag, so the volume Windows opens next
    /// is closed rather than crashed.
    ///
    /// The NFS client gives us no unmount signal — macOS sends `MNT` and never `UMNT`, measured —
    /// so the trigger is our own shutdown (`Server::run` calls this when it stops). Dropping the
    /// process without it is a crash by design: the next open replays the journal.
    pub fn end_session(&mut self) -> std::result::Result<(), Error> {
        if self.read_only {
            return Ok(());
        }
        // Everything deferred becomes a promise before the session says goodbye (F-624).
        self.volume.sync()?;
        self.volume.set_dirty(false)?;
        if let Some(wal) = self.volume.wal() {
            wal.mark_closed()?;
        }
        Ok(())
    }

    pub fn new(volume: Volume, options: MountOptions, read_only: bool, export: String) -> Self {
        let serial = volume.info().map(|i| i.serial).unwrap_or(0);
        let root = volume.root_record();
        // NFSv3 asks for durability at COMMIT, not at every create (F-624). The journal record is
        // still written first, so a crash rolls back instead of needing a repair.
        volume.defer_metadata(!read_only);
        Self {
            volume,
            options,
            handles: HandleTable::with_root(root),
            read_only,
            serial,
            export,
            sidecars: std::collections::HashSet::new(),
            pending: std::collections::HashMap::new(),
        }
    }

    /// Is this the AppleDouble sidecar of another entry — `._name` beside `name`?
    ///
    /// macOS creates one for every file it creates, and writes the file's Finder metadata into it,
    /// because NFSv3 has nowhere else to put extended attributes. Stored as real files they double the
    /// number of creates in a folder copy and show up as `._name` junk when the same disk is opened on
    /// Windows. The name is the client's own convention, and it is unambiguous: a name of exactly `._`
    /// is not a sidecar, and the target must exist for one to make sense.
    fn sidecar_of(path: &str) -> Option<(&str, &str)> {
        let at = path.rfind('/')?;
        let (parent, name) = (&path[..at], &path[at + 1..]);
        let target = name.strip_prefix("._")?;
        if target.is_empty() {
            return None;
        }
        Some((parent, target))
    }

    /// `/a/b` + `c` → `/a/b/c`, and `/` + `c` → `/c`.
    fn joined(parent: &str, target: &str) -> String {
        if parent.is_empty() || parent == "/" {
            format!("/{target}")
        } else {
            format!("{parent}/{target}")
        }
    }

    /// The bytes a sidecar holds right now: what the client wrote in this session, else what the
    /// target's `AFP_AfpInfo` stream kept from an earlier one (F-622).
    fn sidecar_data(&self, path: &str) -> Vec<u8> {
        if let Some(bytes) = self.pending.get(path) {
            return bytes.clone();
        }
        let Some((parent, target)) = Self::sidecar_of(path) else {
            return Vec::new();
        };
        self.volume
            .get_xattr(&Self::joined(parent, target), SIDECAR_STREAM)
            .unwrap_or_default()
    }

    /// Does the client see this sidecar? While it is live in this session, or while its target
    /// carries stored metadata from an earlier one (F-622), so tags survive a remount.
    fn sidecar_present(&self, path: &str) -> bool {
        self.sidecars.contains(path) || !self.sidecar_data(path).is_empty()
    }

    /// A stand-in for a sidecar the client asked about: the target's identity, sized to the
    /// metadata it holds.
    ///
    /// The client uses the attributes only to size its cache of the metadata file, so the file id may
    /// be the target's and the size must be zero. Returning the target's own size would make Finder
    /// read `._name` as a copy of the file.
    fn sidecar_entry(&self, path: &str) -> Option<Entry> {
        let (parent, target) = Self::sidecar_of(path)?;
        let full = Self::joined(parent, target);
        let mut e = self.entry(&full).ok()?;
        e.name = path.rsplit('/').next().unwrap_or(&e.name).to_string();
        e.size = self.sidecar_data(path).len() as u64;
        e.alloc_size = e.size;
        e.is_dir = false;
        e.is_symlink = false;
        Some(e)
    }

    /// Dispatch one NFS procedure. `args` is the body after the procedure number.
    pub fn nfs(&mut self, procedure: u32, args: &[u8]) -> Vec<u8> {
        let mut r = Reader::new(args);
        match procedure {
            0 => crate::xdr::code(NFS3_OK), // NULL
            1 => self.getattr(&mut r),
            2 => self.setattr(&mut r),
            3 => self.lookup(&mut r),
            4 => self.access(&mut r),
            6 => self.read(&mut r),
            7 => self.write(&mut r),
            8 => self.create(&mut r, CreateKind::File),
            9 => self.create(&mut r, CreateKind::Dir),
            12 => self.remove(&mut r, CreateKind::File),
            13 => self.remove(&mut r, CreateKind::Dir),
            14 => self.rename(&mut r),
            16 => self.readdir(&mut r, false),
            17 => self.readdir(&mut r, true),
            18 => self.fsstat(&mut r),
            19 => self.fsinfo(&mut r),
            20 => self.pathconf(&mut r),
            21 => self.commit(&mut r),
            5 => self.readlink(&mut r),
            10 => self.symlink(&mut r),
            11 => fail(NFS3ERR_NOTSUPP), // MKNOD
            15 => self.link(&mut r),
            _ => fail(NFS3ERR_NOTSUPP),
        }
    }

    // ---- helpers -------------------------------------------------------------------------

    fn resolve(&mut self, r: &mut Reader<'_>) -> std::result::Result<(String, u64), u32> {
        let fh = r.opaque().ok_or(NFS3ERR_BADHANDLE)?;
        let handle = self.handles.resolve(fh).ok_or(NFS3ERR_STALE)?;
        Ok((handle.path, handle.record))
    }

    fn entry(&self, path: &str) -> ferrite_core::Result<Entry> {
        self.volume.lookup(path)
    }

    fn child(&self, dir: &str, name: &str) -> String {
        if dir == "/" {
            format!("/{name}")
        } else {
            format!("{dir}/{name}")
        }
    }

    fn post_attr(&self, path: &str) -> Writer {
        let mut w = Writer::with_capacity(96);
        match self.entry(path) {
            Ok(e) => {
                w.bool(true);
                self.fattr(&mut w, &e);
            }
            Err(_) => {
                w.bool(false);
            }
        }
        w
    }

    fn fattr(&self, w: &mut Writer, e: &Entry) {
        let posix = e.posix(&self.options);
        // The entry is already in hand, so its link count must come from its record, not from
        // resolving its path a second time: that resolution is what made every attribute reply
        // slower the fuller the directory got (F-618).
        let nlink = if e.is_dir {
            2
        } else {
            self.volume.nlink_of(e.record).unwrap_or(1)
        };
        let kind = if e.is_dir {
            NF3DIR
        } else if e.is_symlink {
            NF3LNK
        } else {
            NF3REG
        };
        w.u32(kind)
            .u32(posix.mode)
            .u32(nlink)
            .u32(posix.uid)
            .u32(posix.gid)
            .u64(e.size)
            .u64(e.alloc_size)
            .u64(0) // rdev: specdata3 is two u32s, written as one zero u64
            .u64(self.serial)
            .u64(e.record);
        self.nfstime(w, e.accessed);
        self.nfstime(w, e.modified);
        self.nfstime(w, e.created);
    }

    fn nfstime(&self, w: &mut Writer, filetime: u64) {
        let unix = filetime_to_unix(filetime);
        let secs = unix.clamp(0, u32::MAX as i64) as u32;
        w.u32(secs).u32(0);
    }

    fn wcc(&self, path: &str, before: Option<&Entry>) -> Writer {
        let mut w = Writer::with_capacity(128);
        match before {
            Some(e) => {
                w.bool(true);
                w.u64(e.size);
                self.nfstime(&mut w, e.modified);
                self.nfstime(&mut w, e.created);
            }
            None => {
                w.bool(false);
            }
        }
        let post = self.post_attr(path);
        w.bytes.extend_from_slice(&post.bytes);
        w
    }

    // ---- procedures ----------------------------------------------------------------------

    fn getattr(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        let mut w = Writer::with_capacity(128);
        // A sidecar is answered from memory, sized to the metadata it holds (F-621, F-622).
        if Self::sidecar_of(&path).is_some() {
            return match self.sidecar_entry(&path) {
                Some(e) if self.sidecar_present(&path) => {
                    w.u32(NFS3_OK);
                    self.fattr(&mut w, &e);
                    w.bytes
                }
                _ => fail(NFS3ERR_NOENT),
            };
        }
        match self.entry(&path) {
            Ok(e) => {
                // GETATTR3resok carries `fattr3` directly — no `post_op_attr` bool. Sending one
                // made the kernel read type==1 (regular file) and fail the mount with ENOTDIR;
                // our own test misread it the same way, which is why only a real client caught it.
                w.u32(NFS3_OK);
                self.fattr(&mut w, &e);
            }
            Err(e) => {
                return status_reply(&e, |w| {
                    let post = self.post_attr(&path);
                    w.bytes.extend_from_slice(&post.bytes);
                });
            }
        }
        w.bytes
    }

    fn lookup(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let (dir, _) = match self.resolve(r) {
            Ok(v) => v,
            Err(code) => return fail(code),
        };
        let name = match r.string() {
            Some(n) => n,
            None => return fail(NFS3ERR_INVAL),
        };
        let path = self.child(&dir, &name);
        // Sidecars are answered from the session's own table, not from the index (F-621).
        if Self::sidecar_of(&path).is_some() {
            let post = self.post_attr(&dir);
            return match self.sidecar_entry(&path) {
                Some(e) if self.sidecar_present(&path) => {
                    let fh = self.handles.intern(&path, e.record);
                    let mut w = Writer::with_capacity(160);
                    w.u32(NFS3_OK);
                    w.opaque(&fh);
                    w.bool(true);
                    self.fattr(&mut w, &e);
                    w.bytes.extend_from_slice(&post.bytes);
                    w.bytes
                }
                _ => {
                    let mut w = Writer::with_capacity(64);
                    w.u32(NFS3ERR_NOENT);
                    w.bytes.extend_from_slice(&post.bytes);
                    w.bytes
                }
            };
        }
        match self.entry(&path) {
            Ok(e) => {
                let fh = self.handles.intern(&path, e.record);
                let mut w = Writer::with_capacity(160);
                w.u32(NFS3_OK);
                // LOOKUP3resok carries a bare `nfs_fh3` (RFC 1813 §3.3.3): a lookup either returns
                // a handle or fails. Only CREATE and MKDIR use `post_op_fh3`, which can be empty on
                // success. Putting a bool here made the kernel read length=1 and send back a
                // four-byte handle, which is exactly the "RPC struct is bad" the mount showed.
                w.opaque(&fh);
                w.bool(true);
                self.fattr(&mut w, &e);
                let dirpost = self.post_attr(&dir);
                w.bytes.extend_from_slice(&dirpost.bytes);
                w.bytes
            }
            Err(e) => status_reply(&e, |w| {
                let post = self.post_attr(&dir);
                w.bytes.extend_from_slice(&post.bytes);
            }),
        }
    }

    fn access(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        let requested = r.u32().unwrap_or(0);
        let post = self.post_attr(&path);
        let mut w = Writer::with_capacity(160);
        let granted = if self.read_only {
            requested & !(0x0004 | 0x0010 | 0x0020) // MODIFY | EXTEND | DELETE
        } else {
            requested
        };
        w.u32(NFS3_OK);
        w.bytes.extend_from_slice(&post.bytes);
        w.u32(granted);
        w.bytes
    }

    fn read(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        let offset = r.u64().unwrap_or(0);
        let count = r.u32().unwrap_or(0).min(MAX_IO);
        // A sidecar reads back the metadata it holds — what the client wrote, or what the target's
        // named stream kept from an earlier session (F-621, F-622).
        if Self::sidecar_of(&path).is_some() {
            let mut w = Writer::with_capacity(224);
            w.u32(NFS3_OK).bool(true);
            match self.sidecar_entry(&path) {
                Some(e) => self.fattr(&mut w, &e),
                None => {
                    w.bool(false);
                }
            }
            let data = self.sidecar_data(&path);
            let start = (offset as usize).min(data.len());
            let len = (count as usize).min(data.len() - start);
            w.u32(len as u32);
            w.bool(true);
            w.opaque(&data[start..start + len]);
            return w.bytes;
        }
        let entry = match self.entry(&path) {
            Ok(e) => e,
            Err(e) => return status_reply(&e, |_| {}),
        };
        if entry.is_dir {
            return fail(NFS3ERR_ISDIR);
        }
        let size = entry.size;
        let want = count.min(size.saturating_sub(offset) as u32);
        let data = if want == 0 {
            Vec::new()
        } else {
            match self
                .volume
                .record(entry.record)
                .and_then(|rec| self.volume.read_record_range(&rec, offset, want as usize))
            {
                Ok(d) => d,
                Err(e) => return status_reply(&e, |_| {}),
            }
        };
        let mut w = Writer::with_capacity(data.len() + 128);
        w.u32(NFS3_OK).bool(true);
        self.fattr(&mut w, &entry);
        w.u32(data.len() as u32);
        w.bool(offset + data.len() as u64 >= size);
        w.opaque(&data);
        w.bytes
    }

    fn write(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        if self.read_only {
            return fail(NFS3ERR_ROFS);
        }
        let offset = r.u64().unwrap_or(0);
        let count = r.u32().unwrap_or(0).min(MAX_IO);
        let stable = r.u32().unwrap_or(0);
        let data = match r.opaque() {
            Some(d) if d.len() == count as usize => d.to_vec(),
            _ => return fail(NFS3ERR_INVAL),
        };
        let before = self.entry(&path).ok();
        if before.as_ref().is_some_and(|e| e.is_dir) {
            return fail(NFS3ERR_ISDIR);
        }
        // A sidecar's bytes are kept in memory and committed to the target's `AFP_AfpInfo` stream
        // (F-621, F-622): storing them as files is what made a folder copy create two files per
        // file, but dropping them loses Finder tags. The reply is `FILE_SYNC` because the bytes are
        // ours to keep; `commit` is where they land.
        if Self::sidecar_of(&path).is_some() {
            self.sidecars.insert(path.clone());
            let at = offset as usize;
            let held = self.sidecar_data(&path);
            let buf = self.pending.entry(path.clone()).or_insert(held);
            if buf.len() < at + data.len() {
                buf.resize(at + data.len(), 0);
            }
            buf[at..at + data.len()].copy_from_slice(&data);
            let mut w = Writer::with_capacity(160);
            w.u32(NFS3_OK);
            let wcc = self.wcc(&path, before.as_ref());
            w.bytes.extend_from_slice(&wcc.bytes);
            w.u32(data.len() as u32);
            w.u32(2);
            w.bytes.extend_from_slice(&self.serial.to_be_bytes());
            return w.bytes;
        }
        // `stable` is the client telling us what it needs before we answer (F-616):
        //   0 UNSTABLE — "the bytes are yours; I will send COMMIT before I care"
        //   1 DATA_SYNC / 2 FILE_SYNC — "on the platter before you reply"
        // Answering every 4 KiB UNSTABLE write with a journalled, flushed transaction measured
        // 2.2 MB/s through a mount, because that is a flush per RPC. So the two answers differ, and
        // the reply says which one the client got rather than claiming FILE_SYNC for both.
        let durable = stable != 0;
        let writer = if durable {
            ferrite_core::write::Writer::new(&self.volume)
        } else {
            ferrite_core::write::Writer::new_loose(&self.volume)
        };
        match writer.overwrite_at(&path, offset, &data) {
            Ok(()) => {
                let written = data.len() as u32;
                let mut w = Writer::with_capacity(160);
                w.u32(NFS3_OK);
                let wcc = self.wcc(&path, before.as_ref());
                w.bytes.extend_from_slice(&wcc.bytes);
                w.u32(written);
                w.u32(if durable { 2 } else { 0 });
                // The verifier: what a later COMMIT has to cover. The engine's own serial is enough
                // to notice a stale COMMIT from a previous mount of the same image.
                w.bytes.extend_from_slice(&self.serial.to_be_bytes());
                w.bytes
            }
            Err(e) => status_reply(&e, |w| {
                let wcc = self.wcc(&path, before.as_ref());
                w.bytes.extend_from_slice(&wcc.bytes);
            }),
        }
    }

    fn create(&mut self, r: &mut Reader<'_>, kind: CreateKind) -> Vec<u8> {
        if self.read_only {
            return fail(NFS3ERR_ROFS);
        }
        let (dir, _) = match self.resolve(r) {
            Ok(v) => v,
            Err(code) => return fail(code),
        };
        let name = match r.string() {
            Some(n) => n,
            None => return fail(NFS3ERR_INVAL),
        };
        let how = if kind == CreateKind::File {
            r.u32().unwrap_or(0)
        } else {
            0
        };
        // sattr3 is eleven u32s in the UNCHECKED/GUARDED shape; EXCLUSIVE is an 8-byte verifier.
        if kind == CreateKind::File && how == 2 {
            let _verf = r.fixed(8);
        } else if skip_sattr(r).is_err() {
            return fail(NFS3ERR_INVAL);
        }
        if std::env::var_os("FERRITE_NFS_TRACE3").is_some() {
            // Which name, and which of UNCHECKED(0)/GUARDED(1)/EXCLUSIVE(2) the client chose. macOS
            // has been seen sending two CREATEs for a single `: > file`, and this says whether the
            // second is a retry of the first or a different request.
            eprintln!("create: dir={dir} name={name:?} how={how} kind={kind:?}");
        }

        let path = self.child(&dir, &name);
        // A sidecar is remembered, not created: it is the client's private place for extended
        // attributes, and making it a file doubles the cost of every folder copy and leaves junk on
        // the Windows side (F-621).
        if Self::sidecar_of(&path).is_some() {
            if kind == CreateKind::Dir {
                return fail(NFS3ERR_INVAL);
            }
            self.sidecars.insert(path.clone());
            let e = match self.sidecar_entry(&path) {
                Some(e) => e,
                // No target to hang the attributes on: report the directory's own entry instead.
                None => match self.entry(&dir) {
                    Ok(e) => e,
                    Err(err) => return status_reply(&err, |_| {}),
                },
            };
            return self.dir_ok(&dir, &path, &e);
        }
        // `FERRITE_NFS_TRACE4=1` splits a create into its parts: the existence check, the engine's
        // own create, the re-read of the new entry and the reply. The engine's create measures 2.4 ms
        // on a file-backed volume while a whole NFS create measures 5.1 ms, so this split is the only
        // way to know which half to work on (F-620).
        let probe = std::env::var_os("FERRITE_NFS_TRACE4").is_some();
        let t_pre = std::time::Instant::now();
        let exists = self.entry(&path).is_ok();
        let pre = t_pre.elapsed();
        if exists {
            if kind == CreateKind::File && how != 1 {
                // UNCHECKED over an existing file is a success: open it as-is.
                let e = match self.entry(&path) {
                    Ok(e) => e,
                    Err(err) => return status_reply(&err, |_| {}),
                };
                return self.dir_ok(&dir, &path, &e);
            }
            return fail(NFS3ERR_EXIST);
        }

        let t_make = std::time::Instant::now();
        let outcome = match kind {
            CreateKind::File => self.volume.create_file(&dir, &name, &[]).map(|_| ()),
            CreateKind::Dir => self.volume.create_dir(&dir, &name).map(|_| ()),
        };
        let make = t_make.elapsed();
        if let Err(e) = &outcome {
            if std::env::var_os("FERRITE_NFS_TRACE3").is_some() {
                eprintln!("create failed: dir={dir} name={name:?} err={e:?}");
            }
        }
        match outcome {
            Ok(()) => {
                let t_back = std::time::Instant::now();
                let again = self.entry(&path);
                let back = t_back.elapsed();
                let t_reply = std::time::Instant::now();
                let reply = match again {
                    Ok(e) => self.dir_ok(&dir, &path, &e),
                    Err(err) => status_reply(&err, |_| {}),
                };
                if probe {
                    eprintln!(
                        "create split: name={name:?} exists={pre:?} engine={make:?} reread={back:?} reply={:?}",
                        t_reply.elapsed()
                    );
                }
                reply
            }
            Err(e) => status_reply(&e, |w| {
                let wcc = self.wcc(&dir, None);
                w.bytes.extend_from_slice(&wcc.bytes);
            }),
        }
    }

    fn dir_ok(&mut self, dir: &str, path: &str, e: &Entry) -> Vec<u8> {
        let fh = self.handles.intern(path, e.record);
        let mut w = Writer::with_capacity(200);
        w.u32(NFS3_OK);
        w.bool(true).opaque(&fh);
        w.bool(true);
        self.fattr(&mut w, e);
        let wcc = self.wcc(dir, None);
        w.bytes.extend_from_slice(&wcc.bytes);
        w.bytes
    }

    /// SYMLINK (F-612): write a reparse point, the way `ln -s` inside the mount asks for one.
    ///
    /// The engine stores a symlink as a file with no data and a `$REPARSE_POINT` attribute, which
    /// is what Windows reads as a link arrow. The client's `sattr3` is parsed and dropped: the
    /// attributes a reparse point carries are its own, and pretending to honour a mode would be
    /// worse than ignoring it.
    fn symlink(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        if self.read_only {
            return fail(NFS3ERR_ROFS);
        }
        let (dir, _) = match self.resolve(r) {
            Ok(v) => v,
            Err(code) => return fail(code),
        };
        let name = match r.string() {
            Some(n) => n,
            None => return fail(NFS3ERR_INVAL),
        };
        if skip_sattr(r).is_err() {
            return fail(NFS3ERR_INVAL);
        }
        let target = match r.string() {
            Some(t) => t,
            None => return fail(NFS3ERR_INVAL),
        };
        let path = self.child(&dir, &name);
        if self.entry(&path).is_ok() {
            return fail(NFS3ERR_EXIST);
        }
        match self.volume.create_symlink(&dir, &name, &target) {
            Ok(_) => match self.entry(&path) {
                Ok(e) => self.dir_ok(&dir, &path, &e),
                Err(err) => status_reply(&err, |_| {}),
            },
            Err(e) => status_reply(&e, |w| {
                let wcc = self.wcc(&dir, None);
                w.bytes.extend_from_slice(&wcc.bytes);
            }),
        }
    }

    fn remove(&mut self, r: &mut Reader<'_>, kind: CreateKind) -> Vec<u8> {
        if self.read_only {
            return fail(NFS3ERR_ROFS);
        }
        let (dir, _) = match self.resolve(r) {
            Ok(v) => v,
            Err(code) => return fail(code),
        };
        let name = match r.string() {
            Some(n) => n,
            None => return fail(NFS3ERR_INVAL),
        };
        let path = self.child(&dir, &name);
        // Removing a sidecar forgets it and drops the metadata it kept — deleting `._name` is how a
        // client removes tags, so the stream goes too (F-621, F-622).
        if Self::sidecar_of(&path).is_some() && self.sidecar_present(&path) {
            self.sidecars.remove(&path);
            self.pending.remove(&path);
            if let Some((parent, target)) = Self::sidecar_of(&path) {
                let full = Self::joined(parent, target);
                if self.volume.get_xattr(&full, SIDECAR_STREAM).is_ok() {
                    let _ = self.volume.remove_xattr(&full, SIDECAR_STREAM);
                }
            }
            let mut w = Writer::with_capacity(96);
            w.u32(NFS3_OK);
            let wcc = self.wcc(&dir, None);
            w.bytes.extend_from_slice(&wcc.bytes);
            return w.bytes;
        }
        let entry = match self.entry(&path) {
            Ok(e) => e,
            Err(e) => {
                return status_reply(&e, |w| {
                    let wcc = self.wcc(&dir, None);
                    w.bytes.extend_from_slice(&wcc.bytes);
                });
            }
        };
        if kind == CreateKind::Dir && !entry.is_dir {
            return fail(NFS3ERR_NOTDIR);
        }
        if kind == CreateKind::File && entry.is_dir {
            return fail(NFS3ERR_ISDIR);
        }
        let outcome = match kind {
            CreateKind::Dir => self.volume.remove_dir(&path),
            CreateKind::File => self.volume.unlink(&path),
        };
        match outcome {
            Ok(()) => {
                self.handles.note_removed(&path);
                let mut w = Writer::with_capacity(128);
                w.u32(NFS3_OK);
                let wcc = self.wcc(&dir, None);
                w.bytes.extend_from_slice(&wcc.bytes);
                w.bytes
            }
            Err(e) => status_reply(&e, |w| {
                let wcc = self.wcc(&dir, None);
                w.bytes.extend_from_slice(&wcc.bytes);
            }),
        }
    }

    fn rename(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        if self.read_only {
            return fail(NFS3ERR_ROFS);
        }
        let (from_dir, _) = match self.resolve(r) {
            Ok(v) => v,
            Err(code) => return fail(code),
        };
        let from_name = match r.string() {
            Some(n) => n,
            None => return fail(NFS3ERR_INVAL),
        };
        let (to_dir, _) = match self.resolve(r) {
            Ok(v) => v,
            Err(code) => return fail(code),
        };
        let to_name = match r.string() {
            Some(n) => n,
            None => return fail(NFS3ERR_INVAL),
        };
        let from = self.child(&from_dir, &from_name);
        let to = self.child(&to_dir, &to_name);
        match self.volume.rename(&from, &to) {
            Ok(()) => {
                self.handles.note_rename(&from, &to);
                let mut w = Writer::with_capacity(200);
                w.u32(NFS3_OK);
                let a = self.wcc(&from_dir, None);
                let b = self.wcc(&to_dir, None);
                w.bytes.extend_from_slice(&a.bytes);
                w.bytes.extend_from_slice(&b.bytes);
                w.bytes
            }
            Err(e) => status_reply(&e, |w| {
                let a = self.wcc(&from_dir, None);
                let b = self.wcc(&to_dir, None);
                w.bytes.extend_from_slice(&a.bytes);
                w.bytes.extend_from_slice(&b.bytes);
            }),
        }
    }

    /// READLINK (F-205): the recorded target of a Windows symlink or junction.
    ///
    /// A reparse point we do not understand is not a link and not an error: the engine refuses it
    /// with `Unsupported`, and the client is told `NFS3ERR_INVAL`, which is what `readlink(2)` on
    /// macOS turns into `EINVAL` — the same answer a non-link gives on a local filesystem.
    fn readlink(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        match self.volume.read_link(&path) {
            Ok(target) => {
                let mut w = Writer::with_capacity(200);
                w.u32(NFS3_OK);
                let post = self.post_attr(&path);
                w.bytes.extend_from_slice(&post.bytes);
                w.string(&target);
                w.bytes
            }
            Err(e) => {
                // Not a link is EINVAL, not "we don't do readlink": the procedure works, this entry
                // is simply not a link. `Unsupported` from the engine means exactly that.
                let code = match e {
                    Error::Unsupported(_) => NFS3ERR_INVAL,
                    other => status_of(&other),
                };
                let mut w = Writer::with_capacity(120);
                w.u32(code);
                let post = self.post_attr(&path);
                w.bytes.extend_from_slice(&post.bytes);
                w.bytes
            }
        }
    }

    /// LINK (F-205): a second name for an existing file, in the same volume.
    ///
    /// The link count in `fattr` comes from the record's own `$FILE_NAME` list, so a client that
    /// asks `stat` after this sees 2 rather than 1. A directory is refused, as NFSv3 requires.
    fn link(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        if self.read_only {
            return fail(NFS3ERR_ROFS);
        }
        let (existing, _) = match self.resolve(r) {
            Ok(v) => v,
            Err(code) => return fail(code),
        };
        let (dir, _) = match self.resolve(r) {
            Ok(v) => v,
            Err(code) => return fail(code),
        };
        let name = match r.string() {
            Some(n) => n,
            None => return fail(NFS3ERR_INVAL),
        };
        if name.is_empty() || name.contains('/') || name.contains('\0') {
            return fail(NFS3ERR_INVAL);
        }
        if matches!(self.entry(&existing), Ok(e) if e.is_dir) {
            return fail(NFS3ERR_ISDIR);
        }
        let new_path = self.child(&dir, &name);
        match self.volume.link(&existing, &new_path) {
            Ok(()) => {
                let mut w = Writer::with_capacity(200);
                w.u32(NFS3_OK);
                let file = self.post_attr(&new_path);
                w.bytes.extend_from_slice(&file.bytes);
                let dirwcc = self.wcc(&dir, None);
                w.bytes.extend_from_slice(&dirwcc.bytes);
                w.bytes
            }
            Err(e) => status_reply(&e, |w| {
                let file = self.post_attr(&existing);
                w.bytes.extend_from_slice(&file.bytes);
                let dirwcc = self.wcc(&dir, None);
                w.bytes.extend_from_slice(&dirwcc.bytes);
            }),
        }
    }

    fn readdir(&mut self, r: &mut Reader<'_>, plus: bool) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        let cookie = r.u64().unwrap_or(0);
        let _verf = r.fixed(8);
        let count = if plus {
            let _dircount = r.u32();
            r.u32().unwrap_or(4096)
        } else {
            r.u32().unwrap_or(4096)
        }
        .min(MAX_IO);

        let entry = match self.entry(&path) {
            Ok(e) => e,
            Err(e) => return status_reply(&e, |_| {}),
        };
        if !entry.is_dir {
            return fail(NFS3ERR_NOTDIR);
        }
        let mut entries = match self.volume.list(&path) {
            Ok(v) => v,
            Err(e) => return status_reply(&e, |_| {}),
        };
        entries.sort_by(|a, b| a.name.cmp(&b.name));

        let start = match cookie.checked_sub(1) {
            Some(0) | None => 0usize,
            Some(n) => n as usize,
        };
        if cookie != 0 && start > entries.len() {
            return fail(NFS3ERR_BAD_COOKIE);
        }

        let mut list = Writer::with_capacity(count as usize + 64);
        let mut used = 0usize;
        let mut index = start;
        while index < entries.len() {
            let e = &entries[index];
            let child = self.child(&path, &e.name);
            let fh = self.handles.intern(&child, e.record);
            let mut one = Writer::with_capacity(if plus { 220 } else { 40 });
            one.bool(true)
                .u64(e.record)
                .string(&e.name)
                .u64(index as u64 + 1);
            if plus {
                one.bool(true);
                self.fattr(&mut one, e);
                one.bool(true).opaque(&fh);
            }
            if used + one.bytes.len() > count as usize && used > 0 {
                break;
            }
            used += one.bytes.len();
            list.bytes.extend_from_slice(&one.bytes);
            index += 1;
        }
        list.bool(false); // end of list
        list.bool(index >= entries.len());

        let mut w = Writer::with_capacity(list.bytes.len() + 128);
        w.u32(NFS3_OK).bool(true);
        self.fattr(&mut w, &entry);
        w.raw_padded(&[0u8; 8]); // cookieverf
        w.bytes.extend_from_slice(&list.bytes);
        w.bytes
    }

    fn fsstat(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        let info = match self.volume.info() {
            Ok(i) => i,
            Err(e) => return status_reply(&e, |_| {}),
        };
        let free = info.free_bytes;
        let total = info.size_bytes;
        let mut w = Writer::with_capacity(200);
        w.u32(NFS3_OK);
        let post = self.post_attr(&path);
        w.bytes.extend_from_slice(&post.bytes);
        w.u64(total).u64(free).u64(free);
        // File counts are not tracked by the bitmap cheaply; report the record space instead of a
        // guess, and let `ffiles` be the free records the MFT bitmap actually knows.
        let records = info.record_capacity;
        w.u64(records).u64(0).u64(records);
        w.u32(0);
        w.bytes
    }

    fn fsinfo(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        let mut w = Writer::with_capacity(160);
        w.u32(NFS3_OK);
        let post = self.post_attr(&path);
        w.bytes.extend_from_slice(&post.bytes);
        w.u32(MAX_IO).u32(MAX_IO).u32(4096);
        w.u32(MAX_IO).u32(MAX_IO).u32(4096);
        w.u32(32 * 1024);
        w.u64(1 << 62);
        w.u32(0).u32(1); // time_delta: one second
        // FSF3_LINK and FSF3_SYMLINK are both on: hard links work, and a symlink is a reparse
        // point the engine can now write (F-612), so `ln -s` inside the mount works.
        w.u32(0x0001 | 0x0002 | 0x0008 | 0x0010 | 0x0020 | 0x0040 | 0x0080);
        w.bytes
    }

    fn pathconf(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        let mut w = Writer::with_capacity(96);
        w.u32(NFS3_OK);
        let post = self.post_attr(&path);
        w.bytes.extend_from_slice(&post.bytes);
        w.u32(1023) // linkmax: one record can carry many $FILE_NAME entries (F-205)
            .u32(255)
            .bool(true) // no_trunc
            .bool(true) // chown_restricted: ownership is presentation, never written
            .bool(true) // case_insensitive: NTFS folds through $UpCase (INV-6)
            .bool(true); // case_preserving
        w.bytes
    }

    fn commit(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        let _offset = r.u64();
        let _count = r.u32();
        // Committing a sidecar is where its bytes become durable: they go into the target's
        // `AFP_AfpInfo` named stream, replacing what was there (F-622). Identical bytes are left
        // alone, so a client that commits repeatedly does not pay for it repeatedly.
        if Self::sidecar_of(&path).is_some() {
            let _ = self.volume.sync();
            if let Some(bytes) = self.pending.remove(&path) {
                if let Some((parent, target)) = Self::sidecar_of(&path) {
                    let full = Self::joined(parent, target);
                    let already = self
                        .volume
                        .get_xattr(&full, SIDECAR_STREAM)
                        .unwrap_or_default();
                    if !bytes.is_empty() && bytes != already {
                        let stored = self.volume.set_xattr(&full, SIDECAR_STREAM, &bytes);
                        if std::env::var_os("FERRITE_NFS_TRACE3").is_some() {
                            eprintln!(
                                "sidecar stored: {} bytes={} into {:?} {}",
                                full,
                                bytes.len(),
                                SIDECAR_STREAM,
                                if stored.is_ok() { "ok" } else { "failed" }
                            );
                        }
                        if let Err(e) = stored {
                            self.pending.insert(path.clone(), bytes);
                            return status_reply(&e, |w| {
                                let wcc = self.wcc(&path, None);
                                w.bytes.extend_from_slice(&wcc.bytes);
                            });
                        }
                    }
                }
            }
            self.sidecars.insert(path.clone());
            let mut w = Writer::with_capacity(128);
            w.u32(NFS3_OK);
            let wcc = self.wcc(&path, None);
            w.bytes.extend_from_slice(&wcc.bytes);
            w.raw_padded(&[0u8; 8]);
            return w.bytes;
        }
        match self.volume.sync() {
            Ok(()) => {
                let mut w = Writer::with_capacity(128);
                w.u32(NFS3_OK);
                let wcc = self.wcc(&path, None);
                w.bytes.extend_from_slice(&wcc.bytes);
                w.raw_padded(&[0u8; 8]);
                w.bytes
            }
            Err(e) => status_reply(&e, |w| {
                let wcc = self.wcc(&path, None);
                w.bytes.extend_from_slice(&wcc.bytes);
            }),
        }
    }

    fn setattr(&mut self, r: &mut Reader<'_>) -> Vec<u8> {
        let path = match self.resolve(r) {
            Ok((p, _)) => p,
            Err(code) => return fail(code),
        };
        if self.read_only {
            return fail(NFS3ERR_ROFS);
        }
        let before = self.entry(&path).ok();
        // A sidecar can be truncated, and that is the client discarding metadata it wrote (F-622).
        if Self::sidecar_of(&path).is_some() {
            let sattr = match parse_sattr(r) {
                Some(s) => s,
                None => return fail(NFS3ERR_INVAL),
            };
            if let Some(size) = sattr.size {
                let mut buf = self.sidecar_data(&path);
                buf.resize(size as usize, 0);
                self.pending.insert(path.clone(), buf);
            }
            let mut w = Writer::with_capacity(96);
            w.u32(NFS3_OK);
            let wcc = self.wcc(&path, before.as_ref());
            w.bytes.extend_from_slice(&wcc.bytes);
            return w.bytes;
        }
        let sattr = match parse_sattr(r) {
            Some(s) => s,
            None => return fail(NFS3ERR_INVAL),
        };
        // The `sattrguard3` that follows is advisory: it says "apply this only if the ctime is still
        // what I saw". We are the only writer of this volume and every mutation goes through one
        // mutex, so the condition cannot have changed under the client. It is not parsed, because
        // macOS writes a `2` in its `bool` — measured on a live mount, and a strict bool would fail
        // every SETATTR the Finder makes.

        // A size is the one thing here that is ours to act on. Everything else a client can ask
        // for is either presentation (mode, owner) or not implemented yet (times beyond what a
        // write updates): saying OK without doing it would be a lie, saying ROFS would break `mv`,
        // so those are accepted and change nothing.
        if let Some(size) = sattr.size {
            if let Err(e) = self.volume.truncate(&path, size) {
                return status_reply(&e, |w| {
                    let wcc = self.wcc(&path, before.as_ref());
                    w.bytes.extend_from_slice(&wcc.bytes);
                });
            }
        }
        let mut w = Writer::with_capacity(128);
        w.u32(NFS3_OK);
        let wcc = self.wcc(&path, before.as_ref());
        w.bytes.extend_from_slice(&wcc.bytes);
        w.bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreateKind {
    File,
    Dir,
}

fn fail(status: u32) -> Vec<u8> {
    crate::xdr::code(status)
}

/// A status reply that lets the caller append the shape's obligatory tail.
fn status_reply<F: FnOnce(&mut Writer)>(e: &Error, tail: F) -> Vec<u8> {
    let mut w = Writer::with_capacity(160);
    w.u32(status_of(e));
    tail(&mut w);
    w.bytes
}

/// The one place an engine error becomes an NFS status.
pub fn status_of(e: &Error) -> u32 {
    match e {
        Error::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => NFS3ERR_ACCES,
        Error::Io(_) => NFS3ERR_IO,
        Error::Corrupt(_) | Error::Fault { .. } => NFS3ERR_IO,
        Error::NotFound => NFS3ERR_NOENT,
        Error::NotDir => NFS3ERR_NOTDIR,
        Error::NotEmpty => NFS3ERR_NOTEMPTY,
        Error::InvalidArg(_) => NFS3ERR_INVAL,
        Error::ReadOnly => NFS3ERR_ROFS,
        Error::NoSpace => NFS3ERR_NOSPC,
        Error::Unsupported(_) => NFS3ERR_NOTSUPP,
        Error::Refused(_) => NFS3ERR_ACCES,
    }
}

/// The attributes a client may set, decoded from `sattr3`. Unset fields are `None`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SetAttrs {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<u32>,
    pub mtime: Option<u32>,
}

fn skip_sattr(r: &mut Reader<'_>) -> std::result::Result<(), ()> {
    parse_sattr(r).map(|_| ()).ok_or(())
}

/// `sattr3` is eleven u32s: three `(set, value)` pairs, a size, and two `set_it` time unions.
fn parse_sattr(r: &mut Reader<'_>) -> Option<SetAttrs> {
    // Deliberately forgiving about what is *missing*. macOS sends a `sattr3` that stops after the
    // four "set?" booleans when it has no times to give (CREATE arrives with 16 bytes, not 24), and
    // a strict parser answers every create with INVAL. Times that are absent mean DONT_CHANGE, and
    // a `set_it` value we do not know is treated the same way rather than as a protocol error:
    // nothing here can corrupt a volume, and refusing the whole call would.
    let mut out = SetAttrs::default();
    if r.bool().unwrap_or(false) {
        out.mode = r.u32();
    }
    if r.bool().unwrap_or(false) {
        out.uid = r.u32();
    }
    if r.bool().unwrap_or(false) {
        out.gid = r.u32();
    }
    if r.bool().unwrap_or(false) {
        out.size = r.u64();
    }
    for which in 0..2 {
        let Some(kind) = r.u32() else {
            break;
        };
        if kind == 1 {
            let secs = r.u32();
            let _nsec = r.u32();
            if which == 0 {
                out.atime = secs;
            } else {
                out.mtime = secs;
            }
        }
    }
    Some(out)
}

/// A file handle for the `MOUNT` reply is the same twelve bytes the NFS program issues.
pub const MOUNT_HANDLE_LEN: usize = HANDLE_LEN;
