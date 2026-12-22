"""Exercise the updater in a disposable directory without touching system services."""

import fcntl
import hashlib
import http.server
import io
import json
import runpy
import ssl
import subprocess
import tarfile
import tempfile
import threading
import unittest
import zipfile
from pathlib import Path
from unittest.mock import Mock, patch

up = runpy.run_path(str(Path(__file__).resolve().parents[1] / "desktop/voxl-update"))
# Any certificate will do as an authority here.
AUTHORITY = Path(__file__).resolve().parents[1] / "desktop/build/signing-cert.pem"
OLD = "desktop-0.4.1-4"
NEW = "desktop-0.4.1-11"


class Updates(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.binary = self.root / "voxl"
        self.candidate = self.root / "stage" / "voxl"
        self.candidate.parent.mkdir()
        self.binary.write_bytes(b"old")
        self.candidate.write_bytes(b"new")
        self.cfg = {"binary": str(self.binary), "current": OLD, "extension": True}
        self.state = self.root / "state.json"
        self.restart = Mock()
        self.extension = Mock()
        changes = patch.dict(
            up["replace"].__globals__,
            {
                "STATE": self.state,
                "build_id": lambda p: p.read_text(),
                "probe": lambda c: ("id", self.binary.read_text()),
                "restart": self.restart,
                "extension": self.extension,
            },
        )
        changes.start()
        self.addCleanup(changes.stop)

    def test_connected(self):
        with self.binary.open("rb") as active:
            fcntl.flock(active, fcntl.LOCK_SH)
            up["replace"](self.cfg, self.candidate, NEW)
            self.restart.assert_not_called()
            self.assertEqual(self.binary.read_bytes(), b"old")

    def test_failed_restart(self):
        self.restart.side_effect = [RuntimeError("failed restart"), None]
        with self.assertRaisesRegex(RuntimeError, "failed restart"):
            up["replace"](self.cfg, self.candidate, NEW)
        self.assertEqual(self.binary.read_bytes(), b"old")
        self.assertEqual(self.restart.call_count, 2)
        self.assertEqual(json.loads(self.state.read_text())["blocked"], NEW)

    def test_replace_and_manual_rollback(self):
        up["replace"](self.cfg, self.candidate, NEW)
        self.assertEqual(self.binary.read_bytes(), b"new")
        self.assertEqual((self.root / "voxl.voxl-previous").read_bytes(), b"old")
        cfg = json.loads(self.state.read_text())
        cfg["extension"] = False
        up["update"](cfg, "rollback")
        self.assertEqual(self.binary.read_bytes(), b"old")
        self.assertEqual(json.loads(self.state.read_text())["blocked"], NEW)

    def test_release_integrity(self):
        package = up["PACKAGE"]
        sha = lambda data: hashlib.sha256(data).hexdigest()
        for manifest, body in [
            (b"wrong", b"good"),
            ((sha(b"good") + "  " + package).encode(), b"bad"),
        ]:
            assets = {
                "SHA256SUMS": "sha256:" + sha(manifest),
                package: "sha256:" + sha(b"good"),
            }
            with (
                patch.dict(
                    up["download"].__globals__, fetch=Mock(side_effect=[manifest, body])
                ),
                self.assertRaises(ValueError),
            ):
                up["download"](NEW, assets)

    def test_both_archives(self):
        for mac in (False, True):
            name = "voxl-macos-universal" if mac else "voxl-cachyos-x86_64"
            data = io.BytesIO()
            if mac:
                with zipfile.ZipFile(data, "w") as arc:
                    arc.write(self.binary, name + "/voxl")
                    arc.writestr("../unsafe", b"ignored")
            else:
                with tarfile.open(fileobj=data, mode="w:gz") as arc:
                    arc.add(self.binary, name + "/voxl")
                    arc.add(self.binary, "../unsafe")
            out = self.root / name
            with patch.dict(up["unpack"].__globals__, MAC=mac, PACKAGE=name + ".zip"):
                up["unpack"](data.getvalue(), out)
            self.assertEqual(out.read_bytes(), b"old")
            self.assertFalse((self.root.parent / "unsafe").exists())

    def test_probe_address(self):
        class Health(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.send_header("x-voxl-instance", "id")
                self.send_header("x-voxl-viewer", "viewer")
                self.end_headers()
                self.wfile.write(b"ok")

            def log_message(self, *_):
                pass

        # Like a host started with --addr: nothing answers on 127.0.0.1.
        with http.server.HTTPServer(("127.0.0.2", 0), Health) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            cfg = {"port": server.server_port}
            probe = up["probe"]  # setUp replaces only the one the updater calls
            with self.assertRaises(OSError):
                probe(cfg)
            self.assertEqual(probe({**cfg, "addr": "127.0.0.2"}), ("id", "viewer"))
            server.shutdown()

    def test_python_without_authorities_on_mac(self):
        """It uses the list macOS keeps, and still verifies."""
        bundle = self.root / "cert.pem"
        bundle.write_bytes(AUTHORITY.read_bytes())
        empty = lambda: ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        for mac, found in ((True, 1), (False, 0)):
            with (
                patch.object(ssl, "create_default_context", empty),
                patch.dict(
                    up["trusted"].__globals__, MAC=mac, MAC_AUTHORITIES=str(bundle)
                ),
            ):
                context = up["trusted"]()
            self.assertEqual(context.cert_store_stats()["x509"], found)
            self.assertEqual(context.verify_mode, ssl.CERT_REQUIRED)
            self.assertTrue(context.check_hostname)

    def test_same_signature_on_mac(self):
        """An update macOS would ask permission for again is refused before the restart."""
        rule = 'identifier "com.connormcalinden.voxl" and certificate root = H"fc47"'
        for shown in ("designated => ", "# designated => "):
            calls = []

            def run(*argv, **_):
                calls.append(argv)
                return Mock(stdout=shown + rule + "\n")

            with patch.dict(up["keeps_permissions"].__globals__, run=run):
                up["keeps_permissions"](self.binary, self.candidate)
            self.assertEqual(calls[1][-3:], ("-R", "=" + rule, self.candidate))

        def refuse(*argv, **_):
            if "--verify" in argv:
                raise subprocess.CalledProcessError(3, argv)
            return Mock(stdout='# designated => cdhash H"00"\n')

        with (
            patch.dict(up["keeps_permissions"].__globals__, run=refuse),
            self.assertRaisesRegex(ValueError, "ask for Screen Recording"),
        ):
            up["keeps_permissions"](self.binary, self.candidate)

    def test_restore_reloads_a_lost_mac_service(self):
        lost = subprocess.CalledProcessError(113, "launchctl")
        for mac in (True, False):
            steps = Mock()
            steps.restart.side_effect = lost
            with patch.dict(
                up["restore"].__globals__,
                MAC=mac,
                restart=steps.restart,
                reload=steps.reload,
                ready=steps.ready,
            ):
                if mac:
                    up["restore"](self.cfg, "old")
                    steps.reload.assert_called_once_with(self.cfg)
                    steps.ready.assert_called_once_with(self.cfg, "old", None)
                else:
                    with self.assertRaises(subprocess.CalledProcessError):
                        up["restore"](self.cfg, "old")
                    steps.reload.assert_not_called()

    def test_versions(self):
        self.assertGreater(up["version"](NEW), up["version"]("desktop-0.4.1-10"))
        with self.assertRaises(ValueError):
            up["version"]("desktop-0.4.1-11-rc")


if __name__ == "__main__":
    unittest.main()
