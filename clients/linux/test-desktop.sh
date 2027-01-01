#!/usr/bin/env bash
# Runs a command on a private virtual KDE Wayland desktop: its own display, D-Bus session,
# runtime folder and settings. Never the user's screen, clipboard, sound or passwords.
#   ./test-desktop.sh target/debug/voxl-client
# SIZE=1920x1080 changes the desktop's size. SHOT=out.png takes a picture after SHOT_AFTER
# seconds (default 5) if spectacle can.
set -euo pipefail
root=$(mktemp -d "${TMPDIR:-/tmp}/voxl-desktop.XXXXXX")
trap 'rm -rf "$root"' EXIT
mkdir -m 700 "$root"/{run,config,data,cache,state}
size=${SIZE:-1600x1000}
extra=()
for name in GSK_RENDERER LIBVA_DRIVER_NAME GTK_DEBUG GDK_DEBUG WAYLAND_DEBUG; do
    [ -n "${!name:-}" ] && extra+=("$name=${!name}")
done
for name in $(compgen -e VOXL_ || true); do extra+=("$name=${!name}"); done
export VOXL_TEST_ROOT=$root
env -i PATH="$PATH" HOME="$HOME" LANG="${LANG:-C.UTF-8}" TERM=dumb \
    XDG_RUNTIME_DIR="$root/run" XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data" \
    XDG_CACHE_HOME="$root/cache" XDG_STATE_HOME="$root/state" XDG_CURRENT_DESKTOP=KDE \
    VOXL_TEST_ROOT="$root" RUST_LOG="${RUST_LOG:-info}" GDK_BACKEND=wayland \
    KWIN_SCREENSHOT_NO_PERMISSION_CHECKS=1 KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 \
    SHOT="${SHOT:-}" SHOT_AFTER="${SHOT_AFTER:-5}" GTK_A11Y=none "${extra[@]}" \
    dbus-run-session -- kwin_wayland --virtual --no-lockscreen --no-global-shortcuts \
    --width "${size%x*}" --height "${size#*x}" --socket voxl-test --exit-with-session "$(
        script=$root/session.sh
        {
            echo '#!/usr/bin/env bash'
            echo 'if [ -n "$SHOT" ]; then (sleep "$SHOT_AFTER"; spectacle -b -n -f -o "$SHOT") & fi'
            printf 'exec'; printf ' %q' "$@"; echo
        } >"$script"
        chmod +x "$script"; echo "$script"
    )"
