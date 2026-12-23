#!/bin/sh
# Ferrite — build a distributable archive that tells the truth about itself.
#
# There is no Developer ID here, so there is nothing to notarize, nothing to staple and nothing to
# put in the App Store. What there *is*: a release CLI, a menu-bar app, an FSKit extension that
# builds but cannot load, and an installer that needs no password. This packages exactly that, with
# checksums, so a stranger can verify what they downloaded without trusting us.
#
# Usage: scripts/dist.sh [--out DIR] [--skip-build]
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT="$ROOT/dist"
SKIP_BUILD=0

while [ $# -gt 0 ]; do
    case "$1" in
        --out) OUT=$2; shift 2 ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        *) echo "dist: unknown argument $1" >&2; exit 2 ;;
    esac
done

VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$ROOT/Cargo.toml" | head -1)
[ -n "$VERSION" ] || { echo "dist: no version in Cargo.toml" >&2; exit 1; }
# Universal, not arm64 (F-626): the Intel Macs are the ones with NTFS drives attached, so an
# arm64-only archive is a download that does not start on the machine that needs it most.
ARCH=universal
NAME="Ferrite-$VERSION-macos-$ARCH"
STAGE="$OUT/$NAME"
ZIP="$OUT/$NAME.zip"

if [ "$SKIP_BUILD" -eq 0 ]; then
    echo "dist: building release CLI, app and extension"
    # Same promise as the plists: an object built for a newer macOS than we claim is a lie the
    # linker only warns about.
    # Both architectures by name, never "whatever the host is": the release runs on an Intel runner
    # and a developer's laptop is Apple silicon, and the archive must be the same file either way.
    for triple in aarch64-apple-darwin x86_64-apple-darwin; do
        ( cd "$ROOT" && MACOSX_DEPLOYMENT_TARGET="${MACOS_MIN:-15.4}" \
            cargo build --release --target "$triple" -p ferrite-cli )
    done
    ( cd "$ROOT" && make --no-print-directory app appex >/dev/null )
fi

for f in "$ROOT/target/aarch64-apple-darwin/release/ferrite" \
         "$ROOT/target/x86_64-apple-darwin/release/ferrite" \
         "$ROOT/target/app/Ferrite.app" "$ROOT/target/appex/Ferrite.appex"; do
    [ -e "$f" ] || { echo "dist: missing $f (run without --skip-build)" >&2; exit 1; }
done

rm -rf "$STAGE" "$ZIP" "$ZIP.sha256"
mkdir -p "$STAGE"

# One binary for both architectures: `cargo` builds one target per invocation.
lipo -create "$ROOT/target/aarch64-apple-darwin/release/ferrite" \
    "$ROOT/target/x86_64-apple-darwin/release/ferrite" -output "$STAGE/ferrite"
chmod 755 "$STAGE/ferrite"
lipo -info "$STAGE/ferrite" | grep -q "x86_64 arm64" \
    || { echo "dist: ferrite is not universal" >&2; exit 1; }
cp -R "$ROOT/target/app/Ferrite.app" "$STAGE/Ferrite.app"
cp -R "$ROOT/target/appex/Ferrite.appex" "$STAGE/Ferrite.appex"
cp "$ROOT/scripts/install.sh" "$STAGE/install.sh"
chmod 755 "$STAGE/install.sh"
cp "$ROOT/RELEASE.md" "$STAGE/RELEASE.md"
cp "$ROOT/docs/dist/README.txt" "$STAGE/README.txt"
chmod 644 "$STAGE/README.txt" "$STAGE/RELEASE.md"

# Checksums cover every file we ask the user to trust, so the installer can refuse a tampered tree.
( cd "$STAGE" && find . -type f ! -name SHA256SUMS | LC_ALL=C sort | sed 's|^\./||' \
    | while IFS= read -r f; do shasum -a 256 "$f"; done > SHA256SUMS )

# `ditto` rather than `zip`: it preserves the code signature and resource forks that a plain zip
# would strip, and the result still unpacks with `unzip` on any machine.
# `--norsrc --noextattr`: without them `ditto` writes an AppleDouble `._name` beside every file, and
# the archive then untars into a tree nobody asked for. Signatures live in `_CodeSignature`, not in
# extended attributes, so nothing that must survive is lost.
( cd "$OUT" && ditto -c -k --keepParent --norsrc --noextattr "$NAME" "$ZIP" )
( cd "$OUT" && shasum -a 256 "$NAME.zip" > "$NAME.zip.sha256" )

echo "dist: $ZIP"
echo "dist: $(cat "$ZIP.sha256")"
