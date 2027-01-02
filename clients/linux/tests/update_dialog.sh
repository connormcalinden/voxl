#!/usr/bin/env bash
# Run under ./test-desktop.sh with the compiled voxl-client unit test binary.
set -euo pipefail
[[ $HOME == "${VOXL_TEST_ROOT:?run under test-desktop.sh}" && $WAYLAND_DISPLAY == voxl-test ]]
mkdir -p "$HOME/.local/bin"
cp "$1" "$HOME/.local/bin/voxl-client"
cat >"$HOME/.local/bin/voxl-client-update" <<'MOCK'
#!/usr/bin/env bash
set -eu
case $1 in
    status-json)
        enabled=false
        [[ ! -f $HOME/on ]] || enabled=true
        version=$VOXL_TEST_VERSION
        [[ ! -f $HOME/updated ]] || version=9.0.0
        printf '{"enabled":%s,"installed":"%s"}\n' "$enabled" "$version" ;;
    enable) touch "$HOME/on" ;;
    disable) rm "$HOME/on" ;;
    apply) touch "$HOME/updated" ;;
    *) exit 1 ;;
esac
MOCK
chmod +x "$HOME/.local/bin/voxl-client-update"
export VOXL_TEST_VERSION
VOXL_TEST_VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
exec "$HOME/.local/bin/voxl-client" --ignored ui::window::tests::selection_visibility_and_window_moves --exact
