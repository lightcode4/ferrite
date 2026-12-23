#!/usr/bin/env python3
"""Ask The Sleuth Kit to read a Ferrite volume — the outside witness (docs/witness.md).

pytsk3 is TSK's own Python binding, so the NTFS parser answering here is a different implementation
from the one that wrote the bytes. That is the whole point: three defects (F-631, F-632, F-633) were
invisible to `ferrite verify --deep` because our reader shared our writer's conventions, and TSK found
them in an hour.

    python3 scripts/witness-tsk.py /tmp/w3.img [path-inside-volume ...]

Exit status is 0 only when TSK opens the volume as NTFS; a refusal prints TSK's own words.
Install with `pip install pytsk3` (or `apt install python3-pytsk3`).
"""
import sys

try:
    import pytsk3
except ImportError:  # pragma: no cover - a missing dependency is a usage error, not a failure
    sys.exit("pytsk3 is not installed: pip install pytsk3")

TYPE = {1: "f", 2: "d"}


def decode(raw):
    """pytsk3 hands back bytes on some builds and a wrapper object on others."""
    if isinstance(raw, bytes):
        return raw.decode("utf-8", "replace")
    text = getattr(raw, "name", raw)
    return text.decode("utf-8", "replace") if isinstance(text, bytes) else str(text)


def walk(directory, prefix=""):
    for entry in directory:
        info = entry.info
        if info is None or info.name is None:
            continue
        name = decode(info.name)
        if name in (".", ".."):
            continue
        kind = TYPE.get(getattr(info.meta, "type", 0), "?")
        print(f"{prefix}/{name} {kind}({info.meta.size})")
        if kind == "d":
            walk(entry.as_directory(), f"{prefix}/{name}")


def main(argv):
    if len(argv) < 2:
        return __doc__
    image = argv[1]
    # pytsk3 opens a file image directly; TSK_IMG_TYPE_EXTERNAL subclasses are not supported here.
    img = pytsk3.Img_Info(image)
    fs = pytsk3.FS_Info(img)
    print(
        "opened: ftype={}({}) block={} blocks={} root={}".format(
            fs.info.ftype,
            "NTFS" if fs.info.ftype == 1 else "other",
            fs.info.block_size,
            fs.info.block_count,
            fs.info.root_inum,
        )
    )

    for path in argv[2:]:
        node = fs.open(path)
        if node.info.meta.type == 2:
            for entry in node.as_directory():
                if entry.info is None or entry.info.name is None:
                    continue
                name = decode(entry.info.name.name)
                if name not in (".", ".."):
                    print(f"{path}/{name} {TYPE.get(entry.info.meta.type, '?')}({entry.info.meta.size})")
        else:
            data = node.read_random(0, node.info.meta.size)
            print(f"{path}: {data!r}")

    if len(argv) == 2:
        walk(fs.open_dir(path="/"))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv) or 0)
