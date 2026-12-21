#!/usr/bin/env python3
"""Black-box tests for install.sh release selection and fallback."""

from __future__ import annotations

import hashlib
import io
import json
import os
import platform
import subprocess
import tarfile
import tempfile
import threading
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

REPO_DIR = Path(__file__).resolve().parents[1]
REPO = "higamigu/skm"


def detect_target() -> str:
    system = platform.system()
    if system == "Linux":
        os_part = "unknown-linux-gnu"
    elif system == "Darwin":
        os_part = "apple-darwin"
    else:
        raise RuntimeError(f"unsupported test platform: {system}")

    machine = platform.machine().lower()
    if machine in ("x86_64", "amd64"):
        arch_part = "x86_64"
    elif machine in ("aarch64", "arm64"):
        arch_part = "aarch64"
    else:
        raise RuntimeError(f"unsupported test architecture: {machine}")
    return f"{arch_part}-{os_part}"


TARGET = detect_target()


def asset_name(tag: str) -> str:
    return f"skm-{tag.removeprefix('v')}-{TARGET}.tar.gz"


def make_archive(version: str) -> bytes:
    script = f"#!/bin/sh\necho \"skm {version}\"\n".encode()
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as archive:
        info = tarfile.TarInfo("skm")
        info.size = len(script)
        info.mode = 0o755
        archive.addfile(info, io.BytesIO(script))
    return buf.getvalue()


def checksum_line(archive: bytes, name: str) -> str:
    return f"{hashlib.sha256(archive).hexdigest()}  {name}\n"


class Release:
    def __init__(self, tag: str, archives: dict[str, bytes], sums: str | None):
        self.tag = tag
        self.archives = archives
        self.sums = sums


def valid_release(tag: str) -> Release:
    archive = make_archive(tag.removeprefix("v"))
    name = asset_name(tag)
    return Release(tag, {name: archive}, checksum_line(archive, name))


def other_checksum(tag: str) -> str:
    return f"{'0' * 64}  skm-{tag.removeprefix('v')}-other.tar.gz\n"


class Fixture:
    def __init__(self, releases: list[Release], latest_tag: str):
        self.releases = releases
        self.by_tag = {release.tag: release for release in releases}
        self.latest_tag = latest_tag


def make_handler(fixture: Fixture):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):  # noqa: A002 - stdlib signature
            pass

        def do_GET(self):
            self._route(head=False)

        def do_HEAD(self):
            self._route(head=True)

        def _send(self, status: int, body: bytes = b"", *, head: bool, content_type="text/plain"):
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if not head and body:
                self.wfile.write(body)

        def _route(self, *, head: bool):
            path = urlsplit(self.path).path

            if path == f"/{REPO}/releases/latest":
                self.send_response(302)
                self.send_header("Location", f"/{REPO}/releases/tag/{fixture.latest_tag}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return

            if path.startswith(f"/{REPO}/releases/tag/"):
                self._send(200, b"", head=head)
                return

            if path == f"/api/repos/{REPO}/releases":
                body = json.dumps(
                    [{"tag_name": release.tag} for release in fixture.releases],
                    indent=2,
                ).encode()
                self._send(200, body, head=head, content_type="application/json")
                return

            prefix = f"/{REPO}/releases/download/"
            if path.startswith(prefix):
                rest = path[len(prefix):]
                tag, _, name = rest.partition("/")
                release = fixture.by_tag.get(tag)
                if release is None:
                    self._send(404, b"not found", head=head)
                    return
                if name == "SHA256SUMS":
                    if release.sums is None:
                        self._send(404, b"", head=head)
                    else:
                        self._send(200, release.sums.encode(), head=head)
                    return
                archive = release.archives.get(name)
                if archive is None:
                    self._send(404, b"", head=head)
                else:
                    self._send(200, archive, head=head, content_type="application/octet-stream")
                return

            self._send(404, b"", head=head)

    return Handler


def run_install(
    fixture: Fixture, *, extra_env: dict[str, str] | None = None
) -> tuple[subprocess.CompletedProcess[str], str | None]:
    server = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(fixture))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory() as temp_dir:
            install_dir = Path(temp_dir) / "bin"
            env = os.environ.copy()
            env.pop("SKM_VERSION", None)
            env.update(
                {
                    "SKM_GITHUB_URL": f"http://127.0.0.1:{server.server_port}",
                    "SKM_API_URL": f"http://127.0.0.1:{server.server_port}/api",
                    "SKM_INSTALL_DIR": str(install_dir),
                    "SKM_REPO": REPO,
                    "NO_PROXY": "127.0.0.1,localhost",
                    "no_proxy": "127.0.0.1,localhost",
                }
            )
            if extra_env:
                env.update(extra_env)

            result = subprocess.run(
                ["bash", str(REPO_DIR / "install.sh")],
                cwd=REPO_DIR,
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
            )

            installed = None
            binary = install_dir / "skm"
            if binary.exists():
                version = subprocess.run(
                    [str(binary), "--version"],
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=True,
                )
                installed = version.stdout.strip()
            return result, installed
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def detailed(result: subprocess.CompletedProcess[str]) -> str:
    return (
        f"expected success, got exit {result.returncode}\n"
        f"stdout:\n{result.stdout}\n"
        f"stderr:\n{result.stderr}"
    )


def test_falls_back_when_latest_asset_missing() -> None:
    latest = Release("v0.2.0", {}, other_checksum("v0.2.0"))
    older = valid_release("v0.1.1")
    result, installed = run_install(Fixture([latest, older], "v0.2.0"))
    assert result.returncode == 0, detailed(result)
    assert "Installed skm v0.1.1" in result.stdout, result.stdout
    assert installed == "skm 0.1.1", installed


def test_falls_back_when_latest_checksum_entry_missing() -> None:
    name = asset_name("v0.2.0")
    latest = Release(
        "v0.2.0",
        {name: make_archive("0.2.0")},
        other_checksum("v0.2.0"),
    )
    older = valid_release("v0.1.1")
    result, installed = run_install(Fixture([latest, older], "v0.2.0"))
    assert result.returncode == 0, detailed(result)
    assert "Installed skm v0.1.1" in result.stdout, result.stdout
    assert installed == "skm 0.1.1", installed


def test_uses_latest_when_asset_and_checksum_valid() -> None:
    latest = valid_release("v0.2.0")
    older = valid_release("v0.1.1")
    result, installed = run_install(Fixture([latest, older], "v0.2.0"))
    assert result.returncode == 0, detailed(result)
    assert "Installed skm v0.2.0" in result.stdout, result.stdout
    assert installed == "skm 0.2.0", installed


def test_accepts_release_without_checksum_file() -> None:
    latest = Release(
        "v0.2.0",
        {asset_name("v0.2.0"): make_archive("0.2.0")},
        None,
    )
    older = valid_release("v0.1.1")
    result, installed = run_install(Fixture([latest, older], "v0.2.0"))
    assert result.returncode == 0, detailed(result)
    assert "Installed skm v0.2.0" in result.stdout, result.stdout
    assert "SHA256SUMS not available" in result.stderr, result.stderr
    assert installed == "skm 0.2.0", installed


def test_explicit_version_does_not_fall_back() -> None:
    older = valid_release("v0.1.1")

    name = asset_name("v0.2.0")
    mismatched = Release(
        "v0.2.0",
        {name: make_archive("0.2.0")},
        other_checksum("v0.2.0"),
    )
    result, installed = run_install(
        Fixture([mismatched, older], "v0.2.0"),
        extra_env={"SKM_VERSION": "0.2.0"},
    )
    assert result.returncode != 0, detailed(result)
    assert "checksum entry for" in result.stderr, result.stderr
    assert "Installed skm v0.1.1" not in result.stdout, result.stdout
    assert installed is None, installed

    missing = Release("v0.2.0", {}, other_checksum("v0.2.0"))
    result, installed = run_install(
        Fixture([missing, older], "v0.2.0"),
        extra_env={"SKM_VERSION": "0.2.0"},
    )
    assert result.returncode != 0, detailed(result)
    assert "failed to download" in result.stderr, result.stderr
    assert "Installed skm v0.1.1" not in result.stdout, result.stdout
    assert installed is None, installed


def test_prints_shell_specific_path_guidance() -> None:
    latest = valid_release("v0.2.0")
    result, installed = run_install(
        Fixture([latest], "v0.2.0"), extra_env={"SHELL": "/bin/zsh"}
    )
    assert result.returncode == 0, detailed(result)
    assert ".zshrc" in result.stdout, result.stdout
    assert "export PATH=" in result.stdout, result.stdout
    assert installed == "skm 0.2.0", installed


def main() -> int:
    tests = [
        test_falls_back_when_latest_asset_missing,
        test_falls_back_when_latest_checksum_entry_missing,
        test_uses_latest_when_asset_and_checksum_valid,
        test_accepts_release_without_checksum_file,
        test_explicit_version_does_not_fall_back,
        test_prints_shell_specific_path_guidance,
    ]
    failures = 0
    for test in tests:
        try:
            test()
        except Exception:
            failures += 1
            print(f"FAIL {test.__name__}")
            traceback.print_exc()
        else:
            print(f"PASS {test.__name__}")
    print(f"installer tests: {len(tests) - failures} passed, {failures} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
