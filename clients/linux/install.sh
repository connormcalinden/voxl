#!/usr/bin/env bash
# Install from a checkout after ./build.sh, or from the unpacked release.
set -euo pipefail
prefix=$(realpath -ms -- "${PREFIX:-$HOME/.local}")
cd "$(dirname "$0")"

id=dev.voxl.Client
bin=$prefix/bin/voxl-client
share=$prefix/share
theme=$share/icons/hicolor
icon=$theme/scalable/apps/$id.svg
symbolic=$theme/symbolic/apps/$id-symbolic.svg
desktop=$share/applications/$id.desktop
metainfo=$share/metainfo/$id.metainfo.xml

if [[ $# == 1 && $1 == --uninstall ]]; then
    rm -f -- "$bin" "$desktop" "$metainfo" "$icon" "$symbolic"
    touch -c "$theme"
    echo "Removed voxl-client from $prefix. Kept your settings and saved machines."
    exit 0
elif (( $# )); then
    echo "Usage: $0 [--uninstall]" >&2
    exit 2
fi

source_bin=./voxl-client
if [[ -f Cargo.toml ]]; then
    source_bin=${CARGO_TARGET_DIR:-target}/release/voxl-client
fi
if [[ ! -x $source_bin ]]; then
    echo "Missing $source_bin. Run ./build.sh first or unpack the release." >&2
    exit 1
fi

# Rename beside the destination. A running copy keeps the old executable until it quits.
tmp=
trap 'rm -f -- "$tmp"' EXIT
put() {
    local source=$1 dest=$2 mode=${3:-644}
    mkdir -p -- "${dest%/*}"
    tmp=$(mktemp -- "$dest.XXXXXX")
    if [[ $dest == "$desktop" ]]; then
        # A desktop session needn't have ~/.local/bin on PATH. Quote the executable
        # for Exec, then escape the backslashes for the desktop entry itself.
        local exe line launcher=
        exe=$(printf '%s' "$bin" | sed 's/["`$\\]/\\&/g; s/\\/\\\\/g; s/%/%%/g')
        # GIO checks the first word before expanding %% in unusual prefixes.
        if [[ $bin == *%* ]]; then launcher='env '; fi
        while IFS= read -r line; do
            case $line in
                Exec=voxl-client*) printf 'Exec=%s"%s"%s\n' "$launcher" "$exe" "${line#Exec=voxl-client}" ;;
                *) printf '%s\n' "$line" ;;
            esac
        done < "$source" > "$tmp"
    else
        cat -- "$source" > "$tmp"
    fi
    chmod "$mode" "$tmp"
    mv -fT -- "$tmp" "$dest"
}

put "$source_bin" "$bin" 755
put "data/app/$id.svg" "$icon"
put "data/app/$id-symbolic.svg" "$symbolic"
put "data/app/$id.metainfo.xml" "$metainfo"
put "data/app/$id.desktop" "$desktop"
touch -c "$theme"
echo "Installed $bin. Open voxl from the applications menu."
