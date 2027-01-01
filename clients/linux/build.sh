#!/usr/bin/env bash
# Run from a checkout. The archive also works without Cargo or the source tree.
set -euo pipefail
cd "$(dirname "$0")"

cargo build --locked --release --bin voxl-client

out=dist/voxl-client
mkdir -p "$out/data/app"
install -m755 "${CARGO_TARGET_DIR:-target}/release/voxl-client" install.sh "$out/"
install -m644 README.md ../../LICENSE "$out/"
install -m644 data/app/dev.voxl.Client* "$out/data/app/"
tar -C dist -czf "$out.tar.gz" voxl-client
echo "Built $PWD/$out and $out.tar.gz"
