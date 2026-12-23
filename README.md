# Ferrite

NTFS read-write on macOS without a kernel extension, without macFUSE, and without lowering your
security.

Ferrite is an NTFS engine written from scratch in Rust, a CLI that mounts it, and a menu-bar app that
shows what is mounted. The trick that makes it need no privilege: `ferrite serve` runs a small NFSv3
server on `127.0.0.1`, and the kernel's own NFS client mounts it. Your files are served by our engine;
the mount is an ordinary user mount.

```sh
ferrite image create ~/Desktop/disk.img --size 64GiB --label DATA
ferrite volume mode ~/Desktop/disk.img rw
ferrite mount ~/Desktop/disk.img --at ~/mnt/data
cp ~/Downloads/thing.zip ~/mnt/data/
ferrite umount ~/mnt/data
```

On a Windows disk, pass the device (`diskutil list` names it). macOS keeps raw disks from every
unprivileged process, so the first device mount asks for authorization in a **system dialog** — for
that one disk, for that one mount. Nothing is installed, no daemon keeps running, and there is no
`sudo` anywhere:

```sh
ferrite mount /dev/disk4s1 --mode ro --at ~/mnt/windows   # look first
ferrite mount /dev/disk4s1 --at ~/mnt/windows             # then write
```

Images need no dialog at all.

## Install

Download the archive from Releases, verify it, install it:

```sh
shasum -a 256 -c Ferrite-*.zip.sha256
ditto -x -k Ferrite-*.zip .
cd Ferrite-*/ && ./install.sh --dry-run   # look first
./install.sh                              # ~/Applications + ~/.local/bin, no password
```

Everything is signed ad-hoc: macOS warns the first time you open the app (right-click → Open), and the
bundled FSKit extension is included only for inspection — loading it requires an entitlement Apple
grants per team, which this build does not have and does not need. [RELEASE.md](RELEASE.md) states
exactly what is missing and why, in order.

## What it does today

- Mount an NTFS image or device read-write, read-only, or read-only-then-decide.
- Create, read, write, append, rename, delete, list, and copy trees in and out.
- Create NTFS volumes and images from scratch, verify a volume, repair the safe subset.
- Everything is journalled: a write goes through a WAL, and an unclean shutdown is replayed, not
  "repaired" by guessing.
- The menu-bar app shows what is mounted, what mode it is in, and ejects it.

## Build

```sh
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
cargo test                 # the engine, the CLI, the protocol, the invariants
make app appcheck          # the menu-bar app and its headless model checks
make dist distcheck        # the archive you can hand to someone, and the proof it is honest
make devicecheck           # the real device path: attach, repair the journal, mount, write, verify
cargo test -p ferrite-nfs --test e2e_mount -- --ignored --test-threads=1   # real mounts
```

`AGENTS.md` holds the engineering rules (the invariants, the repo map, what a mount is),
`SPEC.md` the acceptance criteria with one test pinned per feature, `features.md` the product
catalogue, and `PROGRESS.md` the running record of what was built, what broke, and what was chosen
without asking.

## What was it built on?

Not on anyone else's NTFS code. The incumbents are kernel drivers (Paragon's UFSD, Tuxera's driver) or
user-space drivers over `NTFS-3G` + `macFUSE` (Mounty) — see `research/rea-ntfs-for-mac.md` for the
study, sourced. Ferrite's engine, the NFS server, the CLI and the app are ours, in this repository,
under the MIT licence in `LICENSE`; no `ntfs-3g`, no `libntfs`, no FUSE.

The licence/trial code in `apps/Ferrite/Sources/LicensePolicy.swift` is a tested decision function, and
this build never calls it: nothing you copy through Ferrite expires, and no file operation is ever
gated. It exists because a paid build would need it, and because "a licence may not break a filesystem"
is worth having as a test rather than a promise.
