# ADR-0006 — A device is opened with the user's authorization, not a daemon of ours

**Status:** accepted, 2026-12-22.

## The problem

The loopback NFS path (ADR-0005) removed the need for a privileged mount. It did not remove the need
for privileged *device* access, and that gap was invisible until it was measured:

```
$ ls -l /dev/disk0
brw-r-----  1 root  operator
$ head -c 16 /dev/disk0
head: /dev/disk0: Permission denied
```

Even on this machine, where the user is in `operator` and the mode says group-readable, macOS
refuses the read. So `ferrite mount /dev/disk4s1` — the one command a person with a Windows SSD
actually wants — failed with `EACCES`, for reads as well as writes.

The existing design point was a helper daemon (`apps/FerriteHelper`, F-111) installed once and spoken
to over XPC. That needs `SMJobBless` or `SMAppService`, a launch agent or daemon, an installer step,
and a permanent privileged process on the user's machine — for a task that lasts as long as one
mount. The gate test `t_604` already forbids `SMJobBless`, `AuthorizationCreate`, `setuid`, `sudo`
and `launchctl load` in shipped sources, deliberately.

## Decision

Ask, per mount, with Apple's own tool. `/usr/libexec/authopen -stdoutpipe` requests the
`sys.openfile.readonly|readwrite.<path>` right from the security agent — a system dialog, in Apple's
UI — opens exactly that path, and returns the descriptor over a socketpair as `SCM_RIGHTS` data.

- The CLI (`ferrite mount`, `ferrite serve`, `ferrite info`) tries a plain open first. Only
  `PermissionDenied` leads to `authopen`; a missing path, a directory or a non-NTFS boot sector is
  reported as itself, because a password prompt for those would be a lie.
- Receiving the control message needs `recvmsg`, which cannot be written in safe Rust. That code
  lives in `crates/ferrite-ffi/src/device_open.rs`, the crate this repository already designates for
  `unsafe` (AGENTS.md §7). No new dependency: `socketpair`, `recvmsg` and `close` are declared
  directly.
- A block device has no length in `stat`. `FileDevice::open_device` reads the volume's own boot
  sector and uses `total_sectors × bytes_per_sector`, so the engine bounds itself to what NTFS
  believes the volume is — no `DKIOCGETBLOCKCOUNT` ioctl, no privileged call.
- `ferrite serve` therefore holds a descriptor that was authorized for this mount and for nothing
  else. When the server exits, the authorization is gone: there is no state to clean up, no daemon to
  uninstall, and no way for a later process to inherit it.

## What it costs

- One system dialog the first time in a session that touches a device. The user can cancel, and then
  the mount does not happen — `t_604`'s promise ("no privilege beyond what the user grants") holds
  more literally than the daemon design would have.
- The prompt names `authopen`, not Ferrite, unless we pass an `AuthorizationExternalForm`
  (`-extauth`). Accepting Apple's naming is the price of not holding an authorization reference of
  our own; `-extauth` needs `AuthorizationCreate`, which the gate forbids. The CLI prints a line
  before opening a device so the dialog is not a surprise.

## What this supersedes

- F-111's helper stays in the tree, with its policy and its tests, but it is not in the mount path
  and nothing installs it. Its job (formatting a device, which needs the device open *and*
  long-running) would use the same `authopen` descriptor, not an XPC daemon.
- `RELEASE.md` says a device needs authorization; the earlier text implied only writes did.

## Evidence

- `crates/ferrite-ffi/src/device_open.rs::authorized_descriptor_round_trips_through_authopen` proves
  the fd-passing half end to end (write through the received descriptor, verify the bytes on disk).
- `blockdev::declared_length` is unit-tested against a real `mkfs` boot sector and against garbage.
- Measured on this machine: `/dev/disk0` is unreadable without authorization even for a user in
  `operator`, which is what made the daemon-free design necessary rather than merely nicer.
