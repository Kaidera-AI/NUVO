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

    def test_uninstall_reports_owned_files_and_preserves_data_until_purge(self):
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
            with contextlib.redirect_stdout(terminal):
                installer.uninstall(prefix, data, False)
            self.assertIn("removed bin/nuvo", terminal.getvalue())
            self.assertIn("removed libexec/nuvo/nuvo", terminal.getvalue())
            self.assertIn("removed libexec/nuvo/LICENSE", terminal.getvalue())
            self.assertFalse((prefix / "libexec" / "nuvo").exists())
            self.assertEqual(journal.read_bytes(), b"synthetic user state")
            installer.uninstall(prefix, data, True)
            self.assertFalse(data.exists())


if __name__ == "__main__":
    unittest.main()
