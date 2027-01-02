#!/usr/bin/env bash
# Run from a checkout. The archive also works without Cargo or the source tree.
set -euo pipefail
cd "$(dirname "$0")"

cargo build --locked --release --bin voxl-client

out=dist/voxl-client
mkdir -p "$out/data/app"
install -m755 "${CARGO_TARGET_DIR:-target}/release/voxl-client" install.sh "$out/"
install -m644 README.md ../../LICENSE "$out/"
assets=(data/app/dev.voxl.Client{.desktop,.metainfo.xml,.svg,-symbolic.svg})
install -m644 "${assets[@]}" "$out/data/app/"
# Only ship these files, even if there's something else in the output folder.
tar --owner=0 --group=0 --numeric-owner -C dist -czf "$out.tar.gz" voxl-client/{voxl-client,install.sh,README.md,LICENSE} "${assets[@]/#/voxl-client/}"
echo "Built $PWD/$out and $out.tar.gz"
