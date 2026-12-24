#!/usr/bin/env python3
"""The tray menu on Linux, through a panel's side of D-Bus: a real voxl on an X display of its
own is changed, restarted, broken and repaired by picking entries.

    tests/tray.py [voxl]        (needs Xvfb in PATH or $XVFB, dbus-run-session, dbus-python)

Runs itself in namespaces and with folders of its own, away from the desktop's."""

import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

VOXL = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/voxl").resolve()
PORT = 6901
# X servers share /tmp for their locks, so one that no desktop uses.
DISPLAY = next(n for n in range(7000 + os.getpid() % 900, 9000) if not Path(f"/tmp/.X{n}-lock").exists())


def outside():
    with tempfile.TemporaryDirectory(prefix="voxl-tray-") as home:
        env = {k: os.environ[k] for k in ("PATH", "LANG", "XVFB") if k in os.environ}
        env.update(HOME=home, XDG_RUNTIME_DIR=home, XDG_CONFIG_HOME=home + "/config", INSIDE="1")
        script = (
            "mount -t tmpfs none /tmp/.X11-unix && ip link set lo up && "
            'exec dbus-run-session -- "$@"'
        )
        argv = ["unshare", "-Urnmpf", "--mount-proc", "bash", "-c", script, "-", sys.executable, __file__, str(VOXL)]
        sys.exit(subprocess.run(argv, env=env, timeout=170).returncode)


if "INSIDE" not in os.environ:
    outside()

import dbus  # noqa: E402
import dbus.mainloop.glib  # noqa: E402
import dbus.service  # noqa: E402
from gi.repository import GLib  # noqa: E402

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
WATCHER = "org.kde.StatusNotifierWatcher"
icons = []


class Watcher(dbus.service.Object):
    @dbus.service.method(WATCHER, in_signature="s", sender_keyword="sender")
    def RegisterStatusNotifierItem(self, service, sender=None):
        icons.append(sender)

    @dbus.service.method(WATCHER, in_signature="s")
    def RegisterStatusNotifierHost(self, service):
        pass

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        return dbus.Boolean(True) if name == "IsStatusNotifierHostRegistered" else dbus.Int32(0)

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return {"IsStatusNotifierHostRegistered": True, "ProtocolVersion": dbus.Int32(0)}


def until(what, check, seconds=20):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        while GLib.MainContext.default().iteration(False):
            pass
        try:
            if found := check():
                return found
        except (OSError, dbus.DBusException):
            pass
        time.sleep(0.05)
    raise SystemExit(f"FAILED: {what}\n" + Path(os.environ["HOME"], "log").read_text()[-3000:])


def call(method, *args, interface="com.canonical.dbusmenu", path="/MenuBar"):
    # Not blocking: voxl may be asking the watcher something meanwhile.
    out = []
    bus.get_object(icons[-1], path, introspect=False).get_dbus_method(method, interface)(
        *args, reply_handler=lambda *r: out.append(r), error_handler=lambda e: out.append(e)
    )
    end = time.monotonic() + 3
    while not out and time.monotonic() < end:
        GLib.MainContext.default().iteration(False)
    if not out or isinstance(out[0], Exception):
        raise OSError(str(out))
    return out[0]


def menu():
    """{label: (id, enabled, ticked)}, with "Frame rate/60 fps" for a submenu's."""
    found = {}

    def walk(node, prefix):
        for child in node[2]:
            label = str(child[1].get("label", ""))
            state = bool(child[1].get("enabled", True)), child[1].get("toggle-state", -1) == 1
            found[prefix + label] = (int(child[0]), *state)
            walk(child, prefix + label + "/")

    walk(call("GetLayout", 0, -1, dbus.Array([], signature="s"))[1], "")
    return found


def ticked(label):
    return menu()[label][2]


def pick(label):
    call("Event", menu()[label][0], "clicked", dbus.Int32(0, variant_level=1), dbus.UInt32(0))
    print("picked", label)


def get(path):
    with urllib.request.urlopen(f"http://127.0.0.1:{PORT}{path}", timeout=2) as r:
        return r.headers.get("x-voxl-instance"), r.read()


def flags():
    return json.loads(get("/diagnostics?token=" + password)[1])["flags"]


def restarted(old):
    """Waits for a new voxl with its icon."""
    count = len(icons)
    new = until("a restart", lambda: (i := get("/healthz")[0]) != old and i)
    until("the icon again", lambda: len(icons) > count and "Restart Voxl" in menu())
    return new


xvfb = subprocess.Popen(
    [os.environ.get("XVFB", "Xvfb"), f":{DISPLAY}", "-screen", "0", "640x480x24", "-nolisten", "tcp"],
    stderr=subprocess.DEVNULL,
)
until("Xvfb", lambda: os.path.exists(f"/tmp/.X11-unix/X{DISPLAY}"))
name = dbus.service.BusName(WATCHER, bus)
Watcher(bus, "/StatusNotifierWatcher")
log = Path(os.environ["HOME"], "log")
saved = Path(os.environ["XDG_CONFIG_HOME"], f"voxl/settings-{PORT}.json")
argv = [VOXL, "--backend=x11", "--tray", "--addr=127.0.0.1", "--framerate=30", "--encoder=x264"]
argv += ["--audio-enabled=false"]


def start(*more):
    with log.open("ab") as out:
        return subprocess.Popen([*argv, *more], env=dict(os.environ, DISPLAY=f":{DISPLAY}"), stderr=out)


voxl = start()
try:
    first = until("voxl", lambda: get("/healthz")[0])
    # Made up by voxl, and the same after its restarts.
    password = until("the password", lambda: re.search(r"token=(\w+)", log.read_text()))[1]
    until("the icon", lambda: icons and "Restart Voxl" in menu())
    entries = menu()
    print("\n".join(f"  {k} {v[1:]}" for k, v in entries.items()))
    assert ticked("Frame rate/30 fps") and entries["Nobody is connected"][1] is False
    pixmap = call("Get", "org.kde.StatusNotifierItem", "IconPixmap",
                  interface="org.freedesktop.DBus.Properties", path="/StatusNotifierItem")  # fmt: skip
    assert [int(i[0]) for i in pixmap[0]] == [16, 32]

    # Two choices, one restart, in the same process.
    pick("Frame rate/60 fps")
    until("the tick", lambda: ticked("Frame rate/60 fps"))
    pick("Perfectly sharp text")
    second = restarted(first)
    assert voxl.poll() is None and log.read_text().count("restarting for the tray") == 1
    now = flags()
    assert (now["framerate"], now["exact-text"]) == ("60", "false"), now
    assert ticked("Frame rate/60 fps") and not ticked("Perfectly sharp text")

    # Changed and changed back: nothing to restart for.
    pick("Frame rate/144 fps")
    until("the tick", lambda: ticked("Frame rate/144 fps"))
    pick("Frame rate/60 fps")
    until("the tick", lambda: ticked("Frame rate/60 fps"))
    time.sleep(5)
    assert get("/healthz")[0] == second

    # Killed soon after a change, twice: the change goes, after the first start that failed.
    pick("Picture quality/Best")
    restarted(second)
    assert flags()["crf"] == "14"
    voxl.kill()
    voxl.wait()
    icons.clear()
    voxl = start("--basic-auth-password=" + password)
    until("the icon", lambda: icons and "Restart Voxl" in menu())
    assert "crf" not in flags() and "it's undone" in log.read_text()
    third = get("/healthz")[0]

    # An orderly stop keeps it.
    pick("Picture quality/High")
    restarted(third)
    voxl.terminate()
    assert voxl.wait(5) == 0
    icons.clear()
    voxl = start("--basic-auth-password=" + password)
    until("the icon", lambda: icons and "Restart Voxl" in menu())
    assert flags()["crf"] == "18"

    # The helper ends with voxl, and voxl doesn't with it.
    helpers = subprocess.run(["pgrep", "-f", "tray-helper"], capture_output=True, text=True)
    assert len(helpers.stdout.split()) == 1, helpers.stdout
    pick("Undo all changes made here")
    restarted(get("/healthz")[0])
    assert "crf" not in flags() and flags()["framerate"] == "30"
    assert json.loads(saved.read_text())["settings"] == {} and saved.stat().st_mode & 0o77 == 0
    subprocess.run(["pkill", "-f", "tray-helper"], check=True)
    time.sleep(1.5)
    assert get("/healthz")[0] and voxl.poll() is None

    # --tray=false: no icon, no saved settings.
    voxl.terminate()
    voxl.wait(5)
    saved.write_text('{"settings": {"crf": "14"}}')
    icons.clear()
    voxl = start("--tray=false", "--basic-auth-password=" + password)
    until("voxl", lambda: get("/healthz")[0])
    time.sleep(1)
    assert "crf" not in flags() and not icons
    print("ok")
finally:
    voxl.kill()
    xvfb.terminate()  # removes its lock
    xvfb.wait()
