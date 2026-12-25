//! Mount bookkeeping: a persisted per-volume mode, a real NFS mount, and one event per change.
//!
//! ADR-0005 made `ferrite serve` (loopback NFSv3) the mount mechanism, so "automount" is a decision
//! this tool makes rather than a signed module loading itself: the mode a volume mounts with lives in
//! a file, and `ferrite mount` reads it back after a restart (F-103). Every mount and unmount appends
//! exactly one record to the event log, so a UI has one add and one remove per volume to show
//! (F-105).
//!
//! State lives in `$FERRITE_STATE_DIR`, or `~/Library/Application Support/Ferrite` — the file is
//! plain text so it can be read, diffed and repaired with `cat` and `grep`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const MODE_RW: &str = "rw";
pub const MODE_RO: &str = "ro";

/// One volume's remembered settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeEntry {
    pub image: String,
    pub mode: String,
    pub mount_point: Option<String>,
    pub pid: Option<u32>,
    pub listen: Option<String>,
    /// Where to drop the file that asks the server to stop and close the volume cleanly.
    pub stop_file: Option<String>,
    /// The mount point this volume was last mounted at, kept across unmounts so `automount` has
    /// somewhere to put it back (F-613). Distinct from `mount_point`, which means "mounted now".
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub kind: String,
    pub mount_point: String,
    pub mode: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct State {
    pub automount: bool,
    pub volumes: Vec<VolumeEntry>,
}

pub fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("FERRITE_STATE_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    Path::new(&home).join("Library/Application Support/Ferrite")
}

fn volumes_path(dir: &Path) -> PathBuf {
    dir.join("volumes.txt")
}

fn events_path(dir: &Path) -> PathBuf {
    dir.join("events.txt")
}

/// Parse the volume file. A malformed line is skipped rather than fatal: a settings file that lost a
/// byte must not stop an unmount.
pub fn read_state(dir: &Path) -> State {
    let mut state = State::default();
    let Ok(text) = std::fs::read_to_string(volumes_path(dir)) else {
        return state;
    };
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.as_slice() {
            ["automount", v] => state.automount = *v == "on",
            ["volume", image, mode, mount_point, pid, listen, stop, at] => {
                state.volumes.push(VolumeEntry {
                    image: (*image).to_string(),
                    mode: (*mode).to_string(),
                    mount_point: nonempty(mount_point),
                    pid: pid.parse().ok(),
                    listen: nonempty(listen),
                    stop_file: nonempty(stop),
                    at: nonempty(at),
                })
            }
            ["volume", image, mode, mount_point, pid, listen, stop] => {
                state.volumes.push(VolumeEntry {
                    image: (*image).to_string(),
                    mode: (*mode).to_string(),
                    mount_point: nonempty(mount_point),
                    pid: pid.parse().ok(),
                    listen: nonempty(listen),
                    stop_file: nonempty(stop),
                    at: nonempty(mount_point),
                })
            }
            _ => {}
        }
    }
    state
}

pub fn write_state(dir: &Path, state: &State) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut out = String::new();
    out.push_str(&format!(
        "automount\t{}\n",
        if state.automount { "on" } else { "off" }
    ));
    for v in &state.volumes {
        out.push_str(&format!(
            "volume\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            v.image,
            v.mode,
            v.mount_point.clone().unwrap_or_else(|| "-".into()),
            v.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
            v.listen.clone().unwrap_or_else(|| "-".into()),
            v.stop_file.clone().unwrap_or_else(|| "-".into()),
            v.at.clone().unwrap_or_else(|| "-".into())
        ));
    }
    std::fs::write(volumes_path(dir), out)
}

fn nonempty(s: &str) -> Option<String> {
    if s == "-" || s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// The mode a volume should mount with: whatever was last set, read-write by default.
pub fn mode_for(dir: &Path, image: &str) -> String {
    read_state(dir)
        .volumes
        .into_iter()
        .find(|v| v.image == image)
        .map(|v| v.mode)
        .unwrap_or_else(|| MODE_RW.to_string())
}

pub fn set_mode(dir: &Path, image: &str, mode: &str) -> std::io::Result<()> {
    let mut state = read_state(dir);
    match state.volumes.iter_mut().find(|v| v.image == image) {
        Some(v) => v.mode = mode.to_string(),
        None => state.volumes.push(VolumeEntry {
            image: image.to_string(),
            mode: mode.to_string(),
            mount_point: None,
            pid: None,
            listen: None,
            stop_file: None,
            at: None,
        }),
    }
    write_state(dir, &state)
}

pub fn set_automount(dir: &Path, on: bool) -> std::io::Result<()> {
    let mut state = read_state(dir);
    state.automount = on;
    write_state(dir, &state)
}

/// The `-o` string the mount is given.
///
/// `rsize`/`wsize` are not optional detail: without them macOS settles on 32 or 64 KiB transfers and
/// every file costs many RPCs. Measured on this Mac, two freshly made volumes side by side, the same
/// tree copied into each — 1 000 files of 4 KiB: **64.0 s** at the default size, **6.19 s** asking for
/// 128 KiB; one 128 MiB file: 6.43 s vs **1.77 s**, `shasum` identical in both. The server advertises
/// 128 KiB in `FSINFO` (T-638 pins that a write of that size is stored whole), so asking for it is
/// asking for what is already offered.
fn mount_options(port: &str) -> String {
    format!(
        "vers=3,tcp,port={port},mountport={port},nolocks,nobrowse,rsize={MAX_IO},wsize={MAX_IO}"
    )
}

/// Kept next to `mount_options` so the number in the string is the number the server promises.
const MAX_IO: u32 = ferrite_nfs::nfs::MAX_IO;

#[allow(clippy::too_many_arguments)]
fn record_mounted(
    dir: &Path,
    image: &str,
    mode: &str,
    mount_point: &str,
    pid: u32,
    listen: &str,
    stop_file: &Path,
) -> std::io::Result<()> {
    let mut state = read_state(dir);
    let entry = VolumeEntry {
        image: image.to_string(),
        mode: mode.to_string(),
        mount_point: Some(mount_point.to_string()),
        pid: Some(pid),
        listen: Some(listen.to_string()),
        stop_file: Some(stop_file.display().to_string()),
        at: Some(mount_point.to_string()),
    };
    match state.volumes.iter_mut().find(|v| v.image == image) {
        Some(v) => *v = entry,
        None => state.volumes.push(entry),
    }
    write_state(dir, &state)
}

fn record_unmounted(dir: &Path, image: &str) -> std::io::Result<()> {
    let mut state = read_state(dir);
    if let Some(v) = state.volumes.iter_mut().find(|v| v.image == image) {
        v.mount_point = None;
        v.pid = None;
        v.listen = None;
        v.stop_file = None;
    }
    write_state(dir, &state)
}

pub fn append_event(dir: &Path, e: &Event) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let line = format!(
        "{}\t{}\t{}\t{}\t{}\t{}\n",
        e.kind,
        e.mount_point,
        e.mode,
        e.capacity_bytes,
        e.free_bytes,
        e.reason.replace('\t', " ")
    );
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(events_path(dir))?;
    f.write_all(line.as_bytes())
}

pub fn read_events(dir: &Path) -> Vec<Event> {
    let Ok(text) = std::fs::read_to_string(events_path(dir)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            match f.as_slice() {
                [kind, mount_point, mode, capacity, free, reason] => Some(Event {
                    kind: (*kind).to_string(),
                    mount_point: (*mount_point).to_string(),
                    mode: (*mode).to_string(),
                    capacity_bytes: capacity.parse().unwrap_or(0),
                    free_bytes: free.parse().unwrap_or(0),
                    reason: (*reason).to_string(),
                }),
                _ => None,
            }
        })
        .collect()
}

/// Start `ferrite serve` for this image and mount its export at `mount_point`.
///
/// The server prints one line of JSON with its address; that is the whole handshake. The child keeps
/// running after this process exits, and its pid is remembered so `unmount` can stop it.
pub fn mount(
    dir: &Path,
    exe: &Path,
    image: &str,
    mode: &str,
    mount_point: &str,
) -> Result<Event, String> {
    let wal = dir.join("wal");
    let stop_file = dir.join(format!(
        "stop-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .arg(image)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--wal")
        .arg(&wal)
        .arg("--stop-file")
        .arg(&stop_file)
        .arg("--json")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if mode == MODE_RO {
        cmd.arg("--read-only");
    }
    let mut child = cmd.spawn().map_err(|e| format!("start server: {e}"))?;
    let stdout = child.stdout.take().ok_or("server has no stdout")?;
    let mut line = String::new();
    let mut reader = BufReader::new(stdout);
    reader
        .read_line(&mut line)
        .map_err(|e| format!("read server address: {e}"))?;
    let addr = match json_field(&line, "listen") {
        Some(addr) => addr,
        None => {
            // The server died before its handshake line, which means the reason is in its stderr —
            // an unusable image, a device that needs authorization, a volume Windows did not close.
            // Reporting "did not print its address" and dropping that sentence is how a real
            // diagnosis turns into a riddle (seen in the app: mounting a non-NTFS device said
            // "server did not print its address: " with nothing after the colon).
            let mut said = String::from_utf8_lossy(&{
                let mut buf = Vec::new();
                let _ = std::io::Read::read_to_end(
                    &mut child.stderr.take().expect("stderr is piped"),
                    &mut buf,
                );
                buf
            })
            .trim()
            .to_string();
            if said.is_empty() {
                let mut rest = String::new();
                let _ = std::io::Read::read_to_string(&mut reader, &mut rest);
                said = rest.trim().to_string();
            }
            let status = child.wait().map(|s| s.to_string()).unwrap_or_default();
            // `serve --json` answers in JSON; a person reading a window should see the sentence
            // inside it, not the envelope.
            if said.starts_with('{') {
                if let Some(message) = json_field(&said, "message") {
                    said = message;
                }
            }
            // The caller adds its own category ("invalid argument: …"), so a sentence that already
            // carries one would read "invalid argument: invalid argument: …".
            for prefix in [
                "invalid argument: ",
                "i/o error: ",
                "not found: ",
                "refused: ",
            ] {
                if let Some(rest) = said.strip_prefix(prefix) {
                    said = rest.to_string();
                    break;
                }
            }
            return Err(if said.is_empty() {
                format!("the server stopped before it was ready ({status})")
            } else {
                said
            });
        }
    };
    let port = addr.rsplit(':').next().unwrap_or_default().to_string();
    let pid = child.id();

    let status = Command::new("/sbin/mount")
        .arg("-t")
        .arg("nfs")
        .arg("-o")
        .arg(mount_options(&port))
        .arg("127.0.0.1:/export")
        .arg(mount_point)
        .status()
        .map_err(|e| format!("mount: {e}"))?;
    if !status.success() {
        let _ = child.kill();
        return Err(format!("mount exited {status}"));
    }

    record_mounted(dir, image, mode, mount_point, pid, &addr, &stop_file)
        .map_err(|e| e.to_string())?;
    let (capacity, free) = capacity_of(mount_point);
    let event = Event {
        kind: "add".into(),
        mount_point: mount_point.to_string(),
        mode: mode.to_string(),
        capacity_bytes: capacity,
        free_bytes: free,
        reason: reason_for(mode),
    };
    append_event(dir, &event).map_err(|e| e.to_string())?;
    Ok(event)
}

pub fn unmount(dir: &Path, target: &str) -> Result<Event, String> {
    let state = read_state(dir);
    // `target` is a mount point or an image; find the entry either way.
    let entry = state
        .volumes
        .iter()
        .find(|v| v.mount_point.as_deref() == Some(target) || v.image == target)
        .cloned()
        .ok_or_else(|| format!("no ferrite volume at {target}"))?;
    let point = entry
        .mount_point
        .clone()
        .ok_or_else(|| format!("{} is not mounted", entry.image))?;
    let status = Command::new("/sbin/umount")
        .arg(&point)
        .status()
        .map_err(|e| format!("umount: {e}"))?;
    if !status.success() {
        return Err(format!("umount exited {status}"));
    }
    // Ask the server to stop the way a kill cannot: write its stop file, let it flush and clear the
    // dirty flag, and only force it if it is still there after a few seconds.
    if let Some(stop) = &entry.stop_file {
        let _ = std::fs::write(stop, b"stop");
    }
    if let Some(pid) = entry.pid {
        // `kill -0` says "No such process" on stderr when the server has already gone, which is the
        // normal case; a routine unmount must not print that at the user.
        let alive = || -> bool {
            Command::new("/bin/kill")
                .arg("-0")
                .arg(pid.to_string())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        let mut waited = 0;
        while alive() && waited < 60 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            waited += 1;
        }
        if alive() {
            let _ = Command::new("/bin/kill")
                .arg("-9")
                .arg(pid.to_string())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    if let Some(stop) = &entry.stop_file {
        let _ = std::fs::remove_file(stop);
    }
    record_unmounted(dir, &entry.image).map_err(|e| e.to_string())?;
    let event = Event {
        kind: "remove".into(),
        mount_point: point,
        mode: entry.mode.clone(),
        capacity_bytes: 0,
        free_bytes: 0,
        reason: "unmounted".into(),
    };
    append_event(dir, &event).map_err(|e| e.to_string())?;
    Ok(event)
}

fn reason_for(mode: &str) -> String {
    if mode == MODE_RO {
        "Mounted read-only".to_string()
    } else {
        "Mounted read-write; changes go through the journal".to_string()
    }
}

/// Capacity and free space of a mount point, via `statfs(1)`-equivalent `df -k`.
fn capacity_of(mount_point: &str) -> (u64, u64) {
    let Ok(out) = Command::new("/bin/df").arg("-k").arg(mount_point).output() else {
        return (0, 0);
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(row) = text.lines().nth(1) else {
        return (0, 0);
    };
    let f: Vec<u64> = row
        .split_whitespace()
        .filter_map(|c| c.parse::<u64>().ok())
        .collect();
    match f.as_slice() {
        // `df -k`: filesystem, 1024-blocks, used, available, capacity, mounted-on.
        [total, _used, avail, ..] => (total * 1024, avail * 1024),
        _ => (0, 0),
    }
}

/// The value of a top-level string field in one flat JSON object, without a JSON dependency.
fn json_field(line: &str, name: &str) -> Option<String> {
    let key = format!("\"{name}\":\"");
    let start = line.find(&key)? + key.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

// ---- coming back after a login (F-613) ---------------------------------------------------------

/// Where the login item lives: `~/Library/LaunchAgents`, unless a test points somewhere else.
///
/// A user LaunchAgent needs no privilege and no installer, which is the whole reason the product
/// has no privileged component: the thing that puts volumes back is a file the user could have
/// written by hand, and `launchd` runs it as the user, with the user's authorization for any device.
pub fn launch_agents_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("FERRITE_LAUNCH_AGENTS") {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    Path::new(&home).join("Library/LaunchAgents")
}

pub const AGENT_LABEL: &str = "com.lightcode4.ferrite.automount";

pub fn agent_path() -> PathBuf {
    launch_agents_dir().join(format!("{AGENT_LABEL}.plist"))
}

/// Write the login item that runs `exe automount`. Returns where it was written.
///
/// The plist names the binary that is running now, so an app bundle and a Homebrew binary each
/// install their own copy rather than pointing at a path that may not exist after an upgrade.
pub fn install_agent(exe: &Path) -> std::io::Result<PathBuf> {
    let dir = launch_agents_dir();
    std::fs::create_dir_all(&dir)?;
    let path = agent_path();
    let exe = exe.display().to_string();
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>automount</string>
    </array>
    <key>RunAtLoad</key><true/>
    <key>ProcessType</key><string>Interactive</string>
    <key>LowPriorityIO</key><true/>
</dict>
</plist>
"#
    );
    std::fs::write(&path, plist)?;
    Ok(path)
}

/// Remove the login item, if it is there. Moving a volume out of automount is not an error when it
/// was never in it.
pub fn remove_agent() -> std::io::Result<bool> {
    match std::fs::remove_file(agent_path()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// One volume `automount` dealt with: what it tried, and what came of it.
#[derive(Debug, Clone)]
pub struct AutomountOutcome {
    pub image: String,
    pub mount_point: String,
    pub mounted: bool,
    pub reason: String,
}

/// Put back every volume that has a remembered mount point and is not mounted now.
///
/// Deliberately quiet about volumes with no memory (never mounted) and about those already mounted:
/// a login item that remounts what is already there would fail with "mount point busy" and teach the
/// user to ignore its errors.
pub fn automount(dir: &Path, exe: &Path) -> Vec<AutomountOutcome> {
    let state = read_state(dir);
    let mut out = Vec::new();
    for v in &state.volumes {
        let Some(at) = v.at.clone() else { continue };
        if v.mount_point.is_some() {
            continue;
        }
        if let Err(e) = std::fs::create_dir_all(&at) {
            out.push(AutomountOutcome {
                image: v.image.clone(),
                mount_point: at,
                mounted: false,
                reason: format!("cannot create the mount point: {e}"),
            });
            continue;
        }
        match mount(dir, exe, &v.image, &v.mode, &at) {
            Ok(_) => out.push(AutomountOutcome {
                image: v.image.clone(),
                mount_point: at,
                mounted: true,
                reason: reason_for(&v.mode),
            }),
            Err(why) => out.push(AutomountOutcome {
                image: v.image.clone(),
                mount_point: at,
                mounted: false,
                reason: why,
            }),
        }
    }
    out
}

#[cfg(test)]
mod mount_options_tests {
    use super::mount_options;

    /// T-638 (F-638): the mount asks for the transfer size the server already advertises.
    ///
    /// The numbers behind this, two fresh volumes on one Mac: 1 000 files of 4 KiB took **64.0 s** at
    /// the default transfer size and **6.19 s** with `rsize`/`wsize` set; one 128 MiB file took 6.43 s
    /// and 1.77 s. Both copies returned identical bytes (`shasum` matched the source), and the 128 KiB
    /// write this depends on is pinned by `t_638_a_full_size_write_is_stored_whole`.
    #[test]
    fn t_638_the_mount_asks_for_full_size_rpcs() {
        let options = mount_options("12049");
        assert!(
            options.contains("rsize=131072") && options.contains("wsize=131072"),
            "the mount must ask for 128 KiB transfers, else the client settles on 32/64 KiB: {options}"
        );
        assert_eq!(
            options,
            "vers=3,tcp,port=12049,mountport=12049,nolocks,nobrowse,rsize=131072,wsize=131072",
            "the rest of the line is unchanged"
        );
        // The advertised size and the asked-for size must not drift apart: a client allowed to send
        // more than the server accepts would be refused, and one allowed less wastes the round trip.
        assert!(
            options.contains(&format!("rsize={}", ferrite_nfs::nfs::MAX_IO)),
            "the number is the server's own advertisement"
        );
    }
}
