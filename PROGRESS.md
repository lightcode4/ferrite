# PROGRESS — Ferrite (autonomous run)

Working rules for this run: pick the next unfinished item, implement it, run its verification, record
the result here, continue. Nothing is marked done without its command having passed.

## Definition of done (per item)

1. The item's own test exists and passes: `cargo test <the test>` prints `ok`.
2. The whole workspace still passes: `cargo test` (all suites), `cargo clippy --all-targets` reports
   0 warnings, `cargo fmt --all --check` is clean, and `cargo run -p xtask -- spec-lint` reports
   0 problems with the item pinned (not pending).
3. `features.md`, `SPEC.md` and `AGENTS.md` say the same thing the code does.
4. The change is committed with a neutral message.

## Queue

Status legend: `done` (test passes), `blocked` (cannot be verified on this machine — reason given),
`todo`.

| # | Item | Status | Verification |
|---|---|---|---|
| 1 | F-501 `ferrite format` (quick/full, `--cluster`, `--force`) | done | `cargo test -p ferrite-cli t_501` ok; suite green |
| 2 | F-601 no-kext / no-SIP-delta gate (static half) | done | `cargo test -p ferrite-core --test gate` ok; suite green |
| 3 | F-107 dirty / busy-logfile / hibernation refusal, no bytes written | done (was `e2e_write`, now `core_txn`) | `cargo test -p ferrite-core --test core_txn t_107` ok |
| 4 | F-402 first write sets `VOLUME_DIRTY` in its own transaction | done (hardened, not just claimed) | `cargo test --test core_txn` ok (t_401/402/404/407 unchanged semantics) |
| 5 | F-101…F-106, F-108, F-503 (FSKit e2e) | blocked | need a signed FSModule (`xcodebuild` absent; Command Line Tools only) |
| 6 | F-602, F-604, F-605 (notarize, helper, update) | blocked | need Xcode + signing identity + a clean VM |
| 7 | F-603 (licensing/trial) | blocked | needs the app target that F-602 builds |

## Log

### 2026-12-22 — run start

State at start: 78 features declared / 78 pinned / 15 pending (platform); all suites green; HEAD
`d9ec7a6`. Pending items were all in `e2e_mount`, `e2e_write` and `gate`, which REPO requires a
signed FSModule or a release machine for. Two of them can be brought into reach without Xcode —
`F-501` (the CLI half of format) and `F-601` (the static half of the no-kext invariant) — so those
are the first two items; the rest are recorded as blocked with the exact missing prerequisite rather
than silently dropped.

### 2026-12-22 — F-501 `ferrite format` (done)

`ferrite format <target> --size BYTES --cluster BYTES [--label NAME] [--quick] [--force]` lays a fresh
volume down in place. `--quick` writes metadata only; the default zero-fills the whole size first, in
8 MiB chunks. Any target that already holds *any* byte needs `--force`: the first version only asked
for it on a target that looked non-NTFS, and the test made the stricter rule obviously right — a byte
we do not recognise is still somebody's data. Suite becomes `cli`.

Verified: `cargo test -p ferrite-cli t_501` → ok (6 cli tests). spec-lint went 15 → 14 pending.

### 2026-12-22 — F-601 no-kext gate, static half (done)

`crates/ferrite-core/tests/gate.rs` scans every shipped source and manifest (`*.rs`, `*.toml`,
`*.swift`, `*.plist`, `*.entitlements`, `Makefile`; docs excluded, because docs have to name what is
forbidden) for seven strings — kernel extension, `kmutil`, macFUSE, osxfuse, `csrutil`, `nvram`,
`/Library/Filesystems/` — and fails with the reason attached. It also rejects any `Cargo.lock` entry
whose name contains `fuse`, and asserts the workspace still denies `unsafe` outside `ferrite-ffi` and
still lists that crate. The scan excludes its own file (it must name the forbidden strings) and
asserts it saw more than ten files, so a broken walk cannot pass vacuously.

The VM half (`kmutil showloaded`, `csrutil status`, no reboot) still needs the release machine; SPEC
§4.6 now says `gate` rows have two halves and PROGRESS is where the split is recorded.

Verified: `cargo test -p ferrite-core --test gate` → ok. Pending 14 → 13.

### 2026-12-22 — F-107 + F-402: refuse before the first byte (done)

F-107 was pinned to `e2e_write` because it was written as a mount test. Its subject, though, is the
open path, which is ours: the three hazards are now decided from a read-only probe *before* replay,
before the dirty bit, before the session marker, so a refused mount is byte-identical (asserted with
a digest over the whole image, plus "no marker", plus "no staged transaction"). Each hazard has a
stable code: `BUSY_LOGFILE`, `VOLUME_DIRTY`, `HIBERNATED` (`Refusal::code()`), and the three refusals
must be three distinct messages. Reading still works; the overrides mount RW and log why.

A dirty bit is now repairable only when it is ours — a staged journal (`Wal::pending`) or our
`mounted` marker in the log directory. Anything else is somebody else's unfinished session.

F-402 was marked pinned but only *claimed* "first write sets dirty"; the code only ever cleared it.
It is now real: `Volume::stage_dirty` folds the bit into the first mutation's own transaction, so it
costs no extra barrier and rolls back with the write it announces. Two consequences were fixed with
it: `set_dirty` now writes `$MFTMirr` slot 3 as well (the two halves must not disagree), and
`Checkpoint` now captures and restores `$MFTMirr` — a rollback that restored `$MFT` and left the
mirror stale would look like damage.

Decisions made without asking (recorded here as instructed):
- Mount-time dirty marking was tried first and rejected: it turns every unclosed session into a
  refusal for its own next mount and breaks the "one barrier per mutation" budget. Staging the bit
  inside the first real transaction is both cheaper and more truthful.
- `verify` no longer flags `VOLUME_DIRTY` on a handle that is itself writable (that bit is this
  session's own); third-party reads still report it. Tests that inspect a crashed volume now assert
  "no *blocking* findings" instead of "no findings".
- The ownership rule, stated plainly: `open_rw` on a volume left dirty by a crash needs the
  explicit override unless the log directory still holds evidence of that crash (a pending journal
  or our `mounted` marker). Evidence of ours is replayed; anything else is refused.

Verified: `cargo test -p ferrite-core --test core_txn` → 10 ok (t_107 included);
`cargo test -p ferrite-core --test fs_names` 9 ok; the whole workspace green (every suite `ok`,
including cli 6, core lib 32, core_data 12, core_verify 18, fs_names 9, gate 1, ffi 4), clippy 0
warnings, `fmt --check` clean, spec-lint 78/78 pinned, 12 pending, 0 problems.
Pending: F-101…F-106, F-108, F-503, F-602…F-605 — all blocked on Xcode/signing/VM, not on code.

### 2026-12-22 — queue exhausted

Everything in the plan that this machine can verify is now done: 78 of 78 declared features are
pinned to a passing test, and the twelve that remain are the ones whose definition of done includes
a macOS host that can sign and load an FSModule:

- `F-101`…`F-106`, `F-108`, `F-503` need `xcodebuild` + a signing identity to produce a signed
  `FerriteFSModule.appex`, and a machine allowed to load it (`xcodebuild` is absent here; only the
  Command Line Tools are installed).
- `F-602`, `F-604`, `F-605` need Xcode, a Developer ID identity and a clean VM for the
  notarise/install/uninstall/update cycle.
- `F-603` needs the app target that `F-602` builds before a licence gate can be exercised.

Unblocking any of them is a change of machine, not of code: `make app` and `make gate-e2e` are the
two targets that must exist next, and they cannot be written honestly before Xcode is present. No
further work was invented to look busy; the next commit should come from that machine.
