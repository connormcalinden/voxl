"""Run a command on virtual KWin. Even a detached wl-copy belongs to this test."""
import ctypes
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import tempfile
import time
from xml.sax.saxutils import escape


def reap():
    # As a subreaper we inherit grandchildren when their parent exits, even if
    # they started a new session. Only signal our own unreaped children.
    deadline = time.monotonic() + 1
    while True:
        try:
            if os.waitpid(-1, os.WNOHANG)[0]:
                continue
        except ChildProcessError:
            return
        sig = signal.SIGTERM if time.monotonic() < deadline else signal.SIGKILL
        for pid in Path("/proc/thread-self/children").read_text().split():
            os.kill(int(pid), sig)
        time.sleep(0.02)


def run(root):
    for name in ("run", "config", "data", "cache", "state"):
        (root / name).mkdir(mode=0o700)

    # Don't activate desktop services (including portals, which otherwise
    # wait for Plasma startup). No connection to the login session's bus.
    bus = root / "bus.conf"
    bus.write_text(f"""<busconfig>
      <type>session</type><listen>unix:dir={escape(str(root))}/run</listen>
      <policy context="default">
        <allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>
      </policy>
    </busconfig>""")
    env = {k: v for k, v in os.environ.items() if k.startswith("VOXL_") or k in (
        "GSK_RENDERER", "LIBVA_DRIVER_NAME", "GTK_DEBUG", "GDK_DEBUG",
        "WAYLAND_DEBUG", "RUST_LOG", "LANG", "SHOT", "SHOT_AFTER")}
    env.update(
        PATH=f"{Path(__file__).resolve().parent}:{os.environ['PATH']}",
        HOME=root, TMPDIR=root, VOXL_TEST_ROOT=root,
        XDG_RUNTIME_DIR=root / "run", XDG_CONFIG_HOME=root / "config",
        XDG_DATA_HOME=root / "data", XDG_CACHE_HOME=root / "cache",
        XDG_STATE_HOME=root / "state", XDG_CURRENT_DESKTOP="KDE",
        PULSE_SERVER=f"unix:{root}/run/pulse/native",
        GTK_A11Y="none", GDK_BACKEND="wayland", KWIN_SCREENSHOT_NO_PERMISSION_CHECKS="1",
        KWIN_WAYLAND_NO_PERMISSION_CHECKS="1",
    )
    size = os.environ.get("SIZE", "1600x1000")
    width, height = size.split("x")
    env["SIZE"] = size
    script = root / "session.sh"
    script.write_text("""#!/usr/bin/env bash
if [[ -n $SHOT ]]; then
    (sleep "${SHOT_AFTER:-2}" && spectacle -b -n -f -o "$SHOT") &
fi
exec """ + shlex.join(sys.argv[1:]) + "\n")
    script.chmod(0o700)
    return subprocess.Popen([
        "dbus-run-session", f"--config-file={bus}", "--",
        "kwin_wayland", "--virtual", "--no-lockscreen", "--no-global-shortcuts",
        "--width", width, "--height", height, "--socket", "voxl-test",
        "--exit-with-session", script,
    ], env=env, start_new_session=True).wait()


def stop(sig, frame):
    sys.exit(128 + sig)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("usage: test-desktop.sh COMMAND [ARGS...]")
    if ctypes.CDLL(None).prctl(36, 1, 0, 0, 0):  # PR_SET_CHILD_SUBREAPER
        sys.exit("could not become a child subreaper")
    with tempfile.TemporaryDirectory(prefix="voxl-desktop.") as folder:
        signals = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
        try:
            for s in signals:
                signal.signal(s, stop)
            sys.exit(run(Path(folder)))
        finally:
            for s in signals:
                signal.signal(s, signal.SIG_IGN)
            reap()
