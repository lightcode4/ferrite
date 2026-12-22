# features.md — Ferrite feature catalogue

Product truth for **Ferrite**, our own NTFS engine for macOS.
Every row here has exactly one acceptance test in `SPEC.md` §4. IDs are stable: never renumber,
never delete a shipped ID (mark it `REMOVED` with a pointer instead).

**Priority:** P0 = v1 blocker · P1 = v1 if green, else v1.1 · P2 = post-v1, spec'd now so the
architecture does not preclude it.

**"Parity" column** means: at least as good as the best incumbent on that row
(Paragon Microsoft NTFS for Mac / Tuxera NTFS / iBoysoft / Mounty+NTFS-3G). See
`research/rea-ntfs-for-mac.md` for the evidence behind each comparison.

---

## 1. Mount and volume lifecycle (F-1xx)

| ID | Feature | What the user gets | Pri | Parity / difference |
|---|---|---|---|---|
| F-101 | Read-only FSKit mount | Plug in an NTFS drive, it appears in Finder and opens — no driver, no reboot. | P0 | Parity on behavior; different mechanism (user-space `FSUnaryFileSystem`, no kext) |
| F-102 | Read-write mount | Any NTFS volume from NTFS 3.1 through Windows 11 mounts read-write; create/edit/rename/delete all work. | P0 | Parity (all versions, all operations) |
| F-103 | Automount at attach and login | Volumes come up read-write by default after an opt-in toggle; can be turned off per volume and globally. | P0 | Parity (incumbents automount; we make it opt-in with a visible state) |
| F-104 | Safe unmount / eject | Eject flushes, clears the dirty flag, and releases the volume so Windows never sees a dirty disk. | P0 | Better: we clear `VOLUME_DIRTY` only after a successful WAL close, and refuse eject if that fails |
| F-105 | Live volume discovery + status | Drives appear/disappear in the app immediately with mount point, mode, capacity, and health. | P0 | Parity on discovery; we surface *why* a volume is read-only instead of a generic error |
| F-106 | Mount NTFS inside a raw disk image | `.img`/raw VM disks mount like physical volumes — the primary dev/test path and a real VM feature. | P0 | Differentiator; incumbents rely on Disk Arbitration only and mostly require physical media |
| F-107 | Dirty / hibernated volume guard | Volume with a non-empty `$LogFile`, a dirty flag or a hibernation file refuses a read-write mount with its own code (`BUSY_LOGFILE`, `VOLUME_DIRTY`, `HIBERNATED`) and is left byte-identical — no replay, no dirty bit, no session marker — while reading and the logged explicit override still work; a dirty bit that is ours is replayed, not refused. | P0 | Better: incumbents generally force-mount or fail opaquely; we never silently write to a volume Windows did not close |
| F-108 | Multi-volume, multi-disk concurrency | Several NTFS volumes mounted at once, independent state, no cross-volume blocking. | P1 | Parity |
| F-109 | FSKit module builds as a real app extension | `make appex` compiles the Swift sources against FSKit, links the Rust engine as a static library, lays out `Ferrite.appex` with an `Info.plist` that declares the FSKit extension point, lints both plists, signs the bundle and verifies the signature; the resulting binary is a Mach-O bundle that links `FSKit.framework` and carries the extension class. Loading it still needs the restricted `com.apple.developer.fskit.fsmodule` entitlement, which only a paid team's provisioning profile can sign. | P0 | Differentiator: the module is a bundle we build and inspect, not a kext and not a FUSE shim |

## 2. Namespace and metadata semantics (F-2xx)

| ID | Feature | What the user gets | Pri | Parity / difference |
|---|---|---|---|---|
| F-201 | Case-insensitive lookup via `$UpCase` | `README.txt` opens as `readme.TXT`; the stored case is preserved and shown exactly as Windows wrote it. | P0 | Parity |
| F-202 | No normalization on names | Files created on macOS with NFC or NFD names survive a Windows round-trip unchanged; we never silently rewrite bytes. | P0 | Better: macFUSE/NTFS-3G normalize; we preserve code units exactly |
| F-203 | NTFS name rules | 255 UTF-16 code-unit limit, `/` and NUL rejected, `:` disambiguated from streams, trailing dots/spaces handled the way Windows does. | P0 | Parity on limit; explicit errors instead of failing at write time |
| F-204 | Create / unlink / rename / rmdir | Finder-grade file operations: atomic same-volume rename, case-only rename, non-empty directory refusal, no orphaned records. | P0 | Parity |
| F-205 | Hard links, symlinks, junctions | Read Windows symlinks/junctions as POSIX symlinks; create hard links; report reparse points that are not links as opaque. | P1 | Better: Mounty/NTFS-3G mangle junctions; incumbents are inconsistent |
| F-215 | Rebuild a directory index from its records | `ferrite repair --index` rewrites every directory index that deep verify names as corrupt, taking each key from the records' own `$FILE_NAME`: a dangling key, a repeated name, and an orphaned record all disappear, the data stays where it was, and a defect outside the index layer (a bitmap leak, a bad record) makes it refuse instead of rebuilding from bad records. | P1 | chkdsk repairs indexes; doing it only from records is the safe half |
| F-216 | Write from the command line | `mkdir`, `put`, `rm` and `mv` change an image without mounting it: each is one transaction, `rm` needs `--recursive` for a directory, a duplicate name is a usage error, and `verify --deep` is clean afterwards. | P1 | A headless way to build test volumes, and the write path's own integration test |
| F-217 | Recursive and long listings | `ls -R` walks a volume in index order, `--depth N` bounds it, `-l` adds size, link count, record number and mtime, and `--json` gives each row its full path and level — one pass per directory, no remount between them. | P1 | Operators ask "what is on this volume" before they ask for a mount |
| F-218 | Extract, inspect, duplicate | `get` writes a file's bytes to the host unchanged, `stat` reports record, type, sizes, flags, link count, the three timestamps and xattr names under the `schema:1` envelope, and `cp` duplicates a file inside the volume — replacing contents when the name exists and refusing directories. | P1 | Without these the CLI could build a volume but not inspect or reuse what is on it |
| F-206 | Ownership and mode mapping | Files appear owned by the mounting user (default `uid:gid` from the mount owner) with sane modes; configurable per mount. | P0 | Parity |
| F-211 | Bulk create in one transaction | Creating many files in a directory — a folder copy — commits as a single transaction: every name appears or none does, and the per-file cost drops from milliseconds (one durable transaction each) to microseconds. | P1 | Better: copy-a-folder is the most common write workload a mount gets |
| F-212 | Recursive delete in one transaction | Deleting a folder releases every record and cluster under it in a single commit: one user action, one transaction, and a hard link that lives inside the deleted folder keeps its data through its other name. | P1 | Better: emptying a folder over a mount is otherwise as slow as copying it in |
| F-214 | Detect a corrupt directory index | Deep verify walks every in-use directory's index (root plus allocation blocks) and names each defect separately: a key pointing at a record that is not in use, the same name twice in one directory, keys out of collation order, a block reached twice, and a key whose record carries no such name. | P1 | chkdsk-class index repair is table stakes; naming the defect is the prerequisite for repairing it |
| F-213 | Move a folder in one transaction | Every entry of one directory moves to another with its record number and data intact, in a single commit: a collision refuses the whole move, and a hard link inside the moved set keeps working through its other name. | P1 | Better: drag-and-drop within a mount should not cost a transaction per file |
| F-207 | Full timestamp fidelity | `birthtime` from NTFS creation time, mtime/atime to 100 ns, `utimensat` writes back, `atime` updates not amplified to every read. | P1 | Better: `birthtime` is usually lost or faked elsewhere |
| F-208 | Finder metadata round-trip | Resource forks, FinderInfo, tags, and custom icons live in `com.apple.*` alternative data streams and come back when the volume returns to a Mac. | P0 | Parity (modern products do this; naive NTFS-3G does not) |
| F-209 | Extended attributes ⇄ ADS | `xattr`/`listxattr`/`removexattr` map to named streams with a documented prefix, so `tar`/`rsync`/`git` behave. | P1 | Better: explicit, documented mapping instead of silent drops |
| F-219 | Separator-key index root | A spilled directory's `$INDEX_ROOT` holds one separator per leaf block — that block's last key — so a lookup picks the block it needs instead of walking the sibling chain: reads stay at one record plus one block as a folder fills up, and a directory past the resident ceiling still falls back to the chain. | P1 | Better: NTFS-3G re-reads the chain per lookup |
| F-220 | `$MFT`'s own record map | The volume's master file table names which record slots are in use, the way `$Bitmap` names clusters: creating reuses the lowest free slot, deleting frees it in the same transaction, `$MFTMirr` keeps its copy true, and `ferrite verify` reports a slot whose bit disagrees with the record. | P1 | Parity: chkdsk reads this map, and a volume without it is suspect |
| F-221 | Repair the record map | `ferrite repair --mft-bitmap` rewrites `$MFT`'s own record map from what the records actually say — setting bits for used slots, clearing bits for free ones — in one transaction with its `$MFTMirr` copy, and refusing outright when a record is unreadable or any other layer is broken. | P1 | Better: the map is derived from evidence, not from faith in the map itself |
| F-222 | Repair the mirror | `ferrite repair --mirror` copies `$MFT` records 0–3 back over their `$MFTMirr` slots, so a stale backup stops blocking the repairs that follow, and refuses when a source record is unreadable rather than overwriting the backup with garbage. | P1 | Better: the mirror is restored from the primary, never guessed at |
| F-223 | A map too big for one record | On a volume whose table needs more than a resident value, `$MFT`'s record map is a cluster stream instead — allocated, zeroed and counted in `$Bitmap` at creation — so allocation, verification and repair keep consulting the map at any table size instead of falling back to scanning records. | P1 | Better: the map scales with the table, not with what fits in one 1 KiB record |
| F-224 | The map grows with the table | When `$MFT` extends, a cluster-stream record map extends with it — its run list and value grow in the same transaction, new map clusters are allocated and zeroed — so the added record slots are named by the map instead of being left to the record scan. | P1 | Better: coverage follows the table for its whole life, not just the size it had at creation |
| F-225 | Repair in dependency order | `ferrite repair --all` restores the mirror, then the record map, then `$Bitmap`, then any index that is still wrong, repeating until a pass changes nothing — and if anything remains it is printed, with a nonzero exit, instead of being called repaired. | P1 | Better: repairs are ordered by what they depend on, and "clean" is only said when the volume verifies clean |
| F-226 | Build an image from a directory | `ferrite image create --from DIR` reads a real directory into the image: files and directories preserved, entries sorted so the image is deterministic, and symlinks or special files reported as skipped instead of being silently materialised. | P1 | Better: the usable path on a machine where the FSKit extension cannot be built |
| F-227 | Export an image to a directory | `ferrite export IMAGE DEST` writes the image's tree out as ordinary files and directories, skipping reparse points by name and reporting what it skipped; importing what it exported reproduces the same tree. | P1 | Better: data leaves without a mount, and never silently changes shape on the way out |
| F-228 | A listing cannot lie about size | `ferrite verify` compares every directory key's size fields with the record it names, because a directory shows a file's size straight out of its key; `repair --index` rebuilds the directory from the records, which restores the true size. | P1 | Parity: chkdsk checks the same thing |
| F-229 | A file can have more names than one record holds | NTFS spills overflow attributes into extension records named by an `$ATTRIBUTE_LIST`; Ferrite writes that shape when a hard-linked file runs out of record space and reads through it everywhere — `st_nlink`, lookups, `cat`, rename, unlink — collapsing it again when the extra names go away. | P1 | Parity: Windows volumes with long attribute lists open and edit correctly |
| F-230 | 4Kn: 4096-byte sectors and records | A volume whose sectors and `$MFT` records are both 4096 bytes — the geometry modern drives actually report — formats, mounts, reads, writes, verifies and remounts, because the image builder and the reader carry geometry as data instead of a fixed 512/1024 pair; a record smaller than a sector is still refused by name. | P1 | Better: NTFS-3G's 1 KiB record ceiling breaks 4Kn volumes |
| F-231 | Zeros cost no clusters | A file that stores zeros is written as sparse runs — the hole occupies no cluster and appears in no bitmap — so an 8 MiB file of zeros leaves the volume's free space untouched and still reads back as 8 MiB of zeros; a later write into a hole gives just those clusters storage of their own. | P1 | Better: NTFS-3G hands zero clusters to every file that asks |
| F-232 | Overwriting with zeros gives space back | Replacing a file's stored bytes with zeros frees the clusters and leaves holes behind in the same transaction, so a 1 MiB file zeroed out returns all 256 of its clusters to `$Bitmap` and still reads as 1 MiB of zeros; writing one cluster back into the middle of a hole stores exactly that one. | P1 | Better: most drivers keep the clusters and silently waste the space |
| F-233 | A second name from the shell | `ferrite ln IMAGE EXISTING NEW` gives a file another name, reports the link count as JSON, and both names read the same bytes; unlinking one leaves the other, and the CLI has an end-to-end test that drives nothing but the binary itself. | P1 | Better: no incumbent CLI ships hard links, and the whole binary is now covered by one test |
| F-234 | `info` says how much room is left | `ferrite info` counts `$Bitmap` and reports free clusters and free bytes, in text and in JSON, so a script can decide whether the volume has room; writing 1 MiB moves it by exactly 256 clusters, deleting gives every one back, and a file of zeros moves it not at all. | P1 | Better: incumbents report capacity, not what the cluster map actually says |
| F-235 | Running out of space is its own answer | A write larger than the free space fails as `no space left on the volume`, exit 6 and `ENOSPC`, having allocated nothing and created no half-made file — the volume still verifies clean and the next write that fits goes in normally. | P0 | Better: "invalid argument: volume is full" is how the incumbents tell you |
| F-236 | Resize a file from the shell | `ferrite truncate IMAGE PATH SIZE` moves a file to exactly that many bytes: shrinking frees the clusters it drops, growing adds a sparse tail that stores nothing, and the reported size, the allocated size and what `cat` returns all agree — including after a remount. | P1 | Better: the size the caller asks for is the size the run list covers |
| F-237 | Copy a whole tree | `ferrite cp IMAGE FROM TO -R` copies a directory and everything under it: nested directories, files, and holes — a tree holding 1 MiB of zeros costs almost nothing to copy — and copies into itself are refused instead of walking forever. | P1 | Better: no incumbent CLI copies trees inside an image at all |
| F-238 | Export keeps holes | `ferrite export` writes a file whose image holds only zeros as a sparse host file: the size is right, the bytes are right, and an 8 MiB file of zeros takes under 1 MiB on APFS instead of eight. | P1 | Better: every other exporter turns a hole into real disk usage |
| F-239 | A C ABI the Swift side can call | `ferrite-ffi` builds a static and dynamic library exposing `frt_open/close/list/stat/read/write` with errno statuses, out-parameters written only on success, and buffers the caller frees — and one test drives it exactly as the FSKit extension will, with raw pointers and no Rust types. | P0 | Better: the extension, the CLI and the engine can no longer disagree about what a volume means |
| F-240 | The ABI can change the tree | `frt_mkdir`, `frt_unlink` (with a recursive flag) and `frt_rename` give the extension the mutations it needs, with `rmdir` on a non-empty directory answering `ENOTEMPTY` (66) instead of deleting anything, and the errno table corrected for macOS (`EOPNOTSUPP` is 102, not Linux's 45). | P0 | Better: every mutation the extension performs answers with the errno macOS actually has |
| F-241 | Resumable enumeration for the extension | `frt_readdir` hands out one batch at a time with a cookie that resumes exactly where the last batch stopped — stateless, so an interrupted listing costs nothing and a replayed cookie reproduces the same batch — and an empty batch ends the directory without moving the cookie. | P0 | Better: FSKit needs batched, resumable readdir; this is the shape it asks for |
| F-242 | `statfs` and resize through the ABI | `frt_statfs` reports cluster size, cluster count, free clusters and free bytes — the numbers macOS asks for — and they move exactly as data lands and leaves; `frt_truncate` resizes a file with a sparse tail, so a `setattr` to a bigger size costs nothing. | P0 | Better: Finder's capacity bar reads the same figure the engine's own bitmap says |
| F-243 | One header for the C ABI | `crates/ferrite-ffi/include/ferrite_ffi.h` declares exactly the fourteen functions the library exports and nothing else — guarded, C++-safe, handle opaque, errno values listed — and a test reads both files so drift fails the build in either direction. The Swift bridge compiles against that header alone (`make bridge-check`). | P0 | Better: an ABI mismatch is found by us, not by a customer |
| F-210 | Large-directory streaming readdir | Batched, resumable enumeration: the cursor holds compact keys, never parsed records, so `ls` stays responsive and cookies are stable (validated at 5,000 entries). Growing a directory rewrites one index block, not the whole index, so inserts stay flat as a folder fills up. | P1 | Better: this is a common complaint against small vendors |

## 3. Data path (F-3xx)

| ID | Feature | What the user gets | Pri | Parity / difference |
|---|---|---|---|---|
| F-301 | Extent-based read with sparse support | Reading uses runlists directly; sparse holes read as zeros; no whole-file buffering. | P0 | Parity |
| F-302 | Write: allocate, extend, overwrite | Appending and in-place overwrite both work, including growing `$MFT`, allocating new runs, and updating `$Bitmap` transactionally. | P0 | Parity |
| F-303 | LZNT1-compressed file read | Windows-compressed files and folders read transparently. | P1 | Parity (Paragon advertises compressed access) |
| F-304 | Compressed write policy | Writing into compressed data is explicit: default refuses with a clear error, opt-in "decompress on write" rewrites the stream uncompressed. | P1 | Better: no silent corruption, no silent decompression |
| F-305 | Size vs valid-data-length | `truncate` up produces a sparse tail, down shrinks valid data length correctly; files whose initialized length is short read as zeros, not garbage. | P0 | Better: this is a classic corruption source in FUSE drivers |
| F-306 | Durability barriers | `fsync` and `F_FULLFSYNC` mean what they say: WAL flushed, metadata ordered, bitmap consistent. | P0 | Parity |
| F-307 | Preallocation | `F_PREALLOCATE` reserves contiguous space without changing size, so large copies do not fragment. | P2 | Parity (rarely offered) |
| F-308 | Concurrent I/O and write coalescing | Parallel reads/writes from many threads are serialized per-file, coalesced per-cluster, and never deadlock. | P0 | Better: single-threaded FUSE stacks stall under `rsync --parallel`/Xcode builds |
| F-309 | Geometry matrix | Correct on 512 B sectors with cluster sizes 512 B–64 KiB, files > 4 GiB, volumes > 2 TiB. 4 Kn volumes are refused by name until 4096-byte records land (no silent misparse). | P0 | Parity on 512 B; 4 Kn pending |

## 4. Integrity and recovery (F-4xx)

| ID | Feature | What the user gets | Pri | Parity / difference |
|---|---|---|---|---|
| F-401 | Internal write-ahead log | Every metadata mutation is a transaction; a torn update is replayed or rolled back, never left half-applied. | P0 | Better: this is our core engineering bet (see `SPEC.md` §3) |
| F-402 | Dirty-flag discipline | The first write of a session sets `VOLUME_DIRTY` in its own transaction — one barrier, and a crash keeps both or neither — and only a clean close clears it, exactly what Windows expects; the session marker in the log directory says the bit was ours. | P0 | Better: drivers that skip this make Windows run chkdsk |
| F-403 | `$LogFile` awareness | A volume whose NTFS journal is non-empty is treated as "Windows did not finish"; we refuse write unless the user explicitly overrides, and we never truncate the journal ourselves. | P0 | Better: competitors mount and hope |
| F-404 | Crash replay | After a crash mid-write, remount either shows the old state or the new state, and the volume stays mountable in Windows. | P0 | Better |
| F-405 | Volume verify | `ferrite verify` structurally checks boot sector, MFT records, runlists, bitmap/`$UpCase` consistency and reports findings without touching data. | P1 | Parity (Paragon/Tuxera offer check-and-repair) with a read-only default |
| F-406 | Conservative repair | Repair is limited to a documented safe subset (bitmap reconciliation from a full MFT walk), with a written report of every change. | P1 | Deliberate difference: no MFT surgery sold as "repair" |
| F-407 | Pre-write checkpoint | First write to a volume snapshots the boot sector, `$MFT` mirror, and `$Bitmap` into a sidecar file, enabling rollback of our own session. | P1 | Differentiator |
| F-408 | Fail-stop read-only degradation | Any structural inconsistency drops the mount to read-only with a specific diagnostic; no partial writes continue. | P0 | Better |

## 5. Management surface (F-5xx)

| ID | Feature | What the user gets | Pri | Parity / difference |
|---|---|---|---|---|
| F-501 | Format as NTFS | `ferrite format IMAGE --size 16MiB --cluster 4096 [--quick] [--force]` lays a fresh volume down in place with the cluster size asked for; without `--quick` the data region is zeroed first, and a target that already holds data is only replaced when `--force` is said out loud. | P1 | Better: no incumbent CLI formats without a partition tool in the middle |
| F-502 | Create NTFS disk image | Build a sparse raw image with a valid NTFS filesystem, sized by the user — useful for VMs and for tests. | P1 | Differentiator (Tuxera sells image creation; we make it a one-liner) |
| F-503 | Menu-bar app | Volume list, per-volume read-only/write toggle, mount point, one-click eject, clear status text. | P0 | Parity on function; the difference is honest state reporting (see F-107) |
| F-110 | The menu bar tells the truth about each volume | A menu-bar item lists every Ferrite mount with its mode, mount point, capacity and a one-line status reason; the per-volume read-only/read-write picker changes the *next* mount and says so when it does not match the current one; eject removes the row on success and keeps it with the reason on failure; an unreadable mount table is reported, never shown as "no volumes". The state model is tested headlessly (`make appcheck`), with no window server, mount or signed module. | P1 | Better: read-only always comes with a why, and a failed eject is a visible error instead of a silent no-op |
| F-504 | CLI | `ferrite status/mount/umount/verify/format/info/bench` with machine-readable `--json`. | P0 | Better: scriptable, which incumbents largely are not |
| F-505 | Diagnostics bundle | One command collects version, macOS build, volume geometry, recent decisions, and permission state into a redacted zip for support. | P1 | Better |
| F-506 | Non-Latin and emoji names | Cyrillic, CJK, Arabic, emoji, and RTL names round-trip and display correctly in Finder and Terminal. | P0 | Parity (Paragon advertises full alphabet support) |

## 6. Distribution and trust (F-6xx)

| ID | Feature | What the user gets | Pri | Parity / difference |
|---|---|---|---|---|
| F-601 | No-kext invariant, verifiable | Install needs no reboot, no Recovery Mode, no reduced security; Apple Pay and SIP stay on. The property is asserted by a test that scans every shipped source and manifest for a kernel extension, FUSE, SIP-disabling or boot-argument code and for a FUSE dependency — not a marketing line — with the clean-VM comparison run by the release gate. | P0 | Better: the main reason to switch away from kext drivers |
| F-602 | Notarized + App Store-ready packaging | Signed Developer ID build that notarizes cleanly, and an App Store configuration of the same FSModule. | P0 | Parity |
| F-603 | Licensing and trial | 14-day full trial, offline-tolerant license check, no nag during file operations. | P1 | Parity |
| F-604 | Authorized privileged helper | A `SMAppService` daemon performs mount/format after explicit user authorization; the app itself never runs as root. | P0 | Parity on capability; better on least privilege |
| F-111 | The privileged helper cannot be talked into anything else | A helper request is a structured record, never a command line: shell metacharacters and whitespace in a device or path are refused rather than escaped, devices must be `/dev/diskN` (or a slice), mount points must be absolute, non-`/` and outside `/System`, `format` must name `ntfs`, and every request needs an unexpired, single-use token for that exact device — otherwise `EPERM` and nothing runs. A refusal never burns the token. Checked headlessly (`make helpercheck`). | P0 | Better: the least-privilege claim is a decision function with tests, not a comment above a `Process` |
| F-112 | A licence never blocks a file | A 14-day trial runs from first launch and cannot be restarted by winding the clock back; a paid key is Ed25519-signed, verifies offline, and is honoured through its expiry day; expiry stops only the *start* of a new write — reads, in-flight writes and eject keep working — and the notice never appears while a copy is in flight or twice in a day. Checked headlessly (`make licensecheck`). | P1 | Better: the promise "no nag during file operations" is a tested decision function, not a policy document |
| F-605 | Signed auto-update | Updates are signature-verified before install and never interrupt a mounted volume. | P1 | Parity |
| F-113 | An update cannot be talked into installing itself | A package installs only if its Ed25519 signature verifies over `version|archive-digest` (digest lowercase hex, one spelling), it is newer, same major, supported by this macOS — and **no volume is mounted**: the updater waits rather than replacing a driver under a copy. The install is a journal of four states, every one safe to be killed in, and resuming is deterministic so a double launch cannot install twice. Checked headlessly (`make updatecheck`). | P0 | Better: "never interrupt a mounted volume" is a veto in the decision function, not a hopeful check in the updater |

---

## Explicit non-goals for v1

Listed so they are not smuggled in as "small additions":

- **BitLocker / EFS decryption.** Out of scope. BitLocker volumes are reported as unsupported.
- **Partition resizing or conversion.** `diskutil` owns partitioning; we only touch the filesystem.
- **NTFS journal (`$LogFile`) replay.** We detect and defer, we do not implement Windows' LFS.
- **Boot Camp write support beyond the normal volume path** (no special-casing of Apple's
  read-only mount, no SIP tricks).
- **Kernel extension, `macFUSE`, or FUSE-layer compatibility shims** (INV-1).
- **Windows-to-Mac migration tooling, backup scheduler, or cloud sync.** Not our product.
