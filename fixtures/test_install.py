# Copyright 2026 Kaidera AI
# SPDX-License-Identifier: Apache-2.0
"""Offline installer fixture draft. Uses a disposable signing key on execution."""

import contextlib
import hashlib
import io
import json
import subprocess
import tarfile
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
SOURCE = (ROOT / "install.sh").read_text(encoding="utf-8")
PYTHON = SOURCE.split("<<'PYTHON'\n", 1)[1].rsplit("\nPYTHON\n", 1)[0]
installer = types.ModuleType("installer_fixture")
exec(compile(PYTHON, "install.sh", "exec"), installer.__dict__)


class Response(io.BytesIO):
    def __init__(self, status, headers=(), body=b""):
        super().__init__(body)
        self.status = status
        self.headers = list(headers)

    def getheaders(self):
        return self.headers


class Connection:
    def __init__(self, response):
        self.response = response

    def request(self, method, target, headers):
        assert method == "GET"
        assert target.startswith("/") and "Authorization" not in headers

    def getresponse(self):
        return self.response

    def close(self):
        pass


class RedirectFixtures(unittest.TestCase):
    def test_each_allowed_host_is_used_and_a_third_is_not_contacted(self):
        cases = json.loads((ROOT / "fixtures/redirects.json").read_bytes())
        with tempfile.TemporaryDirectory(prefix="nuvo-urls-") as temp:
            for case in cases:
                with self.subTest(case=case["label"]):
                    destination = Path(temp) / case["label"]
                    contacted = []
                    responses = [
                        Response(302, [("Location", case["location"])]),
                        Response(200, body=b"synthetic"),
                    ]

                    def open_mock(host):
                        contacted.append(host)
                        return Connection(responses.pop(0))

                    terminal = io.StringIO()
                    with patch.object(installer, "open_http", open_mock), contextlib.redirect_stdout(terminal):
                        if case["next_host"] is None:
                            with self.assertRaises(installer.InstallError):
                                installer.fetch("SHA256SUMS", destination, 32)
                            self.assertEqual(contacted, ["github.com"])
                            self.assertFalse(destination.exists())
                        else:
                            installer.fetch("SHA256SUMS", destination, 32)
                            self.assertEqual(contacted, ["github.com", case["next_host"]])
                            self.assertEqual(destination.read_bytes(), b"synthetic")
                    self.assertNotIn("proof=synthetic", terminal.getvalue())

    def test_second_redirect_is_refused_even_to_an_approved_host(self):
        contact = []
        lines = [("Location", "https://objects.githubusercontent.com/fixture")]
        with tempfile.TemporaryDirectory(prefix="nuvo-redirect-") as temp:
            def open_mock(host):
                contact.append(host)
                return Connection(Response(302, lines))

            with patch.object(installer, "open_http", open_mock):
                with self.assertRaises(installer.InstallError):
                    installer.fetch("SHA256SUMS", Path(temp) / "fixture", 32)
            self.assertEqual(contact, ["github.com", "objects.githubusercontent.com"])


def sign_fixture(root, stage, linux_hash):
    key = root / "disposable-test-key"
    signer = "/usr/bin/ssh-keygen"
    subprocess.run([signer, "-q", "-t", "ed25519", "-N", "", "-f", str(key)],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    public = " ".join(key.with_suffix(".pub").read_text().split()[:2])
    (stage / "SHA256SUMS").write_text(
        f"{linux_hash}  {installer.ARCHIVES['linux']}\n"
        f"{'0' * 64}  {installer.ARCHIVES['macos']}\n", encoding="ascii",
    )
    subprocess.run([signer, "-Y", "sign", "-n", installer.NAMESPACE, "-f", str(key),
                    str(stage / "SHA256SUMS")],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    return public


def file_hash(data):
    return hashlib.sha256(data).hexdigest()


def make_archive(archive):
    binary = b"#!/bin/sh\nprintf 'nuvo 0.1.0\\n'\n"
    files = {
        "nuvo": binary, "LICENSE": b"fixture licence\n", "NOTICE": b"fixture notice\n",
        "release.json": json.dumps({
            "version": installer.VERSION, "target": "x86_64-unknown-linux-gnu",
            "commit": "1" * 40, "nuvo_sha256": file_hash(binary),
        }).encode(),
    }
    with tarfile.open(archive, "w:gz") as output:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = 0o755 if name == "nuvo" else 0o644
            output.addfile(info, io.BytesIO(data))


class InstallFixtures(unittest.TestCase):
    def test_tampered_archive_with_valid_signature_never_reaches_extraction(self):
        with tempfile.TemporaryDirectory(prefix="nuvo-tamper-") as temp:
            root = Path(temp).resolve()
            stage = root / "stage"
            stage.mkdir()
            archive = stage / installer.ARCHIVES["linux"]
            make_archive(archive)
            public = sign_fixture(root, stage, file_hash(archive.read_bytes()))
            with archive.open("ab") as stream:
                stream.write(b"tampered")
            prefix = root / "prefix"
            with patch.object(installer, "RELEASE_PUBLIC_KEY", public), patch.object(installer, "extract") as call:
                with self.assertRaisesRegex(installer.InstallError, "archive digest mismatch"):
                    installer.install(stage, prefix, "linux", "x86_64-unknown-linux-gnu")
                call.assert_not_called()
            self.assertFalse(prefix.exists())

    def test_uninstall_and_purge_preserve_state_without_a_record(self):
        with tempfile.TemporaryDirectory(prefix="nuvo-uninstall-") as temp:
            root = Path(temp).resolve()
            stage = root / "stage"
            stage.mkdir()
            archive = stage / installer.ARCHIVES["linux"]
            make_archive(archive)
            public = sign_fixture(root, stage, file_hash(archive.read_bytes()))
            prefix, data = root / "prefix", root / "state" / "nuvo"
            data.mkdir(parents=True)
            journal = data / "journal.jsonl"
            journal.write_bytes(b"synthetic user state")
            with patch.object(installer, "RELEASE_PUBLIC_KEY", public):
                installer.install(stage, prefix, "linux", "x86_64-unknown-linux-gnu")
            self.assertTrue((prefix / "bin" / "nuvo").is_symlink())
            terminal = io.StringIO()
            args = ["install.sh", "--uninstall", "--prefix", str(prefix)]
            with contextlib.redirect_stdout(terminal):
                with patch.object(installer.sys, "argv", args), patch.dict(
                    installer.os.environ, {"XDG_STATE_HOME": str(data.parent)}
                ):
                    self.assertEqual(installer.main(), 0)
            self.assertIn("removed bin/nuvo", terminal.getvalue())
            self.assertIn("removed libexec/nuvo/nuvo", terminal.getvalue())
            self.assertIn("removed libexec/nuvo/LICENSE", terminal.getvalue())
            self.assertFalse((prefix / "libexec" / "nuvo").exists())
            self.assertEqual(journal.read_bytes(), b"synthetic user state")
            terminal = io.StringIO()
            with contextlib.redirect_stdout(terminal):
                with patch.object(installer.sys, "argv", args + ["--purge"]), patch.dict(
                    installer.os.environ, {"XDG_STATE_HOME": str(data.parent)}
                ):
                    self.assertEqual(installer.main(), 0)
            self.assertEqual(journal.read_bytes(), b"synthetic user state")
            self.assertIn("No recorded NUVO user state to purge", terminal.getvalue())

    def test_untracked_package_file_refuses_then_uninstall_and_reinstall_succeed(self):
        with tempfile.TemporaryDirectory(prefix="nuvo-untracked-") as temp:
            root = Path(temp).resolve()
            stage = root / "stage"
            stage.mkdir()
            archive = stage / installer.ARCHIVES["linux"]
            make_archive(archive)
            public = sign_fixture(root, stage, file_hash(archive.read_bytes()))
            prefix = root / "prefix"
            package = prefix / "libexec" / "nuvo"
            link = prefix / "bin" / "nuvo"
            args = ["install.sh", "--uninstall", "--prefix", str(prefix)]

            with patch.object(installer, "RELEASE_PUBLIC_KEY", public):
                installer.install(stage, prefix, "linux", "x86_64-unknown-linux-gnu")
                marker_path = package / installer.MARKER
                old_record = json.loads(marker_path.read_bytes())
                old_record.pop("directories", None)
                marker_path.write_text(json.dumps(old_record))
                marker = marker_path.read_bytes()
                untracked = package / "personal.txt"
                untracked.write_bytes(b"untracked")
                stderr = io.StringIO()
                with patch.object(installer.sys, "argv", args), contextlib.redirect_stderr(stderr):
                    self.assertEqual(installer.main(), 1)
                self.assertIn("untracked", stderr.getvalue())
                self.assertEqual(untracked.read_bytes(), b"untracked")
                self.assertEqual((package / installer.MARKER).read_bytes(), marker)
                self.assertTrue(link.is_symlink())
                self.assertTrue((package / "nuvo").is_file())
                with self.assertRaisesRegex(installer.InstallError, "existing install path"):
                    installer.install(stage, prefix, "linux", "x86_64-unknown-linux-gnu")
                untracked.rename(root / "saved-personal.txt")
                with patch.object(installer.sys, "argv", args):
                    self.assertEqual(installer.main(), 0)
                self.assertFalse(package.exists())
                installer.install(stage, prefix, "linux", "x86_64-unknown-linux-gnu")
                self.assertTrue(link.is_symlink())
                self.assertEqual((root / "saved-personal.txt").read_bytes(), b"untracked")

                rmdir = Path.rmdir
                late_file = package / "late.txt"
                def create_late_file(path):
                    if path == package:
                        late_file.write_bytes(b"created during removal")
                    return rmdir(path)

                marker = marker_path.read_bytes()
                with patch.object(Path, "rmdir", create_late_file):
                    with patch.object(installer.sys, "argv", args), contextlib.redirect_stderr(io.StringIO()):
                        self.assertEqual(installer.main(), 1)
                self.assertEqual(marker_path.read_bytes(), marker)
                self.assertEqual(late_file.read_bytes(), b"created during removal")
                late_file.rename(root / "saved-late.txt")
                with patch.object(installer.sys, "argv", args):
                    self.assertEqual(installer.main(), 0)
                self.assertFalse(package.exists())

    def test_inventory_removes_recorded_empty_app_directory(self):
        with tempfile.TemporaryDirectory(prefix="nuvo-app-layout-") as temp:
            root = Path(temp).resolve()
            prefix = root / "prefix"
            target = "aarch64-apple-darwin"
            def extract_fixture(_archive, payload, _system):
                executable = payload / installer.EXECUTABLES["macos"]
                executable.parent.mkdir(parents=True)
                executable.write_bytes(b"#!/bin/sh\nprintf 'nuvo 0.1.0\\n'\n")
                executable.chmod(0o755)
                (executable.parent.parent / "Resources").mkdir()
                (payload / "LICENSE").write_text("fixture licence")
                (payload / "NOTICE").write_text("fixture notice")
                (payload / "release.json").write_text(json.dumps({
                    "version": installer.VERSION, "target": target, "commit": "1" * 40,
                    "nuvo_sha256": file_hash(executable.read_bytes()),
                }))

            with patch.object(installer, "extract", extract_fixture):
                installer.install_verified(root / "fixture.zip", "0" * 64, prefix, "macos", target)
            self.assertTrue((prefix / "libexec/nuvo/Nuvo.app/Contents/Resources").is_dir())
            installer.uninstall(prefix, False)
            self.assertFalse((prefix / "libexec/nuvo").exists())


if __name__ == "__main__":
    unittest.main()
