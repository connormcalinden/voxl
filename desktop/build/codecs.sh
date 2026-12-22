#!/bin/bash
# Runs in the Containerfile's image: static x264 with patches/x264 for every desktop
# target, and the check of those patches (bench/x264_parity.c) on x86-64 and (emulated) ARM.
# /src: the repository, /x264: a clone of x264, /sysroot: macOS headers, /out: results.
set -euo pipefail
commit=$1
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'

build() { # name, patched?, configure arguments...
	local name=$1 patched=$2 dir=/tmp/$1
	shift 2
	git clone -q /x264 "$dir" && cd "$dir" && git checkout -q "$commit"
	# The version string goes into the stream; without .git it's the same for all.
	rm -rf .git
	if [ "$patched" = yes ]; then
		for p in /src/patches/x264/*.patch; do patch -p1 -s <"$p"; done
	fi
	"$@" ./configure --prefix="/out/$name/x264" --enable-static --enable-pic --disable-cli \
		--disable-opencl $target >/tmp/$name.log 2>&1 && make -j6 >>/tmp/$name.log 2>&1 &&
		make install >>/tmp/$name.log 2>&1 || { tail -n 30 "/tmp/$name.log"; tail -n 20 config.log; return 1; }
}
mac() { # arch, clang target
	local cc="clang -target $2-apple-macos14.0 -isysroot /sysroot -fuse-ld=lld"
	target="--host=$2-apple-darwin --sysroot=/sysroot"
	build "macos-$1" yes env CC="$cc" AR="llvm-ar" RANLIB=llvm-ranlib STRIP=llvm-strip
}
linux() { target=$3 build "$1" "$2" env; }
arm="--host=aarch64-linux --cross-prefix=aarch64-linux-gnu-"

jobs=()
linux linux-x86_64 yes "" & jobs+=($!)
linux stock-x86_64 no "" & jobs+=($!)
linux linux-aarch64 yes "$arm" & jobs+=($!)
linux stock-aarch64 no "$arm" & jobs+=($!)
mac arm64 aarch64 & jobs+=($!)
mac x86_64 x86_64 & jobs+=($!)
for j in "${jobs[@]}"; do wait "$j"; done

gcc -O2 /src/bench/x264_decode.c -lopenh264 -o /tmp/x264_decode
parity() { # compiler, runner, arch
	local v
	for v in stock linux; do
		"$1" -O2 -static /src/bench/x264_parity.c -I"/out/$v-$3/x264/include" \
			"/out/$v-$3/x264/lib/libx264.a" -lpthread -lm -o "/tmp/parity-$v-$3"
	done
	export runner=$2 arch=$3
	# Every stream must decode to what the encoder reconstructed, and be the same bytes in both
	# builds, or for a "free" case (x264_parity.c) of about the same size.
	seq 0 $(($(grep -c '^    run' /src/bench/x264_parity.c) - 1)) | xargs -P 12 -I{} bash -c '
		stream=/tmp/$arch-{}.h264
		field() { grep -oE "$1=[0-9a-f]+" <<<"$2" | cut -d= -f2; }
		fail() { echo "x264 patches on $arch: $1: $a / $b"; exit 1; }
		a=$($runner "/tmp/parity-stock-$arch" {})
		b=$(STREAM=$stream $runner "/tmp/parity-linux-$arch" {}) || fail "the encoder failed"
		decoded=$(/tmp/x264_decode "$stream") || fail "the stream does not decode"
		rm -f "$stream"
		[[ -n $(field recon "$b") && $(field recon "$decoded") == $(field recon "$b") ]] ||
			fail "decoded pictures are not the encoded ones"
		if [[ $b == *" free "* ]]; then
			was=$(field bytes "$a") is=$(field bytes "$b")
			((is * 100 < was * 120 && is * 100 > was * 80)) || fail "size"
		else
			[[ -n $(field hash "$a") && $(field hash "$a") == $(field hash "$b") ]] || fail "output"
		fi'
	echo "x264 patches: output identical to stock and decodes on $3"
}
parity gcc "" x86_64 & native=$!
parity aarch64-linux-gnu-gcc qemu-aarch64 aarch64
wait "$native"
