#!/usr/bin/env bash
# Run from a checkout. The archive also works without Cargo or the source tree.
set -euo pipefail
cd "$(dirname "$0")"

if (( $# > 1 )) || [[ $# == 1 && $1 != --sign ]]; then
    echo "Usage: $0 [--sign]" >&2
    exit 2
fi

cargo build --locked --release --bin voxl-client

out=dist/voxl-client
mkdir -p "$out/data/app"
install -m755 "${CARGO_TARGET_DIR:-target}/release/voxl-client" install.sh voxl-client-update "$out/"
install -m644 README.md ../../LICENSE "$out/"
assets=(data/app/dev.voxl.Client{.desktop,.metainfo.xml,.svg,-symbolic.svg})
install -m644 "${assets[@]}" "$out/data/app/"
# Only ship these files, even if there's something else in the output folder.
tar --owner=0 --group=0 --numeric-owner -C dist -czf "$out.tar.gz" voxl-client/{voxl-client,voxl-client-update,install.sh,README.md,LICENSE} "${assets[@]/#/voxl-client/}"
echo "Built $PWD/$out and $out.tar.gz"

if [[ ${1:-} == --sign ]]; then
    cd dist
    package=voxl-client-cachyos-x86_64.tar.gz
    key=$HOME/.config/voxl-signing/linux-client.pem
    version=$(voxl-client/voxl-client --version)
    [[ $version =~ ^voxl-client\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]]
    tag=linux-client-v${BASH_REMATCH[1]}
    cp voxl-client.tar.gz "$package"
    { echo "# $tag"; sha256sum "$package"; } >SHA256SUMS
    openssl pkeyutl -sign -inkey "$key" -rawin -in SHA256SUMS -out SHA256SUMS.sig
    # Catch a mismatched release key before publishing.
    python3 -I - <<'PY'
from pathlib import Path
import runpy
import tempfile
verify = runpy.run_path("voxl-client/voxl-client-update")["verify"]
with tempfile.TemporaryDirectory() as folder:
    verify(Path(folder), Path("SHA256SUMS").read_bytes(), Path("SHA256SUMS.sig").read_bytes())
PY
    echo "Signed $tag. Publish $package, SHA256SUMS and SHA256SUMS.sig with --latest=false."
fi
