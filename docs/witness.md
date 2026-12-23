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
3. **TSK refused** even with the backup boot sector — and that turned out to be a second defect, found
   later. See below.

## The Sleuth Kit opens the volume, and found three defects

TSK answered `Cannot determine file system type` for a volume this crate had just formatted, and its
`-v` output said why: `ntfs_open: Error loading file system version ((General file system error
(unknown version: 0.0))`. `ntfs_load_ver` accepts 1.2, 3.0 or 3.1 and nothing else, and it reads the
version out of `$VOLUME_INFORMATION` — where we had written it in the wrong place. Fixing that one
thing made TSK open the volume, list its root, read the bytes of a file we wrote, and walk into a
directory we made. Along the way it forced two more fixes, because each one had been invisible to a
reader that shared our convention:

| Defect | What the outside reader said | What was wrong |
|---|---|---|
| F-631 | `unknown version: 0.0` | `$VOLUME_INFORMATION` is eight reserved bytes, then major at `+8`, minor at `+9`, flags at `+10`. We wrote the version at `+0` and the dirty flag at `+4` — **padding**. So a volume Windows left dirty would have read as clean here, and we would have written to it. |
| F-632 | `Allocated length of index entries is larger than buffer length` | `index_length` is measured from the index header, so it *includes* the header; `allocated_size` equals it for a resident root and `block − 0x18` for an `INDX` block. We reported the entries' length alone. |
| F-633 | `Address 20 is not for a directory` | The MFT record header carries `0x0002` for "directory", a different vocabulary from the `0x1000_0000` in `$FILE_NAME`. `create_dir` wrote only `0x0001` (in use), so a directory we made was a file to everyone else. |

All three are now pinned by `crates/ferrite-core/tests/witness.rs` (suite `witness`), which reads the
bytes off the device rather than asking the engine — the point is what an outsider sees.

What TSK now reads on a 32 MiB volume with a file, a subdirectory and a file inside it:

```
$ python3 scripts/witness-tsk.py /tmp/w3.img
opened: ftype=1(NTFS) block=4096 blocks=8192 root=5
/  big.bin(4096)  notes.txt(6)  sub/
/sub  deep.txt(11)
notes.txt: 'hello\n'
$MFT $MFTMirr $LogFile $Volume $AttrDef $Bitmap $Boot $BadClus $Secure $UpCase $Extend $OrphanFiles
```

### What TSK still disagrees about

A directory holding 120 files used to list **125** entries to TSK: the 120 names plus five names at
block boundaries, all reported with record number 0. Those were the `$INDEX_ROOT`'s separator entries —
the copies of each child block's last key that make the B-tree a tree — and they carried
`file_ref = 0`, an invented marker our own reader depended on.

Both writers that know the format copy the real entry instead: ntfs-3g's `ntfs_ih_insert` duplicates
the median entry and grows it by a VCN, and Windows promotes the same way. Ours now does too (F-634),
and the reader stopped keying on "reference 0" — a key that points at a child block is a copy, whatever
reference it carries. Re-measured with TSK on the same 120-file volume: **120 names, no ghosts.**

### Windows `chkdsk`: still blocked

`scripts/mbr.py` and `scripts/vhd.py` wrap the image into a fixed VHD, and it downloads to the Windows
machine fine. `Mount-DiskImage` then answers `A required privilege is not held by the client` in a
non-elevated session, so `chkdsk` has not run yet. That is a missing administrator window, not a
finding.

## A real Windows disk, and what it said about our reader

The fourth witness is not a library: it is a 2 TB disk a person actually formatted with Windows
and filled with model files (`/dev/disk6s1`, label `AI-MODELS-𓂀`, serial `0x2264b4eb64b4c339`,
512 B sectors, 4 KiB clusters, 4 352 records). It is mounted read-only by Paragon's UFSD, and by us.

The first thing it did was fail:

```
$ ferrite ls /dev/disk6s1
ferrite: corrupt volume: directory has no $INDEX_ROOT
```

`info` had read the same volume happily — 2 000 363 191 808 bytes, `$LogFile` 67 108 864 bytes,
`dirty: false` — so this was the reader, not the disk. Dumping record 5 showed the truth: the
index attributes are there, but **named**:

```
attr 0x90 nr=0 len=88 vlen=56 name="$I30"   ← $INDEX_ROOT
attr 0xa0 nr=1 len=80 vlen=0  name="$I30"   ← $INDEX_ALLOCATION
attr 0xb0 nr=0 len=40 vlen=8  name="$I30"   ← index $BITMAP
```

Windows names every index attribute `$I30`. This crate looked only for the unnamed form (which is
legal, and is what our own writer emits), so every directory on every Windows-formatted volume
answered "no index". `Record::index_attr` now resolves the named form first and the name-less form
second (F-609), and the same disk then read:

```
$ ferrite ls /dev/disk6s1 | head
-         16384  $MFT
d             0  $RECYCLE.BIN
-    5841049120  bartowski-MiMo-V2.6-Distill-Qwen-9B-GGUF
-    9786062688  DeepSeek-V4-Pro-Qwen3.5-9B-UNCENSORED-heretic.Q8_0.gguf
...
$ FERRITE_STATE_DIR=/tmp/rst ferrite mount /dev/disk6s1 --at /tmp/rmnt --mode ro
/dev/disk6s1 on /tmp/rmnt (ro)
$ head -c 8 /tmp/rmnt/DeepSeek-V4-Pro-...gguf | xxd
00000000: 4747 5546 0300 0000                      GGUF....
$ df -h /tmp/rmnt | tail -1
127.0.0.1:/export   1.8Ti   374Gi   1.5Ti    21%    4%   /private/tmp/rmnt
```

A 9.7 GB file, through our own NFS server, with the right magic at the front and a capacity that
matches the real disk.

## What that disk's journal looks like

Same disk, record 2 (`$LogFile`): **non-resident**, 64 MiB, one run of 16 384 clusters. Page 0 and
page 1 both begin `RSTR`, and the fields are (offsets from the page):

```
+0x00 magic "RSTR"
+0x04 usa_ofs 0x1e     +0x06 usa_count 9        (4096/512 + 1)
+0x08 chkdsk_lsn 0
+0x10 system_page_size 4096   +0x14 log_page_size 4096
+0x18 restart_area_offset 0x30
+0x1a minor 1   +0x1c major 1
RESTART_AREA at +0x30:
+0x00 current_lsn 0x19001ab4   +0x08 log_clients 1
+0x0a client_free_list 0       +0x0c client_in_use_list 0xffff
+0x0e flags 2                  +0x10 seq_number_bits 40
+0x14 restart_area_length 0xe0 +0x18 client_array_offset 0x40
+0x1c file_size 0x4000000      +0x24 last_lsn_data_length 112
+0x28 record_length 48         +0x2a log_page_data_offset 0x40
+0x2c restart_log_open_count 0xb4c7d759
CLIENT_RECORD at +0x70:
+0x00 oldest_lsn 0x19001a65    +0x08 client_restart_lsn 0x19001ab4
+0x10 prev 0xffff  +0x12 next 0xffff  +0x14 sequence 0
+0x18 reserved 0   +0x1c client_name_length 8
+0x20 client_name "NTFS" (UTF-16)
```

That is the target our formatter has to hit: two restart pages, a restart area, one client called
`NTFS`, and the update-sequence arrays applied so every 512-byte sector ends in the same sequence
number. `cargo run -p ferrite-ffi --example dump_log -- <device>` prints exactly this table for any
volume, and `--example dump_rec -- <device> <n>` prints one MFT record's attributes — both exist
because reading a stranger's disk needs a way to ask it questions.

## `diskutil image attach` rewrites the image it attaches

Measured today, twice, on this Mac: attaching a freshly made 16 MiB NTFS image and its 32 MiB
sibling with

```
diskutil image attach --noMount /tmp/k.img      # prints /dev/disk8
```

leaves the volume's journal region reading `0xFF` — through the device *and* in the file itself.
Before the attach the same bytes hold two `RSTR` pages at offset 684 032; afterwards they hold
nothing. The volume's boot sector, label and directory tree come back intact, so the attach is not
rewriting everything, and a dense copy of the image (holes materialised by reading the whole file
and writing it back) loses the journal too, so it is not the sparse-file hole being exposed either.

The consequence for us is honest and therefore worth stating plainly: after such an attach, our
engine refuses that volume for read-write with `$LogFile is non-empty: a Windows session must replay
it before we write`, because a log page of `0xFF` genuinely is not a log. That refusal is correct;
what would be wrong is loosening it to make a test pass.

`t_607` therefore reads the image's bytes *before* the attach, pushes them back onto the device
afterwards, and asserts that `RSTR` reads back from the device at offset 684 032 before it tries to
mount — so the test measures the engine on a block device, not `diskutil`'s opinion of the image.
The same `0xFF` shows up when a sparse image is attached: this is the reason a bare image is never
the source of truth for a device test.

## The device path, witnessed from outside

Everything above was witnessed on an *image file*. The claim that matters for the product is the
device path — a volume opened at `/dev/diskN`, mounted read-write, written through the mount, and then
read by a driver that shares no code with ours.

Done on 2026-12-23, on a 32 MiB volume wrapped in an MBR image and attached (`/dev/disk6s1`):

1. `diskutil image attach` had filled the whole 262 144-byte `$LogFile` with `0xFF`, so the first
   read-write mount refused. `ferrite repair /dev/disk6s1 --logfile` rebuilt the stream (F-636);
   `info` then said `$LogFile: 262144 bytes (empty)`.
2. `ferrite mount /dev/disk6s1 --at /tmp/mntD --mode rw`, then `newfile.txt` and `folder/deep.txt`
   written through the mount point, and `notes.txt` read back as `hello dev`.
3. `ferrite unmount /tmp/mntD`, then `verify --deep` → `clean (deep)`.
4. The partition's bytes were copied off the device with `dd` and handed to The Sleuth Kit on a
   different machine (`python3 scripts/witness-tsk.py dev-after.img`), which shares no code with
   Ferrite at all.

```
opened: ftype=1(NTFS) block=4096 blocks=8192 root=5
//newfile.txt f(31)
//folder d(152)
/folder/deep.txt f(7)
/newfile.txt: b'written through a device mount\n'
```

The file TSK reads is the file written through a mount on a block device. Every layer that could
have lied on its own — the writer, the journal, the NFS server, our verifier — was skipped, and the
bytes still agree.
