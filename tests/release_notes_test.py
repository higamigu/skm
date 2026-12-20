#!/usr/bin/env python3
"""Tests for scripts/generate-release-notes.py."""

from __future__ import annotations

import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import traceback
from pathlib import Path
from typing import Any

REPO_DIR = Path(__file__).resolve().parents[1]
SCRIPT = REPO_DIR / "scripts" / "generate-release-notes.py"


def load_module() -> Any:
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location("generate_release_notes", SCRIPT)
    assert spec is not None and spec.loader is not None, f"cannot load {SCRIPT}"
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def make_pr(
    number: int,
    title: str,
    *,
    author: str = "higamigu",
    base: str = "release/v0.5.0",
    head: str = "feat/batch",
    merge_commit_sha: str | None = "deadbeef",
    merged_at: str | None = "2026-12-19T20:00:00Z",
    labels: list[str] | None = None,
    updated_at: str | None = None,
) -> dict[str, Any]:
    return {
        "number": number,
        "title": title,
        "html_url": f"https://github.com/higamigu/skm/pull/{number}",
        "user": {"login": author},
        "base": {"ref": base},
        "head": {"ref": head},
        "merge_commit_sha": merge_commit_sha,
        "merged_at": merged_at,
        "updated_at": updated_at or merged_at or "2026-12-19T20:00:00Z",
        "labels": [{"name": label} for label in (labels or [])],
    }


def clean_env(extra_path: Path | None = None) -> dict[str, str]:
    env = os.environ.copy()
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_SYSTEM"] = os.devnull
    env["GIT_TERMINAL_PROMPT"] = "0"
    for key in (
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GH_REPO",
        "GITHUB_REPOSITORY",
    ):
        env.pop(key, None)
    if extra_path is not None:
        env["PATH"] = f"{extra_path}{os.pathsep}{env.get('PATH', '')}"
    return env


def git(repo: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", *args],
        cwd=repo,
        env=clean_env(),
        text=True,
        capture_output=True,
    )
    assert result.returncode == 0, f"git {args} failed:\n{result.stderr}"
    return result.stdout.strip()


def test_categorize_pr_labels_prefixes_and_exclusions() -> None:
    mod = load_module()

    # Breaking changes take precedence over feature labels.
    assert (
        mod.categorize_pr(
            make_pr(1, "feat!: drop v1 config", labels=["feature"])
        )
        == "Breaking Changes"
    )
    assert (
        mod.categorize_pr(
            make_pr(2, "feat(cli): rename flag", labels=["breaking-change", "feature"])
        )
        == "Breaking Changes"
    )

    # Labels override conventional prefix when non-breaking.
    assert (
        mod.categorize_pr(make_pr(3, "chore: handle symlink", labels=["bug"]))
        == "Fixes"
    )

    # Conventional prefix fallback when no category labels are set.
    assert mod.categorize_pr(make_pr(4, "feat(tui): add forms")) == "Features"
    assert mod.categorize_pr(make_pr(5, "fix(core): avoid race")) == "Fixes"
    assert mod.categorize_pr(make_pr(6, "docs: update install guide")) == "Documentation"
    assert mod.categorize_pr(make_pr(7, "ci(release): publish notes")) == "CI & Release"
    assert mod.categorize_pr(make_pr(8, "build(deps): bump ratatui")) == "Dependencies"
    assert mod.categorize_pr(make_pr(9, "chore(deps-dev): bump ruff")) == "Dependencies"
    assert mod.categorize_pr(make_pr(10, "refactor(core): tidy planner")) == "Other Changes"

    # Workflow trigger labels like ci:macos must not misclassify a feature PR.
    assert (
        mod.categorize_pr(
            make_pr(11, "feat(import): handle macOS symlinks", labels=["ci:macos"])
        )
        == "Features"
    )

    # Exclusion labels drop the PR completely.
    assert (
        mod.categorize_pr(make_pr(12, "feat: secret", labels=["ignore-for-release"]))
        is None
    )
    assert (
        mod.categorize_pr(make_pr(13, "fix: internal", labels=["SKIP-CHANGELOG"]))
        is None
    )


def test_collect_release_prs_expands_release_branch_and_includes_direct_main_prs() -> None:
    mod = load_module()

    range_commits = {"aaa111", "bbb222", "ccc333"}
    main_prs = [
        # Wrapper release PR for release/v0.5.0 -> should be replaced by its sub-PRs
        make_pr(
            155,
            "release: v0.5.0",
            base="main",
            head="release/v0.5.0",
            merge_commit_sha="bbb222",
            merged_at="2026-12-20T14:37:59Z",
        ),
        # Direct-to-main PR inside range -> must be included
        make_pr(
            150,
            "ci(release): tighten macos workflow",
            base="main",
            head="ci/macos-fix",
            merge_commit_sha="aaa111",
            merged_at="2026-12-19T18:00:00Z",
        ),
        # Direct-to-main PR outside range -> must be excluded
        make_pr(
            137,
            "release: v0.4.0",
            base="main",
            head="release/v0.4.0",
            merge_commit_sha="old999",
            merged_at="2026-12-19T14:54:38Z",
        ),
        # Unmerged closed PR -> must be excluded
        make_pr(
            151,
            "feat: abandoned",
            base="main",
            head="feat/abandoned",
            merge_commit_sha="ccc333",
            merged_at=None,
        ),
    ]
    release_branch_prs = {
        "release/v0.5.0": [
            make_pr(
                154,
                "feat(tui): add MCP forms",
                base="release/v0.5.0",
                merge_commit_sha="rewritten1",
                merged_at="2026-12-19T22:44:51Z",
            ),
            make_pr(
                138,
                "fix(init): harden init discovery",
                base="release/v0.5.0",
                merge_commit_sha="rewritten2",
                merged_at="2026-12-19T19:29:14Z",
            ),
            # Closed without merge on release branch -> excluded
            make_pr(
                139,
                "feat: never merged",
                base="release/v0.5.0",
                merge_commit_sha=None,
                merged_at=None,
            ),
        ]
    }

    collected = mod.collect_release_prs(
        tag="v0.5.0",
        range_commits=range_commits,
        main_prs=main_prs,
        fetch_prs_for_base=lambda base: release_branch_prs.get(base, []),
    )
    numbers = [pr["number"] for pr in collected]
    assert numbers == [150, 138, 154], numbers


def test_collect_release_prs_keeps_wrapper_if_no_sub_prs_exist() -> None:
    mod = load_module()

    main_prs = [
        make_pr(
            200,
            "release: v0.6.0",
            base="main",
            head="release/v0.6.0",
            merge_commit_sha="sha200",
            merged_at="2026-12-21T10:00:00Z",
        )
    ]
    collected = mod.collect_release_prs(
        tag="v0.6.0",
        range_commits={"sha200"},
        main_prs=main_prs,
        fetch_prs_for_base=lambda _base: [],
    )
    assert [pr["number"] for pr in collected] == [200]


def test_collect_release_prs_discovers_alternate_release_branch_name() -> None:
    mod = load_module()

    main_prs = [
        make_pr(
            210,
            "release: v0.6.0",
            base="main",
            head="release/0.6.0-rc1",
            merge_commit_sha="sha210",
            merged_at="2026-12-21T10:00:00Z",
        )
    ]
    by_base = {
        "release/0.6.0-rc1": [
            make_pr(
                209,
                "feat(cli): add export command",
                base="release/0.6.0-rc1",
                merged_at="2026-12-21T09:00:00Z",
            )
        ]
    }
    collected = mod.collect_release_prs(
        tag="v0.6.0",
        range_commits={"sha210"},
        main_prs=main_prs,
        fetch_prs_for_base=lambda base: by_base.get(base, []),
    )
    assert [pr["number"] for pr in collected] == [209]


def test_render_release_notes_matches_github_style_and_order() -> None:
    mod = load_module()

    prs = [
        make_pr(138, "fix(init): harden init", merged_at="2026-12-19T19:29:14Z"),
        make_pr(154, "feat(tui): add MCP forms", merged_at="2026-12-19T22:44:51Z"),
        make_pr(148, "feat(mcp): harden probes", merged_at="2026-12-19T20:37:51Z"),
        make_pr(140, "feat: hidden", labels=["ignore-for-release"]),
    ]
    output = mod.render_release_notes(
        repo="higamigu/skm",
        tag="v0.5.0",
        previous_tag="v0.4.0",
        prs=prs,
    )
    expected = (
        "## What's Changed\n"
        "### Features\n"
        "* feat(mcp): harden probes by @higamigu in https://github.com/higamigu/skm/pull/148\n"
        "* feat(tui): add MCP forms by @higamigu in https://github.com/higamigu/skm/pull/154\n"
        "\n"
        "### Fixes\n"
        "* fix(init): harden init by @higamigu in https://github.com/higamigu/skm/pull/138\n"
        "\n"
        "**Full Changelog**: https://github.com/higamigu/skm/compare/v0.4.0...v0.5.0\n"
    )
    assert output == expected, f"Expected:\n{expected}\nGot:\n{output}"


def test_render_release_notes_fallback_when_no_prs() -> None:
    mod = load_module()

    output = mod.render_release_notes(
        repo="higamigu/skm",
        tag="v0.1.0",
        previous_tag=None,
        prs=[],
        fallback_commits=[
            "feat(cli): initial implementation",
            "chore: release v0.1.0",
        ],
    )
    assert "## What's Changed" in output
    assert "* feat(cli): initial implementation" in output
    assert "chore: release v0.1.0" not in output
    assert "Full Changelog" not in output


def test_cli_end_to_end_with_fake_gh_and_pagination() -> None:
    assert SCRIPT.is_file() and os.access(SCRIPT, os.X_OK), (
        f"script must be executable: {SCRIPT}"
    )

    with tempfile.TemporaryDirectory(prefix="skm-notes-") as tmp:
        tmp_path = Path(tmp)
        repo = tmp_path / "repo"
        repo.mkdir()
        git(repo, "init", "-b", "main")
        git(repo, "config", "user.name", "Test")
        git(repo, "config", "user.email", "test@example.com")
        git(repo, "remote", "add", "origin", "https://github.com/higamigu/skm.git")

        (repo / "file.txt").write_text("v1\n")
        git(repo, "add", "file.txt")
        git(repo, "commit", "-m", "chore: release v0.4.0")
        git(repo, "tag", "-a", "v0.4.0", "-m", "skm v0.4.0")

        (repo / "file.txt").write_text("v2\n")
        git(repo, "add", "file.txt")
        git(repo, "commit", "-m", "ci(release): direct change")
        direct_sha = git(repo, "rev-parse", "HEAD")

        (repo / "file.txt").write_text("v3\n")
        git(repo, "add", "file.txt")
        git(repo, "commit", "-m", "feat(tui): batch work")
        release_pr_sha = git(repo, "rev-parse", "HEAD")

        (repo / "file.txt").write_text("v4\n")
        git(repo, "add", "file.txt")
        git(repo, "commit", "-m", "chore: release v0.5.0")
        git(repo, "tag", "-a", "v0.5.0", "-m", "skm v0.5.0")

        # Write fake gh binary that serves canned JSON based on query string.
        responses = {
            ("main", "1"): [
                make_pr(
                    155,
                    "release: v0.5.0",
                    base="main",
                    head="release/v0.5.0",
                    merge_commit_sha=release_pr_sha,
                    merged_at="2026-12-20T14:37:59Z",
                ),
                make_pr(
                    149,
                    "ci(release): direct change",
                    base="main",
                    head="ci/direct",
                    merge_commit_sha=direct_sha,
                    merged_at="2026-12-19T18:00:00Z",
                ),
            ],
            ("release/v0.5.0", "1"): [
                make_pr(
                    154,
                    "feat(tui): batch work",
                    base="release/v0.5.0",
                    merge_commit_sha="rewritten-sha",
                    merged_at="2026-12-19T22:44:51Z",
                ),
            ],
        }
        data_file = tmp_path / "responses.json"
        data_file.write_text(
            json.dumps({f"{k[0]}|{k[1]}": v for k, v in responses.items()})
        )

        bin_dir = tmp_path / "bin"
        bin_dir.mkdir()
        fake_gh = bin_dir / "gh"
        fake_gh.write_text(
            f"""#!{sys.executable}
import json, sys, urllib.parse
args = sys.argv[1:]
assert args[0] == "api", args
endpoint = [a for a in args[1:] if not a.startswith("-")][-1]
parsed = urllib.parse.urlparse(endpoint)
qs = urllib.parse.parse_qs(parsed.query)
base = qs.get("base", [""])[0]
page = qs.get("page", ["1"])[0]
data = json.loads(open({str(data_file)!r}).read())
print(json.dumps(data.get(f"{{base}}|{{page}}", [])))
"""
        )
        fake_gh.chmod(fake_gh.stat().st_mode | stat.S_IXUSR)

        out_file = tmp_path / "notes.md"
        result = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--tag",
                "v0.5.0",
                "--output",
                str(out_file),
            ],
            cwd=repo,
            env=clean_env(bin_dir),
            text=True,
            capture_output=True,
        )
        assert result.returncode == 0, f"stderr:\n{result.stderr}\nstdout:\n{result.stdout}"
        notes = out_file.read_text()
        assert "### Features\n* feat(tui): batch work by @higamigu in https://github.com/higamigu/skm/pull/154" in notes, notes
        assert "### CI & Release\n* ci(release): direct change by @higamigu in https://github.com/higamigu/skm/pull/149" in notes, notes
        assert "pull/155" not in notes, notes
        assert "**Full Changelog**: https://github.com/higamigu/skm/compare/v0.4.0...v0.5.0" in notes, notes


def main() -> int:
    tests = [
        test_categorize_pr_labels_prefixes_and_exclusions,
        test_collect_release_prs_expands_release_branch_and_includes_direct_main_prs,
        test_collect_release_prs_keeps_wrapper_if_no_sub_prs_exist,
        test_collect_release_prs_discovers_alternate_release_branch_name,
        test_render_release_notes_matches_github_style_and_order,
        test_render_release_notes_fallback_when_no_prs,
        test_cli_end_to_end_with_fake_gh_and_pagination,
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
    print(f"release notes tests: {len(tests) - failures} passed, {failures} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
