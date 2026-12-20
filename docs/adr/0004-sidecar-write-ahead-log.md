# ADR-0004 — Write-ahead log lives beside the volume, not inside it

- Status: accepted (Part 2 groundwork)
- Date: 2026-12-20
- Supersedes: nothing; refines SPEC §3.4

## Context

INV-3 says every metadata mutation passes through a write-ahead log. The obvious place to put
that log is inside the volume — a reserved file, or the volume's own `$LogFile`. Both options
break something we have already promised:

- **A hidden file in the root** shows up to Windows, to `ntfsls`, and to the user. It is
  non-NTFS metadata in a filesystem whose acceptance criterion is "Windows mounts it without
  prompting" (F-501).
- **Reusing `$LogFile`** means writing NTFS journal records with NTFS semantics (LSNs, restart
  areas, client records) that Windows will validate and replay. We do not implement that format,
  and F-403 explicitly requires that we never modify `$LogFile` bytes.
- **Reserved clusters outside the allocation bitmap** make the volume lie about its own free
  space and confuse every other reader's consistency check.

## Decision

The log is a **sidecar directory outside the volume**, one per volume, keyed by the volume serial
and geometry:

```
~/Library/Application Support/Ferrite/wal/<serial>-<bytes_per_sector>-<cluster>-<size>/
```

Each transaction writes `<seq>.wal` (before-images of every staged byte range, plus magic and
sequence), `fsync`s it, applies the after-images, `fsync`s the device, then creates `<seq>.ok` and
removes both files. `Wal::replay` is called by `Volume::open_rw` before the handle is returned:

| State found on open | Meaning | Action |
|---|---|---|
| `.wal` present, no `.ok` | died before commit | restore every before-image, then delete both |
| `.wal` + `.ok` present | died after commit, before cleanup | delete both, change nothing |
| neither | nothing in flight | no-op |

## Consequences

- The volume stays 100% NTFS-shaped: no foreign files, no foreign clusters, no journal bytes.
- Rollback is available from a plain `restore before-image` — no redo log needed, because we
  never write anything before the log is durable.
- A reader other than us (Windows) can still see a dirty volume after a crash; the dirty flag
  (F-402) is what tells it to check. The sidecar is a Ferrite-local repair aid, not a
  cross-vendor one.
- The log is bind-mounted state, not volume state: if the user copies the image elsewhere and
  the sidecar is lost, the volume loses *rollback* but stays consistent, because nothing is ever
  applied before the log is durable.
- Image mounts can keep the sidecar next to the image (`<image>.ferrite-wal/`) when the app
  runs sandboxed; the CLI uses the Application Support path. Both are opaque to the filesystem.

## Rejected

- **In-volume journal file**: breaks F-501's Windows-cleanliness and violates INV-7 (names are
  data, so a hidden journal file is a name we cannot hide).
- **`$LogFile` reuse**: we would have to implement NTFS journal restart semantics *and* violate
  F-403's "never modify `$LogFile`".
- **Copy-on-write block remapping**: elegant, but it requires cluster-level indirection NTFS
  does not have; every write would rewrite the runlist, which is exactly the metadata we are
  trying to protect.

## Open items

- Device mounts need the sidecar directory to survive a reboot: it belongs in Application
  Support, not in `/tmp`. Implemented as a path, not yet integrated with the helper (Part 3).
- Log size is unbounded per transaction (one record per staged range, no cap). The largest
  transaction we stage in Part 2 is one 1 KiB record; Part 3's cluster allocation must add a
  chunked form before it can journal a megabyte of before-images.
