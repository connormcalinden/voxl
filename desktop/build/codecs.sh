#!/bin/bash
# Runs in the Containerfile's image: static x264 with patches/x264 for every desktop
# target, and the parity check of those patches on x86-64 and (emulated) ARM.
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

parity() { # compiler, runner, arch
	local v
	for v in stock linux; do
		"$1" -O2 -static /src/bench/x264_parity.c -I"/out/$v-$3/x264/include" \
			"/out/$v-$3/x264/lib/libx264.a" -lpthread -lm -o "/tmp/parity-$v-$3"
	done
	export runner=$2 arch=$3
	# Every case must give the same bytes in both builds. The timing at the end doesn't count.
	seq 0 22 | xargs -P 12 -I{} bash -c '
		run() { $runner "/tmp/parity-$1-$arch" {} | grep -oE "^[^ ]+|hash=[^ ]+|bytes=[0-9]+" | xargs; }
		a=$(run stock) b=$(run linux)
		[[ $a == *hash=* && $a == "$b" ]] || { echo "x264 patches change $arch output: $a / $b"; exit 1; }'
	echo "x264 patches: output identical to stock on $3"
}
parity gcc "" x86_64 & native=$!
parity aarch64-linux-gnu-gcc qemu-aarch64 aarch64
wait "$native"
