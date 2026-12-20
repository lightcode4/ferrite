# REA — NTFS-for-macOS landscape

**REA = Reverse-Engineering & Evidence Assessment.** Per `AGENTS.md` §9 we study competitors for
*behavior and constraints* only: public documentation, black-box observation, and Apple's own docs.
No decompilation, no code reuse, no license bypass. Every claim below carries its source; anything
we could not verify is marked `UNVERIFIED` and is not used as a hard design constraint.

Probe window: 2026-12-20 · Host: macOS 27.2.1 arm64 · Nothing was installed or modified.

---

## 1. Method

1. **Read the surface**: product pages, feature tables, system requirements, App Store listings,
   security pages — to extract the advertised capability set (this becomes the parity floor).
2. **Read the platform**: Apple FSKit docs and developer-forum threads — to extract what the OS
   actually allows, which is where the real design risk lives.
3. **Black-box probe** (see §4) — to confirm the *mechanism* each product uses, since mechanism
   determines whether it needs a boot into Recovery.
4. **Score against our architecture** — every capability becomes either "parity row", "differentiator",
   or "explicit non-goal" in `features.md`.

---

## 2. Evidence table

| Product | Mechanism (as claimed/observable) | Advertised capability | Source |
|---|---|---|---|
| **Paragon Microsoft NTFS for Mac** | Kernel-level driver (UFSD family); not FSKit-based as of Dec 2026 | All NTFS versions NT 3.1→Win 11; read/edit/delete/rename/create when mounted RW; automount at startup (disableable); format, integrity check, repair; full non-Latin alphabets; Boot Camp compatibility; VMware/Parallels/TrueCrypt compatibility; compressed + sparse access; supports Intel and Apple silicon; claims macOS 27 "Golden Gate" support | [paragon-software.com](https://www.paragon-software.com/us/home/ntfs-mac/), [OP datasheet PDF](https://dl.paragon-software.com/doc/NTFS_for_Mac-OP.pdf) |
| **Tuxera Microsoft NTFS for Mac** | Kernel driver; supports macOS 10.4→27 per its own requirements page | All NTFS versions; create NTFS volumes and disk images; verify and repair; "smart caching"; automatic filename translation; native extended attributes; dual-boot and VM file exchange; "speed similar to native HFS+" | [ntfsformac.tuxera.com](https://ntfsformac.tuxera.com/) |
| **iBoysoft NTFS for Mac** | Claims an FSKit user-space driver; vendor further claims Paragon and Tuxera had not adopted FSKit as of the review | Same core capability set; positions FSKit as "no kext, no Recovery Mode" | [iboysoft.com review](https://iboysoft.com/ntfs-for-mac/iboysoft-ntfs-for-mac-fskit-based-user-space-driver.html) — vendor-authored, treat claims as `PARTIALLY VERIFIED` |
| **NTFSTool** | FSKit module + bundled prebuilt NTFS engine, MIT-licensed app and module | No kernel extension; no Recovery Mode, no reduced security, Apple Pay keeps working; open source with a closed engine | [ntfstool.com/security](https://ntfstool.com/security) |
| **Mounty for NTFS** | Free wrapper: Apple's hidden re-mount trick *before* Ventura; now a UI over `NTFS-3G` + `macFUSE` | Read/write re-mount; explicitly documents that Apple removed NTFS write capability and that `macFUSE` + `NTFS-3G` are now required | [mounty.app](https://mounty.app/) |
| **xNTFS** (App Store) | FSKit + `ntfs-3g` engine, App Store distribution, macOS 15.4+ | Read/write mount, auto-mount to `/Volumes`, read-only option, diagnostics; notes compressed content and compressed xattrs are read-only | [App Store listing](https://apps.apple.com/cn/app/xntfs/id6782636021) |

### Platform facts

| # | Fact | Source |
|---|---|---|
| P1 | macOS ships read-only NTFS; write support was removed by the Ventura era and third-party tools must supply a driver. | [mounty.app](https://mounty.app/) |
| P2 | FSKit (macOS 15.4+) runs a filesystem as a user-space app extension, App Store compatible, integrated with Disk Arbitration, NetFS and `mount(8)`; the current release supports only `FSUnaryFileSystem` (one resource → one volume). NTFS is that shape. | [Apple FSKit docs](https://developer.apple.com/documentation/fskit) |
| P3 | Third-party FSKit **NTFS** modules are masked during probing because kext probes run first; `mount -F` is the workaround, but on physical disks `fskitd` then lacks permission to open the device. | [Apple Developer Forums, FSKit](https://developer.apple.com/forums/tags/fskit) |
| P4 | Kext-based drivers on Apple silicon require Recovery Mode and a lowered security policy — the reason FSKit products market "no Recovery Mode". | [NTFSTool security page](https://ntfstool.com/security), [dev.to write-up](https://dev.to/diskbee/ntfs-pro-for-mac-what-is-this-app-and-can-you-trust-it-with-your-drives-1gjh) (secondary) |

---

## 3. What this tells us

**The capability floor is undifferentiated.** Every serious product claims the same list: all NTFS
versions, full RW operations, automount, format/verify/repair, non-Latin names, Boot Camp, VM
compatibility. Matching that list is table stakes, not a strategy. Our parity rows in `features.md`
are therefore deliberately boring; the differentiation is in mechanism and honesty.

**Mechanism is the product decision.** Kext (Paragon, Tuxera class) buys near-native speed and costs
the user a security downgrade and a reboot. `macFUSE` + `NTFS-3G` (Mounty class) is free and
awkward, and users report slow transfers and disconnects. FSKit (iBoysoft, NTFSTool, xNTFS, and us)
is the only path that is both fast enough and security-neutral — and it is where the platform is
going, which is why a 2026 competitor review can say the two market leaders had not adopted it.

**The unsolved problem in the FSKit generation is not "can it mount", it is "will it mount the
physical disk the user plugged in".** P3 is the concrete, documented failure mode: probe masking
plus `fskitd` privilege. Products that solve it do so with an explicit mount path outside automatic
probing. This is exactly why `SPEC.md` §3.4 exists and why Part 1 cannot exit on an image-only
success.

**Nobody sells integrity.** Repair is advertised as a feature and implemented as a black box; no
competitor publishes a crash-consistency story, a dirty-flag policy, or a rollback. That is the
gap we are attacking with `Txn`, the `$LogFile` guard, and checkpoint/rollback — and it is also the
one claim we can prove with tests instead of adjectives.

**Claims we deliberately do not chase:** "speed similar to native" (a user-space module pays a
copy cost; we publish measured percentages instead, `SPEC.md` §6), and "repairs corrupted volumes"
(we ship a scoped, reported repair, `F-406`).

---

## 4. Probe protocol (read-only)

Safe to run on a machine with these products installed. Nothing below writes to a volume.

```bash
# Which filesystem bundles are installed, and are any of them kexts?
ls -la /Library/Filesystems/
ls -la /Library/Extensions/ | grep -i -E 'ntfs|ufsd|tuxera|paragon|macfuse'
kmutil showloaded | grep -i -E 'ntfs|ufsd|tuxera|paragon|fuse'

# How is the volume actually mounted, and by which driver?
mount | grep -i ntfs
diskutil info -plist /Volumes/<NAME> | plutil -p -

# Is the mount read-only in the kernel's eyes, or only in Finder's?
mount -v | grep -i ntfs

# Security posture the product requires or leaves alone
csrutil status
nvram -p | grep -i -E 'csr-active-config|boot-args'

# Bundle identity and signing of the installed product
codesign -dv --verbose=4 "/Applications/<Product>.app" 2>&1 | head -20
spctl -a -vv "/Applications/<Product>.app"

# FSKit module registration (macOS 15.4+)
pluginkit -m -v -p com.apple.fskit.fsmodule 2>/dev/null

# Observe who touches the device during a mount (needs root; observe only, do not interrupt)
sudo fs_usage -w -f filesys | grep -i -E 'disk[0-9]s|fskitd|ntfs'
```

Interpretation rules: presence of a kext in `kmutil showloaded` for the NTFS mount means kext class;
a `fskitd`-attributed open of the device means FSKit class; `NTFS-3G` appearing in `mount` output
means FUSE class. Record the date — these products change mechanisms between major versions.

---

## 5. Evidence ledger for `SPEC.md`

| SPEC claim | Backed by | Confidence |
|---|---|---|
| macOS has no NTFS write support | P1 | high |
| FSKit is the sanctioned user-space route; unary-only is fine for NTFS | P2, P4, xNTFS shipping 15.4+ | high |
| Automatic probing will lose to Apple's NTFS driver | P3 + our own probe once a volume is attached | medium — must be re-verified on the target build (R-1) |
| Parity requires compressed/sparse access, all NTFS versions, automount, format/verify, non-Latin names | Paragon + Tuxera feature tables | high |
| Parity requires native xattrs and image creation | Tuxera feature table | medium |
| FSKit + third-party engine is a shipping combination (so the architecture is not novel-and-risky) | xNTFS, NTFSTool, iBoysoft | high |
| Market leaders are still kext-based in late 2026 | iBoysoft (vendor-authored, possibly biased) | `UNVERIFIED` — needs our own §4 probe; not used as a design constraint |
| "Speed similar to native" is achievable in user space | Tuxera marketing | `UNVERIFIED` — deliberately not a target; see §6 budgets |

---

## 6. Open probes (do these in Part 1, week 1)

1. Attach a real NTFS USB volume to this macOS 27.2.1 build and record: `mount -v` flags, whether the
   in-box driver auto-mounts, and whether `mount -F` from a root helper succeeds (settles R-1).
2. Run the §4 probe on a machine with Paragon or Tuxera installed to replace the `UNVERIFIED` row
   about kext class with a first-hand observation.
3. Measure in-box read throughput on that volume as the Part 1 baseline for the §6 read budget.
