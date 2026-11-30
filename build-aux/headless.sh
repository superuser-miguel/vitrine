#!/bin/sh
# Run an installed Vitrine on a display nobody is looking at, for screenshots
# and GUI checks (house rule: test windows never open on the user's screen).
#
# A Wayland client cannot choose which monitor it lands on, so the app is given
# a compositor of its own: mutter, headless, one virtual monitor, on a private
# session bus and runtime dir. Nothing is drawn anywhere. Adapted from
# Foresight's build-aux/selftest-headless.sh (same gotchas, same cleanup).
#
# Usage:
#   build-aux/headless.sh [--app ID] [--share DIR]... [--env K=V]... [--portal DIR] [--size WxH] [-- APP ARGS]
#
#   --app ID     the installed app to run; defaults to the release id (house
#                rule for tools that drive an installed app). For dev work pass
#                io.github.superuser_miguel.Vitrine.Devel
#   --share DIR  give the app this folder for the run (fixtures), read-write
#   --env K=V    set in the app's environment (VITRINE_SHOT=…, VITRINE_* hooks)
#   --portal DIR open this folder the way the file chooser hands one over: it
#                is exported through the document portal and the app gets
#                /run/user/<uid>/doc/<id>/<name> as its last argument, with no
#                other access to it. Do NOT --share the same folder. Helper
#                features must be checked this way (V-52): a real path proves
#                nothing about a folder the user picked.
#   APP ARGS     e.g. a folder to open
#
# Example (screenshot of a fixture folder with the dev build):
#   build-aux/headless.sh --app io.github.superuser_miguel.Vitrine.Devel \
#       --share "$PWD/target/fixtures" --share "$PWD/target/shots" \
#       --env VITRINE_SHOT="$PWD/target/shots/grid.png" -- "$PWD/target/fixtures"
# The screenshot is written by the sandboxed app, so its folder must be one of
# the --share folders (and exist); anywhere else the app exits 0 with no file.
#
# Exit status is the app's.
set -eu

HERE="$(cd "$(dirname "$0")/.." && pwd)"
APP=io.github.superuser_miguel.Vitrine
SIZE=1280x800
# One flatpak option per line, so folders and values may hold spaces.
NL="
"
FLAGS=""
PORTAL=""
while [ $# -gt 0 ]; do
    case "$1" in
        --app) APP="$2"; shift 2 ;;
        --share) FLAGS="$FLAGS--filesystem=$2$NL"; shift 2 ;;
        --env) FLAGS="$FLAGS--env=$2$NL"; shift 2 ;;
        --portal) PORTAL="$2"; shift 2 ;;
        --size) SIZE="$2"; shift 2 ;;
        --) shift; break ;;
        *) echo "unknown option $1 (see the header of $0)" >&2; exit 2 ;;
    esac
done
command -v mutter >/dev/null || { echo "mutter not found" >&2; exit 1; }
flatpak info "$APP" >/dev/null 2>&1 || { echo "$APP is not installed" >&2; exit 1; }

# The runtime dir has to be SHORT: flatpak's session helper puts a p11-kit
# socket at <runtime>/.flatpak-helper/pkcs11-flatpak-<pid>, and a Unix socket
# path over 107 bytes cannot be bound. Under target/ it was 110 and the app
# died with "bwrap: Can't find source path …pkcs11-flatpak-…".
WORK="$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/vitrine-hl.XXXXXX")"
mkdir -p "$WORK/run"
chmod 700 "$WORK/run"
# The private session bus starts a document portal and gvfs, which FUSE-mount
# under the runtime dir and are still letting go when the session ends:
# unmount what is left, retry the removal, and never let this decide the status.
cleanup() {
    for mount in "$WORK/run/doc" "$WORK/run/gvfs"; do
        fusermount3 -uz "$mount" 2>/dev/null || true
    done
    n=0
    until rm -rf "$WORK" 2>/dev/null || [ "$n" -ge 30 ]; do
        n=$((n + 1))
        sleep 0.1
    done
}
trap cleanup EXIT

export XDG_RUNTIME_DIR="$WORK/run"
printf '%s' "$FLAGS" >"$WORK/flags"
export HEADLESS_FLAGS="$WORK/flags" HEADLESS_SIZE="$SIZE" HEADLESS_PORTAL="$PORTAL"
unset DISPLAY WAYLAND_DISPLAY

# Not `exec`: the trap has to outlive the run.
status=0
# shellcheck disable=SC2016  # expanded by the inner shell, on purpose
dbus-run-session -- sh -c '
    mutter --headless --no-x11 --wayland-display=vitrine-headless \
        --virtual-monitor "$HEADLESS_SIZE" >"$XDG_RUNTIME_DIR/mutter.log" 2>&1 &
    compositor=$!
    n=0
    while [ ! -S "$XDG_RUNTIME_DIR/vitrine-headless" ]; do
        n=$((n + 1))
        if [ "$n" -gt 100 ] || ! kill -0 "$compositor" 2>/dev/null; then
            echo "the headless compositor did not start:" >&2
            cat "$XDG_RUNTIME_DIR/mutter.log" >&2
            exit 1
        fi
        sleep 0.1
    done
    status=0
    # --portal: export the folder to the app on the document portal of this session
    # and hand over the path the app sees. (`flatpak run --file-forwarding`
    # would do the export too, but with a private runtime dir it passes the
    # host-side path, which does not exist inside the sandbox.)
    if [ -n "$HEADLESS_PORTAL" ]; then
        exported=$(flatpak document-export --app="$1" -r -w -d "$HEADLESS_PORTAL") || {
            echo "could not export $HEADLESS_PORTAL through the document portal" >&2
            exit 1
        }
        id=$(basename "$(dirname "$exported")")
        set -- "$@" "/run/user/$(id -u)/doc/$id/$(basename "$HEADLESS_PORTAL")"
    fi
    # "$@" is the app id and its arguments; put the per-run options in front.
    count=$#
    while IFS= read -r flag; do set -- "$@" "$flag"; done <"$HEADLESS_FLAGS"
    while [ "$count" -gt 0 ]; do
        first=$1
        shift
        set -- "$@" "$first"
        count=$((count - 1))
    done
    WAYLAND_DISPLAY=vitrine-headless flatpak run --nosocket=x11 --nosocket=fallback-x11 --no-a11y-bus \
        --env=GDK_BACKEND=wayland --env=GTK_A11Y=none "$@" || status=$?
    kill "$compositor" 2>/dev/null
    wait "$compositor" 2>/dev/null
    exit "$status"
' headless "$APP" "$@" || status=$?
exit "$status"
