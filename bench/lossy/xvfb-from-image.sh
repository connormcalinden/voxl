#!/bin/sh
# Takes Xvfb out of a container image that is already here, for a machine without it:
#   XVFB=$(bench/lossy/xvfb-from-image.sh <image> <empty folder>) node tests/quic-loss.mjs
set -e
mkdir -p "$2"
podman run --rm --pull never --network none --entrypoint sh "$1" -c '
	tar chf - /usr/bin/Xvfb $(ldd /usr/bin/Xvfb | grep -o "/[^ ]*" | sort -u) 2>/dev/null' |
	tar xf - -C "$2"
cat > "$2/Xvfb" <<EOF
#!/bin/sh
exec "$2/lib64/ld-linux-x86-64.so.2" --library-path "$2/lib/x86_64-linux-gnu" "$2/usr/bin/Xvfb" "\$@"
EOF
chmod +x "$2/Xvfb"
echo "$2/Xvfb"
