"""Drive the actual client from inside test-desktop.sh, including its clipboard."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import select
import shutil
import socket
import struct
import subprocess as sp
import sys
import time
from urllib.request import urlopen
import uuid

from PIL import Image

root = Path(os.environ["VOXL_TEST_ROOT"])
assert os.environ["WAYLAND_DISPLAY"] == "voxl-test"
assert os.environ["XDG_RUNTIME_DIR"] == str(root / "run")
real = sys.argv[1:] == ["--real"]
children = []


def launch(*args, **kwargs):
    child = sp.Popen(args, **kwargs)
    children.append(child)
    return child


def wait_for(what, predicate, seconds=10):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        for child in children:
            if child.poll() is not None:
                sys.exit(f"{child.args[0]} exited with {child.returncode} while waiting for {what}")
        if predicate():
            return
        time.sleep(0.08)
    sys.exit(f"Timed out waiting for {what}")


def events():
    return (root / "events").read_text().splitlines() if (root / "events").exists() else []


def xvfb():
    if exe := shutil.which("Xvfb"):
        return exe
    if os.getenv("VOXL_FETCH_XVFB") != "1":
        return None
    # Arch/CachyOS: extract just the executable, checking the installed package
    # database's digest. No installation or modifications to the package cache.
    packages = sp.check_output(["pacman", "-Sp", "--print-format", "%n %l %h",
                                "extra/xorg-server-xvfb"], text=True)
    for line in packages.splitlines():
        name, url, sha = line.split()
        if name == "xorg-server-xvfb" and url.startswith("https://"):
            with urlopen(url, timeout=25) as response:
                data = response.read()
            if hashlib.sha256(data).hexdigest() != sha:
                sys.exit("Xvfb did not match the package database")
            sp.run(["bsdtar", "-xf", "-", "-C", root, "usr/bin/Xvfb"], input=data, check=True)
            return root / "usr/bin/Xvfb"
    sys.exit("No Xvfb package on an HTTPS mirror")


def real_server():
    server = Path(os.getenv("VOXL_SERVER", "../../target/debug/voxl"))
    if not server.is_file() or not (exe := xvfb()):
        print("SKIP --real needs Xvfb and a built voxl server (VOXL_SERVER)")
        sys.exit(0)
    # X chooses a free display atomically. A wildcard display in our private
    # authority file lets us give it a fresh cookie before we know its number.
    auth = root / "Xauthority"
    fields = [b"", b"", b"MIT-MAGIC-COOKIE-1", secrets.token_bytes(16)]
    auth.write_bytes(b"\xff\xff" + b"".join(struct.pack(">H", len(f)) + f for f in fields))
    x = launch(exe, "-screen", "0", "960x540x24", "-nolisten", "tcp", "-extension", "GLX",
               "-auth", auth, "-displayfd", "1", stdout=sp.PIPE)
    wait_for("Xvfb", lambda: select.select([x.stdout], [], [], 0)[0])
    display = int(x.stdout.readline())
    env = dict(os.environ, DISPLAY=f":{display}", GDK_BACKEND="x11",
               XAUTHORITY=str(auth), NO_AT_BRIDGE="1")
    env.pop("WAYLAND_DISPLAY")
    launch(sys.executable, "tests/x11.py", env=env)
    wait_for("X11 test app", lambda: "ready" in events())
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    launch(server, "--backend=x11", "--encoder=x264", "--addr=127.0.0.1", f"--port={port}",
           "--audio-enabled=false", "--enable-basic-auth=false", "--quic=false",
           "--tray=false", "--file-transfers=none", "--stripes=2", env=env, stdout=sp.DEVNULL)
    url = f"http://127.0.0.1:{port}"

    def healthy():
        try:
            with urlopen(url + "/healthz", timeout=1) as reply:
                return reply.read() == b"ok"
        except OSError:
            return False

    wait_for("real server", healthy)
    return {"url": url}


def records():
    data = (root / "server.jsonl").read_bytes().split(b"\n")[:-1]
    return [json.loads(row) for row in data]


def fake_server():
    with (root / "server.jsonl").open("wb") as log:
        launch("target/debug/examples/fake-server", *sys.argv[1:], stdout=log)
    wait_for("fake server", records, 30)
    return records()[0]


def screenshot():
    shot = root / "client.png"
    shot.unlink(missing_ok=True)
    sp.run(["spectacle", "-b", "-n", "-f", "-o", shot], timeout=6, check=True)
    with Image.open(shot) as image:
        if image.size != tuple(map(int, os.environ["SIZE"].split("x"))):
            sys.exit("Wrong virtual desktop size")
        # A window or spinner alone must not pass. Both test patterns cover a
        # substantial area with saturated colours, across the desktop.
        preview = image.convert("RGB").resize((100, 80))
        pixels = [preview.getpixel((x, y)) for y in range(80) for x in range(100)]
    if output := os.getenv("VOXL_E2E_SHOT"):
        shutil.copyfile(shot, output)
    return sum(max(p) - min(p) > 80 for p in pixels) > 500


def clipboard():
    return sp.run(["wl-paste", "-n"], stdout=sp.PIPE, stderr=sp.DEVNULL, timeout=2).stdout


def main():
    address = real_server() if real else fake_server()
    ident = str(uuid.uuid4())
    config = Path(os.environ["XDG_CONFIG_HOME"]) / "voxl-client"
    config.mkdir()
    machine = dict(address, id=ident, name="Test desktop")
    (config / "machines.json").write_text(json.dumps({
        "version": 1, "machines": [machine], "tabs": [ident], "selected": ident}))
    (config / "settings.json").write_text('{"tray":false,"reopen_tabs":true}')
    client = launch(os.getenv("VOXL_CLIENT", "target/debug/voxl-client"))
    if not real:
        wait_for("a WebSocket connection", lambda: any(r.get("event") == "connected" for r in records()))
        wait_for("frame acknowledgement", lambda: any("ack_us" in r for r in records()))
        wait_for("pong", lambda: any(r.get("cmd") == "po" for r in records()))
        print("PASS connection, video acknowledgements and pings")
    wait_for("a colourful streamed picture", screenshot)
    print("PASS streamed picture")
    width, height = map(int, os.environ["SIZE"].split("x"))
    sp.run(["voxl-input", "move", str(width // 2), str(height // 2), "wait", "80",
            "click", "272", "wait", "100", "key", "30", "scroll", "240", "wait", "120"], check=True)
    sp.run(["voxl-input", "down", "29", "key", "46", "up", "29", "wait", "80"], check=True)
    wait_for("remote copy", lambda: clipboard() == b"voxl copy", 4)
    launch("wl-copy", "--foreground", "voxl paste")
    wait_for("local copy", lambda: clipboard() == b"voxl paste", 3)
    sp.run(["voxl-input", "down", "29", "key", "47", "up", "29", "wait", "100"], check=True)
    if real:
        for kind in ("click", "typed", "scroll", "pasted"):
            wait_for(f"X11 {kind}", lambda: kind in events(), 4)
    else:
        for cmd, args in [("m", None), ("b", "1,1"), ("b", "1,0"), ("k", "97,1"),
                          ("k", "97,0"), ("sp", None), ("k", "118,1")]:
            wait_for(f"{cmd} {args or ''}", lambda: any(
                r.get("cmd") == cmd and (args is None or r["args"] == args) for r in records()), 4)
        wait_for("clipboard", lambda: any(r.get("cmd") == "c" and r["bytes"] == 10 for r in records()), 4)
    print("PASS mouse, keyboard, scroll and bidirectional clipboard")
    # Quit while frames are arriving. SIGTERM in the cleanup below skips driver teardown.
    sp.run(["voxl-input", "down", "29", "down", "56", "key", "16",
            "up", "56", "up", "29"], check=True, timeout=4)
    status = client.wait(timeout=8)
    if status:
        sys.exit(f"Client exited with {status} on quit")
    print("PASS normal shutdown with an active stream")


try:
    main()
finally:
    for child in reversed(children):
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(2)
            except sp.TimeoutExpired:
                child.kill()
                child.wait()
