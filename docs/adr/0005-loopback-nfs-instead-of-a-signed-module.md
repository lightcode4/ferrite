# ADR-0005 — Mount through a loopback NFS server we own, not a signed FSKit module

- Status: accepted (owner instruction, 2026-12-22: proceed without the Apple Developer Program)
- Date: 2026-12-22
- Supersedes: the *mechanism* in SPEC §2 for F-101…F-108; the FSKit module stays in the tree, dormant

## Context

F-101 through F-108, F-602, F-604 and F-605 all wait on the same three things: a paid Apple team
identity, the restricted entitlement `com.apple.developer.fskit.fsmodule`, and notarisation.
Measured on this machine, twice: an ad-hoc `MH_BUNDLE` silently drops every entitlement
(`codesign -d --entitlements :-` prints nothing), and FSKit will not register a module without that
entitlement. So the module builds, signs and links — and cannot be loaded.

The owner's instruction is to ship without the program. That rules out the module as the mount
mechanism, and the invariants rule out the usual alternatives:

- **kext / macFUSE / SIP changes** — INV-1, forbidden in every build including dev builds.
- **"Just run as root"** — the app must not run privileged (F-604's whole point).
- **Asking the user to approve a kernel extension in System Settings** — that is macFUSE wearing a
  different hat, and it fails "no reboot, no driver".

What macOS gives every process for free is *clients* for filesystems the kernel already speaks.
Of those, NFS over loopback is the only one that can be served from pure userspace with no
portmapper, no lock daemon and no root-owned helper beyond the mount step itself:

- `mount_nfs` accepts `-o port=,mountport=,proto=tcp,nolocks`, so an NFSv3 server on a high port
  needs no `rpcbind` and no `lockd`.
- The server is an ordinary process holding our `Volume` — the same engine, the same WAL, the same
  fail-stop rules.
- The mount itself is one privileged syscall, which is exactly what F-604's authorised helper
  exists to perform. Nothing new needs privilege.

## Decision

Add `crates/ferrite-nfs`: an NFSv3 (MOUNT v3 + NFS v3) server over TCP, backed by `ferrite-core`'s
path API. `ferrite serve` runs it; the helper mounts it.

| Concern | Choice |
|---|---|
| Protocol | NFSv3 over TCP, MOUNT v3, `nolocks` (no lockd), no portmapper |
| Handle | 12 bytes: 4-byte table index + 8-byte generation. Handles survive rename because the table is ours; a stale generation gets `NFS3ERR_STALE`, never a wrong file |
| Identity | `AUTH_UNIX` accepted, mapped to the mount's `MountOptions`; `AUTH_NULL` refused, because a filesystem that ignores who is asking cannot honour the read-only promise |
| Write safety | Every mutation goes through the existing `Volume` API, so INV-2/INV-3 hold unchanged: no new write path |
| Read-only mounts | `--read-only` refuses NFS WRITE/CREATE/REMOVE/SETATTR with `NFS3ERR_ROFS` before touching the engine |
| Shutdown | `COMMIT` then `sync` then `close_clean`, so the dirty flag is cleared only after the WAL closes (F-104) |

The FSKit module in `FerriteFSModule/` is not deleted: it is the right long-term mechanism and the
day a membership exists, the switch is one preference. Until then its tests keep it honest and the
release checklist must not claim it mounts.

## Consequences

- **Good:** F-101…F-108 become testable today on this machine, with a real mounted volume that
  Finder, `ls` and any other client can read — the acceptance criterion that mattered.
- **Good:** no entitlement, no notarisation, no kernel extension, so INV-1 is untouched.
- **Cost:** a mount is an NFS mount. `mount` reports `nfs`, `df` shows the server, and the volume
  appears under `/Volumes` only if we put it there. Finder's "Eject" ejects the NFS mount, which is
  what we want, but Disk Utility will not list the volume as a physical disk.
- **Cost:** NFSv3 has no atomic `open`, no byte-range locks, and 32-bit `nfstime3` seconds. Sparse
  files are supported; hard links and symlinks are reported but not created until F-205/F-207 say so.
- **Cost:** the mount step needs root once, per mount. That is F-604's authorised helper, and its
  gate now has a real subject instead of a stub.
