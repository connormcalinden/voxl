"""Offline update tests. No real install, release key, network or user services."""
import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch, call

ROOT = Path(__file__).resolve().parents[1]
loader = importlib.machinery.SourceFileLoader("updater", str(ROOT / "voxl-client-update"))
u = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
loader.exec_module(u)


def binary(v):
    return f'#!/bin/sh\ntest "$1" = "--version" || exit 1\necho voxl-client {v}\n'.encode()


def archive(v, kind=tarfile.REGTYPE, copies=1):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        for name in ["../escaped", "voxl-client/install.sh"] + ["voxl-client/voxl-client"] * copies:
            member = tarfile.TarInfo(name)
            member.type = kind
            data = binary(v) if kind == tarfile.REGTYPE else b""
            member.size = len(data)
            tar.addfile(member, io.BytesIO(data))
    return buf.getvalue()


def release(tag, draft=False, prerelease=False):
    return dict(tag_name=tag, draft=draft, prerelease=prerelease, assets=[])


class Updates(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)
        self.key = self.dir / "test-key"
        subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", self.key], check=True)
        pub = subprocess.check_output(["openssl", "pkey", "-in", self.key, "-pubout"])
        self.bin = self.dir / "bin/voxl-client"
        self.bin.parent.mkdir()
        self.bin.write_bytes(binary("0.1.0"))
        self.bin.chmod(0o755)
        self.bin.with_name("voxl-client-update").touch()
        patches = patch.multiple(
            u, BIN=self.bin, PREVIOUS=self.bin.with_suffix(".previous"),
            BLOCKED=self.bin.with_suffix(".blocked"), LAST=self.bin.with_suffix(".last-update"),
            UNITS=self.dir / "units", PUBLIC=pub)
        patches.start()
        self.addCleanup(patches.stop)
        self.assets = {}
        self.v = "0.1.1"
        self.payload = archive(self.v)
        self.sign()
        mock = patch.object(u, "fetch", side_effect=self.fetch)
        mock.start()
        self.addCleanup(mock.stop)

    def sign(self):
        sha = hashlib.sha256(self.payload).hexdigest()
        sums = self.dir / "SHA256SUMS"
        sums.write_text(f"# {u.PREFIX}{self.v}\n{sha}  {u.PACKAGE}\n")
        sig = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-inkey", self.key,
                                       "-rawin", "-in", sums])
        self.assets = {u.PACKAGE: self.payload, "SHA256SUMS": sums.read_bytes(), "SHA256SUMS.sig": sig}

    def fetch(self, url, limit):
        if url.startswith("https://api.github.com/"):
            item = release(u.PREFIX + self.v)
            item["assets"] = [dict(name=k, digest="sha256:" + hashlib.sha256(v).hexdigest())
                              for k, v in self.assets.items()]
            return json.dumps([item]).encode()
        return self.assets[url.rsplit("/", 1)[-1]]

    def test_only_stable_numeric_viewer_tags(self):
        items = [release("desktop-0.4.2-15"), release(u.PREFIX + "1.0.0", draft=True),
                 release(u.PREFIX + "2.0.0", prerelease=True), release(u.PREFIX + "0.1.10"),
                 release(u.PREFIX + "0.1.9"), release(u.PREFIX + "3.0.0-rc1"),
                 release(u.PREFIX + "4.0.0/other")]
        with patch.object(u, "fetch", return_value=json.dumps(items)):
            self.assertEqual(u.latest(), ("0.1.10", {}))

    def test_check_and_replace_without_modifying_open_binary(self):
        self.assertIn("available", u.update("check"))
        with self.bin.open("rb") as old:
            u.update("apply")
            self.assertEqual(old.read(), binary("0.1.0"))
        self.assertEqual(u.installed(self.bin), "0.1.1")
        self.assertEqual(u.installed(u.PREVIOUS), "0.1.0")
        self.assertFalse((self.dir / "escaped").exists())
        self.assertFalse((self.bin.parent / "escaped").exists())
        self.assertIn("up to date", u.update("apply"))

    def test_no_downgrade(self):
        self.v = "0.0.9"
        self.assertIn("up to date", u.update("apply"))
        self.assertEqual(u.installed(self.bin), "0.1.0")

    def test_rollback_skips_broken_version_and_accepts_next(self):
        u.update("apply")
        self.bin.write_bytes(b"broken")
        u.update("rollback")
        self.assertEqual(u.installed(self.bin), "0.1.0")
        self.assertIn("Skipping", u.update("apply"))
        self.v = "0.1.2"
        self.payload = archive(self.v)
        self.sign()
        u.update("apply")
        self.assertEqual(u.installed(self.bin), self.v)

    def reject(self, problem):
        before = self.bin.stat().st_ino
        with self.assertRaisesRegex(ValueError, problem):
            u.update("apply")
        self.assertEqual(self.bin.stat().st_ino, before)
        self.assertFalse(u.PREVIOUS.exists())
        self.assertFalse(list(self.bin.parent.glob(".voxl-update-*")))

    def test_tampered_signature(self):
        self.assets["SHA256SUMS.sig"] = bytes(64)
        self.reject("signature")

    def test_tampered_package_with_matching_github_digest(self):
        self.assets[u.PACKAGE] += b"extra"
        self.reject("Signed checksum")

    def test_replayed_old_signature(self):
        self.v = "0.1.2"
        self.reject("release version")

    def test_missing_or_bad_digest(self):
        with patch.object(u, "latest", return_value=(self.v, {})):
            self.reject("Missing release digest")
        with patch.object(u, "latest", return_value=(self.v, {"SHA256SUMS": "sha256:bad"})):
            self.reject("failed verification")

    def test_version_mismatch_and_failed_startup(self):
        for v, reason in [("0.1.2", "executable does not match"), ("invalid", "startup check")]:
            self.payload = archive(v)
            self.sign()
            self.reject(reason)

    def test_invalid_archive_entries(self):
        for payload in (archive(self.v, tarfile.SYMTYPE), archive(self.v, copies=0),
                        archive(self.v, copies=2)):
            self.payload = payload
            self.sign()
            self.reject("executable")

    def test_busy_install(self):
        with patch.object(u.sys, "argv", ["update", "apply"]), \
                patch.object(u.platform, "freedesktop_os_release", return_value={"ID": "cachyos"}), \
                patch.object(u.platform, "machine", return_value="x86_64"), \
                patch.object(u.os, "geteuid", return_value=1000):
            fd = os.open(self.bin.parent, os.O_DIRECTORY)
            try:
                u.fcntl.flock(fd, u.fcntl.LOCK_EX)
                with self.assertRaisesRegex(ValueError, "in progress"):
                    u.main()
            finally:
                os.close(fd)

    def test_schedule_is_viewer_only(self):
        with patch.object(u, "systemctl", return_value=0) as ctl:
            u.schedule(True)
            u.schedule(False)
            self.assertEqual(ctl.call_args_list, [
                call("daemon-reload"), call("enable", "--now", u.TIMER),
                call("is-active", "--quiet", u.TIMER), call("disable", "--now", u.TIMER)])
        self.assertIn("voxl-client-update", (u.UNITS / u.SERVICE).read_text())
        self.assertNotIn("voxl-fork", (u.UNITS / u.TIMER).read_text())


if __name__ == "__main__":
    unittest.main()
