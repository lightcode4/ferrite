#!/usr/bin/env python3
"""Put a Ferrite image inside an MBR-partitioned disk image, the way a real Windows disk is laid out.

A bare NTFS filesystem starting at byte 0 is a "superfloppy" — legal, and fine for `ferrite mount`,
but both of the NTFS drivers on this Mac refused to mount it and Windows would show it as an
unpartitioned disk. Real disks carry a partition table, so this wraps one around the volume:

    sector 0            MBR: one partition, type 0x07 (NTFS/HPFS/exFAT), active
    sectors 2048..      the NTFS volume (1 MiB alignment, what Windows itself uses)

usage: mbr.py <raw-ntfs-image> <out.disk-img>
"""

import struct
import sys

START_LBA = 2048  # 1 MiB, the alignment Windows uses for its own volumes.


def mbr(total_sectors: int, part_sectors: int) -> bytes:
    boot = bytearray(512)
    # Partition entry 1 at 0x1BE: status, CHS start, type, CHS end, LBA start, sector count.
    entry = bytearray(16)
    entry[0] = 0x80  # active
    entry[1:4] = bytes([0x00, 0x02, 0x00])  # CHS start, ignored by everything modern
    entry[4] = 0x07  # NTFS / HPFS / exFAT
    entry[5:8] = bytes([0xFE, 0xFF, 0xFF])  # CHS end
    entry[8:12] = struct.pack("<I", START_LBA)
    entry[12:16] = struct.pack("<I", part_sectors)
    boot[0x1BE : 0x1BE + 16] = entry
    boot[510:512] = b"\x55\xaa"
    return bytes(boot)


def main() -> int:
    if len(sys.argv) != 3:
        print("usage: mbr.py <raw-ntfs-image> <out.img>", file=sys.stderr)
        return 2
    source, target = sys.argv[1], sys.argv[2]
    with open(source, "rb") as f:
        volume = f.read()
    if len(volume) % 512 != 0:
        volume = volume[: len(volume) // 512 * 512]
    part_sectors = len(volume) // 512
    with open(target, "wb") as out:
        out.write(mbr(START_LBA + part_sectors, part_sectors))
        out.write(b"\x00" * (512 * (START_LBA - 1)))
        out.write(volume)
    print(
        f"{target}: MBR + {START_LBA} reserved sectors + {part_sectors} sector NTFS partition "
        f"(type 0x07)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
