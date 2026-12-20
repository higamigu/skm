#!/usr/bin/env python3
"""Generate GitHub-style PR-based release notes for skm.

Unlike GitHub's built-in generator (which only inspects PRs whose merge commit
SHAs land directly on `main`), this script also discovers milestone batch PRs
merged into `release/<tag>` (or any `release/*` branch merged into the default
branch within the tag range) whose commit SHAs were rewritten by rebase-merge.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import subprocess
import sys
import urllib.parse
from pathlib import Path
from typing import Any, Callable

EXCLUDED_LABELS = frozenset({"ignore-for-release", "skip-changelog"})

CATEGORIES: tuple[tuple[str, frozenset[str], re.Pattern[str] | None], ...] = (
    (
        "Breaking Changes",
        frozenset({"breaking-change", "breaking", "semver-major"}),
        re.compile(r"^[a-zA-Z]+(\([^)]*\))?!:"),
    ),
    (
        "Features",
        frozenset({"feature", "enhancement", "semver-minor"}),
        re.compile(r"^feat(\([^)]*\))?:"),
    ),
    (
        "Fixes",
        frozenset({"bug", "fix"}),
        re.compile(r"^fix(\([^)]*\))?:"),
    ),
    (
        "Documentation",
        frozenset({"documentation", "docs"}),
        re.compile(r"^docs(\([^)]*\))?:"),
    ),
    (
        "CI & Release",
        frozenset({"ci", "release", "github-actions"}),
        re.compile(r"^(ci|release)(\([^)]*\))?:"),
    ),
    (
        "Dependencies",
        frozenset({"dependencies"}),
        re.compile(r"^(chore|build)\(deps[^)]*\):"),
    ),
    ("Other Changes", frozenset(), None),
)

RELEASE_COMMIT_RE = re.compile(r"^(chore:\s*release\b|release:)", re.IGNORECASE)
GITHUB_REMOTE_RE = re.compile(
    r"(?:github\.com[:/])([^/\s]+/[^/\s]+?)(?:\.git)?$"
)


def categorize_pr(pr: dict[str, Any]) -> str | None:
    """Return the changelog category for a PR, or None if excluded."""
    labels = {
        str(label.get("name", "")).strip().lower()
        for label in (pr.get("labels") or [])
        if isinstance(label, dict)
    }
    if labels & EXCLUDED_LABELS:
        return None

    title = str(pr.get("title") or "").strip()

    # Breaking changes always take precedence over other labels/prefixes.
    breaking_title, breaking_labels, breaking_re = CATEGORIES[0]
    if (labels & breaking_labels) or (breaking_re and breaking_re.match(title)):
        return breaking_title

    # Next, check explicit category labels.
    for category, category_labels, _ in CATEGORIES[1:-1]:
        if labels & category_labels:
            return category

    # Fall back to conventional PR title prefixes.
    for category, _, pattern in CATEGORIES[1:-1]:
        if pattern and pattern.match(title):
            return category

    return CATEGORIES[-1][0]


def collect_release_prs(
    tag: str,
    range_commits: set[str],
    main_prs: list[dict[str, Any]],
    fetch_prs_for_base: Callable[[str], list[dict[str, Any]]],
) -> list[dict[str, Any]]:
    """Collect release PRs from both release branches and direct default-branch merges."""
    matched_main_prs = [
        pr
        for pr in main_prs
        if pr.get("merged_at") and pr.get("merge_commit_sha") in range_commits
    ]

    candidate_release_branches: list[str] = [f"release/{tag}"]
    for pr in matched_main_prs:
        head_ref = str((pr.get("head") or {}).get("ref") or "")
        if head_ref.startswith("release/") and head_ref not in candidate_release_branches:
            candidate_release_branches.append(head_ref)

    expanded_branches: dict[str, list[dict[str, Any]]] = {}
    for branch in candidate_release_branches:
        sub_prs = [pr for pr in fetch_prs_for_base(branch) if pr.get("merged_at")]
        if sub_prs:
            expanded_branches[branch] = sub_prs

    by_number: dict[int, dict[str, Any]] = {}
    for pr in matched_main_prs:
        head_ref = str((pr.get("head") or {}).get("ref") or "")
        if head_ref in expanded_branches:
            # Skip wrapper release PR when its batch PRs were expanded.
            continue
        by_number[int(pr["number"])] = pr

    for sub_prs in expanded_branches.values():
        for pr in sub_prs:
            by_number[int(pr["number"])] = pr

    return sorted(
        by_number.values(),
        key=lambda pr: (str(pr.get("merged_at") or ""), int(pr["number"])),
    )


def format_pr_line(repo: str, pr: dict[str, Any]) -> str:
    title = str(pr.get("title") or "").strip().splitlines()[0]
    number = int(pr["number"])
    url = str(pr.get("html_url") or f"https://github.com/{repo}/pull/{number}")
    login = str((pr.get("user") or {}).get("login") or "").strip()
    if login:
        return f"* {title} by @{login} in {url}"
    return f"* {title} in {url}"


def render_release_notes(
    repo: str,
    tag: str,
    previous_tag: str | None,
    prs: list[dict[str, Any]],
    fallback_commits: list[str] | None = None,
) -> str:
    """Render GitHub-style markdown release notes."""
    grouped: dict[str, list[dict[str, Any]]] = {name: [] for name, _, _ in CATEGORIES}
    for pr in prs:
        category = categorize_pr(pr)
        if category is not None:
            grouped[category].append(pr)

    sections: list[str] = []
    for category, _, _ in CATEGORIES:
        entries = sorted(
            grouped[category],
            key=lambda pr: (str(pr.get("merged_at") or ""), int(pr["number"])),
        )
        if not entries:
            continue
        lines = [f"### {category}"]
        lines.extend(format_pr_line(repo, pr) for pr in entries)
        sections.append("\n".join(lines))

    body_parts: list[str] = ["## What's Changed"]
    if sections:
        body_parts.append("\n\n".join(sections))
    elif fallback_commits:
        cleaned = [
            subject.strip()
            for subject in fallback_commits
            if subject.strip() and not RELEASE_COMMIT_RE.match(subject.strip())
        ]
        if cleaned:
            body_parts.append("\n".join(f"* {subject}" for subject in cleaned))
        else:
            body_parts.append("No notable changes.")
    else:
        body_parts.append("No notable changes.")

    text = "\n".join(body_parts) + "\n"
    if previous_tag:
        text += (
            f"\n**Full Changelog**: "
            f"https://github.com/{repo}/compare/{previous_tag}...{tag}\n"
        )
    return text


def run_git(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        ["git", *args],
        text=True,
        capture_output=True,
    )
    if check and result.returncode != 0:
        raise RuntimeError(
            f"git {' '.join(args)} failed (exit {result.returncode}): {result.stderr.strip()}"
        )
    return result


def detect_previous_tag(tag: str) -> str | None:
    result = run_git(
        "describe", "--tags", "--abbrev=0", "--match", "v[0-9]*", f"{tag}^",
        check=False,
    )
    if result.returncode != 0:
        return None
    prev = result.stdout.strip()
    return prev or None


def detect_repo() -> str:
    for env_key in ("GH_REPO", "GITHUB_REPOSITORY"):
        value = os.environ.get(env_key, "").strip()
        if value:
            return value
    remote = run_git("remote", "get-url", "origin").stdout.strip()
    match = GITHUB_REMOTE_RE.search(remote)
    if not match:
        raise RuntimeError(
            f"could not determine GitHub owner/repo from origin URL: {remote!r}; pass --repo"
        )
    return match.group(1)


def git_range_spec(tag: str, previous_tag: str | None) -> str:
    return f"{previous_tag}..{tag}" if previous_tag else tag


def git_range_commits(tag: str, previous_tag: str | None) -> set[str]:
    out = run_git("rev-list", git_range_spec(tag, previous_tag)).stdout
    return {line.strip() for line in out.splitlines() if line.strip()}


def git_range_subjects(tag: str, previous_tag: str | None) -> list[str]:
    out = run_git(
        "log", "--reverse", "--pretty=format:%s", git_range_spec(tag, previous_tag)
    ).stdout
    return [line for line in out.splitlines() if line.strip()]


def parse_iso_utc(raw: str) -> dt.datetime:
    normalized = raw.strip()
    if normalized.endswith("Z"):
        normalized = normalized[:-1] + "+00:00"
    parsed = dt.datetime.fromisoformat(normalized)
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=dt.timezone.utc)
    return parsed.astimezone(dt.timezone.utc)


def git_earliest_committer_cutoff(
    tag: str, previous_tag: str | None
) -> dt.datetime | None:
    out = run_git(
        "log", "--pretty=format:%cI", git_range_spec(tag, previous_tag)
    ).stdout
    dates = [parse_iso_utc(line) for line in out.splitlines() if line.strip()]
    if not dates:
        return None
    return min(dates) - dt.timedelta(days=1)


def fetch_prs_for_base(
    repo: str,
    base: str,
    *,
    updated_since: dt.datetime | None = None,
) -> list[dict[str, Any]]:
    """Fetch closed PRs targeting `base` via `gh api` with pagination."""
    prs: list[dict[str, Any]] = []
    page = 1
    while True:
        query = urllib.parse.urlencode(
            {
                "state": "closed",
                "base": base,
                "sort": "updated",
                "direction": "desc",
                "per_page": 100,
                "page": page,
            }
        )
        endpoint = f"repos/{repo}/pulls?{query}"
        result = subprocess.run(
            ["gh", "api", endpoint],
            text=True,
            capture_output=True,
        )
        if result.returncode != 0:
            raise RuntimeError(
                f"gh api {endpoint} failed (exit {result.returncode}): {result.stderr.strip()}"
            )
        batch = json.loads(result.stdout or "[]")
        if not isinstance(batch, list) or not batch:
            break
        prs.extend(batch)
        if len(batch) < 100:
            break
        if updated_since is not None:
            last_updated = batch[-1].get("updated_at")
            if last_updated and parse_iso_utc(str(last_updated)) < updated_since:
                break
        page += 1
    return prs


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Generate GitHub-style PR-based release notes."
    )
    parser.add_argument("--tag", required=True, help="Release tag (e.g. v0.5.0)")
    parser.add_argument(
        "--previous-tag",
        default=None,
        help="Previous release tag (auto-detected from git tags if omitted)",
    )
    parser.add_argument(
        "--repo",
        default=None,
        help="GitHub repository in owner/repo format (defaults to GH_REPO / origin)",
    )
    parser.add_argument(
        "--default-branch",
        default="main",
        help="Repository default branch (default: main)",
    )
    parser.add_argument(
        "--output",
        default=None,
        help="Write generated markdown to this file instead of stdout",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    repo = args.repo or detect_repo()
    previous_tag = (
        args.previous_tag
        if args.previous_tag is not None
        else detect_previous_tag(args.tag)
    )
    range_commits = git_range_commits(args.tag, previous_tag)
    cutoff = git_earliest_committer_cutoff(args.tag, previous_tag)

    main_prs = fetch_prs_for_base(
        repo, args.default_branch, updated_since=cutoff
    )
    prs = collect_release_prs(
        tag=args.tag,
        range_commits=range_commits,
        main_prs=main_prs,
        fetch_prs_for_base=lambda base: fetch_prs_for_base(repo, base),
    )
    fallback = None if prs else git_range_subjects(args.tag, previous_tag)
    notes = render_release_notes(
        repo=repo,
        tag=args.tag,
        previous_tag=previous_tag,
        prs=prs,
        fallback_commits=fallback,
    )

    if args.output:
        Path(args.output).write_text(notes, encoding="utf-8")
    else:
        sys.stdout.write(notes)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
