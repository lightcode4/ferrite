#!/bin/sh
# Ferrite — a disk image a person can double-click, without a Developer ID.
#
# A `.dmg` is the shape a Mac user expects: open it, drag the app to Applications, run the CLI's
# installer if you want the command on your PATH. Nothing here is notarized and nothing pretends to
# be: the signatures are ad-hoc (there is no certificate), so the first launch is a right-click →
# Open, and the README inside the image says so before the user finds out the hard way.
#
# Usage: scripts/dmg.sh [--skip-build] [--out DIR]
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT="$ROOT/dist"
SKIP_BUILD=0

while [ $# -gt 0 ]; do
    case "$1" in
        --out) OUT=$2; shift 2 ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        *) echo "dmg: unknown argument $1" >&2; exit 2 ;;
    esac
done

VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$ROOT/Cargo.toml" | head -1)
[ -n "$VERSION" ] || { echo "dmg: no version in Cargo.toml" >&2; exit 1; }
ARCH=universal
NAME="Ferrite-$VERSION-macos-$ARCH"
DMG="$OUT/$NAME.dmg"
STAGE="$OUT/dmg-stage"

if [ "$SKIP_BUILD" -eq 0 ]; then
    echo "dmg: building the release CLI, the app and the extension"
    ( cd "$ROOT" && MACOSX_DEPLOYMENT_TARGET="${MACOS_MIN:-15.4}" cargo build --release -p ferrite-cli )
    ( cd "$ROOT" && make --no-print-directory app appex >/dev/null )
fi

for f in "$ROOT/target/release/ferrite" "$ROOT/target/app/Ferrite.app" \
         "$ROOT/target/appex/Ferrite.appex"; do
    [ -e "$f" ] || { echo "dmg: missing $f (run without --skip-build)" >&2; exit 1; }
done

rm -rf "$STAGE" "$DMG"
mkdir -p "$STAGE"
cp -R "$ROOT/target/app/Ferrite.app" "$STAGE/Ferrite.app"
cp -R "$ROOT/target/appex/Ferrite.appex" "$STAGE/Ferrite.appex"
cp "$ROOT/target/release/ferrite" "$STAGE/ferrite"
chmod 755 "$STAGE/ferrite"
cp "$ROOT/scripts/install.sh" "$STAGE/install-ferrite.sh"
chmod 755 "$STAGE/install-ferrite.sh"
cp "$ROOT/docs/dist/README.txt" "$STAGE/README.txt"
cp "$ROOT/RELEASE.md" "$STAGE/RELEASE.md"
chmod 644 "$STAGE/README.txt" "$STAGE/RELEASE.md"

# The drag target. A `.dmg` without this is a folder with a copy step.
ln -s /Applications "$STAGE/Applications"

# `-format UDZO` is the compressed read-only image every Mac mounts; `-fs HFS+` keeps the symlink
# and the code signatures intact without the case-sensitivity questions APFS would add on a
# filesystem a Windows disk might be formatted with.
hdiutil create -quiet -volname "Ferrite $VERSION" -srcfolder "$STAGE" -fs HFS+ \
    -format UDZO -ov "$DMG"
hdiutil verify -quiet "$DMG"
( cd "$OUT" && shasum -a 256 "$(basename "$DMG")" > "$(basename "$DMG").sha256" )
rm -rf "$STAGE"

echo "dmg: $DMG"
echo "dmg: $(cat "$DMG.sha256")"
