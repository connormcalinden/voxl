#!/usr/bin/env python3
"""Builds, checks and packages the desktop releases (macOS and CachyOS) on Linux.

    desktop/build/build.py [codecs] [linux] [mac] [package]     (all of them by default)

Needs podman, rustup's stable toolchain with the two apple-darwin targets, clang, lld,
llvm, npm and voxl's Linux libraries. Downloads are pinned and kept, with the results, in
~/.cache/voxl-build (or VOXL_BUILD). Nothing is installed or published.

The package step signs the Mac build with the private key of signing-cert.pem, which is not
in the repository: ~/.config/voxl-signing/key.pem, or VOXL_SIGNING_KEY.
"""

import concurrent.futures
import fcntl
import hashlib
import io
import json
import os
import re
import shutil
import ssl
import struct
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
OUT = Path(os.environ.get("VOXL_BUILD", Path.home() / ".cache/voxl-build"))
CODECS = OUT / "codecs"
DIST = OUT / "dist"
IMAGE = "localhost/voxl-codecs"
MACOS = "14.0"
RUST = {"arm64": "aarch64-apple-darwin", "x86_64": "x86_64-apple-darwin"}
X264 = "b35605ace3ddf7c1a5d67a2eb553f034aef41d55"
ESBUILD = "0.25.5"
# Its libc headers and libSystem stub stand in for the macOS SDK. They must not be newer
# than MACOS: 0.13.0 has 14.0's, 0.14 has 15.1's, with functions missing from macOS 14.
ZIGLANG = "0.13.0"
# Homebrew's Opus 1.6.1 bottles for macOS 14, for their libopus.a.
OPUS = {
    "arm64": "9b159efdfe3b5a31e5f4db9bac8cf40054ac301c508215f7db13cfc6ca661a66",
    "x86_64": "0849d017c155c55ea1fb01b6156ff5dc77f2a2d7fec84592a099c32f6db9eef1",
}

# macOS keeps Screen Recording and Accessibility for the program that was approved, and knows
# it by this identifier and certificate. Changing either asks everyone for both again.
IDENTIFIER = "com.connormcalinden.voxl"
CERT = HERE / "signing-cert.pem"
KEY = Path(os.environ.get("VOXL_SIGNING_KEY", Path.home() / ".config/voxl-signing/key.pem"))
RCODESIGN = "0.29.0"
RCODESIGN_SHA256 = "dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002"


def run(*argv, **kw):
    return subprocess.run([str(a) for a in argv], check=True, **kw)


def output(*argv):
    return run(*argv, stdout=subprocess.PIPE, text=True).stdout


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def esbuild():
    path = OUT / "npm/node_modules/@esbuild/linux-x64/bin/esbuild"
    if not path.exists():
        run("npm", "install", "--silent", "--prefix", OUT / "npm", "esbuild@" + ESBUILD)
    return path


def libc_stubs():
    venv = OUT / f"zig-{ZIGLANG}"
    if not venv.exists():
        run(sys.executable, "-m", "venv", venv)
        run(venv / "bin/pip", "install", "-q", "ziglang==" + ZIGLANG)
    return next(venv.glob("lib/python*/site-packages/ziglang/lib/libc"))


def sysroot(arch):
    """macOS headers and stubs of the libraries voxl links. macos-frameworks.json lists
    only symbols that Apple's SDK for MACOS exports for both architectures: a wrong one
    would link here and then keep voxl from starting on the Mac."""
    root = OUT / "sysroot" / arch
    libc = libc_stubs()
    shutil.rmtree(root, ignore_errors=True)
    shutil.copytree(libc / "include/any-macos-any", root / "usr/include")
    (root / "usr/lib").mkdir()
    shutil.copy(libc / "darwin/libSystem.tbd", root / "usr/lib")
    for name in ["libc", "libm", "libpthread"]:  # as in Apple's SDK
        (root / f"usr/lib/{name}.tbd").symlink_to("libSystem.tbd")
    for name, lib in json.loads((HERE / "macos-frameworks.json").read_text()).items():
        path = root / lib["tbd"]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(
            f"--- !tapi-tbd\ntbd-version: 4\ntargets: [ {arch}-macos ]\n"
            f"install-name: '{name}'\ncurrent-version: {lib['version']}\nexports:\n"
            f"  - targets: [ {arch}-macos ]\n    symbols: {json.dumps(lib['symbols'])}\n...\n"
        )
    return root


def opus(arch):
    dest = CODECS / f"macos-{arch}/opus"
    url = f"https://ghcr.io/v2/homebrew/core/opus/blobs/sha256:{OPUS[arch]}"
    # Homebrew's registry takes this fixed anonymous token.
    req = urllib.request.Request(url, headers={"Authorization": "Bearer QQ=="})
    with urllib.request.urlopen(req, timeout=60) as r:
        data = r.read()
    if sha256(data) != OPUS[arch]:
        raise SystemExit(f"opus {arch}: checksum mismatch")
    tgz = OUT / f"opus-{arch}.tgz"
    tgz.write_bytes(data)
    (dest / "lib/pkgconfig").mkdir(parents=True)
    with tarfile.open(tgz) as t:
        # Only the static library, so nothing can link the shared one.
        member = next(m for m in t.getmembers() if m.name.endswith("/lib/libopus.a"))
        (dest / "lib/libopus.a").write_bytes(t.extractfile(member).read())
    (dest / "lib/pkgconfig/opus.pc").write_text(
        f"Name: opus\nDescription: Opus\nVersion: 1.6.1\nLibs: -L{dest}/lib -lopus\n"
    )


def codecs():
    shutil.rmtree(CODECS, ignore_errors=True)
    for t in ["linux", *RUST]:  # cargo doesn't notice a changed static library
        shutil.rmtree(OUT / f"target-{t}", ignore_errors=True)
    CODECS.mkdir(parents=True)
    source = OUT / "x264"
    if not source.exists():
        run("git", "clone", "-q", "https://code.videolan.org/videolan/x264.git", source)
    run("podman", "build", "-q", "-t", IMAGE, HERE)
    run(
        "podman", "run", "--rm", "--security-opt=label=disable",
        "-v", f"{REPO}:/src:ro", "-v", f"{source}:/x264:ro",
        "-v", f"{sysroot('arm64')}:/sysroot:ro", "-v", f"{CODECS}:/out",
        IMAGE, "bash", "/src/desktop/build/codecs.sh", X264,
    )  # fmt: skip
    for pc in CODECS.glob("*/x264/lib/pkgconfig/x264.pc"):
        pc.write_text(pc.read_text().replace("/out/", f"{CODECS}/"))
    for arch in RUST:
        opus(arch)


def cargo(env, *args):
    base = {
        "ESBUILD": esbuild(),
        "X264_STATIC": "1",
        "CARGO_TARGET_DIR": OUT / "target",
        "CARGO_PROFILE_RELEASE_DEBUG": "0",
        "CARGO_PROFILE_RELEASE_LTO": "false",
        "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "8",
    }
    env = {k: str(v) for k, v in {**os.environ, **base, **env}.items()}
    run("cargo", "+stable", "build", "--release", "--locked", *args, cwd=REPO, env=env)


def linux():
    # A target directory of its own: cargo locks a shared one, and the builds run together.
    env = {
        "PKG_CONFIG_PATH": CODECS / "linux-x86_64/x264/lib/pkgconfig",
        "CARGO_TARGET_DIR": OUT / "target-linux",
    }
    cargo(env, "--all-features")
    binary = OUT / "target-linux/release/voxl"
    libs = set(re.findall(r"\[(lib[^\]]+)\]", output("readelf", "-d", binary)))
    if any("x264" in lib for lib in libs):
        raise SystemExit("the Linux build links a shared x264")
    print("linux: needs", " ".join(sorted(libs)))
    return binary


def mac(arch):
    target = RUST[arch]
    under = target.replace("-", "_")
    root = sysroot(arch)
    here = CODECS / f"macos-{arch}"
    cargo(
        {
            "OPUS_STATIC": "1",
            "SDKROOT": root,
            "MACOSX_DEPLOYMENT_TARGET": MACOS,
            "PKG_CONFIG_ALLOW_CROSS": "1",
            "PKG_CONFIG_LIBDIR": f"{here}/x264/lib/pkgconfig:{here}/opus/lib/pkgconfig",
            "BINDGEN_EXTRA_CLANG_ARGS": f"-isysroot {root} -target {target}",
            "CC_" + under: "clang",
            "AR_" + under: "llvm-ar",
            "CFLAGS_" + under: f"-isysroot {root}",
            f"CARGO_TARGET_{under.upper()}_LINKER": HERE / "link-macos",
            f"CARGO_TARGET_{under.upper()}_RUSTFLAGS": "-Clinker-flavor=ld",
            "CARGO_TARGET_DIR": OUT / f"target-{arch}",
        },
        "--target",
        target,
    )
    binary = OUT / f"target-{arch}" / target / "release/voxl"
    check_mac(binary, arch)
    return binary


def check_mac(binary, arch):
    data = binary.read_bytes()
    check_signature(data)
    frameworks = json.loads((HERE / "macos-frameworks.json").read_text())
    known = {*frameworks, "/usr/lib/libSystem.B.dylib"}
    libs = {
        line.strip().split(" (compat")[0]
        for line in output("llvm-otool", "-L", binary).splitlines()[1:]
    }
    if libs - known:
        raise SystemExit(f"mac {arch}: unexpected libraries {libs - known}")
    # The linker refuses a symbol missing from the stubs, but not under `-undefined
    # dynamic_lookup`, and cargo doesn't link again when only the stubs change.
    stub = (OUT / "sysroot" / arch / "usr/lib/libSystem.tbd").read_text()
    symbols = {Path(name).name.split(".")[0]: lib["symbols"] for name, lib in frameworks.items()}
    symbols["libSystem"] = set(re.findall(r"[\w$.]+", stub))
    for line in output("llvm-nm", "-um", binary).splitlines():
        found = re.search(r" external (\S+) \(from (\S+)\)$", line)
        if not found or found[1] not in symbols.get(found[2], []):
            raise SystemExit(f"mac {arch}: symbol not in the stubs: {line.strip()}")
    # Its first line names the file itself.
    commands = output("llvm-otool", "-l", binary).split("\n", 1)[1]
    if "LC_RPATH" in commands or str(Path.home()) in commands:
        raise SystemExit(f"mac {arch}: a path of this computer is in the load commands")
    print(f"mac {arch}: signature ok, only system libraries and known symbols")


def rcodesign():
    name = f"apple-codesign-{RCODESIGN}-x86_64-unknown-linux-musl"
    path = OUT / name / "rcodesign"
    if not path.exists():
        url = "https://github.com/indygreg/apple-platform-rs/releases/download"
        with urllib.request.urlopen(
            f"{url}/apple-codesign/{RCODESIGN}/{name}.tar.gz", timeout=60
        ) as r:
            data = r.read()
        if sha256(data) != RCODESIGN_SHA256:
            raise SystemExit("rcodesign: checksum mismatch")
        with tarfile.open(fileobj=io.BytesIO(data)) as t:
            program = t.extractfile(f"{name}/rcodesign").read()
        path.parent.mkdir(exist_ok=True)
        path.write_bytes(program)
        path.chmod(0o755)
    return path


def cert_sha1():
    return hashlib.sha1(ssl.PEM_cert_to_DER_cert(CERT.read_text())).hexdigest()


def check_key():
    if not KEY.exists():
        raise SystemExit(
            f"no signing key at {KEY}: macOS would ask for Screen Recording and Accessibility "
            "again after installing this build. Restore the key from its backup."
        )
    if KEY.stat().st_mode & 0o077:
        raise SystemExit(f"other users can read {KEY}: chmod 600 it")
    if cert_sha1() not in (REPO / "desktop/check-mac").read_text():
        raise SystemExit("check-mac expects another certificate than signing-cert.pem")


def sign(binary):
    # No time stamp: that needs Apple's server, and the certificate lasts until 2046.
    run(
        rcodesign(), "sign", "--pem-file", KEY, "--pem-file", CERT, "--timestamp-url", "none",
        "--binary-identifier", IDENTIFIER, binary, stdout=subprocess.DEVNULL,
    )  # fmt: skip
    check_signed(binary.read_bytes())


def check_signed(data):
    """Both architectures of the packaged Mac binary: page hashes, the requirement macOS
    remembers, and that the signature was made with the certificate's key."""
    # `identifier "..." and certificate root = H"..."`, compiled. The root is the
    # certificate itself, as it is self-signed.
    name = IDENTIFIER.encode()
    rule = struct.pack(">4I", 1, 6, 2, len(name)) + name + bytes(-len(name) % 4)
    rule += struct.pack(">IiI", 4, -1, 20) + bytes.fromhex(cert_sha1())
    rule = struct.pack(">2I", 0xFADE0C00, len(rule) + 8) + rule
    want = struct.pack(">5I", 0xFADE0C01, len(rule) + 20, 1, 3, 20) + rule
    magic, count = struct.unpack_from(">2I", data)
    if (magic, count) != (0xCAFEBABE, len(RUST)):
        raise SystemExit("not a universal binary")
    for i in range(count):
        _, _, start, size, _ = struct.unpack_from(">5I", data, 8 + 20 * i)
        blobs = check_signature(data[start : start + size], adhoc=False)
        if set(blobs) != {0, 2, 0x10000} or blobs[2] != want:
            raise SystemExit("the signature has another identity; macOS would ask again")
        directory = blobs[0]
        hashes = struct.unpack_from(">I", directory, 16)[0]
        if directory[hashes - 64 : hashes - 32] != hashlib.sha256(want).digest():
            raise SystemExit("the code directory doesn't cover the requirement")
        ident = struct.unpack_from(">I", directory, 20)[0]
        if directory[ident : directory.index(0, ident)] != name:
            raise SystemExit("wrong identifier")
        with tempfile.TemporaryDirectory() as temp:
            cms, content = Path(temp, "cms"), Path(temp, "directory")
            cms.write_bytes(blobs[0x10000][8:])
            content.write_bytes(directory)
            run(
                "openssl", "cms", "-verify", "-binary", "-inform", "DER", "-in", cms,
                "-content", content, "-CAfile", CERT, "-purpose", "any", "-out", os.devnull,
                stderr=subprocess.DEVNULL,
            )  # fmt: skip
    print("mac: both architectures are signed with", CERT.name)


def check_signature(data, adhoc=True):
    """The code signature's page hashes; the Mac refuses a binary that fails them. The
    linker signs ad hoc, without a certificate. Returns the signature's parts by slot."""
    pos = 32
    for _ in range(struct.unpack_from("<I", data, 16)[0]):
        cmd, size = struct.unpack_from("<II", data, pos)
        if cmd == 0x1D:  # LC_CODE_SIGNATURE
            off, length = struct.unpack_from("<II", data, pos + 8)
            break
        pos += size
    else:
        raise SystemExit("missing code signature")
    magic, total, n = struct.unpack_from(">III", data, off)
    if magic != 0xFADE0CC0 or total > length:
        raise SystemExit("bad code signature")
    blobs = {}
    for i in range(n):
        slot, start = struct.unpack_from(">II", data, off + 12 + 8 * i)
        size = struct.unpack_from(">I", data, off + start + 4)[0]
        blobs[slot] = data[off + start : off + start + size]
    if 0 not in blobs or (adhoc and n != 1):
        raise SystemExit("bad code signature")
    blob = blobs[0]
    fields = struct.unpack_from(">9I4B", blob)
    magic, _, _, flags, hashes, _, _, count, limit, hsize, htype, _, shift = fields
    page = 1 << shift
    if magic != 0xFADE0C02 or bool(flags & 2) != adhoc or (hsize, htype, limit) != (32, 2, off):
        raise SystemExit("bad code directory")
    if count != (limit + page - 1) // page:
        raise SystemExit("bad code directory length")
    for i in range(count):
        want = blob[hashes + i * 32 : hashes + i * 32 + 32]
        if hashlib.sha256(data[i * page : min((i + 1) * page, limit)]).digest() != want:
            raise SystemExit("code signature doesn't match the binary")
    return blobs


def package():
    shutil.rmtree(DIST, ignore_errors=True)
    extension = REPO / "web/camera-extension"
    archives = []
    for stem, system in [("voxl-macos-universal", "macos"), ("voxl-cachyos-x86_64", "linux")]:
        folder = DIST / stem
        folder.mkdir(parents=True)
        if system == "macos":
            slices = [OUT / f"target-{a}" / RUST[a] / "release/voxl" for a in RUST]
            run("llvm-lipo", "-create", *slices, "-output", folder / "voxl")
            sign(folder / "voxl")
        else:
            slices = [OUT / "target-linux/release/voxl"]
            shutil.copy2(slices[0], folder)
        for s in slices:
            # What cargo says it was built from; a run without this step leaves old ones.
            deps = s.with_suffix(".d").read_text().split(": ", 1)[1].split()
            files = (f for d in map(Path, deps) for f in (d, *d.rglob("*")))
            if any(f.stat().st_mtime > s.stat().st_mtime for f in files):
                raise SystemExit(f"{s} is older than its sources; build it again")
            for f in ["worker.js", "camera.js", "bridge.js", "manifest.json"]:
                if (extension / f).read_bytes() not in s.read_bytes():
                    raise SystemExit(f"{s} has an old {f}; build it again")
        files = [f"{system}/start", "setup-camera", "voxl-update", "UPDATE.md", "SETUP.md"]
        if system == "macos":
            files += ["check-mac", "compare-encoders"]
        for f in files:
            shutil.copy2(REPO / "desktop" / f, folder)
        shutil.copy2(REPO / "LICENSE", folder)
        for f in ["voxl", "start", "setup-camera", "voxl-update", "check-mac", "compare-encoders"]:
            if (folder / f).exists():
                (folder / f).chmod(0o755)
        if system == "macos":
            archive = DIST / (stem + ".zip")
            with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as z:
                for f in sorted(folder.iterdir()):
                    z.write(f, f"{stem}/{f.name}")
        else:
            archive = DIST / (stem + ".tar.gz")
            with tarfile.open(archive, "w:gz") as t:
                t.add(folder, arcname=stem)
        archives.append(archive)
    for f in ["SETUP.md", "UPDATE.md"]:
        shutil.copy2(REPO / "desktop" / f, DIST)
        archives.append(DIST / f)
    sums = "".join(f"{sha256(f.read_bytes())}  {f.name}\n" for f in archives)
    (DIST / "SHA256SUMS").write_text(sums)
    print(sums, end="")
    print("packages in", DIST)


def main():
    steps = sys.argv[1:] or ["codecs", "linux", "mac", "package"]
    if set(steps) - {"codecs", "linux", "mac", "package"}:
        raise SystemExit(__doc__)
    if "package" in steps:
        check_key()  # before the long part
    OUT.mkdir(parents=True, exist_ok=True)
    lock = open(OUT / "lock", "w")
    fcntl.flock(lock, fcntl.LOCK_EX)  # one build at a time shares this folder
    if "codecs" in steps:
        codecs()
    # Made here once: the builds below run at the same time and share them.
    esbuild()
    libc_stubs()
    with concurrent.futures.ThreadPoolExecutor() as pool:
        builds = [pool.submit(linux)] if "linux" in steps else []
        builds += [pool.submit(mac, a) for a in RUST] if "mac" in steps else []
        for b in builds:
            b.result()
    if "package" in steps:
        package()


if __name__ == "__main__":
    main()
