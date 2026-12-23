#!/usr/bin/env python3
"""Wrap a raw NTFS image in a fixed-size VHD so Windows will mount it as a real disk.

A fixed VHD is just the raw bytes followed by a 512-byte footer ("conectix"). This exists so a
volume Ferrite wrote can be opened by Windows' own driver — that is the external witness the project
had never had (see PROGRESS.md, gap #5 on the audit list).
"""

import struct
import sys
import time


def footer(size_bytes: int) -> bytes:
    total_sectors = size_bytes // 512
    heads, sectors_per_track = 4, 63
    cylinders = total_sectors // (heads * sectors_per_track)
    cylinders = min(cylinders, 0xFFFF)

    # Seconds since 2000-01-01 00:00:00 UTC, as the VHD spec counts them.
    timestamp = int(time.time()) - 946684800

    def field_disk_header() -> bytes:
        return b"".join(
            [
                b"conectix",  # cookie
                struct.pack(">I", 2),  # features: reserved bit
                struct.pack(">I", 0x00010000),  # version 1.0
                struct.pack(">Q", 0xFFFFFFFFFFFFFFFF),  # data offset: none for a fixed disk
                struct.pack(">I", timestamp & 0xFFFFFFFF),
                b"ftFS",  # creator application
                struct.pack(">I", 0x00010000),  # creator version
                b"Mac ",  # creator host OS
                struct.pack(">Q", size_bytes),  # original size
                struct.pack(">Q", size_bytes),  # current size
                struct.pack(">H", cylinders),
                struct.pack(">B", heads),
                struct.pack(">B", sectors_per_track),
                struct.pack(">I", 2),  # disk type: fixed
                b"\x00\x00\x00\x00",  # checksum placeholder
                b"\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f\x10",  # unique id
                b"\x00",  # saved state
                b"\x00" * 427,  # reserved
            ]
        )

    header = field_disk_header()
    assert len(header) == 512, len(header)
    checksum = (~sum(header)) & 0xFFFFFFFF
    return header[:64] + struct.pack(">I", checksum) + header[68:]


def main() -> int:
    if len(sys.argv) != 3:
        print("usage: vhd.py <raw-image> <out.vhd>", file=sys.stderr)
        return 2
    source, target = sys.argv[1], sys.argv[2]
    with open(source, "rb") as src, open(target, "wb") as out:
        data = src.read()
        out.write(data)
        out.write(footer(len(data)))
        out.flush()
    print(f"{target}: {len(data)} bytes + 512-byte footer")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
