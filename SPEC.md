# SPEC.md — Ferrite: our own NTFS engine for macOS

Status: **draft v0.1** · Owner: engine · Supersedes: none
Companion docs: `features.md` (product), `AGENTS.md` (rules), `research/rea-ntfs-for-mac.md` (evidence)

---

## 1. Goal and scope

Ship `Ferrite`: a read/write NTFS filesystem for macOS that needs **no kernel extension, no
macFUSE, and no reduction of system security**, implemented as a user-space FSKit module over an
NTFS engine we write ourselves.

**In scope (v1):** mount read-only and read-write, full POSIX file semantics on NTFS volumes,
crash-safe metadata updates, dirty-volume safety, verify/format, CLI + menu-bar app, Developer ID
and App Store packaging.

**Out of scope:** see `features.md` §"Explicit non-goals" — BitLocker/EFS, partitioning, `$LogFile`
replay, kext/FUSE fallbacks.

**Success looks like:** a user formats a 2 TB USB SSD as NTFS on Windows, moves it to a Mac, edits
files for a day, ejects, and plugs it back into Windows — and Windows shows no dirty bit, no
chkdsk prompt, no lost file, and byte-identical names.

---

## 2. Environment facts that shape the design

These are measured or documented constraints, not preferences. Each drove a decision in §3.

1. **macOS reads NTFS but does not write it.** Write support was removed from the in-box driver by
   the Ventura era; tooling that "re-enables" it either used a hidden pre-Ventura re-mount path or
   now depends on `NTFS-3G` + `macFUSE` ([Mounty](https://mounty.app/)).
2. **FSKit is the supported user-space path.** Available from macOS 15.4, it lets a filesystem ship
   as an app extension (`FSModule`) running in user space, wired into Disk Arbitration, NetFS and
   `mount(8)`, and it is compatible with Mac App Store distribution. The current release supports
   only `FSUnaryFileSystem` — one resource, one volume per container ([Apple](https://developer.apple.com/documentation/fskit)).
   NTFS volumes are exactly that shape, so this is not a constraint for us.
3. **The in-box read-only NTFS driver masks third-party FSKit NTFS modules during probing.**
   DiskArbitration lets kext probes run first, so a third-party NTFS `FSModule` is never selected
   automatically; `mount -F` is the escape hatch, and on physical disks it then hits privilege
   problems because `fskitd` did not open the device as root ([Apple Developer Forums](https://developer.apple.com/forums/tags/fskit)).
   → This is our highest-risk unknown and gets its own decision (§3.4) and its own spike (Part 1).
4. **Kext drivers cost the user real security.** On Apple silicon a kext flow requires booting into
   Recovery and lowering the security policy. That is the single strongest reason a user looks for
   an alternative, and the reason INV-1 exists.
5. **Incumbent capability baseline** (so v1 is not a downgrade): all NTFS versions from NT 3.1 to
   Windows 11, compressed and sparse file access, automount, volume format/check/repair,
   Boot Camp compatibility, full non-Latin name support ([Paragon](https://www.paragon-software.com/us/home/ntfs-mac/));
   smart caching, native xattrs, filename translation, image creation ([Tuxera](https://ntfsformac.tuxera.com/)).
   FSKit-based competitors now exist ([iBoysoft](https://iboysoft.com/ntfs-for-mac/iboysoft-ntfs-for-mac-fskit-based-user-space-driver.html),
   [NTFSTool](https://ntfstool.com/security)), which confirms the architecture but not the execution.

Local dev box (verified 2026-12-20): macOS 27.2.1 arm64, `rustc 1.100.0`, `cargo 1.100.0`,
Apple clang, Swift from Command Line Tools. **No NTFS volume is currently attached**, so all
development happens on generated images.

---

## 3. Architecture decisions

### 3.1 Layering

```
SwiftUI app  ──────────────┐
                           ├── FerriteHelper (SMAppService daemon, root, mount/format only)
FSModule (Swift, FSKit) ───┤
  FSUnaryFileSystem        │
  FSUnaryFileSystemOperations
        │  C ABI (ferrite_bridge_*)
        ▼
ferrite-bridge (Rust, cdylib + staticlib)   ← only unsafe + errno mapping
        ▼
ferrite-core (Rust)  boot · mft · attr · upcase · txn · fs · volume
        ▼
BlockDevice trait → RawDevice (app) | FileDevice (tests) | MockDevice (unit)
```

Nothing above the bridge knows NTFS; nothing in core knows FSKit or errno.

### 3.2 Why Rust core + Swift shell

The FSKit entry point must be Swift/Obj-C (app extension, App Store compatible). The on-disk engine
benefits most from memory safety plus cheap fuzzing and property testing in CI on Linux, with no
Apple frameworks. Bridge surface is deliberately dumb: 14 functions, fixed-size structs, no
allocation ownership shared across the boundary, `catch_unwind` on every entry.

### 3.3 Write-ahead log and the three-state guarantee

Metadata changes are transactions in a sidecar WAL (`/.ferrite/wal.<volume-uuid>`), never in-place
edits:

1. `begin` → journal intent (target LCNs, before-image, after-image) + `fsync`.
2. `apply` → write metadata clusters in a safe order (`$Bitmap` allocation *before* link is
   visible), then `fsync`.
3. `commit` → mark the WAL record committed, `fsync`, then release the record.

Crash at any point leaves either the old state or the new state visible after replay. A third state
is a bug by definition (`T-404`). `FERRITE_CRASH_AT=<n>` kills the process at the n-th write barrier
to test this exhaustively.

### 3.4 Mount model (the risky part)

- **Discovery:** subscribe to Disk Arbitration; the module never claims a disk it was not asked to
  claim.
- **Automatic path:** register the FSKit module and let the system probe. Expect Apple's read-only
  NTFS driver to win the probe (fact 3). Accepted, and surfaced honestly in the UI.
- **Explicit path (default):** the menu-bar app or CLI asks `FerriteHelper` to mount a specific
  `BSD name` + mount point. The helper opens the device as root, hands the descriptor to the
  module, and mounts through the FSKit mount path. This bypasses the probe race instead of fighting
  it.
- **Fallback if 3.4 fails on physical media:** unmount Apple's read-only mount, claim the `DADisk`,
  mount explicitly. If neither works on a given macOS build, we ship read-only there and say so —
  we never fall back to a kext.
- **Decision record:** ADR-0003, and Part 1 does not exit until a physical USB volume mounts
  read-write with codesigned helper + module. An image-only success does not count.

### 3.5 Name policy (highest semantic risk)

`$FILE_NAME` stores UTF-16 code units. We treat them as opaque: **no NFC/NFD normalization** on
lookup or create, **case folding only through `$UpCase`** (per-volume table, so per-volume behavior
matches the Windows machine that formatted it). macOS callers that expect normalization-insensitive
lookup (APFS behavior) will see stricter behavior; we document that and never silently rewrite
names. `:` maps to `\0xF022` (the Apple "illegal character" private-use escape) on the POSIX surface,
matching what other Mac filesystem drivers do.

### 3.6 Ownership, modes, flags

Default mount owner = the user who authorized the mount; files report `uid`/`gid` from mount
options, mode `0755`/`0644` (or `0777`/`0666` with `-o allow_other`), with the NTFS read-only
attribute honoured as `0444`. `FERRITE_OWNER=` overrides. We do not attempt to model Windows ACLs
in v1; `$SECURITY_DESCRIPTOR` is preserved untouched.

### 3.7 FSKit mapping summary

| FSKit operation | Core call | Notes |
|---|---|---|
| `loadResource` | `volume::open_ro` | geometry validation, `$UpCase` load, boot sector checks |
| `activate`/`mount` | `volume::mount(mode)` | read-only unless RW gate passes (`T-403`, `T-407`) |
| `attributes(of:)` | `fs::stat` | fills `.volumeID`, file ids from MFT record number |
| `enumerateDirectory` | `fs::readdir_batch` | stable cookies, additive packer, no full-index load |
| `lookupItem(named:)` | `fs::lookup` | `$UpCase` fold, no normalization |
| `createItem` | `fs::create` | validates name (`T-203`), txn-allocates record |
| `removeItem` | `fs::unlink` / `rmdir` | non-empty dir refusal, txn-deallocates |
| `renameItem` | `fs::rename` | same-volume only; case-only rename handled explicitly |
| `read(from:)` | `fs::read` | extent-based, sparse holes → zeros, LZNT1 decompress |
| `write(contents:to:)` | `fs::write` | WAL + allocate + `$Bitmap` txn, coalesced per cluster |
| `setAttributes` | `fs::setattr` | size, times, mode bits; unsupported → `ENOTSUP` |
| `synchronize` | `txn::barrier` | `F_FULLFSYNC`-equivalent ordering |
| `unmount` | `volume::close` | flush WAL, clear dirty flag, release device |

---

## 4. Acceptance criteria — one test per feature

Every row is the whole definition of done for that feature: the criteria are what the test asserts,
nothing more. Test IDs are permanent. Suites are defined in §5.

### 4.1 Mount and volume lifecycle

| F | Acceptance criteria | Test | Suite |
|---|---|---|---|
| F-101 | Generated NTFS image mounts read-only through the loopback NFSv3 export (ADR-0005; the FSKit module is dormant until a signed build exists); `ls` lists the fixture's top-level entries and file contents read back byte-identical to the fixture manifest. | `T-101` `t_101_ro_mount_reads_fixture` | `e2e_mount` |
| F-102 | Same volume mounted RW through the loopback server: create a 1 MiB file, edit it in place, rename it, delete it from the client's side; after unmount the image is reopened by the engine and its own independent deep verifier reports the final tree exactly, with zero free-cluster drift, and the journal is closed clean. | `T-102` `t_102_rw_full_cycle_verified_externally` | `e2e_mount` |
| F-103 | `ferrite mount` reads the volume's saved mode and mounts with it: set read-only, a fresh process mounts read-only and the client's write is refused and leaves nothing behind; set read-write, the same fresh process mounts read-write and the write lands; the setting persists across processes (a file under Application Support, not memory); unmounting asks the server to stop by file, so the volume is closed clean rather than killed, and it verifies clean afterwards. | `T-103` `t_103_a_saved_mode_is_what_the_next_mount_uses` | `e2e_mount` |
| F-613 | A volume comes back after a login, and the thing that brings it is inspectable. `ferrite volume automount on --json` answers `automount:true` and a path, and that path holds a plist whose `ProgramArguments` are this binary and `automount`, with `RunAtLoad` true — a user LaunchAgent, so no privileged daemon exists anywhere in the product. Unmounting clears the mounted record but keeps the mount point (`volumes.txt` grew a column, and the seven-column form older versions wrote is still read); `ferrite automount --json` then reports `attempted:1, mounted:1`, the mount point holds the volume's own files again, and a second run reports `attempted:0` rather than remounting over itself. `volume automount off` removes the plist. A volume that fails to come back does not stop the others and makes the exit status 5. `make gate-e2e` runs this with the mount suites, since it mounts a real volume. | `T-613` `t_613_automount_puts_a_volume_back_and_the_login_item_is_a_file` | `cli` |
| F-104 | After a session that writes 100 files, unmount: `fsync` completes, `VOLUME_DIRTY` is clear on disk, the device is released (`diskutil info` shows unmounted), and a second unmount returns success idempotently; if WAL flush fails, unmount returns an error and keeps the volume mounted. | `T-104` `t_104_unmount_clears_dirty_and_releases` | `e2e_mount` |
| F-105 | Each mount appends exactly one `add` and each unmount exactly one `remove` record for that volume — no duplicate rows across repeated refreshes — and the `add` record carries the mount point, mode, a measured capacity and free space (never zeros), and a non-empty status reason in words. `ferrite events --json` is the whole contract a UI has to draw. | `T-105` `t_105_each_mount_is_one_add_and_one_remove` | `e2e_mount` |
| F-106 | `ferrite mount ./fixture.ntfs.img /tmp/mnt` mounts a raw image RW without any physical device or Disk Arbitration event; verified by external reader after unmount. | `T-106` `t_106_image_mount_rw` | `e2e_mount` |
| F-107 | Three fixtures — `VOLUME_DIRTY` set, non-empty `$LogFile`, `/hiberfil.sys` present — each refuse a read-write mount with its own reason (`VOLUME_DIRTY`, `BUSY_LOGFILE`, `HIBERNATED`), the image is byte-identical afterwards (nothing replayed, no dirty bit, no session marker, no staged transaction), and each still mounts read-only; the explicit override mounts RW, writes the decision to the session log and closes clean. A dirty bit that is ours (staged journal, or our marker in the log directory) is replayed instead of refused. | `T-107` `t_107_dirty_guards_mount_ro_no_write` | `core_txn` |
| F-108 | Three volumes mounted simultaneously; a 200 MB write on A completes while B and C serve reads with p95 latency within 2× of their solo baseline; unmounting A does not disturb B or C. | `T-108` `t_108_three_volumes_independent` | `e2e_mount` |
| F-109 | The module is a well-formed FSKit app extension: `Info.plist` declares the `com.apple.fskit.fsmodule` extension point, a principal class `FerriteFSModule.FerriteExtension` that exists in the sources, a lowercase `FSShortName` (the `mount -t` token) and `FSSupportsBlockResources`; the entitlements file asks for `com.apple.developer.fskit.fsmodule` and nothing else; the sources implement `probeResource`, `loadResource` and `unloadResource` against `FSProbeResult`, `FSVolume.Operations` and `FSDirectoryEntryPacker`; and `make appex` builds a Mach-O bundle that links `FSKit.framework`, carries the extension class, lints both plists, signs and verifies the signature. Loading a signed module (the `e2e_mount` half) needs the restricted entitlement, which a paid team's provisioning profile signs. | `T-109` `t_109_fskit_module_bundle_declares_and_implements_the_extension` | `appex` |
| `app` | macOS + Xcode | `make appcheck` and `make app` | the menu-bar state model (mount table, mode preference, eject) and that the app bundle builds and signs |
| `helper` | macOS + Xcode | `make helpercheck` | the privileged helper's request policy: shape, target, single-use authorization (F-111) |
| `license` | macOS + Xcode | `make licensecheck` | trial clock, offline licence verification, and that expiry never blocks I/O (F-112) |
| `update` | macOS + Xcode | `make updatecheck` | signature, the mounted-volume veto, and the resumable install journal (F-113) |
| `app` | macOS + Xcode | `make appcheck` | the window's copy: no invented numbers, no duplicated badges, no Markdown (F-115) |
| `robustness` | any | `cargo test -p ferrite-core --test robustness` | deterministic mutation of a real image, no panic (F-117) |
| `ffi` | macOS | `cargo test -p ferrite-ffi` | the device-authorization and durable-barrier halves that need `unsafe` (F-604, F-608) |
| `dist` | macOS | `cargo test -p ferrite-cli --test uninstall`; `make dist distcheck` | uninstall scoping (F-114); the archive, its checksums, its signatures and its installer (F-116) |
| `nfs` | any OS | `cargo test -p ferrite-nfs` | the NFSv3 wire format, read from RFC 1813 rather than from our own encoder (F-101…F-108) |
| `e2e_mount` | macOS | `cargo test -p ferrite-nfs --test e2e_mount -- --ignored --test-threads=1` | a real client on a real mount: read-only fixture, read-write cycle, saved mode, events, unmount, image mounts, three volumes (F-101…F-108, F-503) |

### 4.2 Namespace and metadata semantics

| F | Acceptance criteria | Test | Suite |
|---|---|---|---|
| F-201 | `readme.TXT` opens via `README.txt`; `stat` returns the stored case (`readme.TXT`); two names differing only in case resolve to one file; a `$UpCase`-folded Turkish dotless-i edge case matches the volume's own table, not a hardcoded locale rule. | `T-201` `t_201_case_fold_uses_volume_upcase` | `fs_names` |
| F-202 | Create `é` as U+00E9 and as U+0065 U+0301; both exist as distinct files; after unmount/remount the on-disk names are byte-for-byte the inputs (no NFC, no NFD), and no `$UpCase` collision is silently merged. | `T-202` `t_202_no_unicode_normalization` | `fs_names` |
| F-203 | 255 UTF-16 unit name accepted, 256 rejected with `ENAMETOOLONG`; `/` and NUL rejected with `EINVAL`; `:` stored and returned via the private-use escape; trailing dot and trailing space names survive a round-trip; a name that would exceed one MFT attribute is rejected before any allocation. | `T-203` `t_203_name_limits_and_illegals` | `fs_names` |
| F-204 | Create/unlink/rename matrix: same-volume rename atomic across 1,000 iterations with no lost file; case-only rename changes stored case; rename into non-empty dir over existing file replaces it; `rmdir` on non-empty returns `ENOTEMPTY`; unlink of open file keeps data readable until last close, then frees; no `$MFT` record leaks (free-record count returns to baseline). | `T-204` `t_204_namespace_ops_leave_no_leaks` | `fs_names` |
| F-205 | A Windows-created junction and symlink both appear as symlinks with the recorded target; `readlink` matches; a created hard link shares content and inode id; a mount-point reparse point is reported as an opaque file, not a broken link. Through a mount, the same holds end to end: `ls -l` marks the entry `l` and shows its target, `readlink` follows it, `ln` adds a second name whose bytes match and whose link count is 2, both survive a reopen of the image, creating a symlink fails loudly (writing a reparse point is not implemented), and the volume verifies clean afterwards; over the wire, `READLINK` on a non-link is `NFS3ERR_INVAL` and `LINK` on a directory is `NFS3ERR_ISDIR`. | `T-205` `t_205_links_and_junctions` `t_205_readlink_returns_the_target_or_refuses_a_non_link` `t_205_link_makes_a_second_name_and_a_directory_is_refused` `t_205_links_work_through_a_real_mount` | `fs_attrs` |
| `appex` | macOS + Xcode | `cargo test -p ferrite-ffi --test appex` and `make appex` | the module is a well-formed FSKit extension bundle that builds, links FSKit and the Rust engine, and signs |
| F-206 | All entries report the mount owner's uid/gid; mode bits reflect the NTFS read-only attribute (`0444`); `-o owner=501:20` changes reported ownership without touching disk; chown to another uid fails with `EPERM` (or is a documented no-op) consistently. | `T-206` `t_206_ownership_and_mode_mapping` | `fs_attrs` |
| F-211 | Creating 250 files in one directory in a single call either lands all 250 names or none of them, takes under 2 s, verifies clean, survives remount, and refuses a batch containing a duplicate name without writing the names before it. | `T-211` `t_211_bulk_create_is_one_transaction` | `fs_names` |
| F-212 | Deleting a directory containing 200 files, two subdirectories and a hard link returns the record count, takes under 2 s, leaves the volume verifying clean, keeps the hard link's data readable through its surviving name, frees space the same names can immediately use, and does not resurrect the tree across remount. | `T-212` `t_212_remove_tree_is_one_transaction` | `fs_names` |
| F-214 | `verify --deep` on a directory index whose key names a record that is not in use reports `INDEX_DANGLING`; a key rewritten to repeat a sibling's name reports `INDEX_DUPLICATE_NAME` and `INDEX_NAME_MISMATCH`; two keys swapped report `INDEX_UNSORTED`; a clean image reports no finding in the index class; every finding is classified `Index`. | `T-214` `t_214_index_defects_are_named` | `core_verify` |
| F-213 | Moving 200 files from one directory into another in a single call takes under 2 s, leaves the source empty and the destination complete with record numbers and contents unchanged, keeps a hard link's other name readable, verifies clean across remount, refuses a colliding move leaving the source intact, and refuses moving a directory into its own subtree. | `T-213` `t_213_move_children_is_one_transaction` | `fs_names` |
| F-207 | `stat` `birthtime` equals the fixture's NTFS creation timestamp; `utimensat` writes mtime with 100 ns precision and survives remount; reading a file 10× does not bump atime on disk more than once per configured interval. | `T-207` `t_207_timestamps_full_fidelity` | `fs_attrs` |
| F-208 | Copy a file with a resource fork, FinderInfo, colour tag and custom icon to the volume; `xattr`/Finder show them intact; after remount they are intact; a subsequent Windows-side listing shows only the file plus its `:com.apple.*` streams, no stray visible files. | `T-208` `t_208_finder_metadata_roundtrip` | `fs_attrs` |
| F-209 | `setxattr`/`getxattr`/`listxattr`/`removexattr` round-trip a 64 KiB value via ADS with the documented prefix; a name that is not a valid stream name fails cleanly; `listxattr` never returns our internal streams (`$DATA` of the WAL/checkpoint). | `T-209` `t_209_xattr_stream_mapping` | `fs_attrs` |
| F-226 | A host directory containing two files, a nested file, a 9,000-byte file, a symlink and an empty directory imports as 4 files and 2 directories with the symlink listed as skipped; the resulting image verifies clean, every file reads back byte-identical, the skipped name does not resolve, and a later import that adds an empty directory keeps it. | `T-226` `t_226_import_a_host_directory` | `host_tree` |
| F-229 | A 7-name file whose extra names do not fit in one record reports `st_nlink` 7 in both a read-write and a read-only mount, an extension record exists with one name left in the base, every one of the seven names reads the same bytes, `verify` is clean, renaming and unlinking spilled names keeps `verify` clean with the count dropping to 6, and dropping every extra name frees the extension record and leaves the file readable. | `T-229` `t_229_names_overflow_into_an_extension_record` | `fs_names` |
| F-230 | A 4Kn volume with 4096-byte sectors and 4096-byte records opens read-write, reports its record size, reads a fixture file, creates a 20 KB file and appends to another, `verify` is clean, and the remounted volume reads the appended bytes back; an image whose records are smaller than its sectors is refused instead of parsed. | `T-230` `t_230_four_kn_records` | `core_data` |
| F-231 | An 8 MiB file of zeros grows the volume's used-cluster count by at most 2, its run list is entirely sparse, it reads back as the same 8 MiB of zeros, a file with one real trailing cluster keeps exactly one allocated run behind a sparse one, writing into a hole allocates exactly the clusters it touches and reads back with the surrounding zeros intact, and `verify` is clean throughout. | `T-231` `t_231_zeros_cost_no_clusters` | `core_data` |
| F-232 | A 1 MiB file that stores 256 clusters, then has all 1 MiB overwritten with zeros, ends up with zero stored clusters, an all-sparse run list, the volume's used-cluster count back at its pre-creation value, and reads back as 1 MiB of zeros; writing one cluster into the middle of the hole stores exactly one cluster as three runs and reads back with the surrounding zeros intact; `verify` is clean throughout. | `T-232` `t_232_zeros_give_space_back` | `core_data` |
| F-233 | Running the `ferrite` binary alone: create an 8 MiB image, `put` a host file, `ln` it to a second path (the JSON reports `nlink` 2), `cat` the second name to the same bytes, `stat` the first name reporting `nlink` 2, `rm` the first name and still `cat` the second, `verify --deep` reporting `clean:true`, and `ln` from a missing path exiting 3. | `T-233` `t_233_the_cli_can_link_a_file` | `cli` |
| F-612 | A symbolic link can be written, not only read. `ferrite ln -s IMAGE TARGET LINK` creates a record with `$STANDARD_INFORMATION`, one `$FILE_NAME` and a resident `$REPARSE_POINT`, with `FILE_ATTRIBUTE_REPARSE_POINT` (0x400, plus archive) in the record and in the parent's index key, and no `$DATA` at all. The buffer is built in one place: `IO_REPARSE_TAG_SYMLINK`, a data length that excludes the eight-byte tag header, substitute and print names stored without terminators and offset from the end of the fixed body, and `SYMLINK_FLAG_RELATIVE` set for a target that is not absolute — the three details Windows calls corruption when they are wrong. `parse_reparse_target` reads back exactly what was written for relative, spaced and absolute targets; a junction is the same builder with `IO_REPARSE_TAG_MOUNT_POINT`, an eight-byte body and no flags word. Through a read-write NFS mount the server now answers SYMLINK (FSF3_SYMLINK advertised), so `ln -s notes.txt shortcut2` inside the mount lists as `l`, `readlink` answers `notes.txt`, reading through it returns the target's bytes, and after unmount `read_link` still reports it with the volume deeply clean. | `T-612` `t_612_the_cli_can_write_a_symlink` `t_612_a_symlink_reads_back_as_the_target_it_was_given` `t_612_the_symlink_buffer_is_shaped_the_way_windows_writes_it` `t_612_a_junction_is_a_mount_point_without_a_flags_word` | `cli` |
| F-234 | `ferrite info --json` on a fresh 8 MiB image reports `free_bytes` equal to `free_clusters * 4096` and greater than zero; putting a 1 MiB file of `0x5A` drops `free_bytes` by exactly 256 clusters' worth, deleting it restores the original figure, a 1 MiB file of zeros leaves the figure untouched, and the text mode prints a `free:` line. | `T-234` `t_234_info_reports_free_space` | `cli` |
| F-235 | Putting a 64 MiB host file into an 8 MiB image exits 6 with a `no space` message, leaves `free_bytes` unchanged, leaves the file absent from `ls --json`, keeps `verify --deep` reporting `clean:true`, and a small file put afterwards still reads back correctly. | `T-235` `t_235_running_out_of_space_leaves_no_debris` | `cli` |
| F-236 | Truncating a 4 MiB file down to 4096 bytes reports `size` 4096 and `alloc_size` 4096, `cat` returns exactly 4096 bytes, and the free space recovers to within a few clusters of its pre-put value; growing the same file to 2 MiB reports `size` 2097152 with `alloc_size` still 4096, spends no free space, `cat` returns 2 MiB whose first 4096 bytes are the original data and whose tail is zeros, and `verify --deep` reports `clean:true`. | `T-236` `t_236_truncate_shrinks_and_grows_sparse` | `cli` |
| F-237 | After importing a host tree (nested directory, an 8 KiB file, and a 1 MiB file of zeros), `cp -R /nested /copy` exits 0 reporting `recursive:true`, the copy's `b.bin` reads back 8192 bytes, `ls -R` sees both names, the whole copy spends under 64 KiB of free space, deleting the original leaves the copy readable, `verify --deep` reports `clean:true`, `cp` of a directory without `-R` exits 2, and copying a directory into itself exits 2. | `T-237` `t_237_copy_a_whole_tree` | `cli` |
| F-238 | Exporting a volume whose only file is 8 MiB of zeros produces a host file of exactly 8 MiB whose `st_blocks` accounts for less than 1 MiB, and reading it returns 8 MiB of zeros. | `T-238` `t_238_export_leaves_holes` | `host_tree` |
| F-239 | Through the C ABI only: `frt_open` a fixture image read-only returns 0, `frt_list "/"` returns JSON naming `hello.txt` with `dir:false`, `frt_stat` reports `size:12`, `frt_read` returns the file's 12 bytes, a missing path returns 2 and writes nothing, `frt_list` on a null handle returns 22, `frt_close` returns 0; a writable handle then writes a new file, reads it back byte for byte, and closes clean. | `T-239` `t_239_the_c_abi_works_like_a_caller` | `ffi` |
| F-240 | Through the C ABI: `frt_mkdir` creates two nested directories, `frt_unlink` without the recursive flag on the outer one returns 66 and leaves its child in place, `frt_rename` moves a file into the nested directory (visible in listings at both ends), unlinking leaf-up empties the tree back to `[]`, `frt_unlink` with the recursive flag removes a tree that would otherwise be refused, a missing path returns 2, creating an existing directory name is refused, and the image verifies clean afterwards. | `T-240` `t_240_the_abi_can_change_the_tree` | `ffi` |
| F-241 | A 250-entry directory read through `frt_readdir` in batches of 40 arrives as 7 non-empty batches plus one empty batch, every name exactly once and in name order, each cookie strictly greater than the last, the empty batch leaving the cookie unchanged, replaying cookie 0 reproducing the same 3-entry batch, and `frt_readdir` on a file returning 20. | `T-241` `t_241_readdir_resumes_from_a_cookie` | `ffi` |
| F-242 | `frt_statfs` on a writable mount reports `cluster_size` 4096, `free_bytes` equal to `free_clusters * 4096`, `read_only` false, and a positive free count; truncating the 64 KiB fixture file to zero grows free space by at least 16 clusters; truncating it to 1 MiB leaves `statfs` unchanged and `frt_read` returns 1 MiB of zeros; a read-only mount reports `read_only` true; the image has no short-run finding afterwards. | `T-242` `t_242_statfs_and_truncate` | `ffi` |
| F-243 | Every `frt_*` function exported from `crates/ferrite-ffi/src/lib.rs` is declared in `include/ferrite_ffi.h`, and every declaration has a definition; the header is include-guarded, `extern "C"`-wrapped, keeps `FrtVolume` opaque, and the errno values it promises (2, 5, 16, 20, 22, 28, 30, 66, 102) are the ones `error.rs` maps. The Swift bridge declares nothing of its own (`make bridge-check` compiles and runs against a formatted image). | `T-243` `t_243_header_matches_the_library` | `ffi` |
| F-228 | An image whose root key claims a 12,345-byte `notes.txt` reports exactly one `INDEX_KEY_STALE` naming both sizes; `repair_indexes` rebuilds that one directory and the volume then verifies clean; and appending to the file (which changes its size) leaves the key agreeing with the record, with the appended bytes readable. | `T-228` `t_228_a_stale_key_is_reported_and_rebuilt` | `core_verify` |
| F-227 | Exporting an image with three files, a nested directory and an empty directory writes 4 files and 3 directories with nothing skipped, each file byte-identical to the source, the empty directory present; importing that export reports the same counts and the same root names, and putting that tree into a fresh image lists exactly those paths. | `T-227` `t_227_export_back_to_a_directory` | `host_tree` |
| F-225 | A volume carrying a stale `$MFTMirr` slot, a cluster marked used that nothing owns, and a stray record-map bit reports all three findings; `repair_all` clears every one of them, reports the mirror stage first, and leaves nothing behind, with the tree readable and a resident map still resident afterwards; a second pass changes nothing and reports nothing; and a volume whose run list points past its own data is left with that finding reported rather than being called repaired. | `T-225` `t_225_repair_all_orders_the_repairs` | `core_verify` |
| F-224 | Filling a 3,846-slot image until `$MFT` grows leaves the record map's value grown to exactly `ceil(new capacity/8)` bytes with enough clusters behind it, the volume verifying clean, the newest record readable, and the newest slot reusable: unlink it, and the next create is handed that exact record number. | `T-224` `t_224_the_map_grows_with_the_table` | `core_verify` |
| F-223 | An image built with 4,000 planned records keeps `$MFT`'s `$BITMAP` as a non-resident attribute: its run list is real, its stream is exactly `ceil(capacity/8)` bytes, its own clusters are accounted for in `$Bitmap`, and `verify --deep` is clean; three creates take the next three slots and set their bits in the cluster stream, an unlink clears its bit, the next create reuses that slot, and the attribute's run list never moves; a stray bit written into the stream is reported as `MFT_BITMAP_MISMATCH` and `repair_mft_bitmap` clears it in the stream, leaving the volume verifying clean. | `T-223` `t_223_mft_bitmap_in_clusters` | `core_verify` |
| F-222 | With two `$MFTMirr` slots overwritten, `verify --deep` names both as `RECORD_MIRROR_MISMATCH`; `repair_mft_mirror` rewrites exactly slots 0 and 2, leaves no findings behind, and afterwards every mirrored slot 0–3 equals its `$MFT` source byte for byte; a second run reports nothing; on a volume whose mirror is stale *and* whose map lies, the map repair refuses until the mirror is repaired and then succeeds; and when a source record (say `$LogFile`) does not start with the `FILE` magic, the repair refuses and writes nothing. | `T-222` `t_222_repair_rewrites_the_mirror_from_the_mft` | `core_verify` |
| F-221 | On an image whose `$MFT` map lies in both directions (a bit for a free slot, no bit for a used one, written to record 0 and its mirror), `verify --deep` names both as `MFT_BITMAP_MISMATCH`; `repair_mft_bitmap` reports exactly two slot changes, clears the stray bit, restores the used one, leaves no findings behind, and the repaired image verifies clean with `$MFTMirr` matching `$MFT`, the tree still readable, and record 0 free of the stray claim; a second repair finds nothing to do; and a volume carrying any other finding (a run list pointing past the disk) is refused with zero writes. | `T-221` `t_221_repair_mft_bitmap_from_the_records` | `core_verify` |
| F-220 | A fresh image's `$MFT` carries a resident `$BITMAP` of exactly `ceil(capacity/8)` bytes naming slots 0–15 and nothing else; five creates set bits 16–20 in order; unlinking two clears their bits and the next two creates reuse slots 17 and 19; `$MFTMirr` record 0 equals `$MFT` record 0; `verify --deep` is clean; a stray bit for a free slot and a cleared bit for a used slot are each reported as `MFT_BITMAP_MISMATCH` (0x2004) naming the slot; and growing `$MFT` extends the map's coverage to the new capacity with the added slots free, still verifying clean. | `T-220` `t_220_mft_bitmap_tracks_its_slots` | `core_verify` |
| F-219 | On a 40-long-name directory the root holds at least three separators, each a key (record 0) pointing at the block it names in order, followed by one `END` with no child; every separator equals its block's last key; a lookup of the first, middle and last name resolves to a record at or above 16 and costs at most six device reads; `ls` returns exactly 40 names with no separator leaking through; `verify --deep` is clean; and a 300-name directory that outgrows the resident root falls back to the chain, still lists 300 names, finds both ends, and verifies clean. | `T-219` `t_219_separator_root_picks_the_block` | `fs_names` |
| F-210 | A fixture directory with 5,000 entries enumerates in batches of 64 with peak RSS growth < 32 MiB, cookies stay valid across batches (no duplicates, no skips, resumable), and two interleaved enumerations do not interfere. **Scale note:** the cursor is `O(entries)` in compact keys, not `O(records)`. Inserts into a spilled index are now local — one block rewritten, or two when the block splits — and an insert into a 400-entry directory writes < 24 KiB, so growth is no longer quadratic. What 100k still needs is a separator-key root: today blocks are chained by `END` pointers, so a lookup walks the chain (`O(blocks)`, bounded iterations, no recursion). Pinned at 5,000 until the separator level lands. | `T-210` `t_210_large_dir_streaming_enum` `t_210_index_insert_is_local_and_chain_lookups_work` | `fs_names` |

### 4.3 Data path

| F | Acceptance criteria | Test | Suite |
|---|---|---|---|
| F-301 | Fragmenting a file with 200 discontiguous runs reads back correctly at every offset; a sparse file with two data regions reads zeros in the hole; read of 1 byte at the last byte of the file returns only that byte. | `T-301` `t_301_extents_and_sparse_read` | `core_data` |
| F-302 | Append 10,000 records, overwrite the middle, grow `$MFT` beyond its current extent, and grow a directory's index past its inline `$INDEX_ROOT` into `$INDEX_ALLOCATION` and back; all reads correct; `$Bitmap` free count matches an independent recount; `$MFT` mirror is updated. | `T-302` `t_302_alloc_extend_overwrite` | `core_data` |
| F-303 | A fixture file compressed with LZNT1 reads correctly (full file and random 4 KiB slices); a file with inconsistent compression units returns `EIO` rather than decoded garbage. | `T-303` `t_303_lznt1_read` | `core_data` |
| F-304 | Writing into a compressed file fails with `EOPNOTSUPP` and leaves the file unchanged (sha256 stable); with the opt-in policy, the write succeeds, the file becomes uncompressed, and content matches byte-for-byte. | `T-304` `t_304_compressed_write_policy` | `core_data` |
| F-305 | `truncate` up by 1 GiB produces sparse zeros (no cluster allocation, verified via `$Bitmap` delta); truncate down shrinks valid-data-length; a fixture with `$DATA` size > valid-data-length reads zeros past valid data, never stale bytes. | `T-305` `t_305_size_vs_vdl` | `core_data` |
| F-306 | After `fsync` + `F_FULLFSYNC`, simulating power loss at the device layer (dropping unflushed writes) still leaves the file's committed bytes present; data written but not fsynced may be absent, and nothing in between. | `T-306` `t_306_durability_barriers` | `core_txn` |
| F-307 | `F_PREALLOCATE` reserves N bytes without changing `st_size`; a subsequent sequential write of N bytes uses ≤ 2 extents; free space accounting reflects the reservation. | `T-307` `t_307_preallocate` | `core_data` |
| F-308 | 16 threads × 32 files × random read/write for 60 s on one volume: zero errors, zero deadlocks (watchdog asserts), final content matches the expected model; metadata ops never observe a torn record. | `T-308` `t_308_concurrent_io_stress` | `core_data` |
| F-309 | Matrix of cluster sizes 512 B/4 KiB/64 KiB on 512 B sectors, a 5 GiB file past the 2^32 boundary, and a 3 TiB volume built as a sparse file: every combination mounts, writes, and verifies. A 4 Kn volume (4096-byte sectors carrying 1024-byte FILE records) is a contradiction and is **rejected by name** until 4096-byte records are implemented — never parsed as if it made sense. | `T-309` `t_309_geometry_matrix` | `core_data` |

### 4.4 Integrity and recovery

| F | Acceptance criteria | Test | Suite |
|---|---|---|---|
| F-401 | Every metadata mutation in the codebase goes through `Txn` (compile-time: raw `BlockDevice::write` is `pub(crate)` to `txn` only); a mutation that is interrupted before commit leaves the before-image, after commit the after-image. | `T-401` `t_401_all_metadata_goes_through_wal` | `core_txn` |
| F-402 | First write sets `VOLUME_DIRTY`; clean unmount clears it; a crash mid-write leaves it set; a Windows reader sees the expected flag in all three cases. | `T-402` `t_402_dirty_flag_lifecycle` | `core_txn` |
| F-403 | Fixture with non-empty `$LogFile` refuses RW mount with a specific reason; override mounts RW and records the override in the volume's session log; `$LogFile` bytes are never modified by us (`sha256` before/after). | `T-403` `t_403_logfile_guard_never_truncates` | `core_txn` |
| F-404 | Crash injection at every write barrier of a representative workload (create, rename, append, truncate, unlink): 100% of runs mount afterwards, and every file is in the old or the new state — never a third state, never a lost directory entry, never a leaked cluster. | `T-404` `t_404_crash_replay_three_state` | `core_txn` |
| F-405 | `ferrite verify --deep` on 20 fixtures (5 deliberately corrupted: bad boot signature, bad `$UpCase`, broken runlist, bitmap mismatch, orphaned record) reports each expected finding with a stable code, and never writes to the image. | `T-405` `t_405_verify_reports_all_defects` | `core_verify` |
| F-218 | `get` on `/hello.txt` writes a host file byte-identical to `cat`; `stat --json` reports `"size":19`, `"nlink":1`, `"xattrs":[]` and a record number under `schema:1`, and `stat` on a directory reports `"dir":true`; `cp` into a missing directory exits 3, a file copy yields identical bytes under a second name, a repeated `cp` replaces rather than duplicating the name, a directory source exits 2, `get` on a missing name exits 3, and `verify --deep` is clean afterwards. | `T-218` `t_218_cli_get_stat_cp` | `core_verify` |
| F-217 | On the demo image: `ls` lists 9 top-level names; `ls -R` lists more than 95 and reaches `/many/file089.txt` and `/docs/spec.md`; `ls -R --depth 1` lists exactly the 9 top-level names and nothing nested; `ls img /docs` lists that subtree by bare name; `ls -l /docs` yields six columns per row with a `-` type column; `ls -R --json` carries `"path":"/docs/spec.md"` and `"level":2`; a missing directory still exits 3. | `T-217` `t_217_ls_recursive_and_long` | `core_verify` |
| F-216 | `mkdir`, `put`, `rm`, `mv` against an 8 MiB image: `mkdir /archive` then `put` a 14-byte host file reads back byte-identically through `cat`; a second `put` replaces rather than appends; `mv` renames; `rm` on a directory exits 2 without `--recursive` and removes the tree with it; `verify --deep` reports no findings; a duplicate `mkdir` exits 2; the volume is still writable after all of it. | `T-216` `t_216_cli_write_verbs` | `core_verify` |
| F-215 | `ferrite repair --index` on a directory index with a dangling key, a repeated name and a broken order rebuilds exactly one directory (the root) with one key per name, leaves `list` and every file's bytes unchanged, verifies clean afterwards across a fresh mount, and refuses — rebuilding nothing — when a bitmap leak shows the defect is outside the index layer. | `T-215` `t_215_index_repair_rebuilds_from_records` | `core_verify` |
| F-406 | Bitmap repair reconciles a bitmap with 3 injected leaks and 2 injected double-frees, reports every change, and leaves the volume fully readable; repair refuses to proceed when the MFT itself is inconsistent. | `T-406` `t_406_bitmap_repair_scoped` | `core_verify` |
| F-407 | Before the first write, a checkpoint (boot sector + `$MFT` mirror + `$Bitmap` copy) exists; `ferrite rollback` restores the pre-session state and the volume passes `verify --deep`. | `T-407` `t_407_checkpoint_and_rollback` | `core_txn` |
| F-408 | Injecting an inconsistency mid-session (corrupt record read) flips the mount to read-only, returns `EIO` for the failing op, keeps previously opened files readable, and reports a specific diagnostic code — never retries the write. | `T-408` `t_408_fail_stop_readonly` | `core_txn` |

### 4.5 Management surface

| F | Acceptance criteria | Test | Suite |
|---|---|---|---|
| F-501 | `ferrite format <target> --size 16MiB --cluster 4096 --quick` exits 0 reporting `quick:true`, and `info` then reports `cluster_size` 4096, `size_bytes` 16777216, the label given, `dirty:false`; formatting a populated target without `--force` exits 2 and the file still reads back; with `--force` the tree is empty and `verify --deep` is clean; `--cluster 8192` is honoured; a full format (no `--quick`) over a file filled with `0xAA` leaves the data region zeroed; a formatted volume accepts a file straight away. | `T-501` `t_501_format_matches_windows_expectations` | `cli` |
| F-502 | `ferrite image create --size 8G --cluster 4k out.img` produces a sparse image that mounts RW, reports 8 GiB capacity, and consumes < 32 MiB on disk before data is written. | `T-502` `t_502_image_create_sparse` | `core_verify` |
| F-503 | The app's headless dump (`--dump-state`) and the window draw the same model: each mounted volume appears once with mode, mount point, the volume's own capacity, and a status reason in words; a volume that is not mounted leaves no row; nothing is invented when the mount table cannot be read. | `T-503` `t_503_the_app_shows_what_is_mounted` | `e2e_mount` |
| F-507 | `diskutil list -plist` is parsed into NTFS rows (a whole-disk `Windows_NTFS` and a `Windows_NTFS` partition both appear; an APFS partition does not; a malformed plist is an error rather than an empty list); a disk whose device is already mounted (`ferrite volume list --json` with a non-null `mount_point`) is not offered twice; mounting asks for exactly one device, at `~/Volumes/<label>`, with the toggle's mode (`--mode ro` only for read-only); a label containing `/`, `:` or a blank or `..` cannot become a path that escapes `~/Volumes`; a failed mount (`authopen` cancelled, disk busy) keeps the row and shows the CLI's own sentence, and a poll a second later does not wipe it; an unreadable disk list is admitted in the error line. The same rows appear in `--dump-state` (`attached[]` with device, name, size, mount point, mode) so the window can be asserted on headlessly. | `T-507` `t_503_the_app_shows_what_is_mounted` | `e2e_mount` |
| F-504 | CLI covers status/mount/umount/verify/format/info/bench; every command has `--json` emitting a stable schema (versioned); exit codes are documented (0 ok, 2 usage, 3 not-found, 4 permission, 5 volume-refused). | `T-504` `t_504_cli_json_contract` | `core_verify` |
| F-505 | `ferrite diag` produces a zip containing version, `sw_vers`, module/helper state, volume geometry, last 500 decision log lines; it contains no file contents and no user paths beyond volume mount points; a secret-scanner over the zip finds nothing. | `T-505` `t_505_diag_bundle_redacted` | `core_verify` |
| F-506 | Fixture with Cyrillic, CJK, Arabic (RTL), Hebrew, emoji (incl. ZWJ sequences) and combining-mark names: all list, open, create, rename, and survive remount + external reader with code units unchanged. | `T-506` `t_506_nonlatin_names_roundtrip` | `fs_names` |

### 4.6 Distribution and trust

`gate` rows have two halves: the part that can be proved from the repository (`cargo test --test gate`)
and the part that needs a release machine and a clean VM. `PROGRESS.md` records which half is which,
and nothing is called shipped until both have run.

| F | Acceptance criteria | Test | Suite |
|---|---|---|---|
| F-601 | A scan over every shipped source and manifest (`*.rs`, `*.toml`, `*.swift`, `*.plist`, `*.entitlements`, `Makefile`; docs excluded) finds no mention of a kernel extension, kernel-extension management, FUSE, SIP disabling or boot-argument meddling; `Cargo.lock` holds no FUSE binding; the workspace manifest still denies `unsafe` outside the C ABI crate and still lists it. The VM half — `kmutil showloaded` and `csrutil status` unchanged after install, no reboot — runs on the release machine (see `PROGRESS.md`). | `T-601` `t_601_no_kext_no_sip_delta` | `gate` |
| F-602 | Without the Apple Developer Program the release says exactly what it cannot do, and the tree is checked against that statement: `RELEASE.md` names the restricted FSKit entitlement, the Developer ID certificate, notarization and App Store distribution as unavailable here, and names ad-hoc signing as what this build actually carries; no shipped source or manifest invokes `notarytool` or `xcrun stapler`, and no `--timestamp` appears except as `--timestamp=none`; the Makefile still signs the app ad-hoc. The Developer ID half — a notarized, stapled app installing on a clean machine, plus the App Store build of the same FSModule — needs the program and is recorded in `PROGRESS.md` as blocked, not pending. | `T-602` `t_602_the_release_states_what_it_cannot_do` | `gate` |
| F-116 | `make dist` produces exactly one archive named `Ferrite-<version>-macos-universal.zip` with a `<name>.zip.sha256` beside it; unpacked, it contains `ferrite`, `Ferrite.app`, `Ferrite.appex`, `install.sh`, `README.txt`, `RELEASE.md` and `SHA256SUMS`; every listed checksum verifies; both bundles pass `codesign --verify --strict` and report an ad-hoc signature; the release binary runs outside the build tree (no `dyld` failure); `install.sh --dry-run` prints its actions, creates nothing in a fresh `$HOME`, and neither it nor the binary mentions `sudo`, `SMJobBless` or `launchctl`; `README.txt` states ad-hoc signing, that the archive is not notarized, that the extension will not load, and that no kernel extension is involved. | `T-116` `t_116_dist_is_an_honest_archive` | `dist` |
| F-614 | The same build in the shape a Mac user expects, plus a publisher that is not this laptop. `scripts/dmg.sh` stages `Ferrite.app`, `Ferrite.appex`, `ferrite`, `install-ferrite.sh`, `README.txt`, `RELEASE.md` and a symlink to `/Applications`, creates an HFS+ `UDZO` image, runs `hdiutil verify` on it, and writes a `.dmg.sha256` beside it; the test re-checks the sidecar with `shasum -c`, mounts the image read-only at a mount point it owns, asserts every entry plus a drag target that points at `/Applications`, and detaches. `.github/workflows/release.yml` gates on the same checks as `ci.yml` (fmt, clippy, workspace tests, spec-lint, the honesty gate), builds on `macos-14` with `make dist` + `make dmg`, verifies the archive's inner `SHA256SUMS`, refuses a `.dmg` `hdiutil verify` rejects, refuses a bundle that is not `adhoc` signed, requires the release binary to run outside the build tree, refuses to publish when the tag is not `v<Cargo.toml version>`, and uploads the artifacts whether or not publishing happened. | `T-614` `t_614_the_disk_image_is_the_same_build` | `dist` |
| F-615 | One command to install, from a formula whose numbers are computed rather than guessed. `Formula/ferrite.rb` is a head-only formula — `head` at `main`, `depends_on "rust" => :build`, `cargo install --path crates/ferrite-cli` — so there is no `sha256` that could be a placeholder; `scripts/brew-formula.sh <tag>` downloads `https://github.com/lightcode4/ferrite/archive/refs/tags/<tag>.tar.gz` with `curl -f` (so a missing tag is an error instead of a hash of an HTML 404), hashes it with `shasum -a 256`, refuses anything that is not 64 hex digits, and writes the stable formula with that checksum, `--stdout` for a release step that pipes it into the tap. The test parses the checked-in formula with `ruby -c`, refuses a `sha256` beginning `000` (an invented hash breaks for every user after the build), requires `head` or a real checksum, requires the formula to name `image`, `create`, `info`, `verify` and the crate path that exists here, and requires the generator to be executable. The smoke test the formula runs was executed by hand against `cargo install --path crates/ferrite-cli --root /tmp/brewroot`: `HELLO` in `info --json`, `clean (deep)` from `verify --deep`, and `i/o error` with status 5 for a path that is not a volume. | `T-615` `t_615_the_formula_names_verbs_that_exist` | `dist` |
| F-616 | Durability is negotiated per write instead of assumed per write. `Txn::commit_loose` writes a transaction's bytes to the device and skips the journal prepare and the barrier; `Writer::new_loose` chooses it, and `Writer::new` is unchanged, so only the NFS `WRITE` path can reach it. The server now reads `stable_how`: `0 UNSTABLE` takes the loose path and is answered `UNSTABLE` with an 8-byte verifier (the volume serial), `1`/`2` take the durable path and are answered `FILE_SYNC`; `COMMIT` calls `Volume::sync`, which flushes everything loose before it, and session end still clears the dirty flag durably. The engine test pins the pair — a loose write is visible through the volume and leaves the log directory exactly as it found it, and one ordinary commit afterwards drains it to `pending() == 0` with the volume clean. The wire test pins the negotiation — `UNSTABLE` in, `UNSTABLE` out and readable immediately, `COMMIT` accepted, `FILE_SYNC` in, `FILE_SYNC` out. Measured through a real mount: 200 MiB at 1 MiB blocks went 2.15 → 8.03 MB/s, unchanged 45 ms per created file (a metadata commit, not a write), and `verify --deep` after unmount is `clean (deep)`; the table is in `docs/performance.md`. | `T-616` `t_616_a_loose_write_is_visible_and_leaves_the_log_alone` `t_616_an_unstable_write_is_written_and_says_it_is_unstable` | `core_txn` |
| F-617 | A slow mount can be asked where the time went. The server prints one `nfs trace:` line per RPC under `FERRITE_NFS_TRACE=1`, and since F-617 that line ends with the microseconds the server itself spent (`us=`) rather than only the call numbering, because "which call is slow" is the question a trace gets asked and a count of calls cannot answer it. The formatter is a plain function so its field order is pinned: `trace_line(...)` is tested for the exact line and for every field being recoverable by name. Alongside it the idle accept poll went from 20 ms to 1 ms, so an idle mount answers a new connection at once instead of up to 20 ms later. What the trace bought is measurement, not speed, and it is in `docs/performance.md`: one create is seven RPCs (LOOKUP, CREATE twice, WRITE, COMMIT, GETATTR, SETATTR), and the wall-clock cost of a create rises with the size of the directory it lands in — 17.5 ms at 0 entries, 23.5 ms at 400, 36.3 ms at 500 — while the engine alone does not degrade. Loosening every metadata mutation was implemented, measured (3.5x cheaper `CREATE`, no wall-clock change, crash recovery downgraded from replay to repair) and reverted rather than shipped. | `T-617` `t_617_a_trace_line_says_which_call_and_how_long` | `ferrite_nfs` |
| F-630 | Three volumes on one device are three rows, and the menu bar can say a disk is waiting. `VolumeRecord.id` is its mount point (every loopback export shares one device string), the list keys rows by that id, eject removes only that row, and the next-mount preference is keyed by it too, so a mode set on one loopback volume does not leak to its neighbours. A record whose device is not `/dev/…` is unmounted at its mount point instead of being handed to `diskutil eject`, which refuses an NFS export. `capacityLabel` puts the free number first: "250.0 GB free of 500.0 GB". `menuBarSymbol` is a pure function of (something mounted read-write, an NTFS disk attached and unmounted) and returns `externaldrive.fill`, `externaldrive.badge.plus` or `externaldrive`. Mount and eject run on a serial queue with a per-row busy flag, and the view shows a spinner instead of the button while it works. The test drives three records sharing `127.0.0.1:/export`, requires three distinct ids and three rows, ejects the middle one and requires one call for one row and two rows left, requires the mode preference not to leak sideways, requires the three glyph states in priority order, and requires the capacity sentence's first clause to be the free space. | `T-630` `t_630_the_menu_bar_and_the_capacity_line_say_which_state_this_is` | `app` |
| F-629 | Every offset computed from an on-disk number is checked arithmetic. `blockdev::read_runs` computes the run's available bytes as `length.checked_sub(within_run)` then `checked_mul(cluster_size)` then `checked_sub(byte_in_cluster)`, and the device offset as `lcn.checked_add(within_run).checked_mul(cs).checked_add(byte_in_cluster)`; `Volume::open_inner` computes `$MFT`'s offset as `mft_lcn.checked_mul(cluster_size)`; each failure is `Error::Corrupt` naming what overflowed. The test builds a good image and poisons one boot field at a time — `$MFT` LCN at `u64::MAX`, `u64::MAX/2`, `1<<63` — and requires `Err` inside `catch_unwind`, so a panic and a refusal cannot pass as the same result; it also feeds `read_runs` a run of length `u64::MAX` at LCN `u64::MAX-1` and requires `Err`. | `T-629` `t_629_an_mft_lcn_that_overflows_is_refused_not_multiplied` | `hostile_numbers` |
| F-628 | A fuzz campaign the library owns, with two front doors over one body. `crates/ferrite-core/src/campaign.rs` provides `Rng`, `mutate`, `exercise`, `ingest`, `clean_image` and `campaign(rounds, seed) -> Report { rounds, opened, panics, first_panic }`; `campaign` catches a panic and counts it, while `ingest` — the libFuzzer entry — lets it escape so the fuzzer records a crash. `cargo xtask fuzz --rounds N [--seed 0xHEX]` drives 2,000 rounds by default and exits non-zero on any panic or on zero opened images; `fuzz/fuzz_targets/volume.rs` is a `cargo fuzz` target and `fuzz/` is excluded from the workspace so stable `cargo build` is unaffected. The tests require a 120-round campaign at a seed of their own to panic on nothing and to open more than 20 of its mutated images, require two generators with the same seed to produce identical bytes and a different seed to differ, require `ingest` and `exercise` to accept the same seed image, and require the target file, the `cargo-fuzz` marker, the workspace exclusion and the `xtask` call site to all be present — two front doors cannot quietly test different code. | `T-628` `t_628_a_campaign_reaches_the_parser_and_never_panics` | `fuzz_campaign` |
| F-627 | The release pipeline publishes instead of only building locally. Two failures lived only on the runner: the newer SDK makes `FSItem.Identifier.init(rawValue:)` failable and rejects the unlabeled call the older SDK accepts, and `make appex` linked a host-architecture `libferrite_ffi.a` into an `arm64` bundle. The fix is one helper (`ferriteItemIdentifier`) whose argument is assigned into an explicit `Optional`, legal under both signatures, plus a per-triple build of the static library and a `lipo` join for the bundle; `t_608_the_barrier_is_the_cheap_one` stopped asserting a millisecond bound that measured the CI disk and now asserts, through a fallback counter, that the barrier was accepted, then compares its cost with `sync_all` on the same file, best of three batches. With those, tag `v0.1.6` publishes `Ferrite-0.1.6-macos-universal.zip` and `.dmg` with sidecar checksums, and the Homebrew formula is regenerated from the tag tarball after each re-tag. The test unpacks the archive and requires `lipo -info` to name both architectures for `Ferrite.appex`, `otool -L` to still name `FSKit.framework`, `nm` to still find the extension class, `codesign --verify` to pass, and the signature to not carry `com.apple.developer.fskit.fsmodule`, which an ad-hoc identity cannot. | `T-118` `t_627_the_extension_in_the_archive_is_universal` | `dist` |
| F-626 | The distributable carries both architectures. The app and the CLI were built for `arm64` only, so an Intel Mac could not start the download it most needs: those are the machines with NTFS drives plugged in. `make app` now invokes `swiftc` twice — `-target arm64-apple-macos$(MACOS_MIN)` and `-target x86_64-apple-macos$(MACOS_MIN)` — and joins the two executables with `lipo -create`, then requires `lipo -info` to name `x86_64 arm64` before it signs the bundle; `dist.sh` builds `ferrite-cli` for `x86_64-apple-darwin` beside the host build, lipos the pair into the staged `ferrite`, refuses to finish if the result is thin, and names the archive `macos-universal`; `dmg.sh` names the image the same way. The FSKit extension is still `arm64` and still dormant, so it is documented rather than disguised. `t_116_dist_is_an_honest_archive` unpacks the archive and requires `lipo -info` to report both architectures for the shipped CLI and for the app inside the bundle. | `T-116` `t_116_dist_is_an_honest_archive` | `dist` |
| F-625 | A folder made at runtime keeps accepting names. `create_dir` produces a record with only an inline `$INDEX_ROOT`, so the wall that `index_growth_room` avoids at build time is reachable by any folder a copy creates; through a mount, `cp -R` lost its 138th file to EINVAL. Two space calculations were wrong. `attr_room` summed the record's other attributes and subtracted them from the record size, forgetting that attributes start at the record's attribute offset, so the free space it reported was about a header too generous; it now deducts that offset. And `insert_into_separators` grows `$INDEX_ROOT` by a separator and `$INDEX_ALLOCATION` by a run in the same `repatch_index`, but checked each against the record alone, so a pair that did not fit passed both checks and `replace_attr` rejected the record after the blocks had already been written; `index_growth_fits` now sums the header, the record's other attributes and both new attributes, and a split that does not fit returns `None` so the caller repacks the index or drops to the chained shape. The test creates a directory through the engine — under both build settings — adds four hundred names to it, requires every create to succeed, the listing to be four hundred, `verify_deep` to be empty, and a read-only reopen to list all four hundred again. | `T-625` `t_625_a_directory_created_at_runtime_takes_four_hundred_names` | `index_growth` |
| F-624 | Metadata is promised at `COMMIT`, not at every mutation. `Wal` carries two watermarks: `marked`, the newest sequence it may still roll back to, and `applied`, the newest sequence whose after-images are on the device. `Txn::commit_deferred` prepares and applies, then notes the sequence as applied and returns — no device barrier, no marker append; `make_room` refuses to reuse a live slot without first turning what was applied into a promise. `Volume::sync` is the promise: one `dev.sync`, then `Wal::mark_applied`. `Volume::defer_metadata` selects between a deferred and a durable writer for every convenience mutation, so the NFS server turns it on for a read-write mount and every other caller keeps a promise per mutation. The server syncs before it clears the dirty bit at the end of a session, and before it stores a committed sidecar's stream. The test creates three files with deferral on, asserts `pending()` is non-zero while none of them is promised, drops the volume — a crash before the client's `COMMIT` — reopens over a replay and finds those three gone and the pre-existing names intact; it then creates three more, calls `sync`, drops the volume again and finds them all there with `pending()` at zero, and finally turns deferral off and requires an ordinary create to leave `pending()` at zero on its own. | `T-624` `t_624_metadata_is_promised_only_when_the_caller_says_so` | `core_txn` |
| F-623 | The write-ahead log reuses its files instead of creating one per transaction. `prepare` used to create `<seq>.wal` and `fsync` both the file and the directory; `mark_committed` did the same again for `<seq>.ok`; `clear` unlinked both — 1.7 ms of the 2.24 ms a durable create cost on a file-backed volume, measured with `FERRITE_TXN_STATS=1` in `Txn::commit`. `Wal::open` now creates sixteen `slotNN.wal` files and one `committed` marker and makes their directory entries durable once; a transaction writes its before-images into `slot{seq % 16}.wal` and `fsync`s just that file, and records its commit by appending eight bytes to the marker and `fsync`ing it. Nothing is unlinked. The marker is append-only and counts only whole eight-byte records, so a crash mid-append says nothing rather than something wrong; it is compacted by `rename` every 512 commits. Recovery takes the marker's newest record, rolls back every slot holding a newer sequence — newest first, so a later transaction's before-images are the last restored — then appends the highest resolved sequence so a second open does not repeat the work. A slot that does not parse is ignored: `prepare` returns only after its record is durable, and no device write happens before that. Per-transaction `.wal`/`.ok` pairs from before the pool are still replayed and removed. The test runs fifty creates and requires the log directory's listing to be byte-for-byte the same set of names afterwards, `pending()` to be 0, a replay to roll back nothing and keep all fifty files, and then — after staging a transaction, writing its before-images with `prepare_for_test`, applying it by hand and dropping it — a replay to restore every byte and report `rolled_back == 1`. | `T-623` `t_623_a_commit_leaves_the_log_directory_untouched` | `core_txn` |
| F-622 | A sidecar's bytes are stored on the file it describes, in an `AFP_AfpInfo` named stream. F-621 answered `._name` from memory, which made a folder copy one file per file but silently lost Finder tags. `State::sidecar_data` is now the single answer to “what does this sidecar hold”: the bytes the client wrote this session (`State::pending`), else whatever the target's stream kept from an earlier one. WRITE buffers at the offset the client gave; COMMIT moves the buffer into the stream with `Volume::set_xattr`, and skips the write when the bytes are identical, so a client that commits twice pays once; READ, GETATTR and LOOKUP serve the stored bytes with their real size; SETATTR truncates them; REMOVE drops the stream, because deleting `._name` is how a client deletes tags. None of it makes the sidecar a directory entry: `READDIRPLUS` still lists one name per file, so Windows never sees `._`. The stream name is the one Apple's own NTFS driver uses, so the tags travel to a Mac that reads the disk through another driver. Measured with `xtask bench --xattrs`: 2673 us to store a 4 KiB stream on a file-backed image (barrier commit), 62 us to read it back. The test writes a 256-byte AppleDouble header through a sidecar, commits it, **restarts the server on the same blocks**, finds the sidecar again with exactly those bytes, checks the directory still lists no `._`, removes the sidecar, and finally opens the volume directly to assert the stream existed on `/notes.txt` and was gone after the removal, with the file's own contents untouched. | `T-622` `t_622_a_sidecar_s_metadata_survives_a_remount` | `wire` |
| F-621 | AppleDouble sidecars are answered from memory, not from the volume. macOS creates a `._name` file beside every file it creates, to hold extended attributes that NFSv3 has no interface for; stored as files, a folder copy created two NTFS files per file and put `._` junk where Windows looks for real names. `State::sidecar_of` recognises the convention (a name of exactly `._` is not a sidecar), and `create`, `write`, `read`, `getattr`, `setattr`, `lookup` and `remove` handle those paths from `State::sidecars` — a set of paths the client has created in this session — before touching the engine. A sidecar always reports size 0, accepts a WRITE and answers it `FILE_SYNC` because nothing is at stake, reads back empty, never appears in `READDIRPLUS`, and its REMOVE forgets it. Through a mount, one `: > file` fell from 14.0 ms to 6.45 ms, `ls -a` shows no `._` names, and `verify --deep` after unmount is `clean (deep)`. The test drives the whole life of a sidecar over the wire: NOENT before, a handle and size 0 after CREATE, a 4 KiB WRITE accepted and not stored, READ empty, absent from `READDIRPLUS`, REMOVE succeeding, and the target file still readable with its own contents. | `T-621` `t_621_a_sidecar_is_remembered_and_never_written` | `wire` |
| F-620 | The benchmark measures a volume on disk, and a create is attributed to one call. `xtask bench --image PATH` writes the image `mkfs` built to that path and opens it through `FileDevice` instead of `MemDevice`; the same workload then costs 747 files/s in memory and 411 files/s on a file (1.34 vs 2.43 ms per create, release build), and the test asserts the written path is a real volume by opening it read-only and reading its directory back. On the server side, `FERRITE_NFS_TRACE4=1` prints `create split:` with four durations — the existence check, the engine's `create_file`, the re-read of the new entry and the reply — which is what turned "a create costs 5 ms" into "a create costs 60 µs of protocol, 75 µs of re-read, 17 µs of reply and 3.2–4.4 ms of engine", and made the next optimisation a single named call instead of a guess about the NFS layer. | `T-620` `t_620_a_bench_run_can_write_its_volume_to_a_file` | `xtask` |
| F-618 | `st_nlink` comes from the record the caller already has. `Volume::nlink_of(record)` returns the link count of a record directly, and `nlink(path)` is now `nlink_of(lookup(path))` rather than a second walk of the same path. The NFS attribute encoder calls `nlink_of(e.record)`: it is handed an `Entry` and must not resolve that entry's path again, because that repetition — three resolutions per `GETATTR` — is why every attribute reply got slower the fuller the directory became. Measured through a mount on a 666-entry directory: `GETATTR` 1800 µs → 93 µs; one `: > file` in an empty directory 17.5 → 14.0 ms, in a directory of several hundred entries 23.5–36.3 → 19.6 ms. The test pins that the shortcut agrees with the path form at three links and again after two of them are removed, so `nlink_of` cannot drift from `nlink`. | `T-618` `t_233_the_cli_can_link_a_file` | `fs_attrs` |
| F-619 | `ferrite serve --json` emits valid JSON. The first line of `serve` in JSON mode is `{"schema":1,"command":"serve","listen":"<addr>","export":"<path>","read_only":<bool>}`; the export field was previously wrapped in quotes twice (`""/export""`), which no parser accepts. A caller that reads this line to learn the port is exactly the caller that breaks on it, so the test reads the line from a real spawned server, parses the whole object with a small dependency-free reader, asserts the export path is one quoted string and that the doubled-quote form is gone. | `T-619` `t_619_serve_json_is_json` | `cli` |
| F-117 | 200 deterministic mutations of a clean image (single-bit flips, 16-bit writes in the first 64 KiB, zeroed runs, truncation) are each reopened; every engine call the damage can reach (`info`, `verify_basic`, `verify_deep`, a recursive `list`/`lookup`/`nlink`/`read_link`/`read_file` walk, `create_file`, `create_dir`) is exercised and every error discarded; no round may panic (`catch_unwind`), and at least 20 mutated images must still open, so the harness cannot pass by never reaching the engine. The seed is fixed, so a failure reproduces verbatim. | `T-117` `t_117_mutated_volumes_are_refused_and_never_crash` | `robustness` |
| F-603 | The licensing decision is proved headlessly (`make licensecheck`): a 14-day trial that a wound-back clock cannot revive, an offline Ed25519 licence, and an expiry that blocks only *starting* a new write — never a read, an in-flight write, or an unmount, and never a prompt while a copy is in flight. The distribution half (an installed build on a clean machine) needs a Developer ID, so it is recorded as blocked in `PROGRESS.md`. | `T-603` `t_112_license_never_blocks_io` | `license` |
| F-604 | Mounting and unmounting a Ferrite volume requires no privilege: no shipped source mentions an escalation API (`SMJobBless`, `AuthorizationCreate`, `setuid`, `sudo`, `launchctl load`), the CLI binary is not setuid and not root-owned, and the mount path goes through `/sbin/mount` and `/sbin/umount` as the calling user; the privileged helper is therefore not needed for mounting and its policy still refuses by default (T-111). A raw disk, which macOS keeps from every unprivileged process (measured: `/dev/disk0` is `root:operator 0640` and refuses even a read), is opened through Apple's own `authopen` — one system dialog for that one path, a descriptor handed back over `SCM_RIGHTS`, nothing installed and nothing left running. The descriptor-receiving half is proved by a headless test against a file, and a device's size is taken from the volume's own boot sector (`total_sectors × bytes_per_sector`) rather than from a privileged ioctl, proved against a real image and against garbage. | `T-604` `t_604_mount_needs_no_privilege` `authorized_descriptor_round_trips_through_authopen` `a_device_declares_its_own_length` `t_604_only_a_refused_open_asks_the_user` | `gate` |
| F-111 | The helper's policy refuses more than it accepts, and refuses before anything runs: metacharacters, spaces or quotes in a device/mount point/filesystem are `EINVAL`; a device that is not `/dev/diskN[sM]` is `EINVAL`; a mount point that is empty, relative, `/`, under `/System` or (for `unmount`) not present is refused with `EINVAL`/`ENOENT`; `format` without `ntfs` is refused; and every accepted verb needs an unexpired, single-use token bound to that device, otherwise `EPERM`. A refused request leaves the token unspent, so the legitimate retry still succeeds. `make helpercheck` runs it with no root, no XPC and no signature. | `T-111` `t_111_helper_refuses_anything_it_was_not_told_to_do` | `helper` |
| F-112 | Trial and licence behaviour is a pure decision: the 14-day trial counts from first launch and the effective day is `max(today, lastSeenDay)`, so a clock wound back does not revive it; a key is `FERRITE-<expiryDay>-<base64>`, parsed or rejected, verified with Ed25519 against the compiled-in public key over `product|expiryDay` (tampering with either field fails); a verified key licenses through its expiry day and expires the next; an unverified key never reads as licensed; expiry blocks only *starting* a new write (status line says reading and ejecting still work); prompts never appear while `copiesInFlight > 0` or twice a day, and never when licensed; day conversion floors at midnight. `make licensecheck` runs it with a freshly minted key pair. | `T-112` `t_112_license_never_blocks_io` | `license` |
| F-605 | The update decision is proved headlessly (`make updatecheck`): a package with a bad digest, a signature over another version or digest, or another key is refused before anything else; a verified package is still refused while any volume is mounted; the install journal has ordered, idempotent states and resumes to `done` from any of them, so being killed mid-install loses nothing and mount toggles survive. The distribution half (installing a notarized package on a clean machine) needs a Developer ID. | `T-605` `t_113_update_is_signed_and_never_interrupts_a_mount` | `update` |
| F-606 | A mount that cannot start reports the server's own reason instead of a riddle: `ferrite mount <a 1 MiB file of zeros> --mode ro` exits non-zero, says what is missing (a sentence mentioning `NTFS`) rather than `server did not print its address`, never prints the category twice (`invalid argument: invalid argument:`), and leaves no volume recorded as mounted. This was found in the window: clicking Mount on a device that is not an NTFS volume produced `server did not print its address: ` with nothing after the colon, because the child's stderr was captured and thrown away. | `T-606` `t_606_a_mount_that_cannot_start_says_why` | `cli` |
| F-607 | A raw device (`/dev/diskN`) is a first-class target, not a file that happens to be big: attached with `diskutil image attach --noMount`, `info` reads it, `mount` mounts it read-write, a file written through the mount reads back byte-for-byte, `unmount` records the session, `verify --deep` says clean through the device path, `cat` still returns the bytes, `export` copies the tree off it, and a second `verify` finds the volume clean rather than dirty. This exists because both halves were broken and both were measured: `sync_all` requests `F_FULLFSYNC`, a block device answers `ENOTTY`, and the engine reported EIO on every write whose bytes had in fact landed; and a device reports `st_size == 0`, so every opener that trusts the file length failed with `read past end of device` — which is what `verify --deep` and `export` did while `info` and `cat` worked. | `T-607` `t_607_a_raw_device_takes_writes_and_the_deep_checks_see_it` `t_607_only_a_missing_sync_ioctl_falls_back` | `e2e_mount` |
| F-608 | Durability is asked for as cheaply as the filesystem honestly allows. `F_BARRIERFSYNC` (measured 0.36 ms here) is tried first for the journal file, each directory barrier and the volume; a filesystem that refuses it (ENOTTY/EINVAL) falls back to `sync_all` (`F_FULLFSYNC`, measured 3.42 ms), and a raw device that refuses both is treated as durable-on-drive rather than failed. Installed by `ferrite-ffi` at startup because `fcntl` is unsafe and the engine denies unsafe; the engine's own default stays `sync_all`, so a caller that installs nothing loses speed but not correctness. The strategy is tested for cost (20 barriers under 2 ms each) and for effect (a barrier-flushed file reads back), and the resulting numbers are published in `docs/performance.md`: per-file create and unlink went 66 → 488 files/s and the harness itself was measuring the wrong thing until it installed the same strategy. | `T-608` `t_608_a_barrier_flushes_a_real_file` `t_608_the_barrier_is_the_cheap_one` | `ffi` |
| F-609 | Directory index attributes are found whether or not they carry the name Windows gives them. A real 2 TB volume formatted by Windows stores `$INDEX_ROOT`, `$INDEX_ALLOCATION` and the index `$BITMAP` each named `$I30`; every lookup in this crate asked for an unnamed attribute, so `ferrite ls /dev/disk6s1` on that disk reported `corrupt volume: directory has no $INDEX_ROOT` while `info` read it happily. `Record::index_attr` resolves the named form first and the name-less form second, because a name-less index attribute is legal and is what this crate's own writer emits. Measured on the real disk: the root then lists 4 352 records' worth of names, and a 9.7 GB model file read through a read-only NFS mount begins `GGUF` version 3. | `T-609` `t_609_an_index_attribute_is_found_by_its_windows_name_or_its_absence` | `core_data` |
| F-610 | `$LogFile` is a log an outside driver can read, not a stub. Built from a real 2 TB Windows volume: two `RSTR` pages whose update sequence arrays are sized from the sector (512 or 4096, derived from `usa_count - 1`), a RESTART_AREA carrying `current_lsn`, one client in use whose name is `NTFS` in UTF-16, and every LSN zero so the log reads as empty. `journal::state` answers `Empty` only when both restart pages parse, the client array names one client and the log holds no `RCRD` records; a log holding records answers `NeedsReplay`; anything that will not parse answers `Unreadable`, and the volume refuses read-write for that last case instead of for the old "non-empty" reason — which is why a clean disk formatted by Windows, whose LSNs are non-zero but whose log is empty, can now be written. A freshly made volume reports `$LogFile: 262144 bytes (empty)` in `info` and `diag`. | `T-610` `t_610_a_fresh_log_reads_back_empty_and_shaped_like_windows` `t_610_a_log_that_holds_records_or_garbage_is_not_called_empty` `t_610_the_update_sequence_array_follows_the_sector_size` | `core_txn` |
| F-611 | The boot sector's media descriptor sits at byte `0x15`, with `0x10..0x15` reserved and zero, instead of at `0x10`. A volume this crate makes now matches the field layout a commercial NTFS driver's own formatting produced byte for byte around that offset, which is what made the difference findable: `chkntfs` went from refusing the volume to reading its type and label. | `T-611` `t_611_the_media_descriptor_is_where_the_format_says` | `core_data` |
| F-631 | `$VOLUME_INFORMATION` follows the layout every other driver reads (F-631): eight reserved bytes, major at `+8`, minor at `+9`, and `VOLUME_DIRTY` as bit 0 of the flags at `+10` — the offsets ntfs-3g's `layout.h` and TSK's `ntfs_attr_vinfo` agree on. The value this crate writes is 3.1, clean, and nothing is written into the padding at `+4`; setting and clearing the dirty bit moves exactly that bit, and the engine's own `info()` follows it. Found by TSK answering `unknown version: 0.0` and refusing a volume this crate formatted — the dirty flag living in padding meant a Windows-dirtied volume would have been written to. | `T-631` `t_631_the_volume_information_is_where_windows_puts_it` | `witness` |
| F-632 | An index header's `index_length` counts its own header: it is the offset from the header to the end of the entries, so `allocated_size` equals it for a resident `$INDEX_ROOT` and `block − 0x18` for an `INDX` block. A directory of 120 names therefore spills into more than one block, every block's header satisfies both identities, the entries area is 8-byte aligned, and all 120 names are still listed once each. Found by TSK refusing every listing with `Allocated length of index entries is larger than buffer length`. | `T-632` `t_632_the_index_headers_count_their_own_header` | `witness` |
| F-633 | A directory created through the writer carries `0x0002` as well as `0x0001` in its MFT record header, which is the bit TSK, Windows and ntfs-3g read before they look at any attribute. Found by TSK answering `Address 20 is not for a directory` for a directory `create_dir` had just made, and listing it as a file. | `T-633` `t_633_a_created_directory_says_it_is_one_in_the_record_header` | `witness` |
| F-634 | A separator in a spilled directory's `$INDEX_ROOT` is a copy of a real entry and therefore carries that entry's record number in its file reference — the convention ntfs-3g's `ntfs_ih_insert` and Windows both use — and the reader decides "this key points at a child block, so the name lives one level down" from the child VCN rather than from `file_ref == 0`. A 120-name directory lists 120 names, every separator's record exists and carries the separator's name, each separator is its block's last key with that key's reference, and a `verify --deep` stays clean. Measured after the change: The Sleuth Kit lists 120 names where it used to list 125. | `T-634` `t_634_a_separator_carries_the_record_it_copies` | `witness` |
| F-635 | A listed volume carries its NTFS label (`$Volume`'s name), `null` when the volume has none or cannot be opened, so one unmounted-and-deleted image does not fail the listing; the app titles a row by that label, falls back to the mount point's last segment when it is absent or blank, still shows the mount point, and lists the mounted rows even when the CLI cannot answer at all. Found by looking at the window: a disk labelled `Work Disk` appeared as `mnt2`. | `T-635` `t_635_a_listed_volume_carries_its_label` `t_635_a_row_is_titled_by_the_volume_not_by_the_mount_point` | `cli` |
| F-636 | A volume whose `$LogFile` was destroyed by an outside program can have that one stream rebuilt, and only then. `repair::reset_logfile` accepts a volume only when it verifies clean with `JOURNAL_BUSY` as the sole finding, when the log is non-resident and at least two journal pages long, and when **every byte of the stream is the same repeated byte** (`0xFF` or `0x00`) — a log with any structure is records, and the refusal names the offset; a log that is already clean is refused too. It writes `journal::build(size, sector_size)` one cluster at a time through the transaction, commits, clears `VOLUME_DIRTY`, and re-verifies, reporting `was_filled_with`, `bytes` and `findings_after`. `ferrite repair <image> --logfile` reaches it through `WritePolicy { allow_busy_logfile: true }` with every other refusal (dirty, hibernated) intact. Measured on this Mac: `diskutil image attach` fills a 262 144-byte `$LogFile` with `0xFF`; after the reset `info` says `(empty)`, the volume mounts read-write, a file written through the mount reads back, and `verify --deep` is clean. | `T-636` `t_636_a_destroyed_journal_can_be_replaced_and_only_then` | `core_verify` |
| F-637 | The journal directory is chosen so it can be created: an image keeps its `.ferrite-wal` beside it, a device node (`/dev/*`) defaults to `~/Library/Caches/ferrite/wal/<device>` because `/dev` is not writable by its user, an explicit `--wal DIR` always wins, and two device nodes never share one journal. Found by running `repair --logfile /dev/disk6s1` with no flags: `i/o error: Operation not permitted`. | `T-637` `t_637_a_device_gets_a_log_directory_it_can_create` | `cli` |
| F-638 | A mount asks for `rsize=wsize=131072` — the size this server advertises in `FSINFO` — alongside `vers=3,tcp,port,mountport,nolocks,nobrowse`, and the number is the server's own `MAX_IO` rather than a second copy of it, so the advertised and the requested size cannot drift. A client allowed to send more than the server stores would be the one failure this product cannot survive, so the 128 KiB write is pinned at the protocol layer first: two full-size `UNSTABLE` writes back to back, a `COMMIT`, and both blocks read back byte for byte with the file's size agreeing. Measured on one Mac, same volume and tree: 1 000 files of 4 KiB 8.82 s → 4.41 s, one 128 MiB file 1.55 s → 0.50 s, `shasum` matching the source in both mounts. | `T-638` `t_638_the_mount_asks_for_full_size_rpcs` `t_638_a_full_size_write_is_stored_whole` | `cli` |
| F-113 | The update decision refuses more than it accepts: a digest that is not 64 lowercase hex characters, a signature over a different version or digest, or a signature from another key is refused before anything else; a verified package is still refused when any volume is mounted (the reason names the count), when it needs a newer macOS, when it is not newer than the installed build, and when it crosses a major version; `UpdateJournal` has four ordered states, each `advance` is idempotent, a failed step stays put instead of skipping, resuming from any state reaches `done`, and two resumes of the same state produce the same result. `make updatecheck` runs it with a freshly minted key pair. | `T-113` `t_113_update_is_signed_and_never_interrupts_a_mount` | `update` |
| F-114 | Run against a synthetic root holding our five paths (app bundle, `Application Support/Ferrite` with a pending `0001.wal`, caches, preferences, helper launch agent) plus a user document and an unrelated preference: `--dry-run --json` reports `would_remove` and deletes nothing; a real run exits 0, removes all five (including the path containing a space), leaves the two foreign files, and leaves no journal behind; a second run exits 0 with `removed:0`; an unknown flag exits 2. The script contains no `find`, no glob and no device access. | `T-114` `t_114_uninstall_leaves_nothing_of_ours` `t_114b_uninstall_refuses_to_guess` | `dist` |
| F-115 | `make appcheck` renders no window; it checks the strings the window renders. `VolumeModel.capacityLabel` returns "capacity unavailable" when `capacityBytes` is 0 and never a byte count; `statusReason` for a healthy read-write mount differs from `modeLabel` (the badge), and a read-only mount's reason states *why*; no label contains `` ` ``, `**` or `_`; `versionLine(short:build:)` is "Ferrite 0.1.0 (1)" from the bundle and "Ferrite 0.0.0 (0)" when the bundle carries nothing. All three defects were observed in the running app first. | `T-115` `t_115_the_window_says_only_what_is_true` | `app` |

---

### 4.7 Product surface — the menu bar's state

| F | Acceptance criteria | Test | Suite |
|---|---|---|---|
| F-110 | `mount` output filtered to `ferrite` yields one row per volume, ordered by mount point, with the device, the full last path component (spaces included), the read-only flag taken from the mount options and capacity/free bytes from the filesystem; a row's next-mount mode defaults to read-write, persists per device and survives a relaunch; `modeIsApplied` is false while the live mount disagrees with the preference; eject removes the row and calls the right device, a failing eject keeps the row and an error message naming both the volume and the reason; a source that cannot read the table produces an error message instead of an empty machine; byte and capacity labels are stable. `make appcheck` runs this headlessly; the SwiftUI shell over it is built by `make app`. | `T-110` `t_110_volume_model_reflects_and_persists` | `app` |

## 5. Test system

### 5.1 Suites

| Suite | Runs where | Command | What it can prove |
|---|---|---|---|
| `core_data` | any OS, no Apple APIs | `cargo test -p ferrite-core --test core_data` | format logic against images + `MockDevice` |
| `core_txn` | any OS | `cargo test -p ferrite-core --test core_txn` | crash injection, WAL replay, dirty flag |
| `core_verify` | any OS | `cargo test -p ferrite-core --test core_verify` | verify/repair/format/image/CLI contracts |
| `fs_names` | any OS | `cargo test -p ferrite-core --test fs_names` | lookup, creation, limits, Unicode, links |
| `fs_attrs` | any OS | `cargo test -p ferrite-core --test fs_attrs` | ownership, times, xattrs, Finder metadata |
| `nfs` | any OS | `cargo test -p ferrite-nfs` | NFSv3 wire format, handle table, refusal of `AUTH_NULL` |
| `e2e_mount` | macOS, no admin | `cargo test -p ferrite-nfs --test e2e_mount -- --ignored --test-threads=1` | real mounts through the kernel client: RO fixture, RW cycle, saved mode, events, unmount, app state |
| `gate` | release machine | `make gate-release` | invariants, packaging, licensing, helper |

Non-`e2e`/`gate` suites must pass on Linux CI in under 10 minutes.

### 5.2 Fixtures

Images are **generated, never committed** (`.gitignore`). `cargo xtask fixture` builds them with
`mkntfs` (dev-only dependency) plus a small writer that injects the hard cases: fragmented `$MFT`,
non-empty `$LogFile`, dirty flag, hibernation file, LZNT1-compressed files, junctions, 100k-entry
directory, combinational Unicode names, 512 B-sector and 64 KiB-cluster volumes.
`tests/fixtures/manifest.toml` pins each image's logical content + sha256 of a deterministic build;
a mismatch fails the suite before any test runs.

### 5.3 Mechanism tests

One acceptance test per feature (INV-7) does not mean one test per mechanism. A mechanism that
several features stand on may carry its own regression test, named with the prefix of the feature
that owns it: `t_302_index_split_and_shrink` (directory index spills to `$INDEX_ALLOCATION` and folds
back, freeing every cluster it took), `t_204_refusals_do_not_write` (a refused unlink or create
leaves the device bytes untouched), and the in-module round-trips under `write::tests`,
`write::tests2`. These are gates on the *implementation*, not second acceptance criteria: they may
not replace a `T-xxx` test, and they must stay green for the owning feature to count as done.

### 5.4 External validation

Any test that mutates an image ends with an independent read: `ntfsinfo`/`ntfsls` for structure, and
for the release gate a **Windows VM** mount for the real acceptance question ("does Windows accept
this volume cleanly?"). `T-102`, `T-104`, `T-502` are not allowed to pass on our own reader alone.

### 5.5 Crash injection

`FERRITE_CRASH_AT=n` aborts at the n-th write barrier, `FERRITE_TORN_WRITE=1` writes half a cluster,
`FERRITE_LOSE_UNFLUSHED=1` drops everything not fsynced. `T-404` sweeps all three across a workload
of 12 mutation shapes. Every new mutation shape must add itself to that sweep.

---

## 6. Performance budgets (targets, measured by `cargo xtask bench`)

| Metric | Target | Reference |
|---|---|---|
| Sequential read, 1 MiB blocks, USB 3 SSD | ≥ 85% of the same disk measured on APFS | native-comparable |
| Sequential write, 1 MiB blocks | ≥ 65% of APFS | kext drivers claim ~native; a user-space module pays a copy cost |
| Small-file create (1 KiB, 1,000 files) | ≤ 12 µs/op p95 | Finder-folder-copy feel |
| Metadata op (`stat` on warm cache) | ≤ 150 µs p95 | Finder scrolling |
| Mount → first successful `ls` | ≤ 1.5 s for a 2 TB volume | perceived instant |
| Directory listing 100k entries | ≤ 3 s, peak RSS +32 MiB | `T-210` |
| CPU during 100 MB/s copy | ≤ 35% of one core | laptop battery sanity |

Budgets are gates for Part 3 only; Parts 1–2 record numbers without failing.

### 6.1 Recorded baseline

`cargo run --release -p xtask -- bench --files 500 --kb 32` on the M-series build box,
2026-12-20, in-memory volume (so the device is not the variable):

| Path | Result |
|---|---|
| read | 28 771 files/s, 899 MiB/s |
| enumerate | 2.5 M entries/s |
| create, one name per call | 68 files/s, ~15 ms/op |
| create, batched into one transaction (F-211) | 27 048 files/s, ~37 us/op |
| unlink | 69 files/s, ~15 ms/op |

The per-call create/unlink figure is one durable transaction each: WAL `fsync`, device `fsync`,
`.ok` marker, directory `fsync` (F-306). On macOS `sync_all` is `F_FULLFSYNC`, so each of those
three barriers flushes the drive cache — about 4 ms apiece here, which *is* the 15 ms. It is a flat
cost, not a scaling one: 100 files and 500 files both sit at ~15 ms/op.

The same 1 000 files handed over as one batch cost 37 µs/op — 360× cheaper — because the batch
pays those barriers once (F-211). That is the shape the 12 µs/op budget above assumes, and it is
what an FSKit folder copy will do: one call, one transaction.

---

## 7. Build plan — three parts

Each part ends at a **gate**: a demoable result plus a green, non-skipped test set. No part may
borrow the next part's scope to look finished.

### Part 1 — Read-only engine, mounted for real

**Goal:** a user can plug in an NTFS drive and read it through our FSKit module, with no kext.

Scope: `ferrite-core` boot/`$MFT`/attributes/runlists/`$UpCase` read paths; `fs::lookup`,
`fs::readdir_batch`, `fs::read`, `fs::stat`; `ferrite-bridge`; `FSModule` with `loadResource` /
`activate` / enumerate / read; helper doing an explicit mount; LZNT1 read; sparse reads; name policy
(§3.5); CLI `status`, `mount`, `umount`, `info`; fixture generator; external reader check.

Exit gate:
1. `T-101`, `T-105`, `T-106`, `T-201`–`T-203`, `T-206`, `T-210`, `T-301`, `T-303`, `T-506` green.
2. **A physical USB NTFS volume mounts read-only via the codesigned module + helper on this macOS
   build** — the ADR-0003 spike result is recorded, whichever way it goes.
3. `T-601` green: install leaves no kext, no macFUSE, no SIP change, no reboot.
4. Read throughput ≥ 70% of APFS baseline (budget not yet a gate; measure and record).

Primary risk: mount privilege path (§2 fact 3). Mitigation: spike in week 1; fallback read-only
via explicit helper mount; never a kext.

### Part 2 — Write path with a spine

**Goal:** Windows sees a clean volume after a full day of Mac editing, including after a forced crash.

Scope: `txn` (WAL, replay, checkpoint, dirty flag), `$Bitmap` allocator with property tests,
create/unlink/rename/rmdir, write path (allocate/extend/overwrite/truncate), `fsync` barriers,
xattr↔ADS and Finder metadata, ownership/times/birthtime, compressed-write policy, verify +
scoped repair, fail-stop degradation, `ferrite verify`, `format`, `image create`.

Exit gate:
1. `T-102`, `T-104`, `T-107`, `T-108`, `T-204`, `T-205`, `T-207`–`T-209`, `T-302`,
   `T-304`–`T-309`, `T-401`–`T-408`, `T-501`, `T-502` green.
2. `T-404` runs 12 mutation shapes × all crash points with zero third states.
3. Windows VM mounts every post-test volume without a chkdsk prompt; `T-102`/`T-104` pass with the
   external reader.
4. No known path where a dirty or journaled volume gets written without an explicit override.

Primary risk: silent corruption from ordering bugs. Mitigation: INV-2/INV-3, single write path,
crash sweep as a merge gate, checkpoint/rollback as the safety net.

### Part 3 — Product: install, trust, keep up

**Goal:** a stranger can install, mount, work, update, and get support — and Apple can ship it.

Scope: menu-bar app and volume panel, automount service, licensing/trial, signed auto-update,
diagnostics bundle, notarization + App Store configuration, performance work to §6 budgets,
accessibility/localization of the UI, migration guide from Paragon/Tuxera/macFUSE, uninstall path.

Exit gate:
1. `T-103`, `T-503`, `T-504`, `T-505`, `T-602`–`T-605` green.
2. Clean-machine install → mount → edit → eject → Windows mount, with no manual steps and no
   security downgrade.
3. All §6 budgets met or explicitly renegotiated in this file with numbers.
4. `T-601` runs from a clean VM and passes; the release checklist in `AGENTS.md` §5 is fully signed.

Primary risk: App Store review of a filesystem module, and update/licensing friction. Mitigation:
submit the FSModule configuration early in Part 3 (not at the end), keep licensing out of the I/O
path by design (`T-603`).

---

## 8. Risk register

| R | Risk | Impact | Mitigation | Owner |
|---|---|---|---|---|
| R-1 | FSKit probe masking + `fskitd` privilege on physical disks (fact 3) | can only mount images | explicit helper mount; DiskArbitration claim fallback; read-only ship if both fail; spike first | engine |
| R-2 | Apple changes FSKit between 26 and 27+ | build breaks | single FSKit adapter layer, nightly CI against latest beta | app |
| R-3 | Ordering bug corrupts a user volume | catastrophic trust loss | WAL + INV-2 + crash sweep + checkpoint/rollback + fail-stop | engine |
| R-4 | Name/normalization mismatch breaks Finder expectations | confusing UX, dupes | opaque UTF-16 policy (§3.5), dedicated suite `fs_names`, documented | engine |
| R-5 | User-space copy cost misses write budget | "slower than Tuxera" reviews | zero-copy bridges where safe, cluster coalescing, `T-308` profiling | engine |
| R-6 | App Store rejection of privileged mount | no MAS channel | Developer ID channel is primary; MAS configuration independently validated (`T-602`) | app |

---

## 9. Open questions

1. Do we implement `$LogFile` replay in v1.1, or keep deferring it forever? Deferring means a
   hibernated Windows volume can only ever be read. (Decision needed before Part 3 scope freeze.)
2. Is `$UsnJrnl` worth updating on write? Windows tolerates it being stale; skipping avoids a whole
   class of bugs. Current default: skip, document.
3. Do we expose per-volume `noatime`/`nobrowse`/`allow_other` in the UI, or keep them CLI-only?
4. Windows "Fast Startup" volumes: read-only by default is safe but annoying. Is "offer a one-click
   Windows-side fix instructions" enough, or do we need a guided flow?
