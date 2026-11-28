#!/bin/sh
# Copyright 2026 Kaidera AI
# SPDX-License-Identifier: Apache-2.0
set -eu
exec python3 -I - "$@" <<'PYTHON'
import argparse
import hashlib
import http.client
import json
import os
import platform
import re
import shutil
import ssl
import stat
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path
from urllib.parse import urlsplit

VERSION = "0.1.0"
ORIGIN = "github.com"
RELEASE_PATH = f"/Kaidera-AI/NUVO/releases/download/v{VERSION}/"
REDIRECT_HOSTS = frozenset(("objects.githubusercontent.com", "release-assets.githubusercontent.com"))
PRINCIPAL = "nuvo"
NAMESPACE = "nuvo-release"
# D135. Insert only the separately reviewed NUVO Ed25519 public key at release.
RELEASE_PUBLIC_KEY = ""
ARCHIVES = {
    "linux": f"nuvo-{VERSION}-x86_64-linux.tar.gz",
    "macos": f"nuvo-{VERSION}-arm64-macos.zip",
}
EXECUTABLES = {"linux": "nuvo", "macos": "Nuvo.app/Contents/MacOS/nuvo"}
COMMON = frozenset(("LICENSE", "NOTICE", "release.json"))
MARKER = ".nuvo-install.json"
MAX_ARCHIVE = 128 * 1024 * 1024
MAX_EXTRACTED = 256 * 1024 * 1024
MAX_FILES = 256
SMALL = 64 * 1024
DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
FILE_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK
MANIFEST_LINE = re.compile(r"([0-9a-f]{64}) [ *]([A-Za-z0-9][A-Za-z0-9._-]{0,127})")
PART = re.compile(r"[A-Za-z0-9_-][A-Za-z0-9._-]{0,127}")
SHA = re.compile(r"[0-9a-f]{64}")


class InstallError(Exception):
    pass


class Arguments(argparse.ArgumentParser):
    def error(self, _message):
        raise InstallError("invalid installer arguments")


def host_platform():
    system = platform.system()
    cpu = platform.machine()
    if system == "Linux" and cpu == "x86_64":
        return "linux", "x86_64-unknown-linux-gnu"
    if system == "Darwin" and cpu == "arm64":
        return "macos", "aarch64-apple-darwin"
    raise InstallError("unsupported platform")


def download_target(location):
    if (not location or len(location) > 4096 or not location.isascii()
            or any(ord(char) <= 32 or ord(char) == 127 for char in location)
            or "\\" in location or "#" in location):
        raise InstallError("release redirect refused")
    url = urlsplit(location)
    # Match the complete authority to exclude ports, userinfo and suffixes.
    if url.scheme != "https" or url.netloc not in REDIRECT_HOSTS or not url.path.startswith("/"):
        raise InstallError("release redirect refused")
    return url.netloc, url.path + (f"?{url.query}" if url.query else "")


def open_http(host):
    return http.client.HTTPSConnection(host, 443, timeout=30, context=ssl.create_default_context())


def copy_bounded(source, destination, limit):
    remaining = limit
    with destination.open("xb") as output:
        while block := source.read(min(1024 * 1024, remaining + 1)):
            if len(block) > remaining:
                raise InstallError("release asset exceeds size limit")
            output.write(block)
            remaining -= len(block)


def fetch(name, destination, limit):
    host, target = ORIGIN, RELEASE_PATH + name
    for hop in range(2):
        connection = open_http(host)
        try:
            connection.request("GET", target, headers={
                "Accept": "application/octet-stream",
                "User-Agent": "NUVO-release-installer",
            })
            response = connection.getresponse()
            if response.status == 200:
                copy_bounded(response, destination, limit)
                return
            if hop == 0 and response.status == 302:
                locations = [value for field, value in response.getheaders()
                             if field.lower() == "location"]
                if len(locations) == 1:
                    host, target = download_target(locations[0])
                    continue
            raise InstallError("unexpected release response")
        finally:
            connection.close()
    raise InstallError("release redirect refused")


def copy_staged(root, name, destination, limit):
    directory = os.open(root, DIR_FLAGS)
    try:
        with os.fdopen(os.open(name, FILE_FLAGS, dir_fd=directory), "rb") as source:
            if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
                raise InstallError("staged asset must be a regular file")
            copy_bounded(source, destination, limit)
    finally:
        os.close(directory)


def digest(path):
    value = hashlib.sha256()
    with os.fdopen(os.open(path, FILE_FLAGS), "rb") as stream:
        meta = os.fstat(stream.fileno())
        if (not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.geteuid()
                or meta.st_nlink != 1 or meta.st_mode & 0o022):
            raise InstallError("digest source refused")
        while block := stream.read(1024 * 1024):
            value.update(block)
    return value.hexdigest()


def command(argv, data=None):
    return subprocess.run(argv, input=data, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          env={"PATH": os.defpath, "LC_ALL": "C"}, timeout=90, check=False)


def require_anchor():
    if not re.fullmatch(r"ssh-ed25519 [A-Za-z0-9+/]+={0,2}", RELEASE_PUBLIC_KEY):
        raise InstallError("NUVO release trust anchor is pending")


def verify_manifest(work):
    require_anchor()
    manifest = (work / "SHA256SUMS").read_bytes()
    allowed = work / "allowed-signers"
    allowed.write_text(f'{PRINCIPAL} namespaces="{NAMESPACE}" {RELEASE_PUBLIC_KEY}\n', encoding="ascii")
    verify = command(["/usr/bin/ssh-keygen", "-Y", "verify", "-f", str(allowed),
                      "-I", PRINCIPAL, "-n", NAMESPACE, "-s", str(work / "SHA256SUMS.sig")], manifest)
    if verify.returncode:
        raise InstallError("release manifest signature refused")
    values = {}
    for line in manifest.decode("ascii").splitlines():
        match = MANIFEST_LINE.fullmatch(line)
        if match is None or match[2] in values:
            raise InstallError("release manifest entry refused")
        values[match[2]] = match[1]
    if not all(name in values for name in ARCHIVES.values()):
        raise InstallError("signed manifest misses a platform archive")
    return values


def safe_member(name, system, directory=False):
    if not name or any(not PART.fullmatch(part) for part in name.split("/")):
        return False
    if name in COMMON:
        return not directory
    if system == "linux":
        return name == "nuvo" and not directory
    return (name == "Nuvo.app" and directory) or name.startswith("Nuvo.app/")


def precheck(entries, system, apple_metadata=False):
    seen = set()
    total = 0
    for name, directory, size, mode in entries:
        name = name.rstrip("/") if directory else name
        metadata = apple_metadata and name.split("/")[0] == "__MACOSX"
        if metadata:
            parts = name.split("/")
            if any(not PART.fullmatch(part) and not part.startswith("._") for part in parts):
                raise InstallError("archive metadata entry refused")
            if any(re.fullmatch(r"\._[A-Za-z0-9._-]{1,126}", part) is None
                   for part in parts if part.startswith("._")):
                raise InstallError("archive metadata entry refused")
            if not directory and not parts[-1].startswith("._"):
                raise InstallError("archive metadata entry refused")
        elif not safe_member(name, system, directory):
            raise InstallError("archive path refused")
        if (name in seen or size < 0 or mode & 0o7000
                or stat.S_IFMT(mode) not in (0, stat.S_IFDIR if directory else stat.S_IFREG)):
            raise InstallError("archive member type refused")
        seen.add(name)
        total += size
        if len(seen) > MAX_FILES or total > MAX_EXTRACTED:
            raise InstallError("archive expansion limit exceeded")
    if not (COMMON | {EXECUTABLES[system]}) <= seen:
        raise InstallError("archive payload is incomplete")


def extract(archive, payload, system):
    if system == "macos":
        with zipfile.ZipFile(archive) as zipped:
            infos = zipped.infolist()
            if any(item.flag_bits & 1 for item in infos):
                raise InstallError("encrypted archive refused")
            precheck(((item.filename, item.is_dir(), item.file_size, item.external_attr >> 16)
                      for item in infos), system, apple_metadata=True)
        # ditto restores the Apple packaging metadata after bounded layout checks.
        if command(["/usr/bin/ditto", "-x", "-k", str(archive), str(payload)]).returncode:
            raise InstallError("Mac archive extraction failed")
        if command(["/usr/bin/codesign", "--verify", "--deep", "--strict",
                    str(payload / "Nuvo.app")]).returncode:
            raise InstallError("Mac code signature refused")
        return

    with tarfile.open(archive, "r:gz") as tar:
        checked = []
        for item in tar:
            if len(checked) == MAX_FILES or not item.isfile():
                raise InstallError("Linux archive member type refused")
            checked.append(item)
        precheck(((item.name, False, item.size, item.mode) for item in checked), system)
        for item in checked:
            stream = tar.extractfile(item)
            if stream is None:
                raise InstallError("Linux archive payload missing")
            with stream, (payload / item.name).open("xb") as output:
                shutil.copyfileobj(stream, output)
            (payload / item.name).chmod(0o755 if item.name == EXECUTABLES[system] else 0o644)


def directory_chain(path, create=False):
    if path.anchor != "/" or path == Path("/") or ".." in path.parts:
        raise InstallError("installer directory refused")
    current = Path("/")
    for part in path.parts[1:]:
        current /= part
        if create:
            try:
                current.mkdir(mode=0o755)
            except FileExistsError:
                pass
        meta = current.lstat()
        if (not stat.S_ISDIR(meta.st_mode) or meta.st_uid not in (0, os.geteuid())
                or (meta.st_mode & 0o022 and not meta.st_mode & stat.S_ISVTX)):
            raise InstallError("installer directory refused")
    if meta.st_uid != os.geteuid() or meta.st_mode & 0o022:
        raise InstallError("installer directory is not owner-controlled")


def inventory(payload, system):
    files = {}
    directories = []
    for base, dirs, names in os.walk(payload, followlinks=False):
        for entry in dirs + names:
            path = Path(base) / entry
            relative = path.relative_to(payload).as_posix()
            meta = path.lstat()
            directory = entry in dirs
            if (not safe_member(relative, system, directory)
                    or (directory and not stat.S_ISDIR(meta.st_mode))
                    or (not directory and (not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1))):
                raise InstallError("extracted payload layout refused")
            if directory:
                directories.append(relative)
            else:
                files[relative] = digest(path)
    if (not (COMMON | {EXECUTABLES[system]}) <= files.keys()
            or len(files) + len(directories) > MAX_FILES):
        raise InstallError("extracted payload is incomplete")
    return files, sorted(directories)


def install_verified(archive, manifest_digest, prefix, system, target):
    libexec = prefix / "libexec"
    bin_dir = prefix / "bin"
    package = libexec / "nuvo"
    link = bin_dir / "nuvo"
    directory_chain(libexec, create=True)
    directory_chain(bin_dir, create=True)
    if os.path.lexists(package) or os.path.lexists(link):
        raise InstallError("existing install path must be cleared first")
    with tempfile.TemporaryDirectory(prefix=".nuvo-install-", dir=libexec) as scratch:
        payload = Path(scratch) / "payload"
        payload.mkdir()
        extract(archive, payload, system)
        files, directories = inventory(payload, system)
        build = json.loads((payload / "release.json").read_bytes())
        if (build.get("version") != VERSION or build.get("target") != target
                or not re.fullmatch(r"[0-9a-f]{40}", build.get("commit", ""))
                or build.get("nuvo_sha256") != files[EXECUTABLES[system]]):
            raise InstallError("signed build metadata refused")
        result = command([str(payload / EXECUTABLES[system]), "--version"])
        if result.returncode or result.stdout != f"nuvo {VERSION}\n".encode():
            raise InstallError("binary version proof failed")
        (payload / MARKER).write_text(json.dumps({
            "schema":1, "system":system, "files":files, "directories":directories,
            "archive_sha256":manifest_digest,
        }, sort_keys=True), encoding="ascii")
        payload.rename(package)
        try:
            link.symlink_to(f"../libexec/nuvo/{EXECUTABLES[system]}")
        except OSError:
            shutil.rmtree(package)
            raise
    print(f"archive_sha256 {manifest_digest}")
    print(f"nuvo {VERSION}")


def install(staged, prefix, system, target):
    require_anchor()
    with tempfile.TemporaryDirectory(prefix="nuvo-verify-") as directory:
        work = Path(directory)
        for name in ("SHA256SUMS", "SHA256SUMS.sig", ARCHIVES[system]):
            limit = MAX_ARCHIVE if name == ARCHIVES[system] else SMALL
            if staged is None:
                fetch(name, work / name, limit)
            else:
                copy_staged(staged, name, work / name, limit)
            (work / name).chmod(0o400)
        expected = verify_manifest(work)[ARCHIVES[system]]
        archive = work / ARCHIVES[system]
        if digest(archive) != expected:
            raise InstallError("archive digest mismatch before extraction")
        install_verified(archive, expected, prefix, system, target)


def owned_install(package, link):
    directory_chain(package)
    marker = package / MARKER
    with os.fdopen(os.open(marker, FILE_FLAGS), "rb") as stream:
        meta = os.fstat(stream.fileno())
        if (not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.geteuid()
                or meta.st_nlink != 1 or meta.st_mode & 0o022):
            raise InstallError("install record refused")
        raw = stream.read(SMALL + 1)
    if len(raw) > SMALL:
        raise InstallError("install record refused")
    record = json.loads(raw)
    system = record.get("system")
    files = record.get("files")
    if record.get("schema") != 1 or system not in EXECUTABLES or not isinstance(files, dict):
        raise InstallError("install record refused")
    if len(files) > MAX_FILES or not (COMMON | {EXECUTABLES[system]}) <= files.keys():
        raise InstallError("install record refused")
    if os.path.lexists(link) and (not link.is_symlink()
            or os.readlink(link) != f"../libexec/nuvo/{EXECUTABLES[system]}"):
        raise InstallError("installed bin entry has changed")
    for name, expected in files.items():
        if not safe_member(name, system) or not isinstance(expected, str) or not SHA.fullmatch(expected):
            raise InstallError("install record refused")
        path = package / name
        if not os.path.lexists(path):
            continue
        directory_chain(path.parent)
        meta = path.lstat()
        if not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.geteuid() or digest(path) != expected:
            raise InstallError("installed file has changed")
    # Records written before directories were inventoried prove only file parents.
    file_parents = {parent.as_posix() for name in files for parent in Path(name).parents
                    if parent != Path(".")}
    directories = record.get("directories", list(file_parents))
    if (not isinstance(directories, list) or len(directories) + len(files) > MAX_FILES
            or any(not isinstance(name, str) or not safe_member(name, system, directory=True)
                   for name in directories)):
        raise InstallError("install record refused")
    known_dirs = set(directories)
    if len(known_dirs) != len(directories) or not file_parents <= known_dirs:
        raise InstallError("install record refused")

    def walk_error(error):
        raise error

    for base, dirs, names in os.walk(package, onerror=walk_error, followlinks=False):
        for name in dirs:
            path = Path(base) / name
            if path.relative_to(package).as_posix() not in known_dirs:
                raise InstallError("untracked contents in NUVO install; move them out and retry")
            directory_chain(path)
        for name in names:
            path = Path(base) / name
            if path != marker and path.relative_to(package).as_posix() not in files:
                raise InstallError("untracked contents in NUVO install; move them out and retry")
    return files, known_dirs, raw


def uninstall(prefix, purge):
    package = prefix / "libexec" / "nuvo"
    link = prefix / "bin" / "nuvo"
    if os.path.lexists(package):
        if os.path.lexists(link):
            directory_chain(link.parent)
        files, directories, record_bytes = owned_install(package, link)
        if os.path.lexists(link):
            link.unlink()
            print("removed bin/nuvo")
        for name in sorted(files):
            path = package / name
            if os.path.lexists(path):
                path.unlink()
                print(f"removed libexec/nuvo/{name}")
        for name in sorted(directories, key=lambda path: (-path.count("/"), path)):
            try:
                (package / name).rmdir()
            except FileNotFoundError:
                pass
        directory = os.open(package, DIR_FLAGS)
        try:
            if set(os.listdir(directory)) != {MARKER}:
                raise InstallError("untracked contents in NUVO install; move them out and retry")
            os.unlink(MARKER, dir_fd=directory)
            try:
                package.rmdir()
            except OSError:
                # Keep a usable install record if the final removal fails.
                fd = os.open(MARKER, FILE_FLAGS | os.O_WRONLY | os.O_CREAT | os.O_EXCL,
                             0o600, dir_fd=directory)
                with os.fdopen(fd, "wb") as stream:
                    stream.write(record_bytes)
                raise
        finally:
            os.close(directory)
        print(f"removed libexec/nuvo/{MARKER}")
    elif os.path.lexists(link):
        raise InstallError("binary has no NUVO install record")
    if purge:
        print("No recorded NUVO user state to purge")


def main():
    parser = Arguments(description="Install or uninstall the signed NUVO release")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--from", dest="staged", type=Path, metavar="DIR")
    mode.add_argument("--uninstall", action="store_true")
    parser.add_argument("--prefix", type=Path, default=Path.home() / ".local")
    parser.add_argument("--purge", action="store_true",
                        help="request state cleanup; only recorded NUVO state is eligible")
    try:
        args = parser.parse_args()
        if args.purge and not args.uninstall:
            raise InstallError("--purge requires --uninstall")
        if args.uninstall:
            uninstall(args.prefix, args.purge)
        else:
            system, target = host_platform()
            install(args.staged, args.prefix, system, target)
    except InstallError as error:
        print(f"nuvo installer: {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError, TypeError, AttributeError, EOFError, RecursionError,
            http.client.HTTPException, subprocess.SubprocessError, tarfile.TarError, zipfile.BadZipFile):
        print("nuvo installer: operation refused", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
PYTHON
