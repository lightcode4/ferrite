# The witness problem

Every "the volume is clean" claim in this project came from `verify_deep`, written by the same hands as
the writer. This file records the first attempt to get an outside opinion, what it found, and what is
still open. Nothing here is a claim that Windows has mounted a Ferrite volume — it has not yet.

Date: 2026-12-23. Machine: MacBook Pro, macOS 26.2. Rust 1.100.0.

## What was tried

| Reader | Independent implementation | Result |
|---|---|---|
| The Sleuth Kit 4.x (`pytsk3`, Linux host) | TSK's own NTFS parser, used by forensics tools | **refused**: `Cannot determine file system type`, even after adding the backup boot sector. A hand-built FAT12 image opens fine in the same process, so the library works — this is about our volume. |
| Apple NTFS (`ntfs.fs`) | macOS's own read-only NTFS driver | **not available on this macOS**: `/System/Library/Filesystems/ntfs.fs` ships no `mount_ntfs` helper, so `diskutil mount` fails with "Volume on disk8s1 failed to mount" regardless of the volume. Unusable as a witness here. |
| Paragon UFSD (`ufsd_NTFS.fs`, "NTFS for Mac") | the commercial driver this product competes with | **reads the volume, refuses to mount it** — and says why. See below. |

## What Paragon's checker said

```
$ chkntfs /dev/disk8s1
Checking Volume /dev/disk8s1...
Type of the filesystem is NTFS.
Serial number 46657272-69746501.
Failed to load NTFS journal.
Volume label is: WITNESS.
```

That is the most useful output this project has ever received from outside itself:

- It **recognised the filesystem**, read the **serial** (`0x4665727269746501`, exactly what
  `ferrite info` reports) and the **volume label** (`WITNESS`) out of our boot sector and `$Volume`.
- It then refused, for one reason: **there is no NTFS journal it can load.**

## Why the journal is missing

`$LogFile` in a Ferrite-formatted volume is a **resident stub** — a few zero bytes, one cluster at
most. Real NTFS keeps a non-resident log file of at least 256 KiB whose first pages are *restart
pages*: magic `RSTR`, update-sequence fixups, a restart area, and client records, plus a `CHKD`
restart page for a volume that was closed cleanly. Windows' own driver treats a volume without one as
damaged and offers to format it.

So `verify_deep` calling our volumes clean is true and beside the point: it checks the invariants
*we* rely on. An outside driver needs the restart-area structure we never wrote.

## Also found on the way

- **No backup boot sector.** Real NTFS keeps a copy of the boot sector in its last sector, and
  `chkdsk` uses it to recover a damaged first sector. Ferrite never wrote one. Now it does
  (`mkfs`, final 512 bytes), which is a genuine format fix regardless of who is reading.
- **A bare volume is not a disk.** Both drivers refuse a "superfloppy" — an NTFS filesystem starting at
  byte 0. Real Windows disks carry a partition table. `scripts/mbr.py` wraps a Ferrite image in an MBR
  with one type-`0x07` partition at 1 MiB, and `scripts/vhd.py` wraps the result in a fixed VHD so a
  Windows machine can attach it. With the partition table, `diskutil list` identifies the partition as
  `Windows_NTFS` — before that it saw nothing.

Both scripts are kept because they are how the witness is reproduced, not because the product needs
them: `ferrite mount` mounts a volume, and a volume does not need a partition table to be mounted by us.

## Reproducing this

```
ferrite image create /tmp/w.img --size 32MiB --label WITNESS --from <some dir>
python3 scripts/mbr.py /tmp/w.img /tmp/w-disk.img
diskutil image attach --noMount /tmp/w-disk.img          # prints /dev/diskN
/Library/Filesystems/ufsd_NTFS.fs/Contents/Resources/chkntfs /dev/diskN s1   # (no space)
hdiutil detach /dev/diskN
```

## What is still open

1. **Write a real `$LogFile`** — non-resident, at least 256 KiB, two `RSTR` restart pages with correct
   update-sequence arrays, a restart area with one client record, and a `CHKD` page. `chkntfs` is the
   oracle: the day "Failed to load NTFS journal" disappears from that output, the journal is right.
2. **Then** re-run Paragon's mount, and when the Windows machine is online, `Mount-DiskImage` the VHD
   and let `chkdsk /f` speak for itself.
3. **TSK still refuses** even with the backup boot sector. Unknown whether that is a second defect or
   TSK being stricter than Windows; the journal is the more likely explanation, so retest after (1).
