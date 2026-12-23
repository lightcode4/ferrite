# Measured, not felt

`cargo run --release -p xtask -- bench` (defaults: 1000 files × 64 KiB on a 250 MiB image),
MacBook Pro, APFS, Rust 1.100.0, `--release` build. These are published so "usable" is a number
someone can argue with.

## After (current)

| Phase | Work | Time | Rate |
|---|---|---|---|
| `mkfs` | 250 MiB image | 0.005 s | — |
| create | 1000 separate files, one durable commit each | 2.05 s | **488 files/s**, 30.5 MiB/s |
| read | 1000 files | 0.077 s | 13 031 files/s, 814 MiB/s |
| enumerate | 1001 directory entries | < 0.001 s | 2.7 M entries/s |
| unlink | 1000 files | 1.95–2.19 s | **457–512 files/s** |
| bulk | 1000 files in one transaction | 0.13 s | 7 654 files/s, 478 MiB/s |

## Before (the same run, at 0.1.5)

| Phase | Time | Rate |
|---|---|---|
| create | 14.4 s | 66–70 files/s |
| unlink | 14.3 s | 67–70 files/s |
| bulk | 0.16 s | 5 692–6 407 files/s |

**7.4×** on per-file create and unlink. Bulk create was never slow, which is the tell: the cost was
per *commit*, not per byte.

## What the fix was

`std::fs::File::sync_all` asks macOS for `F_FULLFSYNC`, which flushes the drive's own cache too. On
this machine's APFS volume that measured **3.42 ms** per call, against **0.36 ms** for
`F_BARRIERFSYNC` (and 0.04 ms for a plain `fsync`). A commit issued five of them: the journal file,
three directory barriers, and the volume itself.

`F_BARRIERFSYNC` is a barrier APFS honours, and it is what the filesystem itself recommends for
ordering file data. The engine now asks for it first and falls back to `sync_all` when a filesystem
refuses the request (ENOTTY/EINVAL) — HFS+ on some drivers does. Durability is not weakened on the
path that matters: the barrier is issued and its result checked, and only "this filesystem has no
such barrier" downgrades to the slower, stronger call.

Two more things fell out of the same measurement:

- **A raw device was never writable.** A block device answers `F_FULLFSYNC` with `ENOTTY`, and the
  engine read that as a failed write: every write to `/dev/diskN` returned EIO while the bytes had
  already landed. F-607 covers the whole device path now.
- **One barrier was pure overhead.** The directory barrier after unlinking a committed journal file
  bought 1 files/s (487 → 488) and was dropped; recovery already ignores a leftover journal that has
  its `ok` marker beside it.

## Limits of these numbers

- 64 KiB files, one directory, no fsync contention from other processes, image on the internal SSD.
- `MemDevice`-backed volume: this measures the engine and the journal, not the disk. A real Windows
  disk adds the drive's own latency, which no barrier setting can remove.
- Not measured at all: 100k-entry directories, huge sequential copies, concurrent mounts. Those were
  judged not worth guessing about; run `xtask bench --files N --kb N` before quoting anything else.
