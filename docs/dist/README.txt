Ferrite — NTFS read-write for macOS, without a kernel extension
===============================================================

What this is
------------
An NTFS engine written from scratch in Rust, a CLI that mounts it, and a menu-bar app that shows
what is mounted. Mounting works by running a small NFSv3 server on the loopback interface: the
volume is opened by Ferrite, and the kernel's own NFS client talks to it. That is why nothing here
needs root, a kernel extension, macFUSE, or a security downgrade.

Install
-------
  ./install.sh --dry-run     # see exactly what would happen
  ./install.sh               # app -> ~/Applications, cli -> ~/.local/bin

No password, no launch agent, no reboot. Then:

  ferrite image create ~/Desktop/disk.img --size 64GiB --label DATA
  ferrite volume mode ~/Desktop/disk.img rw
  ferrite mount ~/Desktop/disk.img --at ~/mnt/data
  ls ~/mnt/data
  ferrite umount ~/mnt/data

On a real Windows disk, pass the device instead of the image — read it, write it, or both:

  ferrite mount /dev/disk4s1 --mode ro --at ~/mnt/windows   # read-only first, always

What is signed, and what that means
-----------------------------------
Everything is signed ad-hoc. Therefore:

  * macOS will warn the first time you open the app: right-click, Open, Open.
  * The extension (Ferrite.appex) is included so you can inspect it. It will not load: loading an
    FSKit module requires com.apple.developer.fskit.fsmodule, which Apple grants per team. This
    build also does not need it.
  * This archive is not notarized and cannot be. RELEASE.md explains what each missing piece would
    require, in order.

Verify what you downloaded
--------------------------
  shasum -a 256 -c Ferrite-*.zip.sha256
  cd Ferrite-* && shasum -a 256 -c SHA256SUMS

Contents
--------
  ferrite          release CLI (image create, format, mount, unmount, volume, events, cat, ls, cp, …)
  Ferrite.app      menu-bar app: what is mounted, read-write or read-only, eject
  Ferrite.appex    the FSKit extension, dormant by design (see RELEASE.md)
  install.sh       installer, --dry-run supported, writes only inside your home
  RELEASE.md       what this build is and what an ad-hoc signature cannot do
  SHA256SUMS       checksums for every file above
