#!/usr/bin/env bash
# A private KDE Wayland desktop. SIZE=1600x1000 SHOT=out.png SHOT_AFTER=2 (seconds).
#   ./test-desktop.sh target/debug/voxl-client
#   ./test-desktop.sh bash -c 'target/debug/voxl-client & sleep 2; voxl-input move 800 500 wait 50 click 272 key 30 scroll 15; sleep 1'
# voxl-input takes evdev codes. It needs cc, wayland-scanner and plasma-wayland-protocols.
set -eu
exec python3 "$(dirname "$0")/tests/desktop.py" "$@"
