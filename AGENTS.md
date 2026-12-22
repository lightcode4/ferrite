# AGENTS.md — operating rules for this repository

This file is the contract for any agent (human or AI) that changes code or specs here.
Read it fully before your first edit. `SPEC.md` is the technical source of truth;
`features.md` is the product truth; this file is *how we are allowed to work*.
If the three disagree, stop and fix the disagreement — do not pick a side silently.

### 6.2b Attribute overflow belongs in `$ATTRIBUTE_LIST`

A record is 1 KiB and a hard link costs one `$FILE_NAME` attribute, so a file with many names runs
out of room (F-229). We write the shape Windows writes: the base record keeps one name plus an
`$ATTRIBUTE_LIST` (0x20) whose entries say `(type, name, start_vcn, record, attribute id)` for every
attribute, and the rest live in extension records (`$FILE_NAME` still the only attribute we spill)
with header `base record` set to the base. Three rules follow, and all three are load-bearing:

- **Read through the list, not the base.** `Volume::link_values` / `extension_records` are the only
  correct ways to ask "what names does this record have"; counting `$FILE_NAME` in the base record
  under-counts `st_nlink` and makes a link invisible to rename and unlink.
- **One layout, rebuilt whole.** Every name edit (link, unlink, rename, move) recomputes the entire
  name set and calls `rewrite_names`, which either keeps everything in the base or re-spills it.
  Editing one attribute in place leaves the list and the records disagreeing.
- **An extension record is not a file.** It is not reachable from any directory index, so `verify`
  must not call it orphaned; it reports `ATTRIBUTE_LIST_BROKEN` (0x8001, class `attrlist`) when a list
  entry names a record that is not that base's live extension, or an attribute that record does not
  hold. Freeing a record frees its extensions in the same transaction.

### 6.2c Geometry is data, never a constant

Sector size, record size and cluster size are read from the boot sector and carried in one `Geo`
value (F-230). `mkfs` validates them — sector in {512, 1024, 2048, 4096}, record a power of two,
`record >= sector`, record `<= 4096`, cluster a multiple of the sector — and refuses a contradictory
shape by name instead of writing a volume that cannot be read. Nothing sizes a `$FILE_NAME`, an index
block or a fixup array from a hard-coded 1024. A 4Kn volume has 4096-byte records *and* 4096-byte
sectors; 4096-byte sectors with 1024-byte records is the one combination we reject outright.

### 6.2d A cluster of zeros is a hole

`build_data_attr` decides sparsity per cluster (F-231): a cluster whose bytes are all zero becomes a
sparse run, which stores nothing and appears in no bitmap. The cluster-count arithmetic follows — the
attribute's allocated size counts *stored* clusters, not mapped ones — and any write that lands in a
hole must give it storage first (`allocate_at` splits the sparse run) instead of mapping a VCN and
finding no LCN. The same rule runs the other way (F-232): a cluster this write covered completely and
left holding only zeros is freed and turned back into a hole (`sparsify_at` then `coalesce`), so
"write zeros" never quietly keeps paying for space it no longer needs.

### 6.2e A refusal is decided before the first byte

Every read-write mount answers three questions from a read-only probe — is `$LogFile` busy, is
`VOLUME_DIRTY` set, is there a hibernation file — and refuses with `Refusal::code()`
(`BUSY_LOGFILE`, `VOLUME_DIRTY`, `HIBERNATED`) before replaying anything, before setting the dirty
bit, before writing the session marker (F-107). A refused mount must leave the image byte-identical;
that is what makes "mount it read-only and look" a safe default for a stranger's disk.

A dirty bit is only repairable when it is ours: a staged journal (`Wal::pending`) or our `mounted`
marker in the log directory. Anything else belongs to a session we cannot see, so it is refused
unless the caller opts in. The dirty bit itself is written *inside* the first mutation's own
transaction (`Volume::stage_dirty`) — never as a separate barrier — so a crash either keeps the bit
and the write or neither.

### 6.3 Host directories are copied literally

`host::tree_from_dir` and `host::export` (F-226, F-227) move data between a real directory and an
image. Neither follows a symlink: importing one would claim the image contains data it does not have,
and exporting one would write a link where a file was expected. Exporting also leaves runs of zeros
as holes on the host (`host::write_sparse`, F-238), so a file that cost nothing in the image does not
become a dense file on APFS. Both report what they skipped, by name, and both sort entries so the
same directory always produces the same image. These two
directions are the usable path when the FSKit extension cannot be built on the machine.

### 6.5 A mount is a loopback NFS server, and the CLI owns it

`ferrite serve <image>` (ADR-0005) binds `127.0.0.1`, exports the volume as `/export`, and prints the
`mount -t nfs …` line for the stock macOS client. No root, no entitlement, no kext. `ferrite mount
<image> [--at DIR]` wraps that: it starts the server, reads its address from the first stdout line,
mounts, and remembers `{image, mode, mount point, pid, stop file}` in
`~/Library/Application Support/Ferrite/volumes.txt` (`$FERRITE_STATE_DIR` overrides the directory, and
the e2e tests rely on that). `ferrite unmount` unmounts and then **writes the stop file** rather than
killing the server: a killed server never flushes or clears `VOLUME_DIRTY`, and macOS never sends
`UMNT`. `ferrite events` is the add/remove log a UI draws from.

Two consequences for anyone touching this: the engine sees exactly one writer (the server's
`Mutex<State>`), so do not add a second path that mutates a mounted volume; and anything that ends a
session must go through `State::end_session`, because the protocol will not ask for it.

A **raw disk** is a different problem: macOS denies `/dev/diskN` to every unprivileged process, reads
included, so there is no "just open it" path. `open_device` in the CLI tries a plain open first and,
only on `PermissionDenied`, asks Apple's `/usr/libexec/authopen` for that one path and receives the
descriptor over a socketpair (ADR-0006). The receiving half lives in `ferrite-ffi` because
`recvmsg` cannot be safe Rust; the engine never sees it. Consequences: never prompt for a path that
failed for any other reason, never keep the descriptor after the mount ends, and never claim a device
mount "needs no privilege" — it needs the user's, once, which is the point.

### 6.4 The CLI is tested through its own binary

Every verb a user can type is reachable from `crates/ferrite-cli/scripts/
  uninstall.sh            # removes everything of ours and nothing else (F-114), --dry-run/--json
docs/screenshots/         # evidence the window was looked at (F-115): empty state and populated list
tests/cli.rs`, which runs the real
`ferrite` binary (`env!("CARGO_BIN_EXE_ferrite")`) against a scratch image and reads the `--json`
output rather than internal state. A verb added to `usage()` without a case in that file is a verb we
have not shipped; a failure that only shows up there is a wiring bug, not a core bug — those belong
in the core suites instead.

An error the caller cannot fix by changing arguments gets its own `Error` variant and exit code:
`NoSpace` is exit 6 and `ENOSPC` (F-235), not `InvalidArg`. A failed write must allocate nothing, so
the plan is discarded whole and the volume still verifies clean.

---

## 1. What this repo is

**Ferrite** — a read/write NTFS filesystem for macOS, delivered as a user-space
**FSKit file-system module** (an `FSUnaryFileSystem` app extension) plus a container
app, CLI, and privileged helper. Codename `ferrite`, engine crate `ferrite-core`,
CLI binary `ferrite`, bundle id `com.lightcode4.ferrite`.

We reimplement the NTFS on-disk format ourselves. We do **not** ship, link, or
shell out to `ntfs-3g`, Paragon UFSD, Tuxera, `macFUSE`, or Apple's `mount_ntfs`.

---

## 2. Non-negotiable invariants

Each invariant names where it is enforced. Breaking one is a stop-the-line defect,
not a code-review comment.

| ID | Invariant | Enforced by |
|---|---|---|
| **INV-1** | **No kernel extension. No `macFUSE`. No SIP/Recovery-Mode security downgrade.** Ever, in any build configuration, including dev builds. | `tests/gate/no_kext.rs` + release checklist + manual `kmutil showloaded` inspection |
| **INV-2** | **No write reaches a volume that has not passed the pre-write gate** (`$LogFile` empty or replayed, dirty flag understood, geometry validated, checkpoint written). | `ferrite-core::write::gate`, checked in `T-401`, `T-403`, `T-407` |
| **INV-3** | **Every metadata mutation is a WAL transaction.** No ad-hoc metadata write path, no "quick fix" that bypasses `Txn`. | `T-401`; `#![deny(clippy::disallowed_methods)]` on raw `BlockDevice::write` outside `ferrite-core::txn` |
| **INV-4** | **No `panic!`/`unwrap`/`expect`/indexing that can panic in the I/O path.** Panics must never cross the C ABI boundary into FSKit. | `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]` in `ferrite-core`; `catch_unwind` at the FFI trampoline |
| **INV-5** | **The volume is fail-stop, not best-effort.** On any detected structural inconsistency, drop to read-only and return `EIO` (`Error::Fault { code }`, sticky for the handle) — never "repair while serving". | `T-408`, `volume::fail_stop` |
| **INV-6** | **Names are stored and returned as exact UTF-16 code units.** No Unicode normalization is applied on lookup or create; case folding uses `$UpCase` only. | `T-202`, `T-201` |
| **INV-7** | **Every feature ID in `features.md` has exactly one test ID in `SPEC.md`, and that test exists in the tree and passes in CI. One test id may name several functions (a read-side and a write-side proof of the same criterion).** | `cargo xtask spec-lint` (fails the build) |
| **INV-8** | **No new runtime dependency without an ADR** in `docs/adr/`. Dev/test-only dependencies need only a PR note. | review gate |

---

## 3. Repo map

```
AGENTS.md                 # this file — rules
features.md               # product feature catalogue (F-xxx), priority, competitor contrast
SPEC.md                   # spec: acceptance criteria + one test per feature + build plan
RELEASE.md                # what this build is and what an ad-hoc signature cannot do (checked by T-602)
scripts/dist.sh           # `make dist`: release CLI + app + extension, checksummed, zipped (F-116)
scripts/install.sh        # installs into $HOME only; verifies SHA256SUMS; --dry-run (F-116)
docs/dist/README.txt      # the note that ships in the archive: install, limits, how to verify
research/rea-ntfs-for-mac.md  # REA study of the incumbent NTFS-for-mac products
docs/adr/                 # architecture decision records (0001-…)
crates/
  ferrite-core/           # on-disk format engine (no Apple APIs, pure Rust, testable on any OS)
    src/boot/             # boot sector, BPB, MFT geometry
    src/mft/              # FILE records, attributes, runlists
    src/attr/             # $STANDARD_INFORMATION, $FILE_NAME, $DATA, $INDEX_*, …
    src/upcase/           # $UpCase load + fold
    src/txn/              # WAL: txn lifecycle, replay, checkpoint
    src/fs/               # POSIX-facing VFS layer: lookup, readdir, create, unlink, rename, read, write
    src/volume/           # mount, geometry validation, dirty/log checks, verify, format
  ferrite-cli/            # `ferrite` CLI (thin over core)
    src/mounts.rs         # saved per-volume mode, `ferrite mount`/`unmount`, the add/remove event log
  ferrite-nfs/            # loopback NFSv3 server (ADR-0005): xdr, rpc, handles, nfs, mount, server
  ferrite-ffi/            # C ABI (`frt_*`) exposing the VFS to Swift; no business logic (F-239)
    src/device_open.rs    # `authopen` + SCM_RIGHTS: a device descriptor the user authorized (ADR-0006)
apps/
  Ferrite/                # SwiftUI menu-bar + volume window (`make app`)
    Sources/VolumeModel.swift   # mount table + per-volume mode + eject — no SwiftUI, so it is testable
    Sources/FerriteApp.swift    # MenuBarExtra + volume list; renders the model, decides nothing
    Sources/LicensePolicy.swift # trial clock, Ed25519 key, and the rule that expiry blocks no I/O
    Sources/UpdatePolicy.swift  # signed package, mounted-volume veto, resumable install journal
    Sources/StateDump.swift     # `--dump-state`: the model's rows as JSON, before any window exists (F-503)
    Tests/main.swift            # `make appcheck`: the model against a fake source and a memory store
    Tests/License/main.swift    # `make licensecheck`: the licence decisions, with a minted key pair
  FerriteFSModule/        # FSUnaryFileSystem app extension (Swift) → ferrite-bridge
    Sources/              # FerriteExtension, FerriteFileSystem (probe/load), FerriteFSVolume
    Bridge/               # FerriteBridge.swift + main.swift (`make bridge-check`)
    Resources/Info.plist  # the extension point, principal class, FSShortName
    FerriteFSModule.entitlements  # exactly one key: com.apple.developer.fskit.fsmodule
  FerriteHelper/          # privileged helper: `Sources/HelperPolicy.swift` decides every request
                          # (F-111, `make helpercheck`); the XPC daemon shell installs as F-604
tests/
  fixtures/               # fixture generator inputs + manifest (images are generated, not committed)
  gate/                   # release-machine half of the no-kext gate (kmutil/csrutil before vs after)
xtask/                    # `cargo xtask` tasks: fixture, spec-lint, bench, dist
```

`ferrite-core` must build and test on Linux and macOS with no Apple frameworks.
If logic needs `diskutil`, `DiskArbitration`, or FSKit, it belongs in the app or bridge,
not in core.

---

## 4. Toolchain and commands

Verified on this machine: macOS 27.2.1 (arm64), `rustc 1.100.0`, `clang`, `swift`
(Command Line Tools only — **full Xcode is required** to build/sign the FSModule; this is a
documented prerequisite, not something to work around).

If Xcode is installed but its licence has not been accepted, `cc` finds no SDK and every link
fails (`linking with cc failed`); `/usr/bin/git` is an Xcode shim and fails the same way. Point
the tools at the Command Line Tools instead:

```bash
export DEVELOPER_DIR=/Library/Developer/CommandLineTools
```

`make` itself is an Xcode shim too, so the `Makefile` targets only run once the licence is
accepted; on a Command-Line-Tools-only box call `cargo`/`cargo xtask` directly.

```bash
cargo run -p ferrite-cli -- info    <image>
cargo run -p ferrite-cli -- ls      <image> [dir] [-R] [--depth N] [-l] [--json]
cargo run -p ferrite-cli -- cat     <image> <path>
cargo run -p ferrite-cli -- verify  <image> [--deep]   # all commands accept --json
cargo run -p ferrite-cli -- repair  <image> [--wal DIR] [--all | --index | --mft-bitmap | --mirror]
cargo run -p ferrite-cli -- format  <target> --size 16MiB --cluster 4096 [--quick] [--force]  # F-501
cargo run -p ferrite-cli -- image create <out> --from DIR   # a real directory into an image
cargo run -p ferrite-cli -- export <image> <dest>          # and back out again
cargo run -p ferrite-cli -- mkdir   <image> <path> [--wal DIR]
cargo run -p ferrite-cli -- put     <image> <host-file> <path> [--wal DIR]
cargo run -p ferrite-cli -- rm      <image> <path> [--recursive] [--wal DIR]
cargo run -p ferrite-cli -- mv      <image> <from> <to> [--wal DIR]
cargo run -p ferrite-cli -- cp      <image> <from> <to> [-R] [--wal DIR]   # -R copies a tree (F-237)
cargo run -p ferrite-cli -- ln      <image> <existing> <new> [--wal DIR]   # a second name (F-233)
cargo run -p ferrite-cli -- truncate <image> <path> <size> [--wal DIR]     # resize (F-236)
cargo run -p ferrite-cli -- get     <image> <path> <host-file>
cargo run -p ferrite-cli -- stat    <image> <path>
cargo run -p ferrite-cli -- rollback <image> [--wal DIR]
cargo run -p ferrite-cli -- image create <out.img> --size 32MiB
cargo run -p ferrite-cli -- diag    <image> [-o bundle.zip]   # redacted support bundle, F-505
cargo test -p ferrite-core            # unit + image-based integration tests, no Apple APIs
cargo test -p ferrite-core --test fs_names
cargo test -p ferrite-core --test gate    # INV-1: no kext, no FUSE, no SIP change in anything we ship
cargo run -p xtask -- spec-lint       # INV-7: every F-xxx ↔ one T-xxx, and the test exists
# The repository half of INV-1 lives in crates/ferrite-core/tests/gate.rs; the clean-VM half
# (kmutil showloaded / csrutil status unchanged, no reboot) runs on the release machine.
cargo run -p xtask -- spec-lint --strict   # same, but pending platform-bound tests fail too
cargo run --release -p xtask -- bench  # create/read/enumerate/unlink timing, `--files N --kb K`
# Planned, not yet in the tree:
cargo xtask fixture                   # build NTFS test images (requires `mkntfs`, dev-only)
cargo test -p ferrite-nfs             # NFSv3 wire format + handle table (F-101…F-108)
cargo test -p ferrite-nfs --test e2e_mount -- --ignored --test-threads=1
                                      # a real client on a real mount: RO fixture, RW cycle, saved mode,
                                      # events, unmount, image mounts, three volumes (F-101…F-108, F-503)
make appex                            # build + sign the FSKit extension bundle (F-109, needs Xcode)
make appcheck                         # the menu-bar state model, headless: mount table, mode, eject (F-110)
make app                              # build + sign Ferrite.app, the menu-bar app (F-110, needs Xcode)
make helpercheck                      # the privileged helper's request policy: shape, target, tokens (F-111)
make licensecheck                     # trial clock + offline licence + "never blocks I/O" (F-112)
make appcheck                         # the window's copy: no invented numbers, no duplicated badges (F-115)
make updatecheck                      # signed package, mounted-volume veto, resumable journal (F-113)
cargo test -p ferrite-cli --test uninstall  # uninstall scoping against a synthetic home (F-114)
cargo test -p ferrite-ffi --test appex # the bundle's declared contract: extension point, class, entitlement
# `make appex` proves the bundle builds, links FSKit + the Rust engine, and that its signature verifies.
# It cannot prove the module *loads*: an ad-hoc signature on an MH_BUNDLE drops entitlements, so a
# loadable build needs an Apple Development identity for a paid team (see PROGRESS.md).
make app                              # build + codesign app, extension, helper (needs Xcode)
make gate-e2e SUITE=e2e_mount         # the real mounts above, through the mount table (no admin needed)
make dist                             # release CLI + app + extension -> dist/Ferrite-<ver>-macos-arm64.zip (F-116)
make distcheck                        # unpack that archive and prove it: checksums, signatures, installer
```

Rules:
- CI runs `fmt --check`, `clippy -D warnings`, `cargo test -p ferrite-core`, `xtask spec-lint`.
- `make gate-e2e SUITE=e2e_mount` mounts into the system mount table on this machine; it needs no
  admin, only a free port and a writable temp directory. Point it at images, never at a device.
- A mount's mode comes from `volumes.txt`, not from memory: change it with `ferrite volume mode`, and
  expect the next `ferrite mount` in any process to honour it.
- `RELEASE.md` is a checked artifact, not prose: `T-602` fails if the tree claims a signature feature it
  cannot have, or if the file stops naming the entitlement, the certificate and the store. Edit both or
  neither.
- Any command that can modify a block device must take an explicit `--device` / `--mount` target.
  No code path may default to "the first NTFS volume found" when writing.

---

## 5. Definition of done

A change is done only when **all** of these hold:

1. The feature's acceptance criteria in `SPEC.md` are met, stated in the PR description.
2. **Exactly one** named test (its `T-xxx` from `SPEC.md`) exists, is green, and would fail if the
   feature regressed. If you added a feature, you added the row to both `features.md` and `SPEC.md`.
3. `cargo xtask spec-lint` passes (no orphan features, no orphan tests).
4. No invariant from §2 is weakened. If a change *must* touch one, update this file **in the same
   commit** with a short rationale and an ADR.
5. On-disk writes: the change was exercised against a generated image *and* a copy of a
   Windows-created volume, then re-read by a real NTFS reader (Windows VM or `ntfsinfo`/`ntfsls`)
   to confirm the result is structurally valid.
6. Docs that state behavior (`SPEC.md`, `features.md`, README) are updated in the same PR — docs
   drift is a failing gate, not a follow-up.

---

## 6. Disk-format change protocol (the dangerous part)

Writing filesystem metadata can destroy user data. Any change under `src/mft`, `src/attr`,
`src/txn`, `src/volume`, or any new write path follows this protocol:

1. **Work on images, not devices.** Develop against `cargo xtask fixture` images in `output/`.
   Loopback/raw image mounts are the default test target (`T-106`).
2. **Checkpoint before first write.** `T-407` guarantees a metadata checkpoint exists; if you
   disable it to debug, say so in the PR and never merge it.
3. **One transaction, one test.** Every new metadata mutation gets a crash-injection test that
   kills the process at the write barrier (`FERRITE_CRASH_AT=n`) and asserts either the old or the
   new state is visible after replay — never a third state (`T-404`).
4. **Verify after write.** `ferrite verify --deep` must pass on every image your test mutates;
   wire that assertion into the test, not into a manual step.
5. **Never "fix" a volume to make a test pass.** A failing check means the engine is wrong or the
   fixture is unrealistic. Repair logic exists only behind `T-406`'s narrow bitmap scope.

### 6.1 The two directory-index shapes (F-219)

A spilled directory may be written in either shape, and every reader, writer and verifier must
handle both:

- **Chain** — `$INDEX_ROOT` is one `END` entry with a child VCN; each INDX block's `END` links to
  the next block. Lookup is linear in blocks.
- **Separators** — `$INDEX_ROOT` holds one key per leaf block (record 0, that block's *last* key,
  pointing at its VCN) and ends with an `END` that has no child. Lookup picks the first separator
  not below the wanted key. The root is resident, so a directory past the resident ceiling falls
  back to the chain; choose the shape *before* writing the blocks, or later blocks end up
  unreachable.

Rules that follow: a key with `file_ref == 0` is a separator, never an entry — it must not be
listed, matched by lookup, or counted as a name; `all_entries`, `DirIter`, `search_block` and
`check_index` all branch on the shape, and `INDEX_SEPARATOR_MISMATCH` (0x7006) reports a separator
that is not its block's last key.

### 6.2 `$MFT::$BITMAP` is the record allocator

`$MFT` (record 0) carries a resident `$BITMAP` with one bit per record slot. It is authoritative the way
`$Bitmap` is for clusters: `Writer::free_record` takes the first clear bit (checking the record itself
first, because a bitmap can lie), every transaction that claims or releases a slot records the change in
`Plan::mft_bits`, and `commit` folds them into record 0 and its `$MFTMirr` copy in the same commit. The
map is resident on a table of up to 3,840 slots (`MFT_BITMAP_BYTES * 8`); a larger table keeps the same
bit array in a cluster stream owned by record 0 (F-223), so `attr_bytes` reads both forms and the write
path applies its deltas wherever the value lives — one transaction either way. A `$MFT` growth also
grows the map (F-224): `grow_mft` allocates the added map clusters, extends the run list and the value
in record 0, and hands the new stream image to the commit; when the attribute would not fit in record
0 the map keeps its old coverage and the tail is scanned, so bookkeeping never fails a write. Past
whatever the map covers, the record scan still covers the tail. `verify` reports `MFT_BITMAP_MISMATCH` (0x2004) for either direction, and
`ferrite repair --mft-bitmap` (F-221) rebuilds the map from the records — but only the map: any other
finding makes it refuse with zero writes, because a map derived from broken records would bless the
damage. A slot whose record lacks the `FILE` magic is empty, not corrupt. (Codes:
`MFT_BITMAP_MISMATCH` 0x2004, `INDEX_KEY_STALE` 0x7007.)

`$MFTMirr` holds records 0–3 verbatim; `ferrite repair --mirror` (F-222) copies those four records
from `$MFT` over the backup. It is the only repair that copies bytes without interpreting them, so it
ignores every other layer — but it refuses when a source record is unreadable or lacks the `FILE`
magic, because a mirror of a zeroed record is worse than a stale one. Repair order on a volume with
both defects is therefore mirror first, then map.

`ferrite repair --all` (F-225) runs these in that dependency order — mirror, record map, `$Bitmap`,
indexes — and repeats until a pass changes nothing. Each stage keeps its own refusal rules, and the two
bitmap repairs ignore each other's findings by name (`*_ignoring`), because neither layer's truth
depends on the other's. Whatever survives the loop is printed as *left*, with a nonzero exit: the tool
never says "clean" about a volume that still has findings.

---

## 7. Code rules

- **Unsafe policy:** the workspace lint is `unsafe_code = "deny"`; `crates/ferrite-ffi` is the one
  place that overrides it with `#![allow(unsafe_code)]` (F-239), because a C ABI cannot exist
  otherwise. Each block carries a `// SAFETY:` comment naming the invariant it relies on, and the
  ABI is total: null handles and null paths return `EINVAL`, out-parameters are written only on
  success, and every string or buffer handed out is freed by exactly one `frt_free_*`. New `unsafe`
  elsewhere requires an ADR.
- **One header:** `crates/ferrite-ffi/include/ferrite_ffi.h` is the ABI's only public description,
  and `crates/ferrite-ffi/tests/header.rs` (T-243) reads it next to `src/lib.rs`: a function in one
  and not the other fails the build. Adding an export means editing both files in the same commit.
  Swift declares nothing itself — `FerriteFSModule/Bridge/FerriteBridge.swift` imports the header,
  and `make bridge-check` runs it against a freshly formatted image.
- **One bundle:** the FSKit module is built by `make appex` and by nothing else — the rule links a
  Mach-O *bundle*, lints both plists, signs, verifies the signature, and asserts the binary links
  `FSKit.framework` and carries `FerriteExtension`. `crates/ferrite-ffi/tests/appex.rs` (T-109) reads
  the same contract from the repository, so a plist or Makefile edit that breaks it fails `cargo test`.
  Do not write an Xcode project for this: a project that is not in the tree cannot be reviewed, and
  the bundle is four files and three directories.
- **Entitlement honesty:** claims about the module are allowed only where they are true.
  The signature on this machine is ad-hoc, an ad-hoc `MH_BUNDLE` carries no entitlements, and FSKit
  will not load a module without `com.apple.developer.fskit.fsmodule`. Say "builds and signs", never
  "mounts", until `e2e_mount` passes on a signed build.
- **An update never lands under a mounted volume:** `UpdatePolicy.decide` is the only place that may
  answer yes, and `mountedVolumes > 0` is a veto there, not a reminder in the updater. Installation is
  a journal (`UpdateJournal`) whose states are each safe to be killed in and whose `resume` is
  deterministic, so a relaunch finishes and a double launch cannot install twice.
- **A screen is not done until it has been looked at.** F-115 exists because two builds passed
  `cargo test`, `make appcheck` and `make app` while the window showed a literal `` `ferrite mount` ``
  and rows that printed `0 B of 0 B free`. Copy that a person reads belongs to a function in
  `VolumeModel` (`capacityLabel`, `modeLabel`, `statusReason`, `versionLine`), never inline in a
  SwiftUI body, so `t_115` can pin it; and a claim that the UI works requires a screenshot of the
  running app in `docs/screenshots/` (`screencapture -x -o -l$(CGWindowID)`, window only — never the
  whole screen, which catches the user's other windows).
- **A dev switch may not reach a test.** `FERRITE_MOUNT_TABLE=<file>` makes `MountTableSource` read a
  mount table from disk instead of running `mount(8)`. It exists only so the window can be exercised
  before a module can be loaded (F-101), it is inert unless the variable is set, and `appcheck` uses
  `FakeSource` instead. Any new fake-data path has to be justified the same way or not written.
- **A licence never blocks a file:** `LicensePolicy` may refuse to *start* a new write after expiry
  and may ask, at most once a day and never while a copy is in flight. It may not touch reads, writes
  already in progress, or unmounting — those calls do not consult it at all. Any new licensing idea
  lands as a case in `Entitlement` with a check in `make licensecheck`, never as a guard inside the
  I/O path.
- **Privilege is a decision function:** everything the root helper may do is decided by
  `HelperPolicy.decide`, before any `Process` exists. Requests are structured records; a value that
  would need escaping is refused instead of escaped; tokens are single-use, per-device and expiring.
  If a new privileged verb is ever added, it lands with a case in `HelperVerb`, a rule in the policy
  and a check in `make helpercheck` — never as an ad-hoc `Process` call inside the daemon.
- **The app decides nothing:** `VolumeModel` owns every judgement (which rows exist, what the
  next-mount mode is, whether an eject failed and why); `FerriteApp.swift` only renders it. That is
  what lets `make appcheck` run the whole state machine with no window server — and it is why a UI
  change is not allowed to grow logic of its own.
- **Error model:** one `Error` enum; `Error::errno` is the single mapping to POSIX, and the ABI
  returns those numbers directly. Core never invents errno codes at call sites.
- **Block I/O:** all reads/writes go through `trait BlockDevice`. Tests use `MockDevice` and
  `FileDevice`; the app supplies `RawDevice`. No direct `File::write` in core.
- **Allocation:** allocation decisions live in `src/volume/alloc.rs` only. `$Bitmap` bit math has
  property tests (`proptest`) and must agree with a brute-force reference implementation.
- **Caching:** caches are per-mount and must be invalidatable on unmount; no global mutable state.
- **Logging:** `tracing` in core, `os_log` in Swift, one correlation id per mounted volume. Never
  log file contents or full paths of user data at `info` or above.
- **Naming:** types `CamelCase`, functions `snake_case`, test names `t_<id>_<behavior>`
  (e.g. `t_203_name_length_limit_utf16`). Test file layout mirrors `SPEC.md` §5's suite table.
- **Formatting:** `cargo fmt`, 100-col, 4-space indent in Rust, 4-space in Swift, alphabetical
  imports. Comments explain *why*, never *what*.

---

## 8. Git and review

- Conventional Commits: `feat(scope): …`, `fix(scope): …`, `docs: …`, `test(scope): …`,
  `chore: …`, `spec: …`. Scope = feature area (`mft`, `txn`, `fskit`, `app`, …).
- Reference IDs in the body: `Implements F-204 (T-204)`, `Fixes INV-3 violation in …`.
- Branches: `feat/<F-id>-slug`, `fix/<slug>`. Default branch `main`; no direct pushes to `main`
  once CI exists — squash-merge via PR.
- Commit messages must not claim work that is not in the diff. No "WIP, will add tests".
- One logical change per commit. Spec-only commits are fine and encouraged before code.
- Never force-push a shared branch. Never rewrite someone else's commits.
- No secrets, license keys, notarization credentials, or private keys in the repo or in test
  fixtures. Signing identities come from the keychain via `make`, never from repo files.
- Generated artifacts (`target/`, images, `output/`) are never committed. If a fixture is
  expensive, add it to the generator, not the git history.

---

## 9. REA protocol (how we study other products)

**REA = Reverse-Engineering & Evidence Assessment.** We study competitors to learn *behavior and
constraints*, never to copy implementation.

Allowed:
- Public documentation, release notes, support KBs, pricing/feature pages, App Store listings.
- Black-box behavior observation on your own machine: what appears in `/Library/Filesystems`,
  `mount` flags, `kmutil showloaded`, fs_usage traces, timing measurements, error codes returned
  to `cp`/`rsync`.
- Apple's own documentation and forum threads about FSKit, DiskArbitration, and NTFS.

Not allowed:
- Decompiling or disassembling third-party binaries, or shipping any of their code, strings, or
  assets.
- Bypassing license checks, or reverse-engineering keys/activation.
- Writing to a volume containing someone else's data during a probe. Probe read-only by default.

Every REA claim that lands in `SPEC.md` must be reproducible: a command, an observation, and a date
in `research/rea-ntfs-for-mac.md`. Claims we could not verify are labelled `UNVERIFIED` and are
never used as a hard design constraint.

---

## 10. Stop conditions — ask, don't improvise

Stop and escalate (do not guess) when:

- A change would need a kext, `macFUSE`, disabled SIP, or a security downgrade (INV-1).
- A test can only pass by writing to a device path that is not a fixture or an explicit `--device`.
- A spec conflict appears between `features.md` and `SPEC.md`.
- You believe an invariant must be relaxed.
- You found — or caused — a structural inconsistency on a real volume. Report the volume state,
  the step, and do not attempt repair on it.
