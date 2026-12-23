//! `ferrite` — thin CLI over `ferrite-core`.
//!
//! Surface: `info`, `ls`, `cat`, `verify`, `repair`, `rollback`, `image create`, `diag`, the write
//! verbs `mkdir`, `put`, `rm`, `mv` (F-216), and `serve` — the loopback NFS server (ADR-0005). Every command takes the image
//! (or, later, device) explicitly; nothing defaults to "the first NTFS volume found"
//! (AGENTS.md §4).

mod mounts;

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use ferrite_core::blockdev::{BlockDevice, FileDevice};
use ferrite_core::fs::MountOptions;
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::{Error, Volume};

const EXIT_OK: u8 = 0;
const EXIT_USAGE: u8 = 2;
const EXIT_NOT_FOUND: u8 = 3;
const EXIT_PERMISSION: u8 = 4;
const EXIT_REFUSED: u8 = 5;
const EXIT_NO_SPACE: u8 = 6;

/// Version of the `--json` envelope. Bumping it is a breaking change for scripts (F-504).
const JSON_SCHEMA: u32 = 1;

fn main() -> ExitCode {
    // Ask for the cheap durable barrier before any volume opens (F-608). The engine falls back to
    // `sync_all` on its own; this only makes the common path 10x cheaper.
    ferrite_ffi::barrier::install_durable_sync();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|a| a == "--json");
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            let code = exit_code_for(&e);
            if json {
                // Same envelope shape as the success path, so a script can always parse it (F-504).
                eprintln!(
                    "{{\"schema\":{},\"error\":{{\"code\":{},\"message\":{}}}}}",
                    JSON_SCHEMA,
                    code,
                    json_string(&e.to_string())
                );
            } else {
                eprintln!("ferrite: {e}");
            }
            ExitCode::from(code)
        }
    }
}

fn exit_code_for(e: &Error) -> u8 {
    match e {
        Error::NotFound => EXIT_NOT_FOUND,
        // Out of room is its own answer: not a usage mistake and nothing was changed.
        Error::NoSpace => EXIT_NO_SPACE,
        Error::InvalidArg(_) | Error::NotDir | Error::NotEmpty => EXIT_USAGE,
        Error::ReadOnly => EXIT_PERMISSION,
        Error::Unsupported(_) | Error::Corrupt(_) | Error::Refused(_) | Error::Fault { .. } => {
            EXIT_REFUSED
        }
        Error::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => EXIT_PERMISSION,
        Error::Io(_) => EXIT_REFUSED,
    }
}

/// Join a volume path and a child name without doubling the separator.
fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

/// Copy a directory and everything under it (F-237). Files are read and written again, so the copy
/// is an ordinary tree: holes stay holes because the writer stores zeros as holes.
fn copy_tree(vol: &ferrite_core::Volume, from: &str, to: &str) -> ferrite_core::Result<u64> {
    fn walk(
        vol: &ferrite_core::Volume,
        from: &str,
        to: &str,
        count: &mut u64,
    ) -> ferrite_core::Result<()> {
        let (parent, name) = split_path(to);
        match vol.lookup(to) {
            Ok(e) if e.is_dir => {}
            Ok(_) => return Err(ferrite_core::Error::NotDir),
            Err(_) => {
                vol.create_dir(&parent, &name)?;
            }
        }
        for entry in vol.list(from)? {
            let child_from = join(from, &entry.name);
            let child_to = join(to, &entry.name);
            if entry.is_dir {
                walk(vol, &child_from, &child_to, count)?;
            } else {
                let data = vol.read_file(&child_from)?;
                let (p, n) = split_path(&child_to);
                match vol.lookup(&child_to) {
                    Ok(_) => {
                        vol.truncate(&child_to, 0)?;
                        if !data.is_empty() {
                            vol.append(&child_to, &data)?;
                        }
                    }
                    Err(_) => {
                        vol.create_file(&p, &n, &data)?;
                    }
                }
                *count += 1;
            }
        }
        Ok(())
    }

    // Copying a directory into itself would walk the copy it is making, forever.
    if to == from || to.starts_with(&format!("{}/", from.trim_end_matches('/'))) {
        return Err(ferrite_core::Error::InvalidArg(
            "cannot copy a directory into itself".into(),
        ));
    }
    let mut count = 0;
    walk(vol, from, to, &mut count)?;
    Ok(count)
}

/// Split `/a/b/c` into (`/a/b`, `c`), the shape the writer's create calls want.
fn split_path(path: &str) -> (String, String) {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((parent, name)) if !name.is_empty() => (
            if parent.is_empty() {
                "/".to_string()
            } else {
                parent.to_string()
            },
            name.to_string(),
        ),
        _ => ("/".to_string(), trimmed.to_string()),
    }
}

/// Open the image read-write with its WAL beside it, which is what every write verb needs.
fn open_rw(path: &str, wal_dir: &str) -> Result<Volume, Error> {
    let dev: Arc<dyn BlockDevice> = Arc::new(open_rw_device(path)?);
    let wal = Arc::new(ferrite_core::txn::Wal::open(wal_dir)?);
    Volume::open_rw(dev, wal)
}

fn open_rw_device(path: &str) -> ferrite_core::Result<FileDevice> {
    open_device(path, true)
}

/// An image or a raw disk, read-only or read-write — asking the user only when macOS says no
/// (F-604).
///
/// An image needs nothing. A raw device answers `EACCES` for *reads* as well as writes on a modern
/// Mac (measured: `/dev/disk0` is `root:operator 0640` and still refuses a plain read), so that one
/// error is the one case where we ask. The question is asked by Apple's `authopen`, in a system
/// dialog, for that single path; nothing is installed, nothing keeps running, and the answer dies
/// with the descriptor. Anything else — a missing file, a directory, a device with no NTFS boot
/// sector — is reported as it is, because a dialog for those would be a lie.
fn open_device(path: &str, writable: bool) -> ferrite_core::Result<FileDevice> {
    match FileDevice::open_device(path, writable) {
        Ok(dev) => Ok(dev),
        Err(Error::Io(e)) if ferrite_ffi::device_open::needs_authorization(&e) => {
            let authorized = ferrite_ffi::device_open::authorized_file(path, writable);
            match authorized {
                Ok(file) => FileDevice::from_file(file, writable),
                Err(why) => {
                    eprintln!("ferrite: {why}");
                    eprintln!("  {}", ferrite_ffi::device_open::authorization_hint(path));
                    Err(Error::Refused("the device was not authorized"))
                }
            }
        }
        Err(other) => Err(other),
    }
}

/// The `--wal DIR` argument, defaulted beside the image — or, for a raw device, somewhere it can
/// actually be created (F-637).
///
/// An image's journal belongs next to the image: that is what makes deleting the image delete the
/// journal with it, and what keeps two copies of one volume apart. A device has no such place.
/// `/dev/disk4s1.ferrite-wal` is a directory inside `/dev`, which only root may write — measured:
/// `repair --logfile /dev/disk6s1` answered `i/o error: Operation not permitted` until `--wal` was
/// given. The per-user cache is the honest alternative: the log is a crash journal for *this* user's
/// session, and it is created fresh on demand.
fn wal_dir_for(args: &[String], path: &str) -> String {
    if let Some(dir) = args
        .iter()
        .position(|a| a == "--wal")
        .and_then(|i| args.get(i + 1))
    {
        return dir.clone();
    }
    if let Some(device) = path.strip_prefix("/dev/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let name: String = device
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        return format!("{home}/Library/Caches/ferrite/wal/{name}");
    }
    format!("{path}.ferrite-wal")
}

/// `ferrite serve` — hold a volume open and speak NFSv3 to whoever mounts it.
///
/// The address defaults to loopback on a port the OS chooses: a server that listens on `0.0.0.0` by
/// default would export a user's disk to their network, which is not a default anyone asked for.
fn serve(args: &[String], positional: &[&String], json: bool) -> Result<u8, Error> {
    let Some(path) = positional.get(1).map(|p| p.as_str()) else {
        return Ok(usage());
    };
    let read_only = args.iter().any(|a| a == "--read-only");
    let listen = flag(args, "--listen").unwrap_or_else(|| "127.0.0.1:0".to_string());
    let export = flag(args, "--export").unwrap_or_else(|| "/export".to_string());
    let uid = flag(args, "--uid")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(501);
    let gid = flag(args, "--gid")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(20);

    let volume = if read_only {
        open(path)?
    } else {
        open_rw(path, &wal_dir_for(args, path))?
    };
    let mut state = ferrite_nfs::State::new(
        volume,
        MountOptions::owner(uid, gid),
        read_only,
        export.clone(),
    );
    state.export = export.clone();

    let server = ferrite_nfs::Server::bind(&listen).map_err(Error::Io)?;
    let addr = server.local_addr().map_err(Error::Io)?;
    if json {
        // `json_string` already supplies the quotes and the escaping: writing `"{}"` around it
        // produced `""/export""`, which no JSON parser accepts — and a caller that reads this line
        // to find the port is exactly the caller that would choke on it.
        println!(
            "{{\"schema\":{},\"command\":\"serve\",\"listen\":\"{}\",\"export\":{},\"read_only\":{}}}",
            JSON_SCHEMA,
            addr,
            json_string(&export),
            read_only
        );
    } else {
        println!("ferrite serve: {addr} exporting {export}");
        println!(
            "  mount -t nfs -o vers=3,tcp,port={},mountport={},nolocks,nobrowse {}:{} /Volumes/ferrite",
            addr.port(),
            addr.port(),
            addr.ip(),
            export
        );
    }
    let shared = Arc::new(std::sync::Mutex::new(state));
    // `--stop-file PATH`: the caller asks for a clean stop by creating that file. A signal cannot do
    // this job — a killed server never flushes or clears the dirty flag — and macOS never sends
    // `UMNT` on unmount, so this is how `ferrite unmount` closes a volume (F-103).
    if let Some(path) = flag(args, "--stop-file") {
        let stop = server.stop_flag();
        std::thread::spawn(move || {
            while !std::path::Path::new(&path).exists() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    server.run(shared).map_err(Error::Io)?;
    Ok(EXIT_OK)
}

/// The value of `--flag VALUE`, if present.
fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// `ferrite mount <image> [--at DIR] [--mode rw|ro] [--json]`
///
/// The mode comes from the volume's saved setting unless `--mode` overrides it for this mount, so a
/// restart does not lose it (F-103).
fn mount_cmd(args: &[String], positional: &[&String], json: bool) -> Result<u8, Error> {
    let Some(image) = positional.get(1).map(|p| p.as_str()) else {
        return Ok(usage());
    };
    let dir = mounts::state_dir();
    let mode = flag(args, "--mode").unwrap_or_else(|| mounts::mode_for(&dir, image));
    let mount_point = flag(args, "--at").unwrap_or_else(|| {
        let name = Path::new(image)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("ferrite");
        format!("/Volumes/{name}")
    });
    if let Err(why) = std::fs::create_dir_all(&mount_point) {
        return Err(Error::Io(why));
    }
    let exe = std::env::current_exe()?;
    let event = mounts::mount(&dir, &exe, image, &mode, &mount_point).map_err(Error::InvalidArg)?;
    if json {
        println!(
            "{{\"schema\":{},\"command\":\"mount\",\"image\":{},\"mount_point\":{},\"mode\":{},\"capacity_bytes\":{},\"free_bytes\":{},\"reason\":{}}}",
            JSON_SCHEMA,
            json_string(image),
            json_string(&event.mount_point),
            json_string(&event.mode),
            event.capacity_bytes,
            event.free_bytes,
            json_string(&event.reason)
        );
    } else {
        println!("{} on {} ({})", image, event.mount_point, event.mode);
        println!("  {}", event.reason);
    }
    Ok(EXIT_OK)
}

/// `ferrite unmount <mount point | image> [--json]`
fn unmount_cmd(positional: &[&String], json: bool) -> Result<u8, Error> {
    let Some(target) = positional.get(1).map(|p| p.as_str()) else {
        return Ok(usage());
    };
    let dir = mounts::state_dir();
    let event = mounts::unmount(&dir, target).map_err(Error::InvalidArg)?;
    if json {
        println!(
            "{{\"schema\":{},\"command\":\"unmount\",\"mount_point\":{},\"mode\":{}}}",
            JSON_SCHEMA,
            json_string(&event.mount_point),
            json_string(&event.mode)
        );
    } else {
        println!("unmounted {}", event.mount_point);
    }
    Ok(EXIT_OK)
}

/// `ferrite automount [--json]` — put back every volume that was mounted when the machine last shut
/// down or the user last logged out (F-613).
///
/// This is what the login item runs. It is a normal verb, so it can also be run by hand, which is
/// how it is tested: there is nothing magic about the agent, it is a plist that calls this.
fn automount_cmd(json: bool) -> Result<u8, Error> {
    let dir = mounts::state_dir();
    let exe = std::env::current_exe()?;
    let outcomes = mounts::automount(&dir, &exe);
    if json {
        let rows: Vec<String> = outcomes
            .iter()
            .map(|o| {
                format!(
                    "{{\"image\":{},\"mount_point\":{},\"mounted\":{},\"reason\":{}}}",
                    json_string(&o.image),
                    json_string(&o.mount_point),
                    o.mounted,
                    json_string(&o.reason)
                )
            })
            .collect();
        println!(
            "{{\"schema\":{},\"command\":\"automount\",\"attempted\":{},\"mounted\":{},\"volumes\":[{}]}}",
            JSON_SCHEMA,
            outcomes.len(),
            outcomes.iter().filter(|o| o.mounted).count(),
            rows.join(",")
        );
    } else if outcomes.is_empty() {
        println!("nothing to mount");
    } else {
        for o in &outcomes {
            println!(
                "{}{} on {}",
                if o.mounted { "" } else { "not " },
                o.image,
                o.mount_point
            );
            println!("  {}", o.reason);
        }
    }
    // One volume failing to come back must not stop the others, but it must not be reported as
    // success either: the login item's exit status is the only thing a person can see.
    Ok(if outcomes.iter().all(|o| o.mounted) {
        EXIT_OK
    } else {
        EXIT_REFUSED
    })
}

/// `ferrite events [--json]` — every mount and unmount this tool performed, oldest first (F-105).
fn events_cmd(json: bool) -> Result<u8, Error> {
    let dir = mounts::state_dir();
    let events = mounts::read_events(&dir);
    if json {
        let rows: Vec<String> = events
            .iter()
            .map(|e| {
                format!(
                    "{{\"kind\":{},\"mount_point\":{},\"mode\":{},\"capacity_bytes\":{},\"free_bytes\":{},\"reason\":{}}}",
                    json_string(&e.kind),
                    json_string(&e.mount_point),
                    json_string(&e.mode),
                    e.capacity_bytes,
                    e.free_bytes,
                    json_string(&e.reason)
                )
            })
            .collect();
        println!(
            "{{\"schema\":{},\"command\":\"events\",\"events\":[{}]}}",
            JSON_SCHEMA,
            rows.join(",")
        );
    } else {
        for e in &events {
            println!("{} {} ({}) {}", e.kind, e.mount_point, e.mode, e.reason);
        }
    }
    Ok(EXIT_OK)
}

/// `ferrite volume list [--json]`, `ferrite volume mode <image> rw|ro`, `ferrite volume automount on|off`
fn volume_cmd(args: &[String], positional: &[&String], json: bool) -> Result<u8, Error> {
    let dir = mounts::state_dir();
    match positional.get(1).map(|s| s.as_str()) {
        Some("list") => {
            let state = mounts::read_state(&dir);
            if json {
                let volumes: Vec<String> = state
                    .volumes
                    .iter()
                    .map(|v| {
                        format!(
                            "{{\"image\":{},\"mode\":{},\"mount_point\":{},\"pid\":{},\"label\":{}}}",
                            json_string(&v.image),
                            json_string(&v.mode),
                            v.mount_point
                                .as_deref()
                                .map(json_string)
                                .unwrap_or_else(|| "null".into()),
                            v.pid
                                .map(|p| p.to_string())
                                .unwrap_or_else(|| "null".into()),
                            // The volume's own label, read from `$Volume`. The window titles a row
                            // by it because that is the name a person gave the disk; deriving it
                            // from the mount point printed `mnt2` for a disk called `Work Disk`.
                            // A volume that will not open, or has no label, says `null` rather than
                            // failing the listing.
                            volume_label(&v.image)
                                .map(|l| json_string(&l))
                                .unwrap_or_else(|| "null".into())
                        )
                    })
                    .collect();
                println!(
                    "{{\"schema\":{},\"command\":\"volume list\",\"automount\":{},\"volumes\":[{}]}}",
                    JSON_SCHEMA,
                    state.automount,
                    volumes.join(",")
                );
            } else {
                println!("automount {}", if state.automount { "on" } else { "off" });
                for v in &state.volumes {
                    println!(
                        "{}  {}  {}",
                        v.image,
                        v.mode,
                        v.mount_point.clone().unwrap_or_else(|| "-".into())
                    );
                }
            }
            Ok(EXIT_OK)
        }
        Some("mode") => {
            let (Some(image), Some(mode)) = (
                positional.get(2).map(|s| s.as_str()),
                positional.get(3).map(|s| s.as_str()),
            ) else {
                return Ok(usage());
            };
            if mode != mounts::MODE_RO && mode != mounts::MODE_RW {
                return Ok(usage());
            }
            mounts::set_mode(&dir, image, mode)?;
            let _ = args;
            if !json {
                println!("{image} mounts {mode} next time");
            }
            Ok(EXIT_OK)
        }
        Some("automount") => {
            let Some(on) = positional
                .get(2)
                .map(|s| matches!(s.as_str(), "on" | "true" | "yes" | "1"))
            else {
                return Ok(usage());
            };
            mounts::set_automount(&dir, on)?;
            // The flag is only half of it: something has to act on it at login (F-613). A user
            // LaunchAgent is that actor — a file, no privilege, no daemon of our own.
            let agent = if on {
                let exe = std::env::current_exe()?;
                mounts::install_agent(&exe).map_err(Error::Io)?
            } else {
                mounts::agent_path()
            };
            if !on {
                mounts::remove_agent().map_err(Error::Io)?;
            }
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"volume automount\",\"automount\":{},\"agent\":{}}}",
                    JSON_SCHEMA,
                    on,
                    json_string(&agent.display().to_string())
                );
            } else {
                println!("automount {}", if on { "on" } else { "off" });
                if on {
                    println!("  login item: {}", agent.display());
                }
            }
            Ok(EXIT_OK)
        }
        _ => Ok(usage()),
    }
}
fn usage() -> u8 {
    eprintln!(
        "usage:
  ferrite info <image> [--json]
  ferrite ls <image> [path] [-R|--recursive] [--depth N] [-l|--long] [--json]
  ferrite cat <image> <path> [--json]
  ferrite verify <image> [--deep] [--json]
  ferrite repair <image> [--wal DIR] [--all | --index | --mft-bitmap | --mirror | --logfile] [--json]
  ferrite rollback <image> [--wal DIR] [--json]
  ferrite image create <out> [--size BYTES] [--cluster BYTES] [--label NAME] [--from DIR] [--json]
  ferrite export <image> <dest> [--json]
  ferrite mkdir <image> <path> [--wal DIR] [--json]
  ferrite put <image> <host-file> <path> [--wal DIR] [--json]
  ferrite rm <image> <path> [--recursive] [--wal DIR] [--json]
  ferrite mv <image> <from> <to> [--wal DIR] [--json]
  ferrite get <image> <path> <host-file> [--json]
  ferrite stat <image> <path> [--json]
  ferrite cp <image> <from> <to> [-R] [--wal DIR] [--json]
  ferrite ln <image> <existing> <new> [--wal DIR] [--json]
  ferrite format <target> [--size BYTES] [--cluster BYTES] [--label NAME] [--quick] [--force] [--json]
  ferrite truncate <image> <path> <size> [--wal DIR] [--json]
  ferrite diag <image> [--wal DIR] [-o bundle.zip] [--json]
  ferrite serve <image> [--listen ADDR] [--export PATH] [--read-only] [--wal DIR]
                          [--uid N] [--gid N] [--json]
  ferrite mount <image> [--at DIR] [--mode rw|ro] [--json]
  ferrite unmount <mount-point | image> [--json]
  ferrite volume list [--json]
  ferrite volume mode <image> rw|ro
  ferrite volume automount on|off
  ferrite automount [--json]
  ferrite events [--json]

exit codes:
  0  ok
  2  usage error
  3  not found
  4  permission denied
  5  volume refused the operation (read-only, corrupt, fail-stopped)
  6  the volume is out of space

every --json object carries \"schema\": 1"
    );
    EXIT_USAGE
}

/// A listed volume's NTFS label, or `None` — for the window's row titles.
///
/// Read-only and best-effort on purpose: `volume list` is polled every few seconds by the app, so it
/// must not fail because one image moved away, and it must not take a write lock on anything.
fn volume_label(image: &str) -> Option<String> {
    let vol = open(image).ok()?;
    let info = vol.info().ok()?;
    info.label.filter(|l| !l.trim().is_empty())
}

fn open(path: &str) -> ferrite_core::Result<Volume> {
    // A device has no length in `stat`; `open_device` asks the boot sector instead.
    let dev: Arc<dyn BlockDevice> = Arc::new(open_device(path, false)?);
    Volume::open(dev)
}

fn run(args: &[String]) -> ferrite_core::Result<u8> {
    if args.is_empty() {
        return Ok(usage());
    }
    let json = args.iter().any(|a| a == "--json");
    let deep = args.iter().any(|a| a == "--deep");
    // Flags never land in `positional`, and a flag that takes a value swallows it, so
    // `ls img --depth 2` has one positional (`img`) rather than three.
    const VALUED: [&str; 7] = [
        "--wal",
        "--depth",
        "--size",
        "--cluster",
        "--label",
        "-o",
        "--out",
    ];
    let mut positional: Vec<&String> = Vec::new();
    let mut skip_next = false;
    for a in args.iter() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if VALUED.contains(&a.as_str()) {
            skip_next = true;
            continue;
        }
        if a.starts_with('-') {
            continue;
        }
        positional.push(a);
    }

    match args[0].as_str() {
        "info" => {
            let Some(path) = positional.get(1) else {
                return Ok(usage());
            };
            let vol = open(path)?;
            let info = vol.info()?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"info\",\"label\":{},\"serial\":{},\"bytes_per_sector\":{},\"cluster_size\":{},\"size_bytes\":{},\"cluster_count\":{},\"mft_record_size\":{},\"index_block_size\":{},\"record_capacity\":{},\"dirty\":{},\"logfile_bytes\":{},\"read_only\":{},\"free_clusters\":{},\"free_bytes\":{}}}",
                    JSON_SCHEMA,
                    info.label
                        .as_ref()
                        .map(|l| json_string(l))
                        .unwrap_or_else(|| "null".to_string()),
                    info.serial,
                    info.bytes_per_sector,
                    info.cluster_size,
                    info.size_bytes,
                    info.cluster_count,
                    info.mft_record_size,
                    info.index_block_size,
                    info.record_capacity,
                    info.dirty,
                    info.logfile_size,
                    info.read_only,
                    info.free_clusters,
                    info.free_bytes
                );
            } else {
                println!(
                    "label:            {}",
                    info.label.unwrap_or_else(|| "(none)".into())
                );
                println!("serial:           {:#018x}", info.serial);
                println!(
                    "geometry:         {} B sectors, {} B clusters",
                    info.bytes_per_sector, info.cluster_size
                );
                println!(
                    "size:             {} bytes ({} clusters)",
                    info.size_bytes, info.cluster_count
                );
                println!("$MFT record:      {} bytes", info.mft_record_size);
                println!("index block:      {} bytes", info.index_block_size);
                println!("records:          {}", info.record_capacity);
                println!("dirty:            {}", info.dirty);
                println!(
                    "$LogFile:         {} bytes ({})",
                    info.logfile_size,
                    info.journal.as_str()
                );
                println!(
                    "free:             {} bytes ({} clusters)",
                    info.free_bytes, info.free_clusters
                );
                println!(
                    "mode:             {}",
                    if info.read_only {
                        "read-only"
                    } else {
                        "read-write"
                    }
                );
            }
            Ok(EXIT_OK)
        }
        "ls" => {
            let Some(path) = positional.get(1) else {
                return Ok(usage());
            };
            let vol = open(path)?;
            let start = positional.get(2).map(|s| s.as_str()).unwrap_or("");

            // `-R` walks, `--depth N` bounds the walk, `-l` adds the columns `ls` normally has.
            let recursive = args.iter().any(|a| a == "--recursive" || a == "-R");
            let long = args.iter().any(|a| a == "--long" || a == "-l");
            let depth: usize = args
                .iter()
                .position(|a| a == "--depth")
                .and_then(|i| args.get(i + 1))
                .and_then(|s| s.parse().ok())
                .unwrap_or(if recursive { usize::MAX } else { 1 });

            // (path, entry, level) in listing order, so a recursive listing reads like `ls -R`
            // and a JSON consumer gets the same order.
            let mut rows: Vec<(String, ferrite_core::fs::Entry, usize)> = Vec::new();
            let mut queue: Vec<(String, usize)> = vec![(start.to_string(), 0)];
            while let Some((at, level)) = queue.pop() {
                if level >= depth {
                    continue;
                }
                let children = vol.list(&at)?;
                let mut pending = Vec::new();
                for e in children {
                    let child = if at.is_empty() || at == "/" {
                        format!("/{}", e.name)
                    } else {
                        format!("{}/{}", at.trim_end_matches('/'), e.name)
                    };
                    let descend = e.is_dir;
                    rows.push((child.clone(), e, level + 1));
                    if descend {
                        // Pushed now, popped later: reverse the order so the stack yields it
                        // front-to-back, matching the index order the listing was read in.
                        pending.push((child, level + 1));
                    }
                }
                for entry in pending.into_iter().rev() {
                    queue.push(entry);
                }
            }

            if json {
                let items: Vec<String> = rows
                    .iter()
                    .map(|(at, e, level)| {
                        format!(
                            "{{\"path\":{},\"name\":{},\"size\":{},\"dir\":{},\"symlink\":{},\"record\":{},\"level\":{}}}",
                            json_string(at),
                            json_string(&e.name),
                            e.size,
                            e.is_dir,
                            e.is_symlink,
                            e.record,
                            level
                        )
                    })
                    .collect();
                println!(
                    "{{\"schema\":{},\"command\":\"ls\",\"path\":{},\"entries\":[{}]}}",
                    JSON_SCHEMA,
                    json_string(if start.is_empty() { "/" } else { start }),
                    items.join(",")
                );
            } else {
                for (at, e, _) in &rows {
                    let shown = if recursive {
                        at.as_str()
                    } else {
                        e.name.as_str()
                    };
                    if long {
                        let nlink = vol.nlink(at).unwrap_or(1);
                        println!(
                            "{} {:>10} {:>6} {:>6} {:>12}  {}",
                            if e.is_dir { "d" } else { "-" },
                            e.size,
                            nlink,
                            e.record,
                            ferrite_core::fs::filetime_to_unix(e.modified),
                            shown
                        );
                    } else {
                        println!(
                            "{:<4} {:>10}  {}",
                            if e.is_dir { "d" } else { "-" },
                            if e.is_dir { 0 } else { e.size },
                            shown
                        );
                    }
                }
            }
            Ok(EXIT_OK)
        }
        "cat" => {
            let (Some(path), Some(file)) = (positional.get(1), positional.get(2)) else {
                return Ok(usage());
            };
            let vol = open(path)?;
            let data = vol.read_file(file)?;
            if json {
                // A pipe wants the bytes; a script wants to know what it is getting. Text stays
                // text, anything else is reported by size and hash-free `binary` flag.
                match std::str::from_utf8(&data) {
                    Ok(text) => println!(
                        "{{\"schema\":{},\"command\":\"cat\",\"path\":{},\"size\":{},\"binary\":false,\"text\":{}}}",
                        JSON_SCHEMA,
                        json_string(file),
                        data.len(),
                        json_string(text)
                    ),
                    Err(_) => println!(
                        "{{\"schema\":{},\"command\":\"cat\",\"path\":{},\"size\":{},\"binary\":true}}",
                        JSON_SCHEMA,
                        json_string(file),
                        data.len()
                    ),
                }
                return Ok(EXIT_OK);
            }
            use std::io::Write;
            std::io::stdout().write_all(&data)?;
            Ok(EXIT_OK)
        }
        "serve" => serve(args, &positional, json),
        "mount" => mount_cmd(args, &positional, json),
        "unmount" | "umount" => unmount_cmd(&positional, json),
        "volume" => volume_cmd(args, &positional, json),
        "automount" => automount_cmd(json),
        "events" => events_cmd(json),
        "rollback" => {
            // `ferrite rollback <image> [--wal DIR]` — restore the session checkpoint (F-407).
            let Some(path) = positional.get(1) else {
                return Ok(usage());
            };
            let wal_dir = wal_dir_for(args, path);
            let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_read_write(path)?);
            let ckpt = ferrite_core::checkpoint::Checkpoint::open(
                std::path::Path::new(&wal_dir).join("checkpoint"),
            );
            if !ckpt.exists() {
                eprintln!("ferrite: no checkpoint in {}", ckpt.dir().display());
                return Ok(EXIT_NOT_FOUND);
            }
            let report = ckpt.restore(dev.as_ref())?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"rollback\",\"restored\":true,\"boot_bytes\":{},\"mft_bytes\":{},\"bitmap_bytes\":{}}}",
                    JSON_SCHEMA, report.boot_bytes, report.mft_bytes, report.bitmap_bytes
                );
            } else {
                println!(
                    "{path}: restored {} boot, {} $MFT, {} $Bitmap bytes",
                    report.boot_bytes, report.mft_bytes, report.bitmap_bytes
                );
            }
            Ok(EXIT_OK)
        }
        "verify" => {
            let Some(path) = positional.get(1) else {
                return Ok(usage());
            };
            if deep {
                // A volume too broken to open is still a finding, not an error: the boot sector
                // is the first thing a deep verify looks at (F-405).
                let dev: Arc<dyn BlockDevice> = Arc::new(open_device(path, false)?);
                let findings = ferrite_core::verify::verify_device(dev);
                if json {
                    let items: Vec<String> = findings
                        .iter()
                        .map(|f| {
                            format!(
                                "{{\"code\":{},\"class\":{},\"message\":{}}}",
                                f.code,
                                json_string(f.class.as_str()),
                                json_string(&f.detail)
                            )
                        })
                        .collect();
                    println!(
                        "{{\"schema\":{},\"command\":\"verify\",\"deep\":true,\"clean\":{},\"findings\":[{}]}}",
                        JSON_SCHEMA,
                        findings.is_empty(),
                        items.join(",")
                    );
                } else if findings.is_empty() {
                    println!("{path}: clean (deep)");
                } else {
                    for f in &findings {
                        println!(
                            "{path}: {:#06x} [{}] {}",
                            f.code,
                            f.class.as_str(),
                            f.detail
                        );
                    }
                }
                return Ok(if findings.is_empty() {
                    EXIT_OK
                } else {
                    EXIT_REFUSED
                });
            }
            let vol = open(path)?;
            let findings = vol.verify_basic();
            if json {
                let items: Vec<String> = findings
                    .iter()
                    .map(|(code, msg)| {
                        format!("{{\"code\":{},\"message\":{}}}", code, json_string(msg))
                    })
                    .collect();
                println!(
                    "{{\"schema\":{},\"command\":\"verify\",\"deep\":false,\"clean\":{},\"findings\":[{}]}}",
                    JSON_SCHEMA,
                    findings.is_empty(),
                    items.join(",")
                );
            } else if findings.is_empty() {
                println!("{path}: clean");
            } else {
                for (code, msg) in &findings {
                    println!("{path}: {code:#06x} {msg}");
                }
            }
            Ok(if findings.is_empty() {
                EXIT_OK
            } else {
                EXIT_REFUSED
            })
        }
        "repair" => {
            // `ferrite repair <image> [--wal DIR]` — reconcile $Bitmap, refuse anything else (F-406).
            let Some(path) = positional.get(1) else {
                return Ok(usage());
            };
            let wal_dir = wal_dir_for(args, path);
            let dev: Arc<dyn BlockDevice> = Arc::new(open_rw_device(path)?);
            let wal = Arc::new(ferrite_core::txn::Wal::open(&wal_dir)?);
            // `--logfile` is the one repair that has to get *past* the log to fix it: the volume it
            // is asked about is exactly the one every other open refuses (F-636). Nothing else is
            // relaxed — a dirty volume or a hibernated one still refuses, because a new journal is
            // not a licence to ignore what the dirty bit means.
            let vol = if args.iter().any(|a| a == "--logfile") {
                Volume::open_rw_with_policy(
                    dev.clone(),
                    wal,
                    ferrite_core::volume::WritePolicy {
                        allow_busy_logfile: true,
                        ..Default::default()
                    },
                )?
            } else {
                Volume::open_rw(dev.clone(), wal)?
            };

            // `repair --index` rebuilds directory indexes from their records; plain `repair`
            // reconciles `$Bitmap`. Two narrow scopes, never one "fix everything" (F-215 / F-406).
            if args.iter().any(|a| a == "--index") {
                let report = ferrite_core::repair::repair_indexes(&vol)?;
                if let Some(reason) = &report.refused {
                    if json {
                        println!(
                            "{{\"schema\":{},\"command\":\"repair\",\"repaired\":false,\"reason\":{},\"changes\":0}}",
                            JSON_SCHEMA,
                            json_string(reason)
                        );
                    } else {
                        println!("{path}: {reason}");
                    }
                    vol.close_clean()?;
                    return Ok(EXIT_REFUSED);
                }
                if json {
                    let items: Vec<String> = report
                        .rebuilt
                        .iter()
                        .map(|(dir, keys)| format!("{{\"record\":{dir},\"keys\":{keys}}}"))
                        .collect();
                    println!(
                        "{{\"schema\":{},\"command\":\"repair\",\"repaired\":true,\"indexes\":[{}]}}",
                        JSON_SCHEMA,
                        items.join(",")
                    );
                } else if report.rebuilt.is_empty() {
                    println!("{path}: every directory index already consistent");
                } else {
                    for (dir, keys) in &report.rebuilt {
                        println!("{path}: rebuilt the index of record {dir} ({keys} keys)");
                    }
                    println!("{path}: {} index(es) rebuilt", report.rebuilt.len());
                }
                vol.close_clean()?;
                return Ok(EXIT_OK);
            }

            // `repair --logfile` puts a clean journal on a volume whose log an outside program
            // destroyed — macOS does exactly that on purpose (F-636).
            if args.iter().any(|a| a == "--logfile") {
                let report = ferrite_core::repair::reset_logfile(&vol)?;
                if let Some(reason) = &report.refused {
                    if json {
                        println!(
                            "{{\"schema\":{},\"command\":\"repair\",\"repaired\":false,\"reason\":{},\"bytes\":0}}",
                            JSON_SCHEMA,
                            json_string(reason)
                        );
                    } else {
                        println!("{path}: {reason}");
                    }
                    vol.close_clean()?;
                    return Ok(EXIT_REFUSED);
                }
                if json {
                    println!(
                        "{{\"schema\":{},\"command\":\"repair\",\"repaired\":true,\"logfile_bytes\":{},\"was_filled_with\":{},\"left\":{}}}",
                        JSON_SCHEMA,
                        report.bytes,
                        report
                            .was_filled_with
                            .map(|b| b.to_string())
                            .unwrap_or_else(|| "null".into()),
                        report.findings_after.len()
                    );
                } else {
                    println!(
                        "{path}: $LogFile rewritten ({} bytes; the old one was {:#04x} throughout)",
                        report.bytes,
                        report.was_filled_with.unwrap_or(0)
                    );
                    if report.findings_after.is_empty() {
                        println!("{path}: volume verifies clean; it can be written to again");
                    } else {
                        for f in &report.findings_after {
                            println!("{path}: still found: {f}");
                        }
                    }
                }
                vol.close_clean()?;
                return Ok(EXIT_OK);
            }

            // `repair --all` runs the repairs in dependency order and reports what is left (F-225).
            if args.iter().any(|a| a == "--all") {
                let report = ferrite_core::repair::repair_all(&vol)?;
                let done = !report.left.is_empty();
                if json {
                    let stages: Vec<String> = report
                        .stages
                        .iter()
                        .map(|(name, n)| {
                            format!("{{\"stage\":{},\"changes\":{n}}}", json_string(name))
                        })
                        .collect();
                    let left: Vec<String> = report.left.iter().map(|f| json_string(f)).collect();
                    println!(
                        "{{\"schema\":{},\"command\":\"repair\",\"repaired\":{},\"stages\":[{}],\"left\":[{}]}}",
                        JSON_SCHEMA,
                        !done,
                        stages.join(","),
                        left.join(",")
                    );
                } else {
                    for (name, n) in &report.stages {
                        println!("{path}: {name}: {n} repaired");
                    }
                    for f in &report.left {
                        println!("{path}: still wrong: {f}");
                    }
                    if report.stages.is_empty() {
                        println!("{path}: nothing to repair");
                    } else if done {
                        println!(
                            "{path}: {} stage(s) repaired, but findings remain",
                            report.stages.len()
                        );
                    } else {
                        println!("{path}: clean (all repairs)");
                    }
                }
                vol.close_clean()?;
                return Ok(if done { EXIT_REFUSED } else { EXIT_OK });
            }

            // `repair --mirror` copies `$MFT` records 0–3 back over their `$MFTMirr` slots (F-222).
            if args.iter().any(|a| a == "--mirror") {
                let report = ferrite_core::repair::repair_mft_mirror(&vol)?;
                if let Some(reason) = &report.refused {
                    if json {
                        println!(
                            "{{\"schema\":{},\"command\":\"repair\",\"repaired\":false,\"reason\":{},\"changes\":0}}",
                            JSON_SCHEMA,
                            json_string(reason)
                        );
                    } else {
                        println!("{path}: {reason}");
                    }
                    vol.close_clean()?;
                    return Ok(EXIT_REFUSED);
                }
                if json {
                    let items: Vec<String> =
                        report.repaired.iter().map(|n| n.to_string()).collect();
                    println!(
                        "{{\"schema\":{},\"command\":\"repair\",\"repaired\":true,\"slots\":[{}]}}",
                        JSON_SCHEMA,
                        items.join(",")
                    );
                } else if report.repaired.is_empty() {
                    println!("{path}: $MFTMirr already matches");
                } else {
                    for n in &report.repaired {
                        println!("{path}: mirrored slot {n} rewritten from $MFT");
                    }
                    println!("{path}: {} slot(s) mirrored", report.repaired.len());
                }
                vol.close_clean()?;
                return Ok(EXIT_OK);
            }

            // `repair --mft-bitmap` reconciles `$MFT`'s own record map against the records it
            // names (F-221). Its own scope, so a caller can say exactly what it will touch.
            if args.iter().any(|a| a == "--mft-bitmap") {
                let report = ferrite_core::repair::repair_mft_bitmap(&vol)?;
                if let Some(reason) = &report.refused {
                    if json {
                        println!(
                            "{{\"schema\":{},\"command\":\"repair\",\"repaired\":false,\"reason\":{},\"changes\":0}}",
                            JSON_SCHEMA,
                            json_string(reason)
                        );
                    } else {
                        println!("{path}: {reason}");
                    }
                    vol.close_clean()?;
                    return Ok(EXIT_REFUSED);
                }
                if json {
                    let items: Vec<String> = report
                        .changes
                        .iter()
                        .map(|c| {
                            format!(
                                "{{\"slot\":{},\"was_used\":{},\"now_used\":{}}}",
                                c.slot, c.was_used, c.now_used
                            )
                        })
                        .collect();
                    println!(
                        "{{\"schema\":{},\"command\":\"repair\",\"repaired\":true,\"slots\":[{}]}}",
                        JSON_SCHEMA,
                        items.join(",")
                    );
                } else if report.changes.is_empty() {
                    println!("{path}: $MFT map already consistent");
                } else {
                    for c in &report.changes {
                        println!(
                            "{path}: record slot {} {} -> {}",
                            c.slot,
                            if c.was_used { "used" } else { "free" },
                            if c.now_used { "used" } else { "free" }
                        );
                    }
                    println!("{path}: {} slot(s) reconciled", report.changes.len());
                }
                vol.close_clean()?;
                return Ok(EXIT_OK);
            }

            let report = ferrite_core::repair::repair_bitmap(&vol)?;
            if let Some(reason) = &report.refused {
                if json {
                    println!(
                        "{{\"schema\":{},\"command\":\"repair\",\"repaired\":false,\"reason\":{},\"changes\":0}}",
                        JSON_SCHEMA,
                        json_string(reason)
                    );
                } else {
                    println!("{path}: {reason}");
                }
                vol.close_clean()?;
                return Ok(EXIT_REFUSED);
            }
            if json {
                let items: Vec<String> = report
                    .changes
                    .iter()
                    .map(|c| {
                        format!(
                            "{{\"lcn\":{},\"was_used\":{},\"now_used\":{},\"detail\":{}}}",
                            c.lcn,
                            c.was_used,
                            c.now_used,
                            json_string(&c.detail)
                        )
                    })
                    .collect();
                println!(
                    "{{\"schema\":{},\"command\":\"repair\",\"repaired\":true,\"changes\":[{}]}}",
                    JSON_SCHEMA,
                    items.join(",")
                );
            } else if report.changes.is_empty() {
                println!("{path}: $Bitmap already consistent");
            } else {
                for c in &report.changes {
                    println!(
                        "{path}: cluster {} {} -> {} ({})",
                        c.lcn,
                        if c.was_used { "used" } else { "free" },
                        if c.now_used { "used" } else { "free" },
                        c.detail
                    );
                }
                println!("{path}: {} cluster(s) reconciled", report.changes.len());
            }
            // Leave the volume clean: an open RW session sets the dirty flag (F-402).
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "mkdir" => {
            // `ferrite mkdir <image> <path>` — one directory, one transaction (F-216).
            let (Some(path), Some(target)) = (positional.get(1), positional.get(2)) else {
                return Ok(usage());
            };
            let wal = wal_dir_for(args, path);
            let vol = open_rw(path, &wal)?;
            let (parent, name) = split_path(target);
            let record = vol.create_dir(&parent, &name)?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"mkdir\",\"record\":{record},\"path\":{}}}",
                    JSON_SCHEMA,
                    json_string(target)
                );
            } else {
                println!("{path}: created {target} (record {record})");
            }
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "put" => {
            // `ferrite put <image> <host-file> <path>` — copy a host file in, replacing any
            // existing file of that name in one transaction (F-216).
            let (Some(path), Some(source), Some(target)) =
                (positional.get(1), positional.get(2), positional.get(3))
            else {
                return Ok(usage());
            };
            let data = std::fs::read(source).map_err(Error::Io)?;
            let wal = wal_dir_for(args, path);
            let vol = open_rw(path, &wal)?;
            let (parent, name) = split_path(target);
            if vol.lookup(target).is_ok() {
                let entry = vol.lookup(target)?;
                if entry.is_dir {
                    return Err(Error::NotDir);
                }
                vol.truncate(target, 0)?;
                if !data.is_empty() {
                    vol.append(target, &data)?;
                }
            } else {
                vol.create_file(&parent, &name, &data)?;
            }
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"put\",\"bytes\":{},\"path\":{}}}",
                    JSON_SCHEMA,
                    data.len(),
                    json_string(target)
                );
            } else {
                println!("{path}: wrote {} bytes to {target}", data.len());
            }
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "get" => {
            // `ferrite get <image> <path> <host-file>` — extract one file to the host (F-218).
            let (Some(path), Some(target), Some(out)) =
                (positional.get(1), positional.get(2), positional.get(3))
            else {
                return Ok(usage());
            };
            let vol = open(path)?;
            let data = vol.read_file(target)?;
            std::fs::write(out, &data).map_err(Error::Io)?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"get\",\"bytes\":{},\"path\":{}}}",
                    JSON_SCHEMA,
                    data.len(),
                    json_string(target)
                );
            } else {
                println!("{path}: wrote {} bytes from {target} to {out}", data.len());
            }
            Ok(EXIT_OK)
        }
        "stat" => {
            // `ferrite stat <image> <path>` — everything the record says, in one object (F-218).
            let (Some(path), Some(target)) = (positional.get(1), positional.get(2)) else {
                return Ok(usage());
            };
            let vol = open(path)?;
            let e = vol.lookup(target)?;
            let nlink = vol.nlink(target)?;
            let xattrs = vol.list_xattrs(target).unwrap_or_default();
            let created = ferrite_core::fs::filetime_to_unix(e.created);
            let modified = ferrite_core::fs::filetime_to_unix(e.modified);
            let accessed = ferrite_core::fs::filetime_to_unix(e.accessed);
            if json {
                let names: Vec<String> = xattrs.iter().map(|n| json_string(n)).collect();
                println!(
                    "{{\"schema\":{},\"command\":\"stat\",\"path\":{},\"record\":{},\"dir\":{},\"size\":{},\"alloc_size\":{},\"flags\":{},\"nlink\":{},\"created\":{},\"modified\":{},\"accessed\":{},\"xattrs\":[{}]}}",
                    JSON_SCHEMA,
                    json_string(target),
                    e.record,
                    e.is_dir,
                    e.size,
                    e.alloc_size,
                    e.flags,
                    nlink,
                    created,
                    modified,
                    accessed,
                    names.join(",")
                );
            } else {
                println!("{path}: {target}");
                println!("  record     {}", e.record);
                println!(
                    "  type       {}",
                    if e.is_dir { "directory" } else { "file" }
                );
                println!("  size       {} bytes", e.size);
                println!("  allocated  {} bytes", e.alloc_size);
                println!("  flags      {:#010x}", e.flags);
                println!("  links      {nlink}");
                println!("  created    {created}");
                println!("  modified   {modified}");
                println!("  accessed   {accessed}");
                if !xattrs.is_empty() {
                    println!("  xattrs     {}", xattrs.join(", "));
                }
            }
            Ok(EXIT_OK)
        }
        "truncate" => {
            // `ferrite truncate <image> <path> <size>` — shrink frees clusters, growing is sparse
            // (F-305, F-236): the size the caller asks for is the size the file reports.
            let (Some(path), Some(target), Some(size)) =
                (positional.get(1), positional.get(2), positional.get(3))
            else {
                return Ok(usage());
            };
            let Some(size) = parse_size(size) else {
                return Ok(usage());
            };
            let wal = wal_dir_for(args, path);
            let vol = open_rw(path, &wal)?;
            vol.truncate(target, size)?;
            let entry = vol.lookup(target)?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"truncate\",\"path\":{},\"size\":{},\"alloc_size\":{}}}",
                    JSON_SCHEMA,
                    json_string(target),
                    entry.size,
                    entry.alloc_size
                );
            } else {
                println!(
                    "{target}: {} bytes ({} allocated)",
                    entry.size, entry.alloc_size
                );
            }
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "cp" => {
            // `ferrite cp <image> <from> <to>` — copy one file inside the volume, replacing the
            // target's contents if it exists (F-218). Directories are refused: a tree copy is a
            // different feature with its own transaction budget.
            let (Some(path), Some(from), Some(to)) =
                (positional.get(1), positional.get(2), positional.get(3))
            else {
                return Ok(usage());
            };
            let wal = wal_dir_for(args, path);
            let vol = open_rw(path, &wal)?;
            let source = vol.lookup(from)?;
            if source.is_dir {
                // `cp -R` copies a whole tree (F-237); without the flag a directory is still
                // refused, because a tree copy is a different transaction budget.
                if !args.iter().any(|a| a == "-R" || a == "--recursive") {
                    vol.close_clean()?;
                    eprintln!("ferrite: {from} is a directory; cp copies files only (use -R)");
                    return Ok(EXIT_USAGE);
                }
                let copied = copy_tree(&vol, from, to)?;
                if json {
                    println!(
                        "{{\"schema\":{},\"command\":\"cp\",\"recursive\":true,\"entries\":{},\"from\":{},\"to\":{}}}",
                        JSON_SCHEMA,
                        copied,
                        json_string(from),
                        json_string(to)
                    );
                } else {
                    println!("{path}: copied {copied} entries {from} -> {to}");
                }
                vol.close_clean()?;
                return Ok(EXIT_OK);
            }
            let data = vol.read_file(from)?;
            let (parent, name) = split_path(to);
            match vol.lookup(to) {
                Ok(entry) if entry.is_dir => {
                    vol.close_clean()?;
                    return Err(Error::NotDir);
                }
                Ok(_) => {
                    vol.truncate(to, 0)?;
                    if !data.is_empty() {
                        vol.append(to, &data)?;
                    }
                }
                Err(_) => {
                    vol.create_file(&parent, &name, &data)?;
                }
            }
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"cp\",\"bytes\":{},\"from\":{},\"to\":{}}}",
                    JSON_SCHEMA,
                    data.len(),
                    json_string(from),
                    json_string(to)
                );
            } else {
                println!("{path}: {from} -> {to} ({} bytes)", data.len());
            }
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "rm" => {
            // `ferrite rm <image> <path> [--recursive]` — files always; a directory only with
            // `--recursive`, because a typo should not delete a tree (F-216).
            let (Some(path), Some(target)) = (positional.get(1), positional.get(2)) else {
                return Ok(usage());
            };
            let recursive = args.iter().any(|a| a == "--recursive" || a == "-r");
            let wal = wal_dir_for(args, path);
            let vol = open_rw(path, &wal)?;
            let entry = vol.lookup(target)?;
            if entry.is_dir && !recursive {
                vol.close_clean()?;
                eprintln!("ferrite: {target} is a directory; pass --recursive to remove it");
                return Ok(EXIT_USAGE);
            }
            let removed = vol.remove_tree(target)?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"rm\",\"removed\":{removed},\"path\":{}}}",
                    JSON_SCHEMA,
                    json_string(target)
                );
            } else {
                println!("{path}: removed {target} ({removed} entr(y/ies))");
            }
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "mv" => {
            // `ferrite mv <image> <from> <to>` — rename or move, replacing the target (F-216).
            let (Some(path), Some(from), Some(to)) =
                (positional.get(1), positional.get(2), positional.get(3))
            else {
                return Ok(usage());
            };
            let wal = wal_dir_for(args, path);
            let vol = open_rw(path, &wal)?;
            vol.rename(from, to)?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"mv\",\"from\":{},\"to\":{}}}",
                    JSON_SCHEMA,
                    json_string(from),
                    json_string(to)
                );
            } else {
                println!("{path}: {from} -> {to}");
            }
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "ln" => {
            // `ferrite ln <image> <existing> <new>` — a second name for the same file (F-233).
            // `ferrite ln -s <image> <target> <new>` — a symlink, which is a reparse point (F-612).
            let symlink = args.iter().any(|a| a == "-s" || a == "--symbolic");
            let (Some(path), Some(existing), Some(new)) =
                (positional.get(1), positional.get(2), positional.get(3))
            else {
                return Ok(usage());
            };
            let wal = wal_dir_for(args, path);
            let vol = open_rw(path, &wal)?;
            if symlink {
                let (dir, name) = split_path(new);
                vol.create_symlink(&dir, &name, existing)?;
                let shown = vol.read_link(new)?;
                if json {
                    println!(
                        "{{\"schema\":{},\"command\":\"ln\",\"target\":{},\"new\":{},\"symbolic\":true,\"readlink\":{}}}",
                        JSON_SCHEMA,
                        json_string(existing),
                        json_string(new),
                        json_string(&shown)
                    );
                } else {
                    println!("{path}: {new} -> {existing} (symbolic link)");
                }
                vol.close_clean()?;
                return Ok(EXIT_OK);
            }
            vol.link(existing, new)?;
            let nlink = vol.nlink(new)?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"ln\",\"existing\":{},\"new\":{},\"nlink\":{}}}",
                    JSON_SCHEMA,
                    json_string(existing),
                    json_string(new),
                    nlink
                );
            } else {
                println!("{path}: {existing} -> {new} (nlink {nlink})");
            }
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "diag" => {
            // `ferrite diag <image> [-o bundle.zip]` — a support bundle safe to send us (F-505).
            let Some(path) = positional.get(1) else {
                return Ok(usage());
            };
            let wal_dir = wal_dir_for(args, path);
            let out = args
                .iter()
                .position(|a| a == "-o" || a == "--out")
                .and_then(|i| args.get(i + 1))
                .cloned()
                .unwrap_or_else(|| format!("{path}.diag.zip"));

            let mut entries = Vec::new();
            entries.push(ferrite_core::diag::Entry::text(
                "version.txt",
                format!(
                    "ferrite {}\ncli schema {}\nrustc {}\n",
                    env!("CARGO_PKG_VERSION"),
                    JSON_SCHEMA,
                    option_env!("RUSTC_VERSION").unwrap_or("unknown")
                ),
            ));

            // Geometry, if the volume opens; a volume too broken to open is itself worth reporting.
            let volume_text = match open(path) {
                Ok(vol) => match vol.info() {
                    Ok(info) => format!(
                        "label: {}\nserial: {:#018x}\nsector: {}\ncluster: {}\nclusters: {}\nsize: {}\nrecord: {}\nindex block: {}\ncapacity: {}\ndirty: {}\nlogfile: {} ({})\nread-only: {}\n",
                        info.label.unwrap_or_else(|| "(none)".into()),
                        info.serial,
                        info.bytes_per_sector,
                        info.cluster_size,
                        info.cluster_count,
                        info.size_bytes,
                        info.mft_record_size,
                        info.index_block_size,
                        info.record_capacity,
                        info.dirty,
                        info.logfile_size,
                        info.journal.as_str(),
                        info.read_only
                    ),
                    Err(e) => format!("volume opened but would not report geometry: {e}\n"),
                },
                Err(e) => format!("volume did not open: {e}\n"),
            };
            entries.push(ferrite_core::diag::Entry::text("volume.txt", volume_text));

            // Last 500 decisions, redacted. Only the tail: a support bundle is not an archive.
            let log_path = std::path::Path::new(&wal_dir).join("session.log");
            let log = std::fs::read_to_string(&log_path).unwrap_or_else(|_| String::new());
            entries.push(ferrite_core::diag::Entry::text(
                "decisions.log",
                ferrite_core::diag::redact(&ferrite_core::diag::tail(&log, 500)),
            ));

            let bytes = ferrite_core::diag::bundle(&entries)?;
            std::fs::write(&out, &bytes)?;
            if json {
                let names: Vec<String> = entries.iter().map(|e| json_string(&e.name)).collect();
                println!(
                    "{{\"schema\":{},\"command\":\"diag\",\"path\":{},\"bytes\":{},\"entries\":[{}]}}",
                    JSON_SCHEMA,
                    json_string(&out),
                    bytes.len(),
                    names.join(",")
                );
            } else {
                println!(
                    "wrote {out} ({} bytes, {} entries)",
                    bytes.len(),
                    entries.len()
                );
            }
            Ok(EXIT_OK)
        }
        "export" => {
            // `ferrite export <image> <dest>` writes the tree out as files and directories (F-227).
            let (Some(path), Some(dest)) = (positional.get(1), positional.get(2)) else {
                return Ok(usage());
            };
            let dev: Arc<dyn BlockDevice> = Arc::new(open_device(path, false)?);
            let vol = Volume::open(dev)?;
            let report = ferrite_core::host::export(&vol, std::path::Path::new(dest))?;
            if json {
                let skipped: Vec<String> = report.skipped.iter().map(|s| json_string(s)).collect();
                println!(
                    "{{\"schema\":{},\"command\":\"export\",\"files\":{},\"dirs\":{},\"bytes\":{},\"skipped\":[{}]}}",
                    JSON_SCHEMA,
                    report.files,
                    report.dirs,
                    report.bytes,
                    skipped.join(",")
                );
            } else {
                for s in &report.skipped {
                    println!("{path}: skipped {s}");
                }
                println!(
                    "{path}: {} file(s), {} dir(s), {} bytes exported to {dest}",
                    report.files, report.dirs, report.bytes
                );
            }
            Ok(EXIT_OK)
        }
        "format" => {
            // `ferrite format <target> [--size BYTES] [--cluster BYTES] [--label NAME]
            //                    [--quick] [--force]` — lay a fresh volume down (F-501).
            //
            // The target is formatted in place. A non-empty target that is not already such a
            // volume needs `--force`, because that is somebody's data. `--quick` writes metadata
            // only; without it the data region is zeroed first, which is what a full format means.
            let Some(path) = positional.get(1) else {
                return Ok(usage());
            };
            let force = args.iter().any(|a| a == "--force");
            let quick = args.iter().any(|a| a == "--quick");
            let cluster = args
                .iter()
                .position(|a| a == "--cluster")
                .and_then(|i| args.get(i + 1))
                .and_then(|s| parse_size(s))
                .unwrap_or(4096);
            let label = args
                .iter()
                .position(|a| a == "--label")
                .and_then(|i| args.get(i + 1))
                .cloned()
                .unwrap_or_else(|| "Ferrite".to_string());
            let existing = std::fs::metadata(path).ok();
            let existing_len = existing.as_ref().map(|m| m.len()).unwrap_or(0);
            let size = match args
                .iter()
                .position(|a| a == "--size")
                .and_then(|i| args.get(i + 1))
                .and_then(|s| parse_size(s))
            {
                Some(n) => n,
                None if existing_len > 0 => existing_len,
                None => {
                    eprintln!("ferrite: {path} has no length to format; pass --size");
                    return Ok(EXIT_USAGE);
                }
            };
            // Any bytes at all may be somebody's data, whether or not they look like a volume
            // header we recognise: rewriting them takes `--force`, said out loud.
            if !force && existing_len > 0 {
                eprintln!("ferrite: {path} already holds data; pass --force to replace it");
                return Ok(EXIT_USAGE);
            }

            if !quick {
                // A full format leaves no readable bytes behind: zero everything, then lay the
                // metadata over it.
                use std::io::Write;
                let mut f = std::fs::File::create(path)?;
                f.set_len(size)?;
                let zeros = vec![0u8; 8 << 20];
                let mut left = size;
                while left > 0 {
                    let n = left.min(zeros.len() as u64) as usize;
                    f.write_all(&zeros[..n])?;
                    left -= n as u64;
                }
                f.sync_all()?;
            }

            let opts = ferrite_core::mkfs::ImageOptions {
                size_bytes: size,
                cluster_size: cluster as u32,
                label,
                tree: Vec::new(),
                index_growth_room: true,
                ..Default::default()
            };
            ferrite_core::mkfs::build_sparse(path, &opts)?;

            let vol = open(path)?;
            let info = vol.info()?;
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"format\",\"path\":{},\"size_bytes\":{},\"cluster_size\":{},\"bytes_per_sector\":{},\"quick\":{}}}",
                    JSON_SCHEMA,
                    json_string(path),
                    info.size_bytes,
                    info.cluster_size,
                    info.bytes_per_sector,
                    quick
                );
            } else {
                println!(
                    "{path}: formatted, {} bytes, {} B clusters, {} B sectors",
                    info.size_bytes, info.cluster_size, info.bytes_per_sector
                );
            }
            Ok(EXIT_OK)
        }
        "image" => {
            if positional.get(1).map(|s| s.as_str()) != Some("create") {
                return Ok(usage());
            }
            let Some(out) = positional.get(2) else {
                return Ok(usage());
            };
            // A volume made to be mounted gets growth room in every directory: without it a client
            // adding its 62nd name to a fresh directory was told the record was too full.
            let mut opts = ImageOptions {
                index_growth_room: true,
                ..ImageOptions::default()
            };
            let mut from: Option<String> = None;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--from" => {
                        from = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--size" => {
                        if let Some(v) = args.get(i + 1).and_then(|v| parse_size(v)) {
                            opts.size_bytes = v;
                        }
                        i += 2;
                    }
                    "--cluster" => {
                        if let Some(v) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                            opts.cluster_size = v;
                        }
                        i += 2;
                    }
                    "--label" => {
                        if let Some(v) = args.get(i + 1) {
                            opts.label = v.clone();
                        }
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            // `--from DIR` puts a real directory into the image (F-226): the usable path on a
            // machine where the FSKit extension cannot be built.
            let mut imported = None;
            if let Some(dir) = &from {
                let (tree, report) = ferrite_core::host::tree_from_dir(std::path::Path::new(dir))?;
                opts.tree = tree;
                opts.mft_records = ((report.files + report.dirs + 64) as u64).max(64);
                imported = Some(report);
            }
            // Sparse: only the metadata clusters are written, so an 8 GiB image costs megabytes
            // on disk until data lands in it (F-502).
            mkfs::build_sparse(out, &opts)?;
            if let Some(report) = &imported {
                if !json && !report.skipped.is_empty() {
                    for s in &report.skipped {
                        println!("{dir}: skipped {s}", dir = from.clone().unwrap_or_default());
                    }
                }
            }
            if json {
                println!(
                    "{{\"schema\":{},\"command\":\"image create\",\"path\":{},\"size_bytes\":{},\"cluster_size\":{},\"label\":{}}}",
                    JSON_SCHEMA,
                    json_string(out),
                    opts.size_bytes,
                    opts.cluster_size,
                    json_string(&opts.label)
                );
            } else {
                println!(
                    "wrote sparse image {out} ({} bytes declared)",
                    opts.size_bytes
                );
            }
            Ok(EXIT_OK)
        }
        _ => Ok(usage()),
    }
}

fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = if let Some(v) = s.strip_suffix("GiB").or_else(|| s.strip_suffix("G")) {
        (v, 1024u64 * 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("MiB").or_else(|| s.strip_suffix("M")) {
        (v, 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("KiB").or_else(|| s.strip_suffix("K")) {
        (v, 1024)
    } else {
        (s, 1)
    };
    num.trim().parse::<u64>().ok().map(|n| n * mult)
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[allow(dead_code)]
fn unused(_: &Node) {}

#[cfg(test)]
mod wal_dir_tests {
    use super::wal_dir_for;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    /// T-637 (F-637): an image's log sits beside it; a device's log does not go into `/dev`.
    #[test]
    fn t_637_a_device_gets_a_log_directory_it_can_create() {
        assert_eq!(
            wal_dir_for(&args(&[]), "/tmp/work.img"),
            "/tmp/work.img.ferrite-wal",
            "beside the image, so deleting the image deletes the journal"
        );
        assert_eq!(
            wal_dir_for(&args(&["--wal", "/tmp/mine"]), "/dev/disk4s1"),
            "/tmp/mine",
            "an explicit directory always wins"
        );
        let device = wal_dir_for(&args(&[]), "/dev/disk4s1");
        assert!(
            !device.starts_with("/dev/"),
            "a log directory inside /dev cannot be created without root: {device}"
        );
        assert!(
            device.ends_with("/Library/Caches/ferrite/wal/disk4s1"),
            "the per-user cache, named after the device: {device}"
        );
        assert_ne!(
            wal_dir_for(&args(&[]), "/dev/disk4"),
            device,
            "two device nodes do not share one journal"
        );
    }
}
