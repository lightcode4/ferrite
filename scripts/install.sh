#!/bin/sh
# Ferrite — install without a password, without a daemon and without a reboot.
#
# Everything goes into your own home directory: the app into ~/Applications, the CLI into
# ~/.local/bin. Nothing is written outside it, nothing is run as root, and no launch agent is
# installed. `--dry-run` prints every action and touches nothing.
#
# Usage: ./install.sh [--dry-run] [--apps DIR] [--bin DIR]
set -eu

DRY=0
APPS="$HOME/Applications"
BIN="$HOME/.local/bin"

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY=1; shift ;;
        --apps) APPS=$2; shift 2 ;;
        --bin) BIN=$2; shift 2 ;;
        *) echo "install: unknown argument $1" >&2; exit 2 ;;
    esac
done

HERE=$(cd "$(dirname "$0")" && pwd)

say() { echo "install: $*"; }
run() {
    if [ "$DRY" -eq 1 ]; then say "would run: $*"; else "$@"; fi
}

# Refuse a tampered download before anything is copied.
if [ -f "$HERE/SHA256SUMS" ]; then
    if ! ( cd "$HERE" && shasum -a 256 -c SHA256SUMS >/dev/null 2>&1 ); then
        echo "install: checksums do not match; refusing to install" >&2
        exit 1
    fi
    say "checksums verified"
fi

say "app -> $APPS/Ferrite.app"
say "cli -> $BIN/ferrite"
run mkdir -p "$APPS" "$BIN"
run rm -rf "$APPS/Ferrite.app"
run cp -R "$HERE/Ferrite.app" "$APPS/Ferrite.app"
run cp "$HERE/ferrite" "$BIN/ferrite"
run chmod 755 "$BIN/ferrite"

# The extension ships for inspection only: an ad-hoc signature carries no
# com.apple.developer.fskit.fsmodule, so macOS will not load it. Saying so beats a silent failure.
if [ -d "$HERE/Ferrite.appex" ]; then
    say "Ferrite.appex is included but will not load without an Apple-granted entitlement"
fi

say "done. Mount something with: $BIN/ferrite mount <image> --at <dir>"
if [ "$DRY" -eq 0 ]; then
    say "open the app with: open \"$APPS/Ferrite.app\""
fi
