#!/usr/bin/env bash
# Run from clients/linux. Only the policy profile is needed to link the two
# generated sources. Do not start WirePlumber's hardware monitors here.
set -euo pipefail
if [[ ${1:-} != inside ]]; then
    cargo build -p voxl-client-core --example fake-server
    binary=$(cargo test -p voxl-client --no-run --message-format=json | python3 -c '
import json,sys
print(next(o["executable"] for o in map(json.loads,sys.stdin)
           if o.get("executable") and o["target"]["name"]=="voxl-client"))')
    exec ./test-desktop.sh bash "$0" inside "$binary"
fi

test "$HOME" = "$VOXL_TEST_ROOT"
test "$XDG_RUNTIME_DIR" = "$HOME/run"
mkdir -p "$XDG_CONFIG_HOME/pipewire/pipewire.conf.d"
cat > "$XDG_CONFIG_HOME/pipewire/pipewire.conf.d/test.conf" <<'CONF'
context.spa-libs = {
    videotestsrc = videotestsrc/libspa-videotestsrc
    audiotestsrc = audiotestsrc/libspa-audiotestsrc
}
context.objects = [
    { factory = spa-node-factory args = { factory.name = videotestsrc node.name = voxl-test-camera node.description = "Test Camera" media.class = Video/Source node.param.Props = { patternType = 1 } } }
    { factory = adapter args = { factory.name = audiotestsrc node.name = voxl-test-audio node.description = "Test Audio" media.class = Audio/Source node.param.Props = { live = true } } }
]
CONF
pipewire >"$HOME/pw.log" 2>&1 &
sleep .4
wireplumber -p policy >"$HOME/wp.log" 2>&1 &
sleep .7


target/debug/examples/fake-server --offers --fixture >"$HOME/server.log" &
for i in {1..100}; do
    test -s "$HOME/server.log" && break
    sleep .06
done
VOXL_TEST_SERVER=$(head -1 "$HOME/server.log")
export VOXL_TEST_SERVER
G_DEBUG=fatal-criticals timeout 25 "$2" --ignored private_pipewire --test-threads=1
grep -q '"binary":18' "$HOME/server.log"
grep -q '"binary":20' "$HOME/server.log"
