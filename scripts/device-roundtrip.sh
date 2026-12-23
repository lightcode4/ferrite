#!/bin/sh
# The device path, end to end, in one run: build a volume, wrap it in a partition table, attach it so
# the kernel gives us /dev/diskN, repair the journal macOS destroys on the way in, mount read-write,
# write through the mount point, unmount, verify, read back, and detach.
#
# Why a script: everything here was done by hand once (2026-12-23) and is the difference between "the
# engine works on a buffer" and "the product works on a disk". By hand it is six commands whose
# failure modes are all silent — the wrong device node, a stale mount from a previous run, a journal
# macOS filled with 0xFF. As a script it either proves the path or says which step failed.
#
# `hdiutil attach` is what gives an image a device node, and it is also what destroys the journal:
# macOS writes 0xFF over the whole `$LogFile` extent on purpose, so Windows must replay. That is why
# this script always tries the read-write mount *first* and expects it to refuse.
#
# usage: scripts/device-roundtrip.sh [--keep]
#   --keep   leave the image and the mount behind for inspection (prints where they are)
#
# Needs no root: the device node of an attached image belongs to the user who attached it.

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${FERRITE:-$ROOT/target/release/ferrite}
KEEP=0
[ "${1:-}" = "--keep" ] && KEEP=1

if [ ! -x "$BIN" ]; then
    echo "device-roundtrip: no ferrite binary at $BIN (run: make release)" >&2
    exit 1
fi
if [ "$(uname -s)" != "Darwin" ]; then
    echo "device-roundtrip: attaches a disk image with hdiutil; macOS only" >&2
    exit 77
fi

WORK=$(mktemp -d "${TMPDIR:-/tmp}/ferrite-device.XXXXXX")
IMG="$WORK/volume.img"
DISK="$WORK/disk.img"
MNT="$WORK/mnt"
DEV=""
DETACHED=0

cleanup() {
    status=$?
    if [ "$DETACHED" = 0 ] && [ -n "$DEV" ]; then
        # An unmount that fails must not hide the failure that brought us here.
        if mount | grep -q " on $MNT "; then
            "$BIN" unmount "$MNT" >/dev/null 2>&1 || umount "$MNT" 2>/dev/null || true
        fi
        hdiutil detach "$DEV" >/dev/null 2>&1 || true
    fi
    if [ "$KEEP" = 0 ]; then
        rm -rf "$WORK"
    else
        echo "kept: $WORK (mounted at $MNT if the mount survived)"
    fi
    exit $status
}
trap cleanup EXIT INT TERM

say() { printf '%s\n' "$*"; }

say "1. build a 32 MiB volume"
mkdir -p "$WORK/src/sub"
printf 'hello dev\n' > "$WORK/src/notes.txt"
printf 'deep\n' > "$WORK/src/sub/deep.txt"
"$BIN" image create "$IMG" --size 32MiB --label DevDisk --from "$WORK/src" --force >/dev/null
"$BIN" verify --deep "$IMG" | grep -q "clean (deep)" || {
    echo "device-roundtrip: the fresh volume does not verify clean" >&2
    exit 1
}

say "2. wrap it in a partition table (a superfloppy is not what a Windows disk looks like)"
python3 "$ROOT/scripts/mbr.py" "$IMG" "$DISK" >/dev/null

say "3. attach it, so the kernel has a device to read"
# `hdiutil attach -nomount` prints one node per line: the whole disk, then its partition, each
# followed by a tab and a description. The node is the first field — `sed 's/\(disk[0-9]*\).*/\1/'`
# would eat the `s1` of a partition, which is how the first version of this script mounted the whole
# disk and reported "not an NTFS volume".
NODES=$(hdiutil attach -nomount -readwrite "$DISK" | sed -n 's/^\(\/dev\/disk[^[:space:]]*\).*/\1/p')
DEV=$(printf '%s\n' "$NODES" | head -1)
PART=$(printf '%s\n' "$NODES" | sed -n '2p')
if [ -z "$DEV" ] || [ -z "$PART" ]; then
    echo "device-roundtrip: hdiutil did not hand us a partition node (got: $NODES)" >&2
    exit 1
fi
say "   $DEV, partition $PART"

say "4. the journal macOS wrote over: the first read-write mount must refuse"
if "$BIN" mount "$PART" --at "$MNT" --mode rw >"$WORK/mount1.log" 2>&1; then
    echo "device-roundtrip: the read-write mount succeeded on an attached image; either macOS stopped" >&2
    echo "  destroying \$LogFile, or the repair below is no longer needed. Investigate before trusting" >&2
    echo "  the rest of this script." >&2
    exit 1
fi
say "   refused, as it should: $(head -1 "$WORK/mount1.log")"

say "5. rebuild the journal (no --wal: the default has to be a directory it can create)"
"$BIN" repair "$PART" --logfile | sed 's/^/   /'
"$BIN" info "$PART" | grep -q "(empty)" || {
    echo "device-roundtrip: \$LogFile is not empty after the repair" >&2
    exit 1
}

say "6. mount read-write and write through the mount point"
mkdir -p "$MNT"
"$BIN" mount "$PART" --at "$MNT" --mode rw >/dev/null
printf 'written through a device mount\n' > "$MNT/newfile.txt"
mkdir -p "$MNT/folder"
printf 'nested\n' > "$MNT/folder/deep.txt"
[ "$(cat "$MNT/notes.txt")" = "hello dev" ] || {
    echo "device-roundtrip: the volume's own file did not read back" >&2
    exit 1
}

say "7. unmount, verify, read the new file back from the device"
"$BIN" unmount "$MNT" >/dev/null
"$BIN" verify --deep "$PART" | grep -q "clean (deep)" || {
    echo "device-roundtrip: the device does not verify clean after a write" >&2
    exit 1
}
GOT=$("$BIN" cat "$PART" /newfile.txt)
[ "$GOT" = "written through a device mount" ] || {
    echo "device-roundtrip: read back $GOT, not what was written" >&2
    exit 1
}
"$BIN" ls "$PART" / | grep -q "folder" || {
    echo "device-roundtrip: the directory written through the mount is not there" >&2
    exit 1
}

say "8. detach"
hdiutil detach "$DEV" >/dev/null
DETACHED=1

say ""
say "device roundtrip: ok — repaired, mounted read-write, wrote, verified deep clean, read back"
