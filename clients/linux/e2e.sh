#!/usr/bin/env bash
# ./e2e.sh [fake-server options, e.g. --tls --size 2560x1440 --fps 60]
# ./e2e.sh --real   # Xvfb, Python GTK 3, VOXL_SERVER or ../../target/debug/voxl
# VOXL_FETCH_XVFB=1 extracts Xvfb from the Arch extra package if absent.
# Requires test-desktop.sh's tools, wl-clipboard, Spectacle and Python Pillow.
# SHOT=out.png keeps the checked picture. VOXL_CLIENT selects a prebuilt binary.
set -euo pipefail
if [[ -n ${SHOT:-} ]]; then
    VOXL_E2E_SHOT=$(realpath -m "$SHOT")
    export VOXL_E2E_SHOT
    unset SHOT
fi
cd "$(dirname "$0")"
if [[ -z ${VOXL_CLIENT:-} ]]; then
    cargo build -q --bins --example fake-server
elif [[ ${1:-} != --real ]]; then
    cargo build -q --example fake-server
fi
export VOXL_TEST_SECRETS=memory
exec ./test-desktop.sh python3 tests/e2e.py "$@"
