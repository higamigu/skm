#!/usr/bin/env python3
"""Black-box tests for scripts/release.sh."""

from __future__ import annotations

import os
import subprocess
import tempfile
import traceback
from pathlib import Path

REPO_DIR = Path(__file__).resolve().parents[1]
SCRIPT = REPO_DIR / "scripts" / "release.sh"

CARGO_TOML = """\
[workspace]
resolver = "2"
members = ["crates/demo"]

[workspace.package]
version = "0.2.0"
edition = "2024"
"""

CRATE_CARGO_TOML = """\
[package]
name = "demo"
version.workspace = true
edition.workspace = true
"""

README = """\
# demo

Use `SKM_VERSION=0.2.0` or tag `v0.2.0`.
"""


def clean_env(repo: Path) -> dict[str, str]:
    env = os.environ.copy()
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_SYSTEM"] = os.devnull
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["CARGO_TARGET_DIR"] = str(repo / "target")
    for key in (
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ):
        env.pop(key, None)
    return env


def run_git(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        cwd=repo,
        env=clean_env(repo),
        text=True,
        capture_output=True,
    )


def git(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    result = run_git(repo, *args)
    assert result.returncode == 0, detailed(result)
    return result


def detailed(result: subprocess.CompletedProcess[str]) -> str:
    return (
        f"exit={result.returncode}\n"
        f"stdout:\n{result.stdout}\n"
        f"stderr:\n{result.stderr}"
    )


def make_repo(tmp_path: Path) -> Path:
    repo = tmp_path / "repo"
    crate = repo / "crates" / "demo"
    (crate / "src").mkdir(parents=True)
    (repo / ".gitignore").write_text("/target\n")
    (repo / "Cargo.toml").write_text(CARGO_TOML)
    (crate / "Cargo.toml").write_text(CRATE_CARGO_TOML)
    (crate / "src" / "lib.rs").write_text("")
    (repo / "README.md").write_text(README)

    git(repo, "init", "-b", "main")
    git(repo, "config", "user.name", "Release Test")
    git(repo, "config", "user.email", "release@example.com")

    lock = subprocess.run(
        ["cargo", "generate-lockfile"],
        cwd=repo,
        env=clean_env(repo),
        text=True,
        capture_output=True,
    )
    assert lock.returncode == 0, detailed(lock)

    git(repo, "add", "-A")
    git(repo, "commit", "-m", "initial")
    return repo


def run_release(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["bash", str(SCRIPT), *args],
        cwd=repo,
        env=clean_env(repo),
        text=True,
        capture_output=True,
    )


def head(repo: Path) -> str:
    return git(repo, "rev-parse", "HEAD").stdout.strip()


def snapshot(repo: Path) -> dict[str, str]:
    return {
        name: (repo / name).read_text()
        for name in ("Cargo.toml", "Cargo.lock", "README.md")
    }


def assert_no_release(
    repo: Path,
    old_head: str,
    old_files: dict[str, str],
    tag: str = "v0.3.0",
    *,
    check_tag: bool = True,
) -> None:
    assert head(repo) == old_head, "HEAD moved on a failed release"
    if check_tag:
        assert git(repo, "tag", "-l", tag).stdout.strip() == "", "tag was created"
    for name, content in old_files.items():
        assert (repo / name).read_text() == content, f"{name} changed"


def test_release_creates_commit_tag_and_updates_files() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        repo = make_repo(Path(tmp))
        result = run_release(repo, "0.3.0")
        assert result.returncode == 0, detailed(result)
        assert SCRIPT.is_file() and os.access(SCRIPT, os.X_OK), (
            f"release script must be executable: {SCRIPT}"
        )

        assert 'version = "0.3.0"' in (repo / "Cargo.toml").read_text()
        assert "0.2.0" not in (repo / "Cargo.toml").read_text()

        readme = (repo / "README.md").read_text()
        assert "SKM_VERSION=0.3.0" in readme
        assert "`v0.3.0`" in readme
        assert "0.2.0" not in readme

        lock = (repo / "Cargo.lock").read_text()
        assert 'name = "demo"' in lock
        assert 'version = "0.3.0"' in lock
        assert 'version = "0.2.0"' not in lock

        assert git(repo, "log", "-1", "--pretty=%s").stdout.strip() == (
            "chore: release v0.3.0"
        )
        changed = {
            line
            for line in git(
                repo, "show", "--pretty=format:", "--name-only", "HEAD"
            ).stdout.splitlines()
            if line
        }
        assert changed == {"Cargo.toml", "Cargo.lock", "README.md"}, changed

        assert git(repo, "cat-file", "-t", "v0.3.0").stdout.strip() == "tag"
        assert git(
            repo, "tag", "-l", "--format=%(contents:subject)", "v0.3.0"
        ).stdout.strip() == "skm v0.3.0"
        assert git(repo, "rev-parse", "v0.3.0^{commit}").stdout.strip() == head(
            repo
        )
        assert git(repo, "status", "--porcelain").stdout.strip() == ""


def test_requires_version_argument() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        repo = make_repo(Path(tmp))
        old_head = head(repo)
        old_files = snapshot(repo)
        result = run_release(repo)
        assert result.returncode != 0, detailed(result)
        assert "version is required" in result.stderr, detailed(result)
        assert_no_release(repo, old_head, old_files)


def test_rejects_invalid_version() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        repo = make_repo(Path(tmp))
        old_head = head(repo)
        old_files = snapshot(repo)
        for bad in ("v0.3.0", "0.3", "0.3.0.1", "banana"):
            result = run_release(repo, bad)
            assert result.returncode != 0, detailed(result)
            assert "invalid version" in result.stderr, detailed(result)
        assert_no_release(repo, old_head, old_files)


def test_rejects_unknown_option() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        repo = make_repo(Path(tmp))
        old_head = head(repo)
        old_files = snapshot(repo)
        result = run_release(repo, "0.3.0", "--bogus")
        assert result.returncode != 0, detailed(result)
        assert "unknown option" in result.stderr, detailed(result)
        assert_no_release(repo, old_head, old_files)


def test_rejects_current_version() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        repo = make_repo(Path(tmp))
        old_head = head(repo)
        old_files = snapshot(repo)
        result = run_release(repo, "0.2.0")
        assert result.returncode != 0, detailed(result)
        assert "already" in result.stderr, detailed(result)
        assert_no_release(repo, old_head, old_files)


def test_rejects_dirty_working_tree() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        repo = make_repo(Path(tmp))
        (repo / "dirty.txt").write_text("uncommitted\n")
        old_head = head(repo)
        old_files = snapshot(repo)
        result = run_release(repo, "0.3.0")
        assert result.returncode != 0, detailed(result)
        assert "working tree is not clean" in result.stderr, detailed(result)
        assert_no_release(repo, old_head, old_files)


def test_rejects_existing_tag() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        repo = make_repo(Path(tmp))
        git(repo, "tag", "-a", "v0.3.0", "-m", "skm v0.3.0")
        old_head = head(repo)
        old_files = snapshot(repo)
        result = run_release(repo, "0.3.0")
        assert result.returncode != 0, detailed(result)
        assert "tag v0.3.0 already exists" in result.stderr, detailed(result)
        assert_no_release(repo, old_head, old_files, check_tag=False)
        assert git(repo, "rev-parse", "v0.3.0^{commit}").stdout.strip() == old_head


def test_requires_readme_current_version() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        repo = make_repo(Path(tmp))
        (repo / "README.md").write_text("# demo\n\nNo version here.\n")
        git(repo, "add", "README.md")
        git(repo, "commit", "-m", "drop version from readme")
        old_head = head(repo)
        old_files = snapshot(repo)
        result = run_release(repo, "0.3.0")
        assert result.returncode != 0, detailed(result)
        assert "README.md does not contain" in result.stderr, detailed(result)
        assert_no_release(repo, old_head, old_files)


def test_push_flag_pushes_branch_and_tag() -> None:
    with tempfile.TemporaryDirectory(prefix="skm-release-") as tmp:
        tmp_path = Path(tmp)
        repo = make_repo(tmp_path)
        remote = tmp_path / "origin.git"
        init = subprocess.run(
            ["git", "init", "--bare", str(remote)],
            env=clean_env(repo),
            text=True,
            capture_output=True,
        )
        assert init.returncode == 0, detailed(init)
        git(repo, "remote", "add", "origin", str(remote))
        git(repo, "push", "-u", "origin", "main")

        result = run_release(repo, "0.3.0", "--push")
        assert result.returncode == 0, detailed(result)

        pushed_head = git(
            repo, "ls-remote", "origin", "refs/heads/main"
        ).stdout.split()[0]
        assert pushed_head == head(repo)
        pushed_tag = git(
            repo, "ls-remote", "origin", "refs/tags/v0.3.0"
        ).stdout.strip()
        assert pushed_tag, "tag was not pushed"
        remote_tag_type = subprocess.run(
            ["git", "--git-dir", str(remote), "cat-file", "-t", "v0.3.0"],
            text=True,
            capture_output=True,
        )
        assert remote_tag_type.returncode == 0, detailed(remote_tag_type)
        assert remote_tag_type.stdout.strip() == "tag"


def main() -> int:
    tests = [
        test_release_creates_commit_tag_and_updates_files,
        test_requires_version_argument,
        test_rejects_invalid_version,
        test_rejects_unknown_option,
        test_rejects_current_version,
        test_rejects_dirty_working_tree,
        test_rejects_existing_tag,
        test_requires_readme_current_version,
        test_push_flag_pushes_branch_and_tag,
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
    print(f"release script tests: {len(tests) - failures} passed, {failures} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
