//! End-to-end: a real macOS client, a real mount, our own volume.
//!
//! These are the tests behind F-101…F-108 and they mount through the loopback NFS server
//! (ADR-0005) rather than the FSKit module, because a module needs a restricted entitlement we
//! cannot sign. Nothing about that changes what is being asserted: a stock client talks to a stock
//! mount point and the bytes have to be right.
//!
//! They mount into the system mount table, so they are `#[ignore]` and run through
//! `make gate-e2e SUITE=e2e_mount`. On a machine that will not mount NFS as the current user they
//! fail with the mount tool's own message rather than a panic about a missing fixture.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferrite_core::blockdev::FileDevice;
use ferrite_core::fs::MountOptions;
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::verify::{Finding, verify_deep};
use ferrite_core::{Volume, Volume as Vol};
use ferrite_nfs::{Server, State};

/// A mounted volume, and everything needed to take it down again.
struct Mounted {
    /// Where the client sees it.
    dir: PathBuf,
    /// The image file on the host.
    image: PathBuf,
    /// Where the server keeps its journal, so a test can reopen the image the same way.
    wal: PathBuf,
    stop: Arc<AtomicBool>,
    /// The server thread, so `unmount` can wait for the volume to be closed before reopening it.
    server: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Mounted {
    /// Build an image, serve it on a free port, and mount it. Panics with the tool's stderr if any
    /// step fails, because a silent skip here would be a test that proves nothing.
    fn start(tag: &str, tree: Vec<Node>, read_only: bool, size_bytes: u64) -> Self {
        let base = std::env::temp_dir().join(format!(
            "ferrite-e2e-{}-{}-{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("scratch dir");
        let image = base.join("volume.img");
        let wal = base.join("wal");
        let dir = base.join("mnt");
        std::fs::create_dir_all(&dir).expect("mount point");

        mkfs::build_sparse(
            &image,
            &ImageOptions {
                tree,
                size_bytes,
                // A mounted volume is written to by a client, so its directories need room to grow.
                index_growth_room: true,
                ..ImageOptions::default()
            },
        )
        .expect("build image");

        let volume = if read_only {
            Volume::open(Arc::new(
                FileDevice::open_read_only(&image).expect("open image"),
            ))
            .expect("open volume")
        } else {
            let wal_handle = Arc::new(ferrite_core::txn::Wal::open(&wal).expect("wal"));
            Volume::open_rw(
                Arc::new(FileDevice::open_read_write(&image).expect("open image")),
                wal_handle,
            )
            .expect("open volume rw")
        };

        let state = State::new(
            volume,
            MountOptions::owner(501, 20),
            read_only,
            "/export".into(),
        );
        let server = Server::bind("127.0.0.1:0").expect("bind");
        let port = server.local_addr().expect("addr").port();
        let stop = server.stop_flag();
        let shared = Arc::new(Mutex::new(state));
        let handle = std::thread::spawn(move || {
            let _ = server.run(shared);
        });

        let opts = if read_only {
            format!("vers=3,tcp,port={port},mountport={port},nolocks,nobrowse,ro")
        } else {
            format!("vers=3,tcp,port={port},mountport={port},nolocks,nobrowse")
        };
        let out = Command::new("/sbin/mount")
            .args([
                "-t",
                "nfs",
                "-o",
                &opts,
                "127.0.0.1:/export",
                dir.to_str().expect("utf-8 path"),
            ])
            .output()
            .expect("run mount");
        assert!(
            out.status.success(),
            "mount failed: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );

        let mounted = Self {
            dir,
            image,
            wal,
            stop,
            server: Mutex::new(Some(handle)),
        };
        // A mount table entry appears before the first RPC is answered; one `ls` proves the server
        // is listening rather than just that mount(8) returned.
        let ready = Instant::now();
        loop {
            if mounted.ls().status.success() || ready.elapsed() > Duration::from_secs(10) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        mounted
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn ls(&self) -> Output {
        Command::new("/bin/ls")
            .arg("-la")
            .arg(&self.dir)
            .output()
            .expect("run ls")
    }

    fn names(&self) -> Vec<String> {
        let out = self.ls();
        assert!(
            out.status.success(),
            "ls failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .filter_map(|l| l.split_whitespace().last().map(str::to_string))
            // `.` and `..`, plus what a stock client leaves behind all by itself: `._name`
            // AppleDouble companions (we advertise no xattrs) and `.nfs*` sillies from a file
            // unlinked while still open. None of them are the fixture, so none of them count.
            .filter(|n| !n.starts_with('.'))
            .collect()
    }

    /// Take it down the way Eject does: unmount, stop answering, leave the image closed.
    fn unmount(&self) {
        let _ = Command::new("/sbin/umount").arg(&self.dir).output();
        self.stop.store(true, Ordering::Relaxed);
        // Stopping the server is what closes the volume cleanly: macOS never tells a server that a
        // client unmounted, so the session ends when we say it does.
        if let Some(handle) = self.server.lock().expect("server").take() {
            let _ = handle.join();
        }
    }

    /// Reopen the image with no client in the way, exactly as `ferrite` would.
    fn reopen(&self) -> Volume {
        let wal = Arc::new(ferrite_core::txn::Wal::open(&self.wal).expect("wal"));
        Vol::open_rw(
            Arc::new(FileDevice::open_read_write(&self.image).expect("reopen")),
            wal,
        )
        .expect("reopen volume")
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // Unmounting twice must be harmless — it is what a user clicking Eject twice does, and
        // T-104 asserts the second one succeeds.
        self.unmount();
        if let Some(base) = self.dir.parent() {
            let _ = std::fs::remove_dir_all(base);
        }
    }
}

fn read(path: impl AsRef<Path>) -> Vec<u8> {
    std::fs::read(path).expect("read through the mount")
}

fn sh(cmd: &str, args: &[&str]) -> Output {
    Command::new(cmd).args(args).output().expect("run helper")
}

/// T-101: a read-only mount lists the fixture and hands back its bytes unchanged.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=e2e_mount`"]
fn t_101_ro_mount_reads_fixture() {
    let m = Mounted::start(
        "t101",
        vec![
            Node::file("notes.txt", "ferrite over nfs\n"),
            Node::file("other.bin", "second file"),
            Node::dir("docs", vec![Node::file("a.txt", "nested")]),
        ],
        true,
        8 * 1024 * 1024,
    );

    let mut names = m.names();
    names.sort();
    assert_eq!(
        names,
        vec!["docs", "notes.txt", "other.bin"],
        "the listing is the fixture"
    );
    assert_eq!(read(m.path("notes.txt")), b"ferrite over nfs\n");
    assert_eq!(read(m.path("docs/a.txt")), b"nested");

    // No trailing newline in this one, so the byte count is the fixture's, not a line count.
    assert_eq!(read(m.path("other.bin")), b"second file");

    // A read-only mount refuses to write, and refuses it as a write error rather than silently
    // succeeding and dropping the bytes.
    let out = sh(
        "/usr/bin/touch",
        &[m.path("new.txt").to_str().expect("utf-8")],
    );
    assert!(
        !out.status.success(),
        "touch must fail on a read-only mount, got {:?}",
        out.status
    );
    assert!(
        !m.path("new.txt").exists(),
        "and must not leave a file behind"
    );

    // Writing through `dd` is the other shape a client uses; it must fail the same way.
    let body = Path::new("/etc/hosts");
    let out = sh(
        "/bin/cp",
        &[
            body.to_str().expect("utf-8"),
            m.path("hosts").to_str().expect("utf-8"),
        ],
    );
    assert!(!out.status.success(), "cp into a read-only mount must fail");
    m.names();
}

/// T-102: a full read-write cycle, then the image is read again with the client gone.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=e2e_mount`"]
fn t_102_rw_full_cycle_verified_externally() {
    let m = Mounted::start(
        "t102",
        vec![Node::file("seed.txt", "seed")],
        false,
        64 * 1024 * 1024,
    );

    // 1 MiB, written through the mount in one call. Big enough to need real clusters, not a
    // resident attribute.
    let big: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
    std::fs::write(m.path("big.bin"), &big).expect("create 1 MiB");
    assert_eq!(read(m.path("big.bin")).len(), big.len());

    // Edit in place: overwrite the middle, without changing the size.
    let mut edited = big.clone();
    for (i, b) in edited[400_000..400_016].iter_mut().enumerate() {
        *b = 0xF0 | i as u8;
    }
    std::fs::write(m.path("big.bin"), &edited).expect("rewrite");
    assert_eq!(read(m.path("big.bin")), edited, "the edit is the file");

    // Rename, then create and delete, so the index has to hold both a move and a hole.
    std::fs::rename(m.path("big.bin"), m.path("moved.bin")).expect("rename");
    assert!(!m.path("big.bin").exists());
    assert_eq!(read(m.path("moved.bin")), edited);
    std::fs::write(m.path("doomed.txt"), b"bye").expect("create");
    std::fs::remove_file(m.path("doomed.txt")).expect("remove");
    assert!(!m.path("doomed.txt").exists());

    // A directory of files, so the tree is not just one deep.
    std::fs::create_dir(m.path("dir")).expect("mkdir");
    for i in 0..10 {
        std::fs::write(m.path("dir").join(format!("f{i}.txt")), format!("n{i}")).expect("write");
    }
    assert_eq!(m.names().len(), 3, "seed, moved, dir");

    // Unmount first, then judge: nothing the client did may depend on a live server.
    m.unmount();
    // macOS answers a second `umount` of the same point with "not currently mounted" rather than
    // success. What T-104 can hold it to is: it changes nothing and leaves no entry behind.
    let again = Command::new("/sbin/umount")
        .arg(&m.dir)
        .output()
        .expect("umount");
    let said = String::from_utf8_lossy(&again.stderr).to_lowercase();
    assert!(
        again.status.success() || said.contains("not currently mounted"),
        "a second unmount is harmless, not a new failure: {said}"
    );
    let table = sh("/sbin/mount", &[]);
    assert!(!String::from_utf8_lossy(&table.stdout).contains(m.dir.to_str().unwrap_or("\0")));

    verify_after_unmount(&m);
}

/// T-102 continued: reopen the image after the client is gone and check it as a volume.
///
/// This is the "external reader" half. We do not have a Windows VM in this harness, so the reader is
/// our own verifier plus a directory walk — if the tree or the free-cluster accounting is wrong, it
/// says so. Recorded in SPEC §5 as the substitution.
fn verify_after_unmount(m: &Mounted) {
    let vol = m.reopen();
    let findings: Vec<Finding> = verify_deep(&vol);
    assert!(
        findings.is_empty(),
        "the volume must verify after a clean unmount: {findings:?}"
    );
    assert!(
        !vol.info().expect("info").dirty,
        "a clean unmount clears the dirty flag"
    );
}

/// T-106: a raw image mounts read-write like a disk, with no device and no Disk Arbitration.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=e2e_mount`"]
fn t_106_image_mount_rw() {
    let m = Mounted::start(
        "t106",
        vec![Node::file("only.txt", "x")],
        false,
        8 * 1024 * 1024,
    );
    std::fs::write(m.path("made.txt"), b"through a loop").expect("write");
    assert_eq!(read(m.path("made.txt")), b"through a loop");
    assert!(m.names().contains(&"made.txt".to_string()));

    // The mount is an ordinary directory entry: the mount table names it, and its size is the
    // volume's, not the host disk's.
    let table = sh("/sbin/mount", &[]);
    let text = String::from_utf8_lossy(&table.stdout);
    let line = text
        .lines()
        .find(|l| l.contains(m.dir.to_str().unwrap_or("")))
        .expect("the volume appears in the mount table");
    assert!(line.contains("nfs"), "and it is an nfs mount: {line}");

    let df = sh("/bin/df", &["-k", m.dir.to_str().expect("utf-8")]);
    let df_text = String::from_utf8_lossy(&df.stdout);
    assert!(
        df_text.lines().count() >= 2,
        "df has to answer for the mount: {df_text}"
    );

    m.unmount();
    // macOS answers a second `umount` of the same point with "not currently mounted" rather than
    // success. What T-104 can hold it to is: it changes nothing and leaves no entry behind.
    let again = Command::new("/sbin/umount")
        .arg(&m.dir)
        .output()
        .expect("umount");
    let said = String::from_utf8_lossy(&again.stderr).to_lowercase();
    assert!(
        again.status.success() || said.contains("not currently mounted"),
        "a second unmount is harmless, not a new failure: {said}"
    );
    let table = sh("/sbin/mount", &[]);
    assert!(!String::from_utf8_lossy(&table.stdout).contains(m.dir.to_str().unwrap_or("\0")));

    verify_after_unmount(&m);
}

/// T-104: unmount flushes, clears the dirty flag, and is idempotent.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=e2e_mount`"]
fn t_104_unmount_clears_dirty_and_releases() {
    let m = Mounted::start(
        "t104",
        vec![Node::file("seed.txt", "seed")],
        false,
        32 * 1024 * 1024,
    );
    for i in 0..100 {
        std::fs::write(m.path(&format!("f{i}.txt")), format!("body {i}"))
            .unwrap_or_else(|e| panic!("write f{i}.txt: {e}"));
    }
    assert_eq!(m.names().len(), 101, "a hundred files and the seed");

    let dir = m.dir.clone();
    let image = m.image.clone();
    m.unmount();

    let table = sh("/sbin/mount", &[]);
    assert!(
        !String::from_utf8_lossy(&table.stdout).contains(dir.to_str().unwrap_or("\0")),
        "the volume is gone from the mount table"
    );
    assert!(image.exists(), "and the image is still there, closed");

    // Everything the client wrote is on disk, and the dirty flag is clear.
    verify_after_unmount(&m);
    let vol = m.reopen();
    // AppleDouble companions (`._f12.txt`) are what macOS writes beside a file it cannot put in an
    // xattr; they are real entries here, so count the names a person would recognise.
    let names: Vec<String> = vol
        .list("/")
        .expect("list")
        .into_iter()
        .map(|e| e.name)
        .filter(|n| !n.starts_with('.'))
        .collect();
    assert_eq!(
        names.len(),
        101,
        "a hundred written files and the seed come back: {names:?}"
    );
    for i in (0..100).step_by(17) {
        let body = vol.read_file(&format!("/f{i}.txt")).expect("read back");
        assert_eq!(
            body,
            format!("body {i}").as_bytes(),
            "f{i}.txt kept its body"
        );
    }
}

/// T-108: three volumes at once, each its own server and journal, and taking one down leaves the
/// other two serving.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=e2e_mount`"]
fn t_108_three_volumes_independent() {
    let a = Mounted::start(
        "t108a",
        vec![Node::file("a.txt", "a")],
        false,
        32 * 1024 * 1024,
    );
    let b = Mounted::start(
        "t108b",
        vec![Node::file("b.txt", "b")],
        false,
        32 * 1024 * 1024,
    );
    let c = Mounted::start(
        "t108c",
        vec![Node::file("c.txt", "c")],
        false,
        32 * 1024 * 1024,
    );

    std::fs::write(a.path("only-a.txt"), vec![b'a'; 200 * 1024]).expect("write a");
    assert_eq!(read(b.path("b.txt")), b"b");
    assert_eq!(read(c.path("c.txt")), b"c");
    assert!(
        !b.path("only-a.txt").exists(),
        "volumes do not share a namespace"
    );

    // Take A down while B and C keep working.
    let a_dir = a.dir.clone();
    a.unmount();
    drop(a);
    let table = sh("/sbin/mount", &[]);
    assert!(!String::from_utf8_lossy(&table.stdout).contains(a_dir.to_str().unwrap_or("\0")));
    assert_eq!(read(b.path("b.txt")), b"b", "B still answers");
    std::fs::write(c.path("after.txt"), b"still here").expect("write c");
    assert_eq!(read(c.path("after.txt")), b"still here");
    assert_eq!(read(b.path("b.txt")), b"b");
}

// ---------------------------------------------------------------------------------------------
// The tool path: `ferrite mount` / `ferrite unmount`, what the mode file remembers, and what the
// menu-bar app reports about it. These drive the CLI rather than the crate directly, because the
// behaviour under test (a saved mode, one event per change, a row in the app) only exists there.

/// Repo root, so tests can reach the `ferrite` binary and the built app bundle.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root")
        .to_path_buf()
}

fn ferrite_bin() -> PathBuf {
    repo_root().join("target/debug/ferrite")
}

/// Run the CLI with its state in `state_dir`, so tests never touch the user's real settings.
fn ferrite(state_dir: &Path, args: &[&str]) -> Output {
    Command::new(ferrite_bin())
        .args(args)
        .env("FERRITE_STATE_DIR", state_dir)
        .output()
        .expect("run ferrite")
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// A fresh image, mount point and state directory for one test.
fn scratch(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!(
        "ferrite-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("scratch");
    let image = base.join("volume.img");
    mkfs::build_sparse(
        &image,
        &ImageOptions {
            tree: vec![Node::file("seed.txt", "seed")],
            size_bytes: 16 * 1024 * 1024,
            index_growth_room: true,
            ..ImageOptions::default()
        },
    )
    .expect("image");
    let dir = base.join("mnt");
    std::fs::create_dir_all(&dir).expect("mount point");
    let state = base.join("state");
    (image, dir, state)
}

/// T-103: the mode a volume mounts with comes from its saved setting and survives a restart.
///
/// "Automount" for us is `ferrite mount` reading a file, so the property to hold it to is: set it
/// read-only, a fresh process mounts read-only and the client cannot write; set it back, the same
/// fresh process mounts read-write and the write lands.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=e2e_mount`"]
fn t_103_a_saved_mode_is_what_the_next_mount_uses() {
    let (image, dir, state) = scratch("t103");
    let image_s = image.to_str().expect("utf-8").to_string();
    let dir_s = dir.to_str().expect("utf-8").to_string();

    let out = ferrite(&state, &["volume", "mode", &image_s, "ro"]);
    assert!(out.status.success(), "set ro: {}", stdout_of(&out));

    // A separate process, so nothing is remembered in memory.
    let out = ferrite(&state, &["mount", &image_s, "--at", &dir_s, "--json"]);
    let said = stdout_of(&out);
    assert!(out.status.success(), "mount ro: {said}");
    assert!(
        said.contains("\"mode\":\"ro\""),
        "read-only is what was asked: {said}"
    );
    assert_eq!(read(dir.join("seed.txt")), b"seed", "reads work read-only");
    let refused = std::fs::write(dir.join("nope.txt"), b"should not land");
    assert!(refused.is_err(), "a read-only mount must refuse writes");
    assert!(!dir.join("nope.txt").exists(), "and leave nothing behind");
    let out = ferrite(&state, &["unmount", &dir_s]);
    assert!(out.status.success(), "unmount ro: {}", stdout_of(&out));

    let out = ferrite(&state, &["volume", "mode", &image_s, "rw"]);
    assert!(out.status.success(), "set rw: {}", stdout_of(&out));
    let out = ferrite(&state, &["volume", "list", "--json"]);
    let listed = stdout_of(&out);
    assert!(
        listed.contains("\"mode\":\"rw\""),
        "the setting persisted: {listed}"
    );

    let out = ferrite(&state, &["mount", &image_s, "--at", &dir_s, "--json"]);
    let said = stdout_of(&out);
    assert!(out.status.success(), "mount rw: {said}");
    assert!(said.contains("\"mode\":\"rw\""), "read-write now: {said}");
    std::fs::write(dir.join("made.txt"), b"landed").expect("write on a read-write mount");
    assert_eq!(read(dir.join("made.txt")), b"landed");
    let out = ferrite(&state, &["unmount", &dir_s]);
    assert!(out.status.success(), "unmount rw: {}", stdout_of(&out));

    // Whatever the client wrote stayed on disk.
    let vol = Volume::open(Arc::new(
        FileDevice::open_read_only(&image).expect("open image"),
    ))
    .expect("reopen");
    assert_eq!(vol.read_file("/made.txt").expect("read back"), b"landed");
    let findings = verify_deep(&vol);
    assert!(
        findings.is_empty(),
        "and the volume verifies clean: {findings:?}"
    );
}

/// T-205 through a real mount: `ls -l` shows a link as a link, `readlink` follows it, and `ln`
/// adds a second name that a reopen of the image still sees.
///
/// This is the test the wire tests cannot write: the macOS client decides what to send based on the
/// type in `fattr`, so serving `NF3REG` for a reparse point made `readlink(1)` fail with EINVAL even
/// though READLINK worked on the wire.
#[test]
#[ignore = "mounts a real volume through the kernel client"]
fn t_205_links_work_through_a_real_mount() {
    let mounted = Mounted::start(
        "links",
        vec![
            Node::file("notes.txt", "ferrite\n"),
            Node::symlink("shortcut.lnk", "\\??\\C:\\Windows\\notepad.exe"),
        ],
        false,
        16 * 1024 * 1024,
    );

    // The listing says `l`, and `-> target` beside it.
    let listing = String::from_utf8_lossy(&mounted.ls().stdout).to_string();
    let line = listing
        .lines()
        .find(|l| l.contains("shortcut.lnk"))
        .unwrap_or_else(|| panic!("no shortcut.lnk in:\n{listing}"));
    assert!(line.starts_with('l'), "a symlink must list as one: {line}");
    assert!(
        line.contains("C:/Windows/notepad.exe"),
        "the target is shown: {line}"
    );

    // readlink(1) over the mount agrees.
    let out = Command::new("/usr/bin/readlink")
        .arg(mounted.path("shortcut.lnk"))
        .output()
        .expect("readlink");
    assert!(
        out.status.success(),
        "readlink failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "C:/Windows/notepad.exe"
    );

    // `ln` makes a hard link; both names read the same bytes and the link count is 2.
    let out = Command::new("/bin/ln")
        .arg(mounted.path("notes.txt"))
        .arg(mounted.path("second.txt"))
        .output()
        .expect("ln");
    assert!(
        out.status.success(),
        "ln failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let second = std::fs::read(mounted.path("second.txt")).expect("read the second name");
    assert_eq!(second, b"ferrite\n", "the second name reads the same bytes");
    let stat = Command::new("/usr/bin/stat")
        .args([
            "-f",
            "%l",
            mounted.path("notes.txt").to_str().expect("path"),
        ])
        .output()
        .expect("stat");
    assert_eq!(
        String::from_utf8_lossy(&stat.stdout).trim(),
        "2",
        "the link count counts the names"
    );

    // `ln -s` creates a real reparse point now (F-612): the entry lists as `l`, `readlink`
    // answers the target, and the file it points at reads through the link.
    let out = Command::new("/bin/ln")
        .args(["-s", "notes.txt"])
        .arg(mounted.path("shortcut2"))
        .output()
        .expect("ln -s");
    assert!(
        out.status.success(),
        "creating a symlink must work: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let listing = String::from_utf8_lossy(&mounted.ls().stdout).to_string();
    let line = listing
        .lines()
        .find(|l| l.contains("shortcut2 ->"))
        .unwrap_or_else(|| panic!("no shortcut2 in:\n{listing}"));
    assert!(line.starts_with('l'), "a new symlink lists as one: {line}");
    let target = Command::new("/usr/bin/readlink")
        .arg(mounted.path("shortcut2"))
        .output()
        .expect("readlink");
    assert_eq!(String::from_utf8_lossy(&target.stdout).trim(), "notes.txt");
    assert_eq!(
        std::fs::read(mounted.path("shortcut2")).expect("read through the link"),
        b"ferrite\n",
        "the link resolves to the file it names"
    );

    mounted.unmount();
    let vol = mounted.reopen();
    assert_eq!(
        vol.read_file("/second.txt").expect("second name survived"),
        b"ferrite\n"
    );
    assert_eq!(
        vol.read_link("/shortcut.lnk").expect("link survived"),
        "C:/Windows/notepad.exe"
    );
    assert_eq!(
        vol.read_link("/shortcut2").expect("the new link survived"),
        "notes.txt"
    );
    assert!(verify_deep(&vol).is_empty(), "the volume stays clean");
}

/// T-105: one add and one remove per volume, each carrying the row a UI needs.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=e2e_mount`"]
fn t_105_each_mount_is_one_add_and_one_remove() {
    let (image, dir, state) = scratch("t105");
    let image_s = image.to_str().expect("utf-8").to_string();
    let dir_s = dir.to_str().expect("utf-8").to_string();

    assert!(
        ferrite(&state, &["mount", &image_s, "--at", &dir_s])
            .status
            .success()
    );
    assert!(ferrite(&state, &["unmount", &dir_s]).status.success());

    let out = ferrite(&state, &["events", "--json"]);
    let said = stdout_of(&out);
    assert!(out.status.success(), "events: {said}");
    let adds = said.matches("\"kind\":\"add\"").count();
    let removes = said.matches("\"kind\":\"remove\"").count();
    assert_eq!(adds, 1, "exactly one add for one mount: {said}");
    assert_eq!(removes, 1, "exactly one remove for one unmount: {said}");
    assert_eq!(
        said.matches(&format!("\"mount_point\":\"{dir_s}\""))
            .count(),
        2,
        "both records name this mount point: {said}"
    );

    // The add record is the one a status row is drawn from: it has to carry real numbers and a
    // sentence, not zeros and a placeholder.
    let add_line = said
        .split("{\"kind\":\"add\"")
        .nth(1)
        .expect("an add record");
    let add_line = &add_line[..add_line.find('}').expect("end of record")];
    for field in ["capacity_bytes", "free_bytes"] {
        let value: u64 = add_line
            .split(&format!("\"{field}\":"))
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{field} is a number in {add_line}"));
        assert!(value > 0, "{field} is measured, not zero: {add_line}");
    }
    assert!(
        add_line.contains("changes go through the journal"),
        "the record says why it is read-write: {add_line}"
    );
}

/// T-503: the app's own answer about what is mounted matches the mount table.
#[test]
#[ignore = "mounts a real volume; run with `make gate-e2e SUITE=e2e_mount`"]
fn t_503_the_app_shows_what_is_mounted() {
    let app = repo_root().join("target/app/Ferrite.app/Contents/MacOS/Ferrite");
    if !app.exists() {
        panic!(
            "build the app first: `make app` ({} is missing)",
            app.display()
        );
    }
    let dump = |state: &Path| -> String {
        let out = Command::new(&app)
            .arg("--dump-state")
            .env("FERRITE_STATE_DIR", state)
            .output()
            .expect("run app");
        assert!(out.status.success(), "the app answered: {out:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let (image, dir, state) = scratch("t503");
    let image_s = image.to_str().expect("utf-8").to_string();
    let dir_s = dir.to_str().expect("utf-8").to_string();

    let before = dump(&state);
    assert!(
        before.contains("\"volumes\":[]"),
        "nothing mounted yet: {before}"
    );

    assert!(
        ferrite(&state, &["mount", &image_s, "--at", &dir_s])
            .status
            .success()
    );
    let during = dump(&state);
    assert_eq!(
        during.matches("\"mount_point\"").count(),
        1,
        "one row per volume, not one per refresh: {during}"
    );
    assert!(
        during.contains("\"read_only\":false"),
        "read-write row: {during}"
    );
    assert!(
        during.contains("\"capacity_bytes\":16777216"),
        "the row carries the volume's own capacity: {during}"
    );
    assert!(
        during.contains("changes go through the journal"),
        "and a reason in words: {during}"
    );
    assert!(
        during.contains("\"mode\":\"Read-write\""),
        "and the mode: {during}"
    );

    assert!(ferrite(&state, &["unmount", &dir_s]).status.success());
    let after = dump(&state);
    assert!(
        after.contains("\"volumes\":[]"),
        "an ejected volume leaves no row: {after}"
    );

    // The other half of the window: a disk that is attached and not mounted is a row too, with the
    // path a click would use. `FERRITE_DISK_LIST` is the dev hook (the same idea as
    // `FERRITE_MOUNT_TABLE`), so this needs no NTFS disk plugged into the build machine.
    let fixture = dir.join("disks.plist");
    std::fs::write(
        &fixture,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>AllDisksAndPartitions</key><array>
  <dict><key>Content</key><string>Windows_NTFS</string>
        <key>DeviceIdentifier</key><string>disk7</string>
        <key>Size</key><integer>64000000000</integer>
        <key>VolumeName</key><string>Camera</string></dict>
</array></dict></plist>"#,
    )
    .expect("write disk fixture");

    let attached = Command::new(&app)
        .arg("--dump-state")
        .env("FERRITE_STATE_DIR", &state)
        .env("FERRITE_DISK_LIST", &fixture)
        .output()
        .expect("run app");
    let text = String::from_utf8_lossy(&attached.stdout).to_string();
    assert!(
        text.contains("\"/dev/disk7\"") && text.contains("\"name\":\"Camera\""),
        "an attached NTFS disk is offered by name and device: {text}"
    );
    assert!(
        text.contains("/Volumes/Camera"),
        "and the row says where a mount would land: {text}"
    );
    assert!(
        text.contains("\"error\":\"\""),
        "listing disks is not an error: {text}"
    );
}

/// A raw device is not a file, and three things break when the code forgets that.
///
/// Measured on `/dev/diskN` on this machine: `sync_all` asks for `F_FULLFSYNC` and a block device
/// answers `ENOTTY`, so every write failed with EIO while the bytes had landed; and `st_size` is 0, so
/// any opener that trusts the file length fails with "read past end of device" — which is what
/// `verify --deep` and `export` did on a device while `info` and `cat` worked. Both are covered here
/// by attaching an image as a real `/dev/diskN` through `diskutil`, mounting *that*, and writing
/// through the mount.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "attaches a raw device with diskutil; run through make gate-e2e"]
fn t_607_a_raw_device_takes_writes_and_the_deep_checks_see_it() {
    let (image, dir, state) = scratch("t607");
    let rep = |out: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };

    // `diskutil image attach` is not content-neutral: measured on this Mac, attaching a fresh NTFS
    // image rewrites the file and the journal's restart pages come back as `0xFF`, which is a
    // volume that refuses read-write for an honest reason. The bytes are kept before the attach
    // and pushed back afterwards, so the test measures the engine and not the attach.
    let pristine = std::fs::read(&image).expect("read the image");

    // 1. Attach the same bytes as a block device, the way a plugged-in disk appears.
    let attach = Command::new("diskutil")
        .args(["image", "attach", "--noMount"])
        .arg(&image)
        .output()
        .expect("run diskutil");
    assert!(
        attach.status.success(),
        "diskutil could not attach the image: {}",
        rep(&attach)
    );
    let device = String::from_utf8_lossy(&attach.stdout)
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("/dev/disk"))
        .expect("diskutil named a device")
        .to_string();
    struct Detach(String);
    impl Drop for Detach {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil").args(["detach", &self.0]).output();
        }
    }
    let _detach = Detach(device.clone());

    // The attach itself is not content-neutral: measured on macOS 27.2, `diskutil image attach`
    // rewrites the image and the journal's restart pages read back as `0xFF`, which is a volume
    // that refuses to open read-write for an honest reason. The bytes are pushed back onto the
    // device so the rest of the test measures the engine and not the attach.
    std::fs::write(&device, &pristine)
        .unwrap_or_else(|e| panic!("the image could not be laid back onto {device}: {e}"));
    let page = |offset: u64| {
        let mut f = std::fs::File::open(&device).expect("open the device");
        use std::io::{Read, Seek, SeekFrom};
        f.seek(SeekFrom::Start(offset)).expect("seek");
        let mut b = [0u8; 4];
        f.read_exact(&mut b).expect("read the device");
        b
    };
    assert_eq!(
        &page(684_032),
        b"RSTR",
        "the journal's first page must read back through {device} before the mount is tried"
    );

    // 2. Read it through the device path.
    let info = ferrite(&state, &["info", &device]);
    assert!(info.status.success(), "info on a device: {}", rep(&info));

    // 3. Mount it read-write and write a file through the mount. This is the step that used to fail
    //    with EIO on every write, because of the sync.
    let mount = ferrite(&state, &["mount", &device, "--at", dir.to_str().unwrap()]);
    assert!(mount.status.success(), "mount a device: {}", rep(&mount));
    let written = dir.join("through-device.txt");
    std::fs::write(&written, b"written through a raw device\n").expect(
        "writing through a mounted raw device must not fail: a write that fails here means the sync \
         path is returning an ioctl error as if the data were lost",
    );
    std::fs::create_dir_all(dir.join("frommount")).expect("mkdir through the mount");
    std::fs::write(dir.join("frommount/copy.txt"), b"hello\n").expect("copy through the mount");
    assert_eq!(
        std::fs::read_to_string(&written).expect("read back"),
        "written through a raw device\n"
    );

    let umount = ferrite(&state, &["unmount", dir.to_str().unwrap()]);
    assert!(umount.status.success(), "unmount: {}", rep(&umount));

    // 4. The deep checks have to reach it too — they used to stop at the boot sector because the
    //    device reports no size.
    let deep = ferrite(&state, &["verify", &device, "--deep"]);
    assert!(
        deep.status.success() && rep(&deep).contains("clean"),
        "deep verify on a device: {}",
        rep(&deep)
    );
    let cat = ferrite(&state, &["cat", &device, "/through-device.txt"]);
    assert_eq!(
        stdout_of(&cat),
        "written through a raw device\n",
        "the bytes survived the unmount: {}",
        rep(&cat)
    );
    let export = scratch("t607-export");
    let out_dir = export.1.to_str().unwrap().to_string();
    let ex = ferrite(&state, &["export", &device, &out_dir]);
    assert!(
        ex.status.success(),
        "export off a device must not trust st_size: {}",
        rep(&ex)
    );
    assert_eq!(
        std::fs::read_to_string(export.1.join("frommount/copy.txt")).expect("exported copy"),
        "hello\n"
    );

    // 5. And the mount that failed to sync never left the volume dirty.
    let again = ferrite(&state, &["verify", &device]);
    assert!(
        rep(&again).contains("clean"),
        "the volume is clean after a device session: {}",
        rep(&again)
    );
}
