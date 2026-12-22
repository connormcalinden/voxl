"""Exercise compare-encoders against a fake launchd, ps, top and Voxl host.

Every run is a real process, so signals, a closed terminal and SIGKILL are real too.
"""

import base64
import fcntl
import importlib.machinery
import importlib.util
import json
import os
import plistlib
import pty
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "desktop/compare-encoders"
LABEL = "test.voxl"
PASSWORD = "secret-pass-phrase"
BUILD = "0123456789abcdef"
PID = 4242


def load():
    loader = importlib.machinery.SourceFileLoader("compare_encoders_tool", str(SCRIPT))
    sys.dont_write_bytecode = True
    module = importlib.util.module_from_spec(
        importlib.util.spec_from_loader(loader.name, loader)
    )
    loader.exec_module(module)
    return module


def read(path, default=None):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return default


def put(path, value):
    tmp = path.with_name(f"{path.name}.{os.getpid()}.{threading.get_ident()}")
    tmp.write_text(json.dumps(value))
    tmp.replace(path)


def take(path):
    """Counts a fault file down. True while it is still in force."""
    left = read(path, 0)
    if left:
        put(path, left - 1)
    return bool(left)


def strike(state, step):
    """Signals the script at the n-th step of a kind, once."""
    plan = read(state / "strike.json")
    if not plan or plan["step"] != step:
        return
    plan["n"] -= 1
    if plan["n"]:
        put(state / "strike.json", plan)
        return
    (state / "strike.json").unlink()
    (state / "struck").touch()
    os.kill(int((state / "script.pid").read_text()), plan["signal"])
    time.sleep(0.05)


# The fakes, run as programs


def fake_launchctl(state, args):
    with (state / "calls").open("a") as f:
        f.write(" ".join(args) + "\n")
    strike(state, "launchctl")
    job = state / "job.json"
    if args[0] == "print":
        running = read(job)
        if not running or (running.get("leaving") and not take(state / "slow-stop")):
            job.unlink(missing_ok=True)
            return 113
        listed = "\n".join("\t\t" + a for a in running["args"])
        print(
            f"gui/1/{LABEL} = {{\n\tactive count = 1\n\tpath = {running['path']}\n"
            f"\tstate = running\n\n\tprogram = {running['args'][0]}\n"
            f"\targuments = {{\n{listed}\n\t}}\n\n\tstdout path = /dev/null\n"
            f"\tenvironment = {{\n\t\tVOXL_PASSWORD => {PASSWORD}\n\t}}\n"
            f"\tpid = {PID}\n}}"
        )
    elif args[0] == "bootout":
        running = read(job)
        if not running:
            return 3
        put(job, dict(running, leaving=True))
    elif args[0] == "bootstrap":
        if job.exists() or take(state / "fail-bootstrap"):
            print("Bootstrap failed: 5: Input/output error", file=sys.stderr)
            return 5
        if args[2].endswith("trial.plist") and (state / "fail-trial").exists():
            return 5
        started(state, args[2])
    elif args[0] == "print-disabled" and (state / "disabled").exists():
        print(f'\t\t"{LABEL}" => disabled')
    return 0


def started(state, path):
    generation = read(state / "generation", 0) + 1
    put(state / "generation", generation)
    args = plistlib.loads(Path(path).read_bytes())["ProgramArguments"]
    put(
        state / "job.json",
        {"path": path, "args": args, "generation": generation, "at": time.time()},
    )


def hardware(job):
    return "--encoder=videotoolbox" in job["args"]


def fake_ps(state):
    job = read(state / "job.json")
    print("    1     0   9:59.99   1000 /sbin/launchd")
    if job:
        ran = time.time() - job["at"]
        voxl = 60 + ran * (0.2 if hardware(job) else 1.0)
        print(
            f" {PID}     1 {int(voxl // 60)}:{voxl % 60:05.2f}  51200 /Applications/My Apps/voxl"
        )
        if hardware(job):
            print(
                f" 5000     1 0:{5 + ran * 0.3:05.2f}  10240 /System/Library/Frameworks/"
                "VideoToolbox.framework/Versions/A/XPCServices/VTEncoderXPCService.xpc"
                "/Contents/MacOS/VTEncoderXPCService"
            )


def fake_top(args):
    print("CPU usage: 50.0% user, 50.0% sys, 0.0% idle", flush=True)
    time.sleep(float(args[args.index("-s") + 1]))
    print("CPU usage: 10.0% user, 15.0% sys, 75.0% idle")


def script(state, args):
    """The real script with its paths, tools and waits replaced."""
    tool = load()
    fake = [sys.executable, "-I", str(Path(__file__).resolve())]
    for name in ("launchctl", "ps", "top"):
        path = state / name
        setattr(tool, name.upper(), str(path))
    tool.MAC = True
    tool.ROOT = state / "updates"
    tool.WORK = tool.ROOT / "encoder"
    for name in ("JOURNAL", "BACKUP", "TRIAL", "LOG"):
        setattr(tool, name, tool.WORK / getattr(tool, name).name)
    tool.GUARD = fake + ["script", str(state), "guard"]
    tool.STEP, tool.SETTLE, tool.RETRY, tool.TICK = 0.2, 0.1, 0.1, 0.05
    tool.STOP_WAIT = tool.START_WAIT = tool.READY_WAIT = 1.5
    tool.ROUNDS = 5
    tool.span = int
    run, write = tool.run, tool.write

    def faked(*argv):
        if str(argv[0]).endswith("/voxl"):
            with (state / "voxl-calls").open("a") as f:
                f.write(" ".join(argv[1:]) + "\n")
            text, code = BUILD + "\n", 0
            if argv[1] == "--help":
                text = (
                    "" if (state / "no-check").exists() else "  --check-encoder  test"
                )
            elif argv[1] == "--check-encoder":
                if (state / "check-hangs").exists():
                    raise subprocess.TimeoutExpired(argv, 40)
                code = int((state / "check-fails").exists())
            return subprocess.CompletedProcess(argv, code, text, "")
        return run(*argv)

    def written(*a, **k):
        strike(state, "before write")
        write(*a, **k)
        strike(state, "after write")

    tool.run = faked
    if args[0] != "guard":
        (state / "script.pid").write_text(str(os.getpid()))
        tool.write = written
    sys.argv = ["compare-encoders", *args]
    tool.cli()


# The fake host


class Host(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        state = self.server.state
        job = read(state / "job.json")
        trial = job and job["path"].endswith("trial.plist")
        if not job or job.get("leaving") or (trial and (state / "dead").exists()):
            self.close_connection = True
            return
        if self.path == "/healthz":
            ready = not (trial and (state / "no-permission").exists())
            return self.answer(
                b"ok",
                **{
                    "x-voxl-instance": str(job["generation"]),
                    "x-voxl-viewer": BUILD if ready else "",
                },
            )
        if self.headers.get("Authorization") not in self.server.accepted:
            self.send_response(401)
            self.end_headers()
            return
        ran = time.time() - job["at"]
        frames = int(ran * 600)
        away = (state / "no-viewer").exists() or (
            read(state / "generation") > 1 and (state / "viewer-lost").exists()
        )
        body = {
            "encoded": frames,
            "captured": frames,
            "bytes": frames * 1000,
            "encode_us_total": frames * (2000 if hardware(job) else 5000),
            "send_lat_us_total": frames * 6000,
            "clients": [{"id": 1, "video": not away and ran > 0.1}],
        }
        if not (state / "old").exists():
            fell_back = (state / "fallback").exists()
            body["hardware_stripes"] = int(hardware(job) and not fell_back)
        self.answer(json.dumps(body).encode())

    def answer(self, body, **headers):
        self.send_response(200)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Mac:
    """One fake Mac: a LaunchAgent, launchd's state and the host it runs."""

    def __init__(self, args=(), **job):
        self.temp = tempfile.TemporaryDirectory()
        self.state = Path(self.temp.name)
        for name in ("launchctl", "ps", "top"):
            tool = self.state / name
            tool.write_text(
                f'#!/bin/sh\nexec "{sys.executable}" -I "{Path(__file__).resolve()}" '
                f'{name} "{self.state}" "$@"\n'
            )
            tool.chmod(0o755)
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Host)
        self.server.daemon_threads = True
        self.server.state = self.state
        self.server.accepted = {"Bearer " + PASSWORD}
        self.binary = self.state / "voxl"
        self.binary.write_bytes(b"\xca\xfe\xba\xbe fake")
        port = self.server.server_address[1]
        self.plist = self.state / (LABEL + ".plist")
        job = {
            "Label": LABEL,
            "ProgramArguments": [str(self.binary), f"--port={port}", *args],
            "EnvironmentVariables": {"VOXL_PASSWORD": PASSWORD},
            "RunAtLoad": True,
        } | job
        # A comment and odd spacing do not survive plistlib, so they prove a restore.
        self.original = plistlib.dumps(job).replace(b"<dict>", b"<!-- mine --> <dict>")
        self.plist.write_bytes(self.original)
        self.plist.chmod(0o640)
        started(self.state, str(self.plist))
        threading.Thread(target=self.server.serve_forever, args=(0.05,)).start()
        time.sleep(0.15)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.server.shutdown()
        self.server.server_close()
        self.temp.cleanup()

    def set(self, name, value=1):
        put(self.state / name, value)

    def strike(self, step, n, number):
        self.set("strike.json", {"step": step, "n": n, "signal": number})

    def argv(self, *args):
        if args[0] != "restore":
            args += ("--service", LABEL, "--seconds", "1", "--wait", "2")
        return [sys.executable, "-I", __file__, "script", str(self.state), *args]

    def run(self, *args, password=PASSWORD):
        env = dict(os.environ)
        env.pop("VOXL_PASSWORD", None)
        if password:
            env["VOXL_PASSWORD"] = password
        r = subprocess.run(
            self.argv(*args),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=60,
            check=False,
        )
        assert PASSWORD not in r.stdout, "the password was printed"
        return r

    @property
    def job(self):
        return read(self.state / "job.json")

    @property
    def journal(self):
        return self.state / "updates/encoder/journal.json"

    def restarts(self):
        return (self.state / "calls").read_text().count("bootstrap ")

    def settle(self):
        """Waits for the guard, which holds the updater's lock until it is done."""
        path = self.state / "updates/lock"
        end = time.monotonic() + 80
        while path.exists() and time.monotonic() < end:
            with path.open("a") as f:
                try:
                    fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    return
                except BlockingIOError:
                    time.sleep(0.05)

    def intact(self):
        """The original file, loaded from its own path, and nothing left over."""
        self.settle()
        job = self.job
        problems = []
        if self.plist.read_bytes() != self.original:
            problems.append("plist changed")
        if self.plist.stat().st_mode & 0o777 != 0o640:
            problems.append("mode changed")
        if not job or job.get("leaving"):
            problems.append("service not loaded")
        elif job["path"] != str(self.plist):
            problems.append("service runs from " + job["path"])
        elif job["args"] != plistlib.loads(self.original)["ProgramArguments"]:
            problems.append("other arguments")
        if self.journal.exists():
            problems.append("journal left")
        if list(self.plist.parent.glob(".*.voxl-tmp")):
            problems.append("temporary file left")
        return problems


class Normal(unittest.TestCase):
    def test_measure_is_read_only(self):
        with Mac() as mac:
            r = mac.run("measure")
            self.assertEqual(r.returncode, 0, r.stdout)
            self.assertEqual(mac.intact(), [])
            self.assertFalse((mac.state / "updates").exists())
            calls = (mac.state / "calls").read_text().splitlines()
            self.assertEqual({c.split()[0] for c in calls}, {"print"})
            row = {
                line[:32].strip(): line[32:].split() for line in r.stdout.splitlines()
            }
            self.assertAlmostEqual(
                float(row["Voxl CPU, % of one core"][0]), 100, delta=25
            )
            self.assertAlmostEqual(float(row["Frames per second"][0]), 600, delta=60)
            self.assertEqual(row["Encode time per frame, ms"], ["5.00"])
            self.assertEqual(row["Capture to send, ms"], ["6.00"])
            self.assertEqual(row["VTEncoderXPCService CPU, %"], ["-"])
            self.assertEqual(
                row["Whole Mac CPU, % of one core"], [f"{25 * os.cpu_count()}"]
            )

    def test_compare(self):
        with Mac() as mac:
            r = mac.run("compare")
            self.assertEqual(r.returncode, 0, r.stdout)
            self.assertEqual(mac.intact(), [])
            self.assertEqual(mac.restarts(), 2)
            row = {
                line[:32].strip(): line[32:].split() for line in r.stdout.splitlines()
            }
            self.assertEqual(row["Encoder in use"], ["x264", "VideoToolbox"])
            # The encoder service counts, or VideoToolbox would look too good.
            voxl, helper, both = (
                float(row[k][1])
                for k in (
                    "Voxl CPU, % of one core",
                    "VTEncoderXPCService CPU, %",
                    "Both, % of one core",
                )
            )
            self.assertGreater(helper, voxl)
            self.assertAlmostEqual(both, voxl + helper, delta=0.2)
            work = mac.state / "updates/encoder"
            self.assertFalse((work / "trial.plist").exists())
            self.assertEqual((work / "original.plist").stat().st_mode & 0o777, 0o600)

    def test_compare_starts_from_videotoolbox(self):
        with Mac(["--encoder", "videotoolbox"]) as mac:
            # launchd still runs what it loaded before the edit.
            job = mac.job
            args = job["args"][:-2] + ["--encoder=videotoolbox"]
            mac.set("job.json", dict(job, args=args))
            r = mac.run("compare")
            self.assertIn("was edited after launchd loaded it", r.stdout)
        with Mac(["--encoder=videotoolbox"]) as mac:
            r = mac.run("compare")
            self.assertEqual(r.returncode, 0, r.stdout)
            self.assertRegex(r.stdout, r"Encoder in use +VideoToolbox +x264")
            self.assertEqual(mac.intact(), [])

    def test_rescue_command_survives_a_later_compare(self):
        with Mac() as mac:
            before = mac.plist.read_bytes()
            r = mac.run("use", "videotoolbox")
            # The last one printed: an earlier one is for this run's own restart.
            kept = Path(re.findall(r'cp "([^"]+)"', r.stdout)[-1])
            self.assertEqual(kept.read_bytes(), before, r.stdout)
            self.assertEqual(mac.run("compare").returncode, 0)
            self.assertEqual(kept.read_bytes(), before)

    def test_use_and_back(self):
        with Mac(["--crf=20"]) as mac:
            self.assertIn("already uses x264", mac.run("use", "x264").stdout)
            r = mac.run("use", "videotoolbox")
            self.assertEqual(r.returncode, 0, r.stdout)
            mac.settle()
            args = plistlib.loads(mac.plist.read_bytes())["ProgramArguments"]
            self.assertEqual(args[2:], ["--crf=20", "--encoder=videotoolbox"])
            self.assertEqual(mac.job["args"], args)
            self.assertEqual(mac.job["path"], str(mac.plist))
            self.assertEqual(mac.plist.stat().st_mode & 0o777, 0o640)
            self.assertFalse(mac.journal.exists())
            backup = mac.state / "updates/encoder/original.plist"
            self.assertEqual(backup.read_bytes(), mac.original)
            r = mac.run("use", "x264")
            self.assertEqual(r.returncode, 0, r.stdout)
            self.assertEqual(mac.job["args"][-1], "--encoder=x264")

    def test_slow_stop_and_bootstrap_race(self):
        with Mac() as mac:
            mac.set("slow-stop", 3)
            mac.set("fail-bootstrap", 2)
            r = mac.run("compare")
            self.assertEqual(r.returncode, 0, r.stdout)
            self.assertEqual(mac.intact(), [])

    def test_fallback_is_reported(self):
        with Mac() as mac:
            mac.set("fallback")
            r = mac.run("compare")
            self.assertIn("VideoToolbox was asked for but x264 ran", r.stdout)
            self.assertEqual(mac.intact(), [])
            r = mac.run("use", "videotoolbox")
            self.assertIn("fell back to x264", r.stdout)

    def test_no_password_needed(self):
        with Mac(["--enable-basic-auth=false"], EnvironmentVariables={}) as mac:
            mac.server.accepted = {None}
            r = mac.run("compare", password=None)
            self.assertEqual(r.returncode, 0, r.stdout)

    def test_host_without_the_encoder_check(self):
        with Mac() as mac:
            mac.set("no-check")
            self.assertEqual(mac.run("compare").returncode, 0)
            # It would have started a second host.
            calls = (mac.state / "voxl-calls").read_text().split("\n")
            self.assertNotIn("--check-encoder", calls)

    def test_password_outside_ascii(self):
        with Mac(["--basic-auth-user=me"]) as mac:
            login = base64.b64encode("me:p\u00e4ss".encode()).decode()
            mac.server.accepted = {"Basic " + login}
            r = mac.run("measure", password="p\u00e4ss")
            self.assertEqual(r.returncode, 0, r.stdout)


class Refused(unittest.TestCase):
    """Nothing may be restarted when the switch cannot be made or undone safely."""

    def refuse(self, mac, message, *args, **kwargs):
        r = mac.run(*(args or ("compare",)), **kwargs)
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertIn(message, r.stdout)
        self.assertNotIn("Traceback", r.stdout)
        self.assertNotIn("bootout ", (mac.state / "calls").read_text())
        self.assertEqual(mac.plist.read_bytes(), mac.original)

    def test_wrapper(self):
        with Mac() as mac:
            mac.binary.write_text("#!/bin/sh\nexec voxl\n")
            self.refuse(mac, "is a wrapper script")
            self.assertEqual(mac.run("measure").returncode, 0)
        with Mac(Program="/bin/sh") as mac:
            self.refuse(mac, "is not the Voxl executable")

    def test_faults(self):
        for name, message in (
            ("old", "no VideoToolbox encoder"),
            ("no-viewer", "Connect a viewer first"),
            ("disabled", "is disabled"),
            ("check-fails", "encoder check failed"),
            ("check-hangs", "encoder check failed"),
        ):
            with self.subTest(name), Mac() as mac:
                mac.set(name)
                self.refuse(mac, message)

    def test_passwords(self):
        with Mac() as mac:
            self.refuse(mac, "did not accept the password", password="wrong")
            self.refuse(mac, "Set VOXL_PASSWORD", password=None)
        with Mac(EnvironmentVariables={}) as mac:
            self.refuse(mac, "no fixed password")

    def test_not_loaded_or_edited(self):
        with Mac() as mac:
            mac.plist.write_bytes(
                mac.original.replace(b"--port", b"--crf=1</string><string>--port")
            )
            mac.original = mac.plist.read_bytes()
            self.refuse(mac, "was edited after launchd loaded it")
            (mac.state / "job.json").unlink()
            self.refuse(mac, "is not loaded")

    def test_updater_running(self):
        with Mac() as mac:
            (mac.state / "updates").mkdir()
            with (mac.state / "updates/lock").open("a") as held:
                fcntl.flock(held, fcntl.LOCK_EX)
                (mac.state / "calls").touch()
                self.refuse(mac, "updater, another comparison or a restore")

    def test_unfinished_run(self):
        with Mac() as mac:
            mac.journal.parent.mkdir(parents=True)
            mac.set("updates/encoder/journal.json", {})
            (mac.state / "calls").touch()
            self.refuse(mac, "did not put the original back")


class Failures(unittest.TestCase):
    def test_trial_fails(self):
        for name in ("fail-trial", "dead", "no-permission", "viewer-lost"):
            with self.subTest(name), Mac() as mac:
                mac.set(name)
                r = mac.run("compare")
                self.assertNotEqual(r.returncode, 0, r.stdout)
                self.assertIn("The original service is back", r.stdout)
                self.assertEqual(mac.intact(), [])

    def test_use_fails(self):
        with Mac() as mac:
            mac.set("viewer-lost")
            r = mac.run("use", "videotoolbox")
            self.assertIn("No viewer reconnected", r.stdout)
            self.assertEqual(mac.intact(), [])

    def test_guard_finishes_a_failed_restore(self):
        with Mac() as mac:
            # Enough to exhaust the trial and the script's own attempts.
            mac.set("fail-bootstrap", 100)
            r = mac.run("compare")
            self.assertIn("A background process keeps trying", r.stdout)
            self.assertIn("restore", r.stdout)
            self.assertNotEqual(r.returncode, 0)
            mac.set("fail-bootstrap", 0)
            self.assertEqual(mac.intact(), [])

    def test_restore_command(self):
        for keep in (False, True):
            with self.subTest(keep=keep), Mac() as mac:
                self.assertIn("Nothing to restore", mac.run("restore").stdout)
                args = ("use", "videotoolbox") if keep else ("compare",)
                mac.set("fail-bootstrap", 1000)
                mac.run(*args)
                # Neither the script nor its guard could do it.
                mac.settle()
                self.assertTrue(mac.journal.exists())
                self.assertIsNone(mac.job)
                mac.set("fail-bootstrap", 0)
                r = mac.run("restore")
                self.assertEqual(r.returncode, 0, r.stdout)
                self.assertEqual(mac.intact(), [])

    def test_plist_edited_meanwhile(self):
        with Mac() as mac:
            with ThreadPoolExecutor() as pool:
                run = pool.submit(mac.run, "compare")
                while mac.job is None or mac.job["path"] == str(mac.plist):
                    time.sleep(0.01)
                mac.plist.write_bytes(b"edited")
                r = run.result()
            self.assertIn("was edited meanwhile", r.stdout)
            self.assertEqual(mac.plist.read_bytes(), b"edited")
            self.assertEqual(mac.job["args"][0], str(mac.binary))
            self.assertNotIn("--encoder=videotoolbox", mac.job["args"])


class Interrupted(unittest.TestCase):
    def interrupt(self, case):
        args, step, n, number = case
        with Mac() as mac:
            mac.strike(step, n, number)
            r = mac.run(*args)
            struck = (mac.state / "struck").exists()
            problems = mac.intact()
            if problems and args[0] == "use":
                # Kept if the signal came after the switch was complete.
                file = plistlib.loads(mac.plist.read_bytes())["ProgramArguments"]
                if r.returncode == 0 and mac.job["args"] == file:
                    problems = []
            return case, struck, problems, r

    def sweep(self, args, steps):
        signals = signal.SIGINT, signal.SIGHUP, signal.SIGTERM, signal.SIGKILL
        cases = [
            (args, step, n, s)
            for step, count in steps
            for n in range(1, count + 1)
            for s in signals
        ]
        hit = set()
        with ThreadPoolExecutor(6) as pool:
            for case, struck, problems, r in pool.map(self.interrupt, cases):
                with self.subTest(case=case):
                    self.assertEqual(problems, [], r.stdout)
                    self.assertNotIn("Traceback", r.stdout)
                if struck:
                    hit.add(case[1:3])
        return hit

    def test_compare_at_every_step(self):
        # 4 reads before the switch, then bootout, print, bootstrap, kickstart, the
        # measurement's print, and the same four to restore.
        hit = self.sweep(
            ("compare",),
            [("launchctl", 15), ("before write", 4), ("after write", 4)],
        )
        self.assertGreaterEqual(len([h for h in hit if h[0] == "launchctl"]), 11)
        self.assertIn(("after write", 4), hit)

    def test_use_at_every_step(self):
        hit = self.sweep(
            ("use", "videotoolbox"),
            [("launchctl", 6), ("before write", 4), ("after write", 4)],
        )
        self.assertIn(("launchctl", 6), hit)
        self.assertIn(("after write", 4), hit)

    def test_terminal_closes(self):
        """The password is typed, then the terminal goes away during the trial."""
        with Mac() as mac:
            env = {k: v for k, v in os.environ.items() if k != "VOXL_PASSWORD"}
            master, slave = pty.openpty()
            own_terminal = (
                "import fcntl, os, sys, termios; os.setsid();"
                "fcntl.ioctl(0, termios.TIOCSCTTY, 0); os.execv(sys.argv[1], sys.argv[1:])"
            )
            child = subprocess.Popen(
                [sys.executable, "-I", "-c", own_terminal, *mac.argv("compare")],
                stdin=slave,
                stdout=slave,
                stderr=slave,
                env=env,
            )
            os.close(slave)
            shown = b""
            while b"Voxl password: " not in shown:
                shown += os.read(master, 1024)
            os.write(master, PASSWORD.encode() + b"\n")
            while b"Restarting with" not in shown:
                shown += os.read(master, 1024)
            while mac.job is None or mac.job["path"] == str(mac.plist):
                time.sleep(0.01)
            os.close(master)
            # Python turns this into 120 when it cannot flush to a dead terminal.
            self.assertIn(child.wait(30), (120, 128 + signal.SIGHUP))
            self.assertNotIn(PASSWORD.encode(), shown)
            self.assertEqual(mac.intact(), [])
            self.assertEqual(mac.restarts(), 2)


class Pieces(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tool = load()

    def encoder(self, *args, **job):
        data = plistlib.dumps({"ProgramArguments": ["voxl", *args]} | job)
        changed = plistlib.loads(self.tool.with_encoder(data, "videotoolbox"))
        return changed["ProgramArguments"][1:]

    def test_arguments(self):
        flag = "--encoder=videotoolbox"
        self.assertEqual(self.encoder(), [flag])
        self.assertEqual(
            self.encoder("--port", "1", "--mic"), ["--port", "1", "--mic", flag]
        )
        self.assertEqual(self.encoder("--encoder", "x264", "--a"), [flag, "--a"])
        self.assertEqual(self.encoder("--encoder", "--a"), [flag, "--a"])
        # Every occurrence, because the last one wins, and in place, because a bare
        # flag takes the word after it as its value.
        self.assertEqual(
            self.encoder("--encoder=x264", "--a", "--encoder=x264", "b"),
            [flag, "--a", flag, "b"],
        )
        self.assertEqual(
            self.encoder("--encoder-threads=2"), ["--encoder-threads=2", flag]
        )
        data = plistlib.dumps({"Program": "/voxl"}, fmt=plistlib.FMT_BINARY)
        changed = self.tool.with_encoder(data, "x264")
        self.assertTrue(changed.startswith(b"bplist00"))
        self.assertEqual(
            plistlib.loads(changed)["ProgramArguments"], ["/voxl", "--encoder=x264"]
        )

    def test_options_match_voxl(self):
        self.assertEqual(
            self.tool.options(
                ["--basic_auth_user", "me", "--a", "--port=1", "--port=2"]
            ),
            {"basic-auth-user": "me", "a": "true", "port": "2"},
        )

    def test_cpu_times(self):
        self.assertAlmostEqual(self.tool.seconds_of("0:12.34"), 12.34)
        self.assertAlmostEqual(self.tool.seconds_of("1234:56.78"), 74096.78)
        self.assertEqual(self.tool.seconds_of("1-02:03:04"), 93784)

    def test_processes_that_come_and_go(self):
        use = self.tool.Usage()
        use.add({1: (0, 10.0, 1024, "a")}, [1], True)
        use.add({1: (0, 11.0, 1024, "a"), 2: (1, 3.0, 1024, "a")}, [1, 2], False)
        use.add({1: (0, 12.0, 1024, "a")}, [1], False)
        self.assertEqual(use.percent(10), 50)

    def test_children_of_a_wrapper(self):
        table = {1: (0,), 5: (1,), 6: (5,), 7: (6,), 8: (1,)}
        self.assertEqual(self.tool.family(table, 5), {5, 6, 7})


if __name__ == "__main__":
    kind = sys.argv[1] if len(sys.argv) > 2 else ""
    if kind == "launchctl":
        sys.exit(fake_launchctl(Path(sys.argv[2]), sys.argv[3:]))
    elif kind == "ps":
        fake_ps(Path(sys.argv[2]))
    elif kind == "top":
        fake_top(sys.argv[3:])
    elif kind == "script":
        script(Path(sys.argv[2]), sys.argv[3:])
    else:
        unittest.main()
