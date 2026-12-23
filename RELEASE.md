# What this build is, and what it is not

Ferrite is built and signed here without the Apple Developer Program. That has consequences, and this
file exists so no one has to guess them. `crates/ferrite-core/tests/gate.rs` checks that the claims
below are still true (`T-602`).

## What we can prove on this machine

- **`make app` produces a working app.** It compiles the engine into `Ferrite.app`, signs it ad-hoc
  (`codesign --sign -`), and the bundle launches, reads the mount table, and ejects.
- **`ferrite mount` mounts a real NTFS image through the kernel's NFS client as the calling user**
  (ADR-0005). No root, no helper, no entitlement, no reboot. `T-101`…`T-108` do this on real mounts.
- **`make appcheck`, `make helpercheck`, `make licensecheck`, `make updatecheck`** prove the model,
  the helper's refusal policy, the licence decisions and the update decisions headlessly.
- **`cargo test -p ferrite-core`** proves the on-disk engine against images, and `tests/gate.rs`
  proves the repository keeps its promises (no kext, no FUSE, no SIP change, no escalation).

## What an ad-hoc signature cannot do

1. **A loadable FSKit module.** `com.apple.developer.fskit.fsmodule` is a restricted entitlement. It
   is granted per team by Apple, and an ad-hoc signature carries no entitlements at all, so
   `FerriteFSModule.appex` builds, links and verifies, but FSKit will not load it. This is why the
   mount path is NFS and why the extension is dormant rather than removed.
2. **Notarization.** Notarization requires a Developer ID certificate, which requires the program.
   There is no `notarytool` step anywhere in this tree, and there must not be one: a build that
   claimed to be notarized would be lying.
3. **App Store distribution.** App Store validation needs a distribution certificate and a provisioning
   profile. Neither exists here.

## How it is distributed, then

`make dist` builds the release CLI, the app and the extension and packs them into
`dist/Ferrite-<version>-macos-universal.zip`, with `Ferrite-<version>-macos-universal.zip.sha256` beside
it and a `SHA256SUMS` inside covering every file. All three binaries carry `x86_64` and `arm64` in the
same file: the Intel Macs are the ones with the most NTFS drives attached, and an arm64-only download
would not start on them. `scripts/install.sh` verifies those checksums before copying
anything, then writes the app to `~/Applications` and the CLI to `~/.local/bin` — no password, no
launch agent, no reboot, `--dry-run` to look first. `make distcheck` unpacks the archive and proves it:
contents, checksums, both signatures, a dry run that creates nothing, and a release binary that runs
outside the build tree.

Distribution is GitHub, not the App Store: anyone can download, verify and install it. What they cannot
get is a build macOS pre-approves — hence the first-open warning, which is stated in the archive's
`README.txt` rather than discovered.

## What a user sees, therefore

- They get a menu-bar app and a CLI that mount, read, write and eject real NTFS volumes, signed by
  nobody — so macOS will warn on first open and Gatekeeper will ask for a right-click → Open.
- They also get a `.dmg` (`make dmg`, and the release workflow attaches one to every tagged
- There are two Homebrew paths. `brew install --HEAD lightcode4/tap/ferrite` builds `main` from
  source; `brew install lightcode4/tap/ferrite` takes the stable formula, whose checksum was computed
  from the tag's real tarball by `scripts/brew-formula.sh <tag>`. Every re-tag changes that tarball,
  so the formula is regenerated and re-pushed after each one — a stale checksum is a download that
  fails for every stranger and passes only on the machine that built it. Nothing is notarized on this
  path either, but the binary is compiled on the user's own machine, which is the one case where that
  costs nothing.
  release): open it, drag `Ferrite.app` to Applications, run `install-ferrite.sh` if they want the
  command on their `PATH`. It is still ad-hoc signed and still not notarized, so the first open is
  still a right-click → Open.
- They do **not** get an installer that needs no click at all, an FSKit volume that appears in Disk
  Utility as a native filesystem, or an App Store listing.
- Mounting a **raw disk** asks for authorization in a system dialog (`authopen`), because macOS gives
  no unprivileged process access to `/dev/diskN` at all — not even a read. That dialog is Apple's,
  it names the device, and it lasts exactly as long as the mount. Images need no dialog.

When the program is joined, three things become possible in order: a Developer ID signature with the
restricted entitlement (turning the FSKit module back on), notarization and stapling of the existing
`make app` output, and finally App Store distribution of the same extension. Each is additive: nothing
in the NFS path has to be removed to make room for them.
