# Measured, not felt

`cargo run --release -p xtask -- bench` (defaults: 1000 files × 64 KiB on a 250 MiB image),
MacBook Pro (Apple silicon), APFS, macOS 26, Rust 1.100.0, `--release` build. These are published so
"usable" is a number someone can argue with. Every number below came from a command printed beside it;
re-run the command and the table is either right or this document is wrong.

## The engine, one process, three commit strategies (F-608, F-616)

```
cargo run -q --release -p xtask -- bench --files 2000 --kb 64 --json                  # barrier (product)
cargo run -q --release -p xtask -- bench --files 2000 --kb 64 --commit full --json   # sync_all
cargo run -q --release -p xtask -- bench --files 2000 --kb 64 --commit none --json   # no barrier
```

| Phase | Work | Time | Rate |
|---|---|---|---|
| `mkfs` | 500 MiB image | 0.004 s | — |
| create | 2000 files, one durable commit each, barrier | 4.28 s | **467 files/s**, 29.2 MiB/s |
| create | 2000 files, `sync_all` | 21.3 s | 94 files/s, 5.9 MiB/s |
| create | 2000 files, no barrier | 1.63 s | 1227 files/s, 76.7 MiB/s |
| read | 2000 files | 0.336 s | 5 948 files/s, 372 MiB/s |
| enumerate | 2001 directory entries | < 0.001 s | 2.65 M entries/s |
| unlink | 2000 files, barrier | 4.85 s | 412 files/s |
| bulk | 2000 files in one transaction | 0.36 s | 5 591 files/s, 350 MiB/s |

Three things this table says, in order of importance:

1. **Batching is the whole story.** One transaction per file is 467 files/s; the same 2000 files in one
   transaction is 5591 files/s. The engine is not the limit — the commit per name is.
2. **The barrier is cheap; `sync_all` is not.** 467 against 94 files/s is the entire reason F-608 exists,
   and it is why "no barrier at all" (1227) is only 2.6× the barrier rather than an order of magnitude.
   The remaining 2.6× is the transaction machinery itself, which is what F-616 attacks at the mount.
3. **Reads are not the problem.** 372 MiB/s out of a `MemDevice` is CPU-bound parsing, and it is 45× what
   the mount delivers today.

## The fix behind the top row (F-608)

`std::fs::File::sync_all` asks macOS for `F_FULLFSYNC`, which flushes the drive's own cache too. On this
machine's APFS volume that measured **3.42 ms** per call, against **0.36 ms** for `F_BARRIERFSYNC` (and
0.04 ms for a plain `fsync`). A commit issued five of them: the journal file, three directory barriers,
and the volume itself. `F_BARRIERFSYNC` is a barrier APFS honours, and the engine now asks for it first
and falls back to `sync_all` when a filesystem refuses it (ENOTTY/EINVAL; HFS+ on some drivers does).
Durability is not weakened on the path that matters: the barrier is issued and its result checked, and
only "this filesystem has no such barrier" downgrades to the slower, stronger call.

Two more things fell out of the same measurement:

- **A raw device was never writable.** A block device answers `F_FULLFSYNC` with `ENOTTY`, and the engine
  read that as a failed write: every write to `/dev/diskN` returned EIO while the bytes had already
  landed. F-607 covers the whole device path now.
- **One barrier was pure overhead.** The directory barrier after unlinking a committed journal file
  bought 1 files/s (487 → 488) and was dropped; recovery already ignores a leftover journal that has its
  `ok` marker beside it.

## Through the mount — loopback NFSv3, the way a user actually gets it

```
ferrite image create p.img --size 1G --label PERF
ferrite mount p.img --at /tmp/mb2/mnt --mode rw
dd if=/dev/urandom of=mnt/big.bin bs=1048576 count=200
```

| Operation | before F-616 | after F-616 |
|---|---|---|
| write 200 MiB, 1 MiB blocks | 2.15 MB/s (42.1 s) | **8.03 MB/s (26.1 s)** |
| write 32 MiB, 1 MiB blocks | 2.15 MB/s | 8.29 MB/s |
| write 8 MiB at 4 KiB / 64 KiB / 1 MiB / 8 MiB blocks | 2.15 / 2.17 / 2.17 / 2.15 MB/s | same shape, ~8.2 MB/s |
| create 500 × 8 KiB files | 22.3 s (45 ms each) | 22.8 s — **unchanged** |
| read 200 MiB back | page cache, 11.8 GB/s — not a number about the disk | same |
| unmount, then `verify --deep` | `clean (deep)` | `clean (deep)` |

The block-size row is the diagnosis, not decoration: throughput was identical at 4 KiB and at 8 MiB, so
the cost was per byte rather than per RPC — which is only possible if the server charged the same price
for every 4 KiB the client sent. It did: `WRITE` read the client's `stable_how` and then ignored it, so
an `UNSTABLE` write was answered with a journalled, flushed transaction. F-616 makes the answer match the
request (loose commit, honest `UNSTABLE` reply, `COMMIT` as the barrier), and 3.7× arrived without
touching the engine's own speed.

What is still slow, and where the next 10× lives:

- **8 MB/s is per-RPC engine cost, not the wire.** 32 MiB in 4.05 s is 8192 RPCs at ~0.5 ms each, and
  0.5 ms is what `overwrite_at` costs when it rewrites the record, the parent index and the bitmap for
  4 KiB. Batching several RPCs into one transaction — or a larger `wsize` — moves this line by an order
  of magnitude.
- **45 ms per created file, untouched by F-616 — and it gets worse as the directory fills.** See below;
  the cause is not the commit.
- **Reads through the mount are page cache.** `dd` of a file just written reads at 11.8 GB/s because
  macOS kept it in memory. There is no honest cold-read number in this document, because dropping the
  cache needs root (`purge`); the engine-level read row is the honest one.

## The create path, measured (F-617)

A folder copy is mostly `create`. `FERRITE_NFS_TRACE=1` now stamps every RPC with the microseconds the
server itself spent (`us=`), so the cost can be attributed instead of guessed. One `: > file` through the
mount is seven RPCs:

| # | RPC | proc | what it is |
|---|---|---|---|
| 1 | `LOOKUP` ×n | 3 | the client resolving the parent and checking the name (answers `NOENT`) |
| 2 | `CREATE` | 8 | "unchecked" create, which the client sends twice |
| 3 | `WRITE` | 7 | 4132 bytes on the wire for an empty file (header + verifier) |
| 4 | `COMMIT` | 21 | the barrier |
| 5 | `GETATTR` | 1 | attributes for the reply |
| 6 | `SETATTR` | 2 | size/mtime |

Server-side microseconds, same image, same mount:

| RPC | directory with 3 entries | directory with ~700 entries |
|---|---|---|
| `CREATE` | 4.1–4.5 ms | 6.4–10.6 ms |
| `WRITE` | 2.1–2.6 ms | 8.5 ms |
| `GETATTR` (a pure read) | 0.03 ms | 1.8–2.0 ms |
| `SETATTR` | 0.1 ms | 4.9 ms |
| `COMMIT` | 0.9–2.3 ms | 2.8 ms |

Controlled scaling run on a fresh 512 MiB volume, one directory, `time` around 100 creates:

| entries already in the directory | wall clock per create |
|---|---|
| 0 → 100 | **17.5 ms** |
| 100 → 400 | 23.5 ms |
| 400 → 500 | 36.3 ms |

So the price of creating a file rises with the size of the directory it lands in. The engine alone does
not do this (`xtask bench` stays at 467 files/s with 2000 entries, and `ferrite stat` on the 700-entry
image is 10 ms including process start), which places the cost in the resolution work each RPC does —
`dir_lookup` walking the directory index — repeated several times per RPC and six times per create.

**Tried and rejected:** committing every metadata mutation loosely (no journal barrier, no flush).
It made `CREATE` 3.5× cheaper (4.3 → 1.2 ms) and moved wall clock by **nothing** (19.5 ms before,
19.5 ms after), while downgrading a crash from "the log replays your last operations" to "the volume says
it is dirty and `repair --all` must be run". A change that costs durability and buys no speed was reverted
rather than kept for its optics.

**What that leaves as the next fix.** Not batching, and not the journal: the lookup itself. Descend the
`$I30` tree instead of walking the leaf chain, and resolve each path once per RPC instead of once per
question. That is where the 17 → 36 ms slope lives.

## F-618: three lookups became one

`fattr` asked for `st_nlink` by path, and `nlink(path)` resolved that path again — on top of the lookup
the caller had already done and the one `post_attr` does. Every attribute reply therefore resolved the
same path up to three times, and each resolution is the part that grows with the size of the directory.

`Volume::nlink_of(record)` counts links for a record the caller already has; the NFS encoder now uses it.

| Through the mount | before F-618 | after F-618 |
|---|---|---|
| `GETATTR` on a 666-entry directory | 1800 µs | **93 µs** |
| one `: > file`, empty directory | 17.5 ms | **14.0 ms** |
| one `: > file`, directory filling up | 23.5–36.3 ms | **19.6 ms** |

The 19× on `GETATTR` is the slope disappearing rather than a constant being shaved: the reply no longer
depends on how many names are in the folder.

**And why every file costs two creates.** The trace says `name="two" how=0`, then `name="._two" how=0`:
macOS writes the AppleDouble sidecar for every file because NFSv3 has no extended attributes. So a folder
copy creates twice as many files as it copies, and each sidecar pays a full durable commit. That is the
largest remaining single multiplier in this document, and it is also why `._name` junk shows up on the
Windows side. Removing it is a design change (intercept `._name` and fold it into an NTFS named stream),
not a tuning change.


Also in F-617: the server's idle accept poll drops from 20 ms to 1 ms, so a mount that is not busy answers
a connection immediately instead of up to 20 ms later.

**What a CPU profile adds.** `sample` of the server during 300 creates shows the main thread asleep in the
accept loop and the connection thread blocked in `recvfrom` waiting for the client for roughly two thirds
of the samples, with almost no stack frames in the engine at all. So the microseconds the trace reports
for `CREATE` are *waiting*, not computing: the time goes to the image's I/O and to the client's own round
trips, which is the same conclusion the loose-commit experiment reached from the other direction.

**A dead server hangs the mount.** If the serve process is killed while a mount is live, I/O through the
mount blocks instead of failing — `: > file` never returns — because macOS mounts NFS hard. Recovering
needs `umount -f`. That is a product decision, not a bug to paper over with `soft`: a soft mount turns a
transient stall on a real Windows disk into an `EIO` in the middle of a write. It is listed here because
anyone testing a kill-the-server scenario will hit it within a minute.


## Limits of these numbers

- 64 KiB (engine) and 8 KiB–1 MiB (mount) files, one directory, no fsync contention from other processes,
  image on the internal SSD.
- `MemDevice`-backed volume for the engine table: that measures the engine and the journal, not the disk.
  A real Windows disk adds the drive's own latency, which no barrier setting removes.
- Not measured at all: 100k-entry directories, huge sequential copies, concurrent mounts, Intel machines
  (this build is arm64 only, F-614). Run `xtask bench --files N --kb N [--commit barrier|full|none]
  [--json]` before quoting anything else.
- No comparison against Paragon or Microsoft's driver: not measured here, so not stated.

## Where a create's milliseconds live (F-620)

`xtask bench --image PATH` puts the volume on a real file instead of in memory, and
`FERRITE_NFS_TRACE4=1` splits one create into its parts:

```
create split: name="z18"  exists=60.8µs engine=4.10ms reread=135.8µs reply=17.6µs
create split: name="._z18" exists=50.4µs engine=4.40ms reread=66.1µs  reply=17.1µs
```

| Device, 400 × 4 KiB creates, release | result |
|---|---|
| `MemDevice` | 747 files/s — 1.34 ms each |
| `FileDevice` (what a mount pays) | 411 files/s — **2.43 ms each** |

The protocol around a create is ~150 µs; the engine's `create_file` is 3.2–4.4 ms. That is where the next
work goes: one durable journal commit per create, and there are two creates per file.

## F-621: one file per file

macOS writes an AppleDouble sidecar (`._name`) beside every file it creates, because NFSv3 has nowhere
else to put extended attributes. Stored as files, that made a folder copy create **two** NTFS files per
file — and it is why `._` junk appears when the same disk is opened on Windows.

The server now answers a sidecar's CREATE, WRITE, READ, GETATTR, SETATTR, LOOKUP and REMOVE from a session
table. It is never written to the volume, never appears in a listing, and always reports zero bytes.

| 100 files into one directory, debug build | before | after |
|---|---|---|
| wall clock | 1.40 s (14.0 ms each) | **0.66 s (6.45 ms each)** |
| NTFS files created | 200 | 100 |
| `ls -a` of the mount | shows nothing extra | shows nothing extra |
| `._` names on the volume | one per file | **none** |
| `verify --deep` after unmount | `clean (deep)` | `clean (deep)` |

The trade, stated plainly: Finder tags and other xattrs sent through the mount are **accepted and not
stored**. Keeping them is the next step — write the sidecar's bytes to an NTFS named stream
(`name:AFP_AfpInfo`) at COMMIT, where the engine already has a tested `set_stream`.

## F-622: tags come back, without a second file

F-621 made a folder copy one file per file by answering `._name` from memory — and dropping what the
client put in it. The bytes now go where Apple's own NTFS driver puts them: a named `$DATA` stream
`AFP_AfpInfo` on the file they describe.

| measured | value |
|---|---|
| store one 4 KiB stream (file-backed image, barrier commit) | **2673 us** |
| read it back | **62 us** |
| 100 plain files through the mount (`cp -R`) | 1.32 s — 13.2 ms each |
| the same 100 files, each carrying metadata | 1.74 s — 17.4 ms each |

So a file with Finder tags costs about 2.7 ms more than one without, which is the price of one durable
commit — the same price every metadata update pays. It is not a second file, and `ls -a` of the mount
still shows nothing extra: `READDIRPLUS` never lists a sidecar because it was never in the index.

The round trip matters more than the number: write a tag on another Mac, copy the folder in, unmount,
mount again — the tag is still there, because it lives in the file rather than beside it.

## F-623: 4.55 ms → 1.78 ms per create

`FERRITE_TXN_STATS=1` prints where a commit's time goes. On a file-backed volume it said this:

| per durable commit, before | | after F-623 | |
|---|---|---|---|
| prepare (create `.wal`, write, `fsync` file + dir) | 867 us | rewrite a slot, `fsync` it | **326 us** |
| apply | 33 us | | 27 us |
| device barrier | 509 us | | 279 us |
| mark committed (create `.ok`, `fsync` file + dir) | 680 us | append 8 bytes to the marker, `fsync` | **205 us** |
| clear (unlink two files) | 152 us | nothing to do | **0 us** |
| **total** | **2.24 ms** | | **0.84 ms** |

The old log created and deleted three files per transaction. The new one lays out sixteen slot files
and one append-only marker when it opens, and reuses them forever. Recovery still works: the marker says
which sequence numbers are committed, so any slot holding a newer one is rolled back — newest first —
and then the marker is advanced so a second open does not repeat it.

| through a mount, 200 empty files, release build | before | after |
|---|---|---|
| wall clock | 0.909 s | **0.356 s** |
| per file | 4.55 ms | **1.78 ms** |

Debug builds do not show the saving, because there the engine's own CPU work (record parse, bitmap,
index insert) is 3.5 ms and the syscalls are noise: 6.45 ms → 6.32 ms. That is a reminder of why the
product ships release. `xtask bench --files 300`: 399 → **876** creates/s on a file-backed image.

Cumulatively, a folder copy through the mount has gone from **17.5 ms per file to 1.78 ms**, and the
remaining cost is now mostly the client's own round trips (seven RPCs per create) rather than our disk.

## F-624 — a folder copy pays for its promises once, not once per file

NFSv3 has a `COMMIT` for a reason: a client picks the moment a write becomes a promise. We were
ignoring that and paying a device barrier plus a journal-marker `fsync` on **every** metadata mutation
— 0.48 ms of the 0.84 ms a post-F-623 commit cost.

`Wal` now tracks two watermarks: `marked` (the newest sequence it may still roll back to) and `applied`
(the newest whose after-images are on the device). `Txn::commit_deferred` prepares — journal record
written and `fsync`ed, so a crash is still rolled back rather than repaired — applies the after-images,
notes the sequence as applied and returns. `Volume::sync` is the promise: one `dev.sync`, then a marker
append. A `sync` with nothing applied costs nothing at all.

A mount turns this on; the CLI, the bridge and every test keep a promise per mutation. Through a mount:

| 200 empty files, release build | before F-624 | after |
|---|---|---|
| wall clock | 0.356 s | **0.294 s** |
| per create | 1.78 ms | **1.47 ms** |
| per unlink | 5.2 ms (shell loop, process-bound) / 1.61 ms (one process) | **0.89 ms** |

`cp -R` of 600 files × 20 KiB (12 MiB): **4.2 s**, ~7 ms per file, `diff -r` identical, tags intact,
`verify --deep` → `clean (deep)`. The remaining per-file cost is two promises the client itself asks for
(the file's `COMMIT` and its sidecar's), plus a journal `fsync` per create.

## Through a mount, measured on the Mac that builds it (2026-12-24)

1 GiB volume on APFS under `~/Library/Caches`, release build, the tree copied straight from
`~/Library/Caches` as well — the earlier attempt in `/tmp` is discarded, because `/tmp` was being
reaped between commands and produced numbers about a filesystem that had nothing in it.

Two freshly made 1 GiB volumes, the same tree copied into each, one after the other:

| what | default mount | `rsize`/`wsize` = 128 KiB |
|---|---|---|
| 1 000 files × 4 KiB, `ditto` | 64.0 s (16 files/s) | **6.19 s (161 files/s)** |
| 128 MiB, `cp` | 6.43 s (20 MB/s) | **1.77 s (72 MB/s)** |
| `shasum` of each copy | identical to the source | identical to the source |
| the same tree into APFS, for scale | 0.14 s (7 100 files/s) | — |

Compare like with like: the first copy into an empty volume is the expensive one, and re-copying into
a volume whose allocator has already laid the space out is several times cheaper. An earlier run of
this same test, on already-used volumes, read 8.8 s and 1.6 s — same code, different starting state.

Writes are the slow side, and the reason is structural rather than mysterious: macOS asks for a
durable write (`stable != 0`) on the ordinary `cp` path, and each of those is answered with a
journalled transaction and a barrier — a per-RPC promise. Reads cost almost nothing because they need
no promise at all.

### Asking for the transfer size the server already advertises

The mount never set `rsize`/`wsize`, so macOS settled on its default transfer size while the server
advertised 128 KiB in `FSINFO`. Setting it — `rsize=131072,wsize=131072`, the same number, one place —
is what turned 64 s into 6.2 s for the same 1 000 files (table above). Both mounts returned identical
bytes: `shasum` of each copy matched its source, and the file count matched. The 128 KiB write this
depends on is pinned at the protocol layer by
`t_638_a_full_size_write_is_stored_whole` — two full-size `UNSTABLE` writes back to back, then
`COMMIT`, then read back — because a client allowed to send more than the server stores would be the
one bug this product cannot survive.

**A false alarm worth writing down**, because it nearly stopped this change from shipping: the first
attempt measured 268 MB/s and produced *nothing* on the volume — `cp` returned success in 0.00 s
without creating a file, and a 1 000-file `ditto` landed 86. The cause was the test harness, not the
filesystem: the experiment ran in `/tmp`, and files under `/tmp` were disappearing between commands
(the source image, the 128 MiB test file, and finally the extracted files themselves). Re-run under
`~/Library/Caches` with the source files intact, every byte arrived. The lesson kept in the receipt:
measure in a directory that is not being reaped underneath you, and check the *source* is still there
before believing a write was dropped.
