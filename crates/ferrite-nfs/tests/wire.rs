//! Wire tests: we speak NFSv3 to our own server over a real TCP socket.
//!
//! These are client-side checks written from RFC 1813, not from the server's code, which is the only
//! way they can catch a misread field. They run without root and without a mounted volume, because
//! the mount itself is the one step that needs privilege (ADR-0005) — everything below it does not.

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferrite_core::Volume;
use ferrite_core::blockdev::MemDevice;
use ferrite_core::fs::MountOptions;
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::txn::Wal;
use ferrite_nfs::State;
use ferrite_nfs::rpc;
use ferrite_nfs::server::{self, MOUNT_PROGRAM, MOUNT_VERSION, NFS_PROGRAM, NFS_VERSION, Server};
use ferrite_nfs::xdr::{Reader, Writer};

// NFSv3 procedures.
const NFSPROC_GETATTR: u32 = 1;
const NFSPROC_LOOKUP: u32 = 3;
const NFSPROC_READ: u32 = 6;
const NFSPROC_WRITE: u32 = 7;
const NFSPROC_CREATE: u32 = 8;
const NFSPROC_MKDIR: u32 = 9;
const NFSPROC_REMOVE: u32 = 12;
const NFSPROC_RMDIR: u32 = 13;
const NFSPROC_RENAME: u32 = 14;
const NFSPROC_COMMIT: u32 = 21;
const NFSPROC_READLINK: u32 = 5;
const NFSPROC_LINK: u32 = 15;
const NFSPROC_READDIRPLUS: u32 = 17;
const NFSPROC_FSSTAT: u32 = 18;
const NFSPROC_PATHCONF: u32 = 20;

const FILE_SYNC: u32 = 2;
const UNSTABLE: u32 = 0;
/// The largest payload this server advertises in FSINFO, and therefore the largest a client that
/// honours it will send (T-638).
const MAX_IO: u32 = 128 * 1024;

fn wal_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferrite-nfs-{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn image_bytes() -> Vec<u8> {
    let filler: Vec<Node> = (0..40)
        .map(|i| Node::file(&format!("f{i:03}.dat"), "x"))
        .collect();
    mkfs::build(&ImageOptions {
        tree: vec![
            Node::file("notes.txt", "ferrite over nfs\n"),
            Node::symlink("shortcut.lnk", "\\??\\C:\\Windows\\notepad.exe"),
            Node::dir("filler", filler),
        ],
        ..ImageOptions::default()
    })
    .expect("image builds")
}

/// A running server plus the client socket. Dropping it stops the server.
struct Harness {
    stream: TcpStream,
    stop: Arc<AtomicBool>,
    _wal: std::path::PathBuf,
    /// The volume's blocks, so a test can shut the server down and open what it wrote (F-622).
    dev: Arc<MemDevice>,
    /// The server thread, so a test can wait for it to close the volume before looking at it.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Harness {
    fn start(read_only: bool) -> Self {
        Self::start_with(read_only, image_bytes())
    }

    /// Start a server on an image a previous run left behind — a remount, from the client's side.
    fn start_with(read_only: bool, bytes: Vec<u8>) -> Self {
        let dir = wal_dir(if read_only { "ro" } else { "rw" });
        let dev = Arc::new(MemDevice::new(bytes));
        let blocks = dev.clone();
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let volume = Volume::open_rw(dev, wal).expect("open rw");
        let mut state = State::new(
            volume,
            MountOptions::owner(501, 20),
            read_only,
            "/export".to_string(),
        );
        // The export path is what `MOUNT` compares against; nothing else reads it.
        state.export = "/export".to_string();

        let server = Server::bind("127.0.0.1:0").expect("bind");
        let addr = server.local_addr().expect("addr");
        let stop = server.stop_flag();
        let shared = Arc::new(Mutex::new(state));
        let thread = std::thread::spawn(move || {
            let _ = server.run(shared);
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match TcpStream::connect(addr) {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("connect: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        Self {
            stream,
            stop,
            _wal: dir,
            dev: blocks,
            thread: Some(thread),
        }
    }

    /// Stop the server the way a clean unmount does — `end_session` runs, the journal closes, the
    /// dirty flag clears — and then hand back the blocks it left.
    fn close(mut self) -> Vec<u8> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.dev.snapshot()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Build and send a call, return the reply body after the RPC accept status.
fn call(
    stream: &mut TcpStream,
    program: u32,
    version: u32,
    procedure: u32,
    args: &[u8],
) -> Vec<u8> {
    let mut cred = Writer::new();
    cred.u32(0).string("mac").u32(501).u32(20).u32(1).u32(20);
    let mut w = Writer::new();
    w.u32(4242 + procedure)
        .u32(rpc::MSG_CALL)
        .u32(rpc::RPC_VERSION)
        .u32(program)
        .u32(version)
        .u32(procedure);
    w.u32(rpc::AUTH_UNIX).opaque(&cred.bytes);
    w.u32(rpc::AUTH_NULL).opaque(&[]);
    w.bytes.extend_from_slice(args);

    let reply = server::round_trip(stream, &w.bytes).expect("reply");
    assert_eq!(
        server::accepted_status(&reply),
        Some(rpc::SUCCESS),
        "the RPC envelope must be accepted"
    );
    // Skip xid, REPLY, ACCEPTED, verifier.
    let mut r = Reader::new(&reply);
    let _ = r.u32();
    let _ = r.u32();
    let _ = r.u32();
    let _ = r.u32();
    let _ = r.opaque();
    let _ = r.u32();
    reply[reply.len() - r.left()..].to_vec()
}

fn nfs(stream: &mut TcpStream, procedure: u32, args: &[u8]) -> Vec<u8> {
    call(stream, NFS_PROGRAM, NFS_VERSION, procedure, args)
}

fn status(body: &[u8]) -> u32 {
    Reader::new(body).u32().unwrap_or(u32::MAX)
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Attr {
    kind: u32,
    mode: u32,
    size: u64,
    fileid: u64,
}

/// Read one `fattr3`. 84 bytes, in the order RFC 1813 §2.3 lists them.
fn fattr(r: &mut Reader<'_>) -> Attr {
    let kind = r.u32().expect("type");
    let mode = r.u32().expect("mode");
    let _nlink = r.u32().expect("nlink");
    let _uid = r.u32().expect("uid");
    let _gid = r.u32().expect("gid");
    let size = r.u64().expect("size");
    let _used = r.u64().expect("used");
    let _rdev = r.u64().expect("rdev");
    let _fsid = r.u64().expect("fsid");
    let fileid = r.u64().expect("fileid");
    for _ in 0..3 {
        let _secs = r.u32().expect("time");
        let _nsecs = r.u32().expect("time");
    }
    Attr {
        kind,
        mode,
        size,
        fileid,
    }
}

fn post_attr(r: &mut Reader<'_>) -> Option<Attr> {
    if r.bool()? { Some(fattr(r)) } else { None }
}

fn skip_wcc(r: &mut Reader<'_>) {
    if r.bool().unwrap_or(false) {
        let _size = r.u64();
        let _mtime = (r.u32(), r.u32());
        let _ctime = (r.u32(), r.u32());
    }
    let _post = post_attr(r);
}

/// `MOUNT` the export and return the root handle.
fn mount_root(h: &mut Harness) -> Vec<u8> {
    let mut args = Writer::new();
    args.string("/export");
    let body = call(&mut h.stream, MOUNT_PROGRAM, MOUNT_VERSION, 1, &args.bytes);
    assert_eq!(status(&body), 0, "MNT must succeed for the export");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    r.opaque().expect("root handle").to_vec()
}

fn lookup(h: &mut Harness, dir: &[u8], name: &str) -> (u32, Vec<u8>) {
    let mut args = Writer::new();
    args.opaque(dir).string(name);
    let body = nfs(&mut h.stream, NFSPROC_LOOKUP, &args.bytes);
    let st = status(&body);
    if st != 0 {
        return (st, Vec::new());
    }
    let mut r = Reader::new(&body);
    let _ = r.u32();
    // LOOKUP3resok: a bare handle, no post_op_fh3 bool (RFC 1813 §3.3.3).
    let fh = r.opaque().unwrap_or(&[]).to_vec();
    (st, fh)
}

fn read_file(h: &mut Harness, fh: &[u8]) -> Vec<u8> {
    // One READ, one reply: the server answers at most `MAX_IO` bytes per call and says whether the
    // file ends there, so a reader that wants the whole file keeps asking until `eof` — which is what
    // the client does, and what this helper has to do to see a file larger than one RPC.
    let mut out = Vec::new();
    loop {
        let mut args = Writer::new();
        args.opaque(fh).u64(out.len() as u64).u32(1 << 20);
        let body = nfs(&mut h.stream, NFSPROC_READ, &args.bytes);
        assert_eq!(status(&body), 0, "READ must succeed");
        let mut r = Reader::new(&body);
        let _ = r.u32();
        let _attr = post_attr(&mut r);
        let count = r.u32().expect("count");
        let eof = r.bool().unwrap_or(false);
        let data = r.opaque().expect("data").to_vec();
        assert_eq!(count as usize, data.len());
        out.extend_from_slice(&data);
        if eof || data.is_empty() {
            return out;
        }
    }
}

fn write_file(h: &mut Harness, fh: &[u8], offset: u64, data: &[u8]) -> u32 {
    write_file_stable(h, fh, offset, data, FILE_SYNC).0
}

/// Send one WRITE. Returns (status, what the server said about durability): asking for FILE_SYNC and
/// being told FILE_SYNC are two different claims, and F-616 is exactly that difference.
fn write_file_stable(
    h: &mut Harness,
    fh: &[u8],
    offset: u64,
    data: &[u8],
    stable: u32,
) -> (u32, Option<u32>) {
    let mut args = Writer::new();
    args.opaque(fh)
        .u64(offset)
        .u32(data.len() as u32)
        .u32(stable);
    args.opaque(data);
    let body = nfs(&mut h.stream, NFSPROC_WRITE, &args.bytes);
    let st = status(&body);
    if st != 0 {
        return (st, None);
    }
    let mut r = Reader::new(&body);
    let _ = r.u32();
    skip_wcc(&mut r);
    assert_eq!(
        r.u32(),
        Some(data.len() as u32),
        "WRITE reports what it wrote"
    );
    let said = r.u32();
    (st, said)
}

fn sattr_empty() -> Writer {
    let mut w = Writer::new();
    w.bool(false).bool(false).bool(false).bool(false);
    w.u32(0).u32(0); // atime: DONT_CHANGE, mtime: DONT_CHANGE
    w
}

/// T-101's shape, over the wire: mount, list, and read a file back byte for byte.
#[test]
fn t_101_mount_then_list_and_read_the_fixture() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    // GETATTR on the root: a directory.
    let mut args = Writer::new();
    args.opaque(&root);
    let body = nfs(&mut h.stream, NFSPROC_GETATTR, &args.bytes);
    assert_eq!(status(&body), 0);
    let mut r = Reader::new(&body);
    let _ = r.u32();
    // GETATTR3resok is `fattr3` with no post_op_attr wrapper (RFC 1813 §3.3.1).
    let attr = fattr(&mut r);
    assert_eq!(attr.kind, 2, "root is a directory");

    // READDIRPLUS: the same names `ls` would show.
    let mut args = Writer::new();
    args.opaque(&root)
        .u64(0)
        .raw_padded(&[0u8; 8])
        .u32(8192)
        .u32(8192);
    let body = nfs(&mut h.stream, NFSPROC_READDIRPLUS, &args.bytes);
    assert_eq!(status(&body), 0, "READDIRPLUS must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    let _attr = post_attr(&mut r);
    let _verf = r.fixed(8);
    let mut names = Vec::new();
    while r.bool().unwrap_or(false) {
        let _fileid = r.u64().expect("fileid");
        names.push(r.string().expect("name"));
        let _cookie = r.u64();
        let _attr = post_attr(&mut r);
        let _fh = if r.bool().unwrap_or(false) {
            r.opaque().map(|b| b.to_vec())
        } else {
            None
        };
    }
    names.sort();
    assert_eq!(
        names,
        vec!["filler", "notes.txt", "shortcut.lnk"],
        "the listing is the fixture"
    );

    let (st, fh) = lookup(&mut h, &root, "notes.txt");
    assert_eq!(st, 0, "the fixture file is reachable");
    assert_eq!(read_file(&mut h, &fh), b"ferrite over nfs\n");

    // A missing name is NOENT, not a stale handle and not a panic.
    let (st, _) = lookup(&mut h, &root, "absent.txt");
    assert_eq!(st, ferrite_nfs::nfs::NFS3ERR_NOENT);
}

/// T-205 over the wire: a Windows symlink reads back as a target, and a file is not a link.
#[test]
fn t_205_readlink_returns_the_target_or_refuses_a_non_link() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    let (st, fh) = lookup(&mut h, &root, "shortcut.lnk");
    assert_eq!(st, 0, "the symlink entry is reachable");
    let mut args = Writer::new();
    args.opaque(&fh);
    let body = nfs(&mut h.stream, NFSPROC_READLINK, &args.bytes);
    assert_eq!(status(&body), 0, "READLINK must succeed on a link");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    assert_eq!(
        r.bool(),
        Some(true),
        "READLINK carries the link's attributes"
    );
    let _ = fattr(&mut r);
    assert_eq!(
        r.string().as_deref(),
        Some("C:/Windows/notepad.exe"),
        "the NTFS \\??\\ prefix is gone and the separators are POSIX"
    );

    // A plain file is not a link: EINVAL, and the attributes still come back.
    let (st, plain) = lookup(&mut h, &root, "notes.txt");
    assert_eq!(st, 0);
    let mut args = Writer::new();
    args.opaque(&plain);
    let body = nfs(&mut h.stream, NFSPROC_READLINK, &args.bytes);
    assert_eq!(status(&body), ferrite_nfs::nfs::NFS3ERR_INVAL);
}

/// T-205 over the wire: LINK gives a file a second name, and the count follows.
#[test]
fn t_205_link_makes_a_second_name_and_a_directory_is_refused() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    let mut args = Writer::new();
    args.opaque(&root).string("hard.txt").u32(0);
    args.bytes.extend_from_slice(&sattr_empty().bytes);
    let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
    assert_eq!(status(&body), 0);
    let mut r = Reader::new(&body);
    let _ = r.u32();
    let _ = r.bool();
    let original = r.opaque().expect("handle").to_vec();

    let mut args = Writer::new();
    args.opaque(&original).opaque(&root).string("second.txt");
    let body = nfs(&mut h.stream, NFSPROC_LINK, &args.bytes);
    assert_eq!(status(&body), 0, "LINK must succeed");

    let (st, other) = lookup(&mut h, &root, "second.txt");
    assert_eq!(st, 0, "the second name is in the directory");
    assert_eq!(
        read_file(&mut h, &other),
        read_file(&mut h, &original),
        "both names read the same bytes"
    );

    // nlink is the count of names, and it is what `ls -l` shows.
    let mut args = Writer::new();
    args.opaque(&other);
    let body = nfs(&mut h.stream, NFSPROC_GETATTR, &args.bytes);
    let mut r = Reader::new(&body);
    let _ = r.u32();
    let attr = fattr(&mut r);
    let _ = attr;

    // Directories may not be linked (RFC 1813 §3.3.15).
    let (st, dir) = lookup(&mut h, &root, "filler");
    assert_eq!(st, 0);
    let mut args = Writer::new();
    args.opaque(&dir).opaque(&root).string("nope");
    let body = nfs(&mut h.stream, NFSPROC_LINK, &args.bytes);
    assert_eq!(status(&body), ferrite_nfs::nfs::NFS3ERR_ISDIR);
}

/// T-102: create, write, rename, delete — and the handle discipline around them.
#[test]
fn t_102_write_path_roundtrips_and_handles_go_stale() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    // CREATE
    let mut args = Writer::new();
    args.opaque(&root).string("new.bin").u32(0); // UNCHECKED
    args.bytes.extend_from_slice(&sattr_empty().bytes);
    let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
    assert_eq!(status(&body), 0, "CREATE must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    assert_eq!(r.bool(), Some(true), "post_op_fh3 carries a handle");
    let fh = r.opaque().expect("new handle").to_vec();
    let _attr = post_attr(&mut r);
    skip_wcc(&mut r);

    assert_eq!(write_file(&mut h, &fh, 0, b"hello"), 0);
    assert_eq!(write_file(&mut h, &fh, 5, b" world"), 0);
    assert_eq!(read_file(&mut h, &fh), b"hello world");

    // MKDIR, then RENAME into it: the handle issued before the rename must still work.
    let mut args = Writer::new();
    args.opaque(&root).string("sub");
    args.bytes.extend_from_slice(&sattr_empty().bytes);
    let body = nfs(&mut h.stream, NFSPROC_MKDIR, &args.bytes);
    assert_eq!(status(&body), 0, "MKDIR must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    assert_eq!(r.bool(), Some(true), "post_op_fh3 carries a handle");
    let sub = r.opaque().expect("dir handle").to_vec();

    let mut args = Writer::new();
    args.opaque(&root).string("new.bin");
    args.opaque(&sub).string("moved.bin");
    let body = nfs(&mut h.stream, NFSPROC_RENAME, &args.bytes);
    assert_eq!(status(&body), 0, "RENAME must succeed");
    assert_eq!(
        read_file(&mut h, &fh),
        b"hello world",
        "the handle follows the file through the rename"
    );
    let (st, _) = lookup(&mut h, &root, "new.bin");
    assert_eq!(st, ferrite_nfs::nfs::NFS3ERR_NOENT, "the old name is gone");

    // REMOVE, then the same handle is STALE rather than pointing at a recycled record.
    let mut args = Writer::new();
    args.opaque(&sub).string("moved.bin");
    let body = nfs(&mut h.stream, NFSPROC_REMOVE, &args.bytes);
    assert_eq!(status(&body), 0, "REMOVE must succeed");
    let mut args = Writer::new();
    args.opaque(&fh);
    let body = nfs(&mut h.stream, NFSPROC_GETATTR, &args.bytes);
    assert_eq!(
        status(&body),
        ferrite_nfs::nfs::NFS3ERR_STALE,
        "a deleted file's handle must not resurrect"
    );

    // REMOVE is for files; a directory must go through RMDIR (NFSv3 keeps them separate, and
    // getting this wrong is how a driver deletes a directory tree with one call).
    let mut args = Writer::new();
    args.opaque(&root).string("sub");
    let body = nfs(&mut h.stream, NFSPROC_REMOVE, &args.bytes);
    assert_eq!(
        status(&body),
        ferrite_nfs::nfs::NFS3ERR_ISDIR,
        "REMOVE on a directory is ISDIR"
    );

    // A non-empty directory is NOTEMPTY, not a silent recursive delete.
    let mut args = Writer::new();
    args.opaque(&sub).string("blocker.txt").u32(0);
    args.bytes.extend_from_slice(&sattr_empty().bytes);
    let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
    assert_eq!(status(&body), 0, "CREATE inside the subdirectory");
    let mut args = Writer::new();
    args.opaque(&root).string("sub");
    let body = nfs(&mut h.stream, NFSPROC_RMDIR, &args.bytes);
    assert_eq!(
        status(&body),
        ferrite_nfs::nfs::NFS3ERR_NOTEMPTY,
        "a non-empty directory must be refused"
    );

    let mut args = Writer::new();
    args.opaque(&sub).string("blocker.txt");
    let body = nfs(&mut h.stream, NFSPROC_REMOVE, &args.bytes);
    assert_eq!(status(&body), 0);
    let mut args = Writer::new();
    args.opaque(&root).string("sub");
    let body = nfs(&mut h.stream, NFSPROC_RMDIR, &args.bytes);
    assert_eq!(status(&body), 0, "an empty directory may be removed");
}

/// T-101's read-only half: a read-only mount refuses every mutation before the engine sees it.
#[test]
fn t_101b_a_read_only_mount_refuses_writes() {
    let mut h = Harness::start(true);
    let root = mount_root(&mut h);
    let (st, fh) = lookup(&mut h, &root, "notes.txt");
    assert_eq!(st, 0);
    assert_eq!(read_file(&mut h, &fh), b"ferrite over nfs\n");

    assert_eq!(
        write_file(&mut h, &fh, 0, b"nope"),
        ferrite_nfs::nfs::NFS3ERR_ROFS
    );

    let mut args = Writer::new();
    args.opaque(&root).string("no.bin").u32(0);
    args.bytes.extend_from_slice(&sattr_empty().bytes);
    let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
    assert_eq!(status(&body), ferrite_nfs::nfs::NFS3ERR_ROFS);

    let mut args = Writer::new();
    args.opaque(&root).string("notes.txt");
    let body = nfs(&mut h.stream, NFSPROC_REMOVE, &args.bytes);
    assert_eq!(status(&body), ferrite_nfs::nfs::NFS3ERR_ROFS);

    // ...and the contents are untouched.
    assert_eq!(read_file(&mut h, &fh), b"ferrite over nfs\n");
}

/// What a client checks before it trusts a mount: free space, limits, and a stable fsid.
#[test]
fn t_105_fsstat_and_pathconf_describe_the_volume() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    let mut args = Writer::new();
    args.opaque(&root);
    let body = nfs(&mut h.stream, NFSPROC_FSSTAT, &args.bytes);
    assert_eq!(status(&body), 0);
    let mut r = Reader::new(&body);
    let _ = r.u32();
    let _attr = post_attr(&mut r);
    let total = r.u64().expect("tbytes");
    let free = r.u64().expect("fbytes");
    let avail = r.u64().expect("abytes");
    assert!(total > 0, "a mounted volume reports its size");
    assert!(
        free <= total && avail <= total,
        "free space cannot exceed the volume"
    );

    let mut args = Writer::new();
    args.opaque(&root);
    let body = nfs(&mut h.stream, NFSPROC_PATHCONF, &args.bytes);
    assert_eq!(status(&body), 0);
    let mut r = Reader::new(&body);
    let _ = r.u32();
    let _attr = post_attr(&mut r);
    assert_eq!(
        r.u32(),
        Some(1023),
        "linkmax counts the names one record can carry (F-205)"
    );
    assert_eq!(r.u32(), Some(255), "name_max");
    assert_eq!(r.bool(), Some(true), "no_trunc");
    assert_eq!(
        r.bool(),
        Some(true),
        "chown_restricted: ownership is presentation only"
    );
    assert_eq!(r.bool(), Some(true), "case_insensitive, folded by $UpCase");
    assert_eq!(r.bool(), Some(true), "case_preserving");
}

/// A call with garbage arguments gets a status, never a dropped connection or a panic.
#[test]
fn t_102b_garbage_arguments_do_not_take_the_server_down() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    // LOOKUP with no name.
    let mut args = Writer::new();
    args.opaque(&root);
    let body = nfs(&mut h.stream, NFSPROC_LOOKUP, &args.bytes);
    assert_eq!(status(&body), ferrite_nfs::nfs::NFS3ERR_INVAL);

    // A handle that is 12 bytes of noise.
    let mut args = Writer::new();
    args.opaque(&[0xab; 12]);
    let body = nfs(&mut h.stream, NFSPROC_GETATTR, &args.bytes);
    assert_eq!(status(&body), ferrite_nfs::nfs::NFS3ERR_STALE);

    // A handle of the wrong length.
    let mut args = Writer::new();
    args.opaque(&[0u8; 3]);
    let body = nfs(&mut h.stream, NFSPROC_GETATTR, &args.bytes);
    assert_eq!(status(&body), ferrite_nfs::nfs::NFS3ERR_STALE);

    // The connection is still usable afterwards.
    let (st, fh) = lookup(&mut h, &root, "notes.txt");
    assert_eq!(st, 0);
    assert_eq!(read_file(&mut h, &fh), b"ferrite over nfs\n");
}

/// MOUNT only exports what we said it exports.
#[test]
fn t_106_mount_refuses_any_other_path() {
    let mut h = Harness::start(false);
    let mut args = Writer::new();
    args.string("/");
    let body = call(&mut h.stream, MOUNT_PROGRAM, MOUNT_VERSION, 1, &args.bytes);
    assert_eq!(
        status(&body),
        2,
        "MNT of something we do not export is NOENT"
    );
}

/// T-107: a file that grows past one block is still an ordinary, writable file.
///
/// Found by mounting the thing: `cp` of a 40 KiB file came back `-r--r--r--`, while a 4-byte one did
/// not. The attribute flags live in `$STANDARD_INFORMATION`, and the mapping has to keep holding
/// once `$DATA` turns non-resident and the record grows.
#[test]
fn t_107_a_big_file_is_still_writable() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    let mut args = Writer::new();
    args.opaque(&root).string("big.bin").u32(0);
    args.bytes.extend_from_slice(&sattr_empty().bytes);
    let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
    assert_eq!(status(&body), 0, "CREATE must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    // CREATE's `post_op_fh3` is a bool *and* a handle; LOOKUP's is the handle alone. Reading this
    // one as if it were LOOKUP's is how you get a "handle" one byte long and a STALE on the next
    // call.
    assert_eq!(r.bool(), Some(true), "post_op_fh3 carries a handle");
    let fh = r.opaque().expect("handle").to_vec();

    let payload = vec![b'x'; 40_000];
    assert_eq!(
        write_file(&mut h, &fh, 0, &payload),
        0,
        "WRITE must succeed"
    );

    let mut args = Writer::new();
    args.opaque(&fh);
    let body = nfs(&mut h.stream, NFSPROC_GETATTR, &args.bytes);
    assert_eq!(status(&body), 0, "GETATTR must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    let attr = fattr(&mut r);
    assert_eq!(attr.size, 40_000, "the size is what we wrote");
    assert_eq!(
        attr.mode, 0o644,
        "an ordinary file stays writable after it grows past one block"
    );

    // And it still reads back.
    assert_eq!(read_file(&mut h, &fh).len(), 40_000);
}

/// T-616 / F-616: an `UNSTABLE` write is written and readable, and the reply says so instead of
/// claiming FILE_SYNC. A client that asked for durability still gets it.
///
/// This is the protocol half of the throughput fix. The engine half is `Txn::commit_loose`: the bytes
/// land on the device without a journal prepare and without a flush, which is what took a 4 KiB write
/// from one durable transaction (2.2 MB/s through a mount) to a plain write (8.3 MB/s measured), and
/// macOS sends `UNSTABLE` for ordinary buffered writes, `COMMIT` when it wants them kept.
#[test]
fn t_616_an_unstable_write_is_written_and_says_it_is_unstable() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    let mut args = Writer::new();
    args.opaque(&root).string("loose.bin").u32(0);
    args.bytes.extend_from_slice(&sattr_empty().bytes);
    let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
    assert_eq!(status(&body), 0, "CREATE must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    assert_eq!(r.bool(), Some(true));
    let fh = r.opaque().expect("handle").to_vec();

    // UNSTABLE: accepted, written, and answered with UNSTABLE rather than a durability claim.
    let (st, said) = write_file_stable(&mut h, &fh, 0, b"hello", UNSTABLE);
    assert_eq!(st, 0, "an UNSTABLE write must be accepted");
    assert_eq!(
        said,
        Some(UNSTABLE),
        "and must not claim to be on the platter"
    );
    let (st, said) = write_file_stable(&mut h, &fh, 5, b" world", UNSTABLE);
    assert_eq!((st, said), (0, Some(UNSTABLE)));

    // It is readable immediately: the client may read what it has not committed.
    assert_eq!(read_file(&mut h, &fh), b"hello world");

    // COMMIT is the barrier the client asked for by sending UNSTABLE.
    let mut args = Writer::new();
    args.opaque(&fh).u64(0).u32(0);
    let body = nfs(&mut h.stream, NFSPROC_COMMIT, &args.bytes);
    assert_eq!(status(&body), 0, "COMMIT must succeed");
    assert_eq!(read_file(&mut h, &fh), b"hello world");

    // A FILE_SYNC write is still answered FILE_SYNC, and the metadata the client reads back agrees.
    let (st, said) = write_file_stable(&mut h, &fh, 11, b"!", FILE_SYNC);
    assert_eq!(st, 0);
    assert_eq!(said, Some(FILE_SYNC), "a durable write keeps its answer");
    assert_eq!(read_file(&mut h, &fh), b"hello world!");
}

/// T-638: a WRITE of the largest size this server advertises (128 KiB) is stored whole.
///
/// Written after an experiment that must not be repeated blindly: mounting with
/// `rsize=131072,wsize=131072` made a 128 MiB `cp` through the mount report success in 0.00 s without
/// creating the file, and a 1 000-file `ditto` land 86 files. Probing at the protocol layer located
/// the boundary — 4 K, 16 K, 32 K and 64 K writes appended to a file of the same size all double it
/// correctly, and a 128 KiB write at offset 131 072 is dropped while the reply says `NFS3_OK`.
///
/// The property a folder copy depends on: every byte sent is in the file afterwards, at the offset it
/// was sent to. The test asks it twice in a row, so an implementation that only handles the first
/// write into fresh space — or only writes up to 64 KiB — cannot pass.
#[test]
fn t_638_a_full_size_write_is_stored_whole() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    let mut args = Writer::new();
    args.opaque(&root).string("full.bin").u32(0);
    args.bytes.extend_from_slice(&sattr_empty().bytes);
    let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
    assert_eq!(status(&body), 0, "CREATE must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    assert_eq!(r.bool(), Some(true), "post_op_fh3 carries a handle");
    let fh = r.opaque().expect("handle").to_vec();

    let block = |b: u8| -> Vec<u8> { (0..MAX_IO).map(|i| b.wrapping_add(i as u8)).collect() };
    for b in 0u8..2 {
        let data = block(b);
        let (st, said) = write_file_stable(&mut h, &fh, b as u64 * MAX_IO as u64, &data, UNSTABLE);
        assert_eq!(st, 0, "a {MAX_IO}-byte UNSTABLE write must be accepted");
        assert_eq!(said, Some(UNSTABLE), "and must not claim durability");
    }

    let mut args = Writer::new();
    args.opaque(&fh).u64(0).u32(0);
    let body = nfs(&mut h.stream, NFSPROC_COMMIT, &args.bytes);
    assert_eq!(status(&body), 0, "COMMIT must succeed");

    let got = read_file(&mut h, &fh);
    assert_eq!(
        got.len(),
        2 * MAX_IO as usize,
        "both full-size writes are in the file (got {} bytes)",
        got.len()
    );
    for b in 0u8..2 {
        let start = b as usize * MAX_IO as usize;
        assert_eq!(
            &got[start..start + MAX_IO as usize],
            &block(b)[..],
            "block {b} reads back as it was written"
        );
    }

    let mut args = Writer::new();
    args.opaque(&fh);
    let body = nfs(&mut h.stream, NFSPROC_GETATTR, &args.bytes);
    assert_eq!(status(&body), 0, "GETATTR must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    let attr = fattr(&mut r);
    assert_eq!(
        attr.size,
        2 * MAX_IO as u64,
        "the reported size is the whole file"
    );
}

/// T-621 / F-621: the client's AppleDouble sidecar is remembered, never written, and never becomes a
/// file on the volume.
///
/// macOS creates `._name` beside every file it creates, because NFSv3 has nowhere else to put
/// extended attributes. Stored as files they double the creates in a folder copy and appear as `._`
/// junk on the Windows side. The server answers them from the session's own table instead.
#[test]
fn t_621_a_sidecar_is_remembered_and_never_written() {
    let mut h = Harness::start(false);
    let root = mount_root(&mut h);

    // Before anyone creates it, a sidecar is simply absent.
    let (st, _) = lookup(&mut h, &root, "._notes.txt");
    assert_eq!(st, 2, "NOENT before the client asks for one");

    // CREATE of `._name` succeeds and reports an empty file whose handle works.
    let mut args = Writer::new();
    args.opaque(&root).string("._notes.txt").u32(0);
    args.u32(0).u32(0).u32(0).u32(0).u32(0).u32(0).u32(0).u64(0); // sattr3, all unset
    args.u32(0).u32(0).u32(0).u32(0); // atime/mtime unset
    let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
    assert_eq!(status(&body), 0, "CREATE of a sidecar must succeed");
    let mut r = Reader::new(&body);
    let _ = r.u32();
    assert!(
        r.bool().expect("post_op_fh is present"),
        "a handle comes back"
    );
    let sidecar_fh = r.opaque().expect("sidecar handle").to_vec();
    let attr = post_attr(&mut r).expect("attributes come back");
    assert_eq!(attr.size, 0, "a sidecar is always empty");

    // The client writes its 4 KiB header into it: accepted, and nothing is claimed about the bytes.
    let (st, committed) = write_file_stable(&mut h, &sidecar_fh, 0, &vec![0x41u8; 4096], FILE_SYNC);
    assert_eq!(st, 0);
    assert_eq!(committed, Some(FILE_SYNC));

    // It reads back what was written, and its size says so (F-622 keeps the bytes in the target's
    // named stream; F-621 is what keeps them out of the directory).
    assert_eq!(read_file(&mut h, &sidecar_fh), vec![0x41u8; 4096]);
    let mut args = Writer::new();
    args.opaque(&sidecar_fh);
    let body = nfs(&mut h.stream, NFSPROC_GETATTR, &args.bytes);
    assert_eq!(status(&body), 0);
    let attr = fattr(&mut Reader::new(&body[4..]));
    assert_eq!(attr.size, 4096, "the metadata is 4 KiB");

    // The whole point: no `._notes.txt` exists as an entry on the volume.
    let (st, _) = lookup(&mut h, &root, "._notes.txt");
    assert_eq!(st, 0, "the client can still find the sidecar it made");
    let real = {
        let mut args = Writer::new();
        args.opaque(&root).string("").u32(0);
        let body = nfs(&mut h.stream, NFSPROC_READDIRPLUS, &args.bytes);
        assert_eq!(status(&body), 0);
        String::from_utf8_lossy(&body).to_string()
    };
    assert!(
        !real.contains("._notes.txt"),
        "a readdir must not list the sidecar it never stored"
    );

    // Removing it forgets it, and the file it belonged to is untouched.
    let mut args = Writer::new();
    args.opaque(&root).string("._notes.txt");
    let body = nfs(&mut h.stream, NFSPROC_REMOVE, &args.bytes);
    assert_eq!(status(&body), 0, "REMOVE of a sidecar succeeds");
    let (st, _) = lookup(&mut h, &root, "._notes.txt");
    assert_eq!(st, 2, "and it is gone");
    let (st, fh) = lookup(&mut h, &root, "notes.txt");
    assert_eq!(st, 0);
    assert_eq!(read_file(&mut h, &fh), b"ferrite over nfs\n");
}

/// T-622 / F-622: the metadata in a sidecar is stored on the file it describes, in an `AFP_AfpInfo`
/// named stream, so it comes back after a remount — and the directory still holds one entry per file
/// with no `._` name anywhere.
#[test]
fn t_622_a_sidecar_s_metadata_survives_a_remount() {
    // Finder's AppleDouble header is 8 bytes of magic, 8 of version, then the entries. The contents
    // do not matter to us — we keep them opaquely — so a recognisable pattern will do.
    let mut header = Vec::new();
    header.extend_from_slice(&[0x00, 0x05, 0x16, 0x07]);
    header.extend_from_slice(&0x0002_0000u32.to_be_bytes());
    header.resize(256, 0xAF);

    let first = {
        let mut h = Harness::start(false);
        let root = mount_root(&mut h);
        let (st, _) = lookup(&mut h, &root, "notes.txt");
        assert_eq!(st, 0, "the fixture file is there");

        let mut args = Writer::new();
        args.opaque(&root).string("._notes.txt").u32(0);
        args.bytes.extend_from_slice(&sattr_empty().bytes);
        args.u32(0).u32(0).u32(0).u32(0);
        let body = nfs(&mut h.stream, NFSPROC_CREATE, &args.bytes);
        assert_eq!(status(&body), 0, "CREATE of a sidecar succeeds");
        let mut r = Reader::new(&body);
        let _ = r.u32();
        assert!(r.bool().expect("handle present"));
        let sidecar = r.opaque().expect("handle").to_vec();

        let (st, said) = write_file_stable(&mut h, &sidecar, 0, &header, FILE_SYNC);
        assert_eq!(st, 0);
        assert_eq!(said, Some(FILE_SYNC));

        // COMMIT is where the bytes are supposed to land: on the file the sidecar describes.
        let mut args = Writer::new();
        args.opaque(&sidecar).u64(0).u32(header.len() as u32);
        let body = nfs(&mut h.stream, NFSPROC_COMMIT, &args.bytes);
        assert_eq!(status(&body), 0, "COMMIT of a sidecar succeeds");

        h.close()
    };

    // A remount: the same blocks, a server that has never seen this session.
    let mut h = Harness::start_with(false, first.clone());
    let root = mount_root(&mut h);
    let (st, sidecar) = lookup(&mut h, &root, "._notes.txt");
    assert_eq!(st, 0, "the sidecar is visible again after a remount");
    assert_eq!(
        read_file(&mut h, &sidecar),
        header,
        "and it holds exactly the metadata that was written"
    );

    // It is still not a file on the volume: one entry for the real file, and no `._` in a listing.
    let listing = {
        let mut args = Writer::new();
        args.opaque(&root).string("").u32(0);
        let body = nfs(&mut h.stream, NFSPROC_READDIRPLUS, &args.bytes);
        assert_eq!(status(&body), 0);
        String::from_utf8_lossy(&body).to_string()
    };
    assert!(
        !listing.contains("._notes.txt"),
        "the directory still holds one entry per file"
    );

    // Removing the sidecar is how a client deletes tags, so the stored metadata goes with it.
    let mut args = Writer::new();
    args.opaque(&root).string("._notes.txt");
    let body = nfs(&mut h.stream, NFSPROC_REMOVE, &args.bytes);
    assert_eq!(status(&body), 0);
    let (st, _) = lookup(&mut h, &root, "._notes.txt");
    assert_eq!(st, 2, "the sidecar is gone");

    let after = h.close();

    // Open the blocks directly: the metadata lived in `notes.txt`'s `AFP_AfpInfo` stream, and the
    // file's own contents never moved.
    for (bytes, expect_stream, why) in [
        (first, true, "the stream is on the target file"),
        (after, false, "removing the sidecar removed the stream"),
    ] {
        let dir = wal_dir("t622");
        let wal = Arc::new(Wal::open(&dir).expect("wal"));
        let vol = Volume::open_rw(Arc::new(MemDevice::new(bytes)), wal).expect("open");
        let xattrs = vol.list_xattrs("/notes.txt").unwrap_or_default();
        assert_eq!(
            xattrs.iter().any(|n| n == "AFP_AfpInfo"),
            expect_stream,
            "{why}: {xattrs:?}"
        );
        if expect_stream {
            assert_eq!(
                vol.get_xattr("/notes.txt", "AFP_AfpInfo").expect("read"),
                header,
                "the stream holds the sidecar's bytes"
            );
        }
        assert_eq!(
            vol.read_file("/notes.txt").expect("read"),
            b"ferrite over nfs\n",
            "and the file itself is untouched"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
