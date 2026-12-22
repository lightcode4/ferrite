#!/bin/sh
# Uninstall Ferrite, and nothing else.
#
# What "uninstall" has to mean for a filesystem product: the app, the extension, the helper
# registration, the session directories (journals live there) and the preferences. What it must never
# mean: touching a volume. Ferrite writes only to the volumes the user mounts; uninstalling the
# driver is not permission to reformat them, and this script does not open a device at all.
#
# Usage:
#   scripts/uninstall.sh [--dry-run] [--json] [--root DIR]
#
# --root removes under a different prefix (used by the test; defaults to /). Everything is scoped to
# the paths below — there is no glob, no `find`, and no recursion outside the app bundle itself.

set -eu

dry_run=0
json=0
root=""

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) dry_run=1 ;;
        --json) json=1 ;;
        --root)
            shift
            [ $# -gt 0 ] || { echo "uninstall: --root needs a directory" >&2; exit 2; }
            root=$1
            ;;
        -h|--help)
            sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "uninstall: unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

# Trailing slashes make `${root}/Applications` wrong; drop them.
root=${root%/}

# Positional parameters, not a word-split string: `Application Support` contains a space, and a
# loop over an unquoted list would silently skip the one directory that holds pending journals.
set -- \
    "${root}/Applications/Ferrite.app" \
    "${root}/Library/Application Support/Ferrite" \
    "${root}/Library/Caches/com.lightcode4.ferrite" \
    "${root}/Library/Preferences/com.lightcode4.ferrite.plist" \
    "${root}/Library/LaunchAgents/com.lightcode4.ferrite.helper.plist"

removed=0
kept=0
report=""
sep=""

for path in "$@"; do
    if [ -e "$path" ] || [ -L "$path" ]; then
        if [ "$dry_run" -eq 1 ]; then
            action=would_remove
        else
            # `rm -rf` on a path we built from a fixed list, never on anything derived from input
            # beyond --root. `|| true` because a half-removed file must not stop the rest.
            rm -rf -- "$path" || true
            if [ -e "$path" ]; then
                action=kept
                kept=$((kept + 1))
            else
                action=removed
                removed=$((removed + 1))
            fi
        fi
        report="$report$sep{\"path\":\"$path\",\"action\":\"$action\"}"
        sep=","
    fi
done

# The helper is registered with SMAppService, which owns its own state; asking it to unregister is
# best-effort and only meaningful when running for real on the real root.
if [ "$dry_run" -eq 0 ] && [ -z "$root" ]; then
    launchctl bootout "gui/$(id -u)/com.lightcode4.ferrite.helper" 2>/dev/null || true
fi

if [ "$json" -eq 1 ]; then
    printf '{"schema":1,"command":"uninstall","dry_run":%s,"root":"%s","removed":%s,"kept":%s,"items":[%s]}\n' \
        "$([ "$dry_run" -eq 1 ] && echo true || echo false)" "$root" "$removed" "$kept" "$report"
else
    [ -n "$report" ] || echo "uninstall: nothing of ours found under ${root:-/}"
    [ "$kept" -eq 0 ] || echo "uninstall: $kept path(s) could not be removed" >&2
fi

[ "$kept" -eq 0 ] || exit 1
exit 0
