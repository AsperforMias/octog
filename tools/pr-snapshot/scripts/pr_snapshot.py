#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 octog Authors.
# Vendored from the Apache-2.0 web-ai-review skill script pr_snapshot.py.
"""Snapshot an exact GitHub pull-request head and diff for multi-account web review.

The snapshot is pinned to an immutable commit identity. The pull request's head
SHA is recorded first, the diff and the file list are fetched for exactly that
SHA pair, and the head is read again afterwards. A head that moved in between
is reported instead of being silently paired with a newer diff.

The file list comes from the API's structured payload, so paths with spaces,
quoted paths and renames keep their real names. The pull request file list is
paginated and complete up to the API limit; the comparison diff is served for
at most 300 files, and a pull request above that limit is reported rather
than silently truncated.

Requires the GitHub CLI (``gh``) on PATH and an authenticated session. The
script stops on a pull request that is not open, because such a pull request
must not be reviewed and its diff must not be fetched. It also stops on a
draft: the review protocol skips a draft by default and must not fetch its
diff. Standard output is UTF-8 so that titles, branch names and file paths
survive redirection on Windows hosts whose console code page cannot encode them.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

DIFF_MEDIA_TYPE = "application/vnd.github.diff"
FILES_PER_PAGE = 100
FILE_PAGE_LIMIT = 30
DIFF_FILE_LIMIT = 300
REPO_PATTERN = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")


def run_gh(args: list[str], accept: str | None = None) -> str:
    """Run one ``gh api`` command and return stdout, failing loudly on a non-zero exit."""
    command = ["gh", "api", *args]
    if accept:
        command += ["-H", f"Accept: {accept}"]
    try:
        completed = subprocess.run(
            command,
            check=False,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
        )
    except FileNotFoundError:
        raise SystemExit("gh is not on PATH; install the GitHub CLI and authenticate it first")
    if completed.returncode != 0:
        detail = (completed.stderr or completed.stdout or "").strip()
        raise SystemExit(f"gh api {' '.join(args)} failed: {detail}")
    return completed.stdout


def gh_json(args: list[str], runner=run_gh) -> object:
    """Run one ``gh api`` command and decode its JSON payload."""
    return json.loads(runner(args))


def check_repo(repo: str) -> str:
    """Validate the ``owner/repo`` form and return it unchanged.

    A bare ``.`` or ``..`` is not a legal owner or repository name. Allowing
    them would let a crafted value be normalized by the HTTP client into a
    different API endpoint, so each side is checked after the general form.
    """
    if not REPO_PATTERN.fullmatch(repo):
        raise SystemExit(f"invalid repository {repo!r}; expected owner/repo")
    owner, name = repo.split("/", 1)
    if owner in {".", ".."} or name in {".", ".."}:
        raise SystemExit(f"invalid repository {repo!r}; owner and repo cannot be '.' or '..'")
    return repo


def pull_request(repo: str, number: int, runner=run_gh) -> dict:
    """Read one pull request's metadata, including the immutable head and base SHAs."""
    payload = gh_json([f"repos/{repo}/pulls/{number}"], runner)
    return payload if isinstance(payload, dict) else {}


def pull_files(repo: str, number: int, runner=run_gh) -> tuple[list[dict], bool]:
    """Return the changed files of one pull request and whether the page limit was hit."""
    files: list[dict] = []
    for page in range(1, FILE_PAGE_LIMIT + 1):
        payload = gh_json(
            [f"repos/{repo}/pulls/{number}/files?per_page={FILES_PER_PAGE}&page={page}"],
            runner,
        )
        page_files = payload if isinstance(payload, list) else []
        files.extend(entry for entry in page_files if isinstance(entry, dict))
        if len(page_files) < FILES_PER_PAGE:
            return files, False
    return files, True


def write_private(path: Path, text: str) -> None:
    """Write a file that other local users cannot read.

    The diff is written to a freshly created private file and then moved onto
    the target, so the content never lives in a file with loose permissions
    and a reader that already holds the old file open keeps reading the old
    content instead of the new diff.
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    descriptor = None
    try:
        descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        mode = stat.S_IMODE(os.fstat(descriptor).st_mode)
        if os.name != "nt" and mode & 0o077:
            raise OSError(f"refusing to write {temporary}: mode {mode:o} is readable by others")
        with os.fdopen(descriptor, "w", encoding="utf-8", newline="") as handle:
            descriptor = None
            handle.write(text)
        os.replace(temporary, path)
    except OSError as error:
        if descriptor is not None:
            os.close(descriptor)
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise SystemExit(f"could not write the diff file privately: {error}")


def snapshot(repo: str, number: int, out_dir: Path, runner=run_gh) -> dict:
    """Write the diff of one pull request and describe its exact head."""
    repo = check_repo(repo)
    meta = pull_request(repo, number, runner)
    state = str(meta.get("state", ""))
    if state != "open":
        raise SystemExit(
            f"PR #{number} is {state}. Stop here: do not fetch the diff and do not review."
        )
    if bool(meta.get("draft", False)):
        raise SystemExit(
            f"PR #{number} is a draft. Stop here: do not fetch the diff and do not review."
        )

    head = str(meta.get("head", {}).get("sha", ""))
    base = str(meta.get("base", {}).get("sha", ""))
    updated_at = str(meta.get("updated_at", ""))
    if not head or not base:
        raise SystemExit(f"PR #{number} has no head/base SHA; cannot pin the snapshot.")

    diff = runner([f"repos/{repo}/compare/{base}...{head}"], accept=DIFF_MEDIA_TYPE)
    files, truncated = pull_files(repo, number, runner)

    after = pull_request(repo, number, runner)
    after_state = str(after.get("state", ""))
    moved = str(after.get("head", {}).get("sha", ""))
    moved_base = str(after.get("base", {}).get("sha", ""))
    after_updated_at = str(after.get("updated_at", ""))
    if after_state != "open":
        raise SystemExit(
            f"PR #{number} is {after_state} after the snapshot; do not review it."
        )
    if moved != head or moved_base != base:
        raise SystemExit(
            f"PR #{number} head or base moved during the snapshot "
            f"(head {head[:7]} -> {moved[:7]}, base {base[:7]} -> {moved_base[:7]}); "
            f"re-run to snapshot the current pull request."
        )
    if after_updated_at != updated_at:
        raise SystemExit(
            f"PR #{number} metadata changed during the snapshot "
            f"(updated_at {updated_at} -> {after_updated_at}); "
            f"re-run to snapshot the current pull request."
        )

    out_dir.mkdir(parents=True, exist_ok=True)
    owner, name = repo.split("/", 1)
    diff_path = out_dir / f"pr-{owner}-{name}-{number}-{head[:7]}.diff"
    write_private(diff_path, diff)

    renamed = [
        {"from": entry["previous_filename"], "to": entry["filename"]}
        for entry in files
        if entry.get("status") == "renamed" and entry.get("previous_filename")
    ]
    return {
        "repo": repo,
        "number": meta.get("number", number),
        "title": meta.get("title", ""),
        "state": state,
        "isDraft": bool(meta.get("draft", False)),
        "base": meta.get("base", {}).get("ref", ""),
        "head": meta.get("head", {}).get("ref", ""),
        "headOid": head,
        "baseOid": base,
        "updatedAt": meta.get("updated_at", ""),
        "fileCount": len(files),
        "files": [entry.get("filename", "") for entry in files],
        "renamed": renamed,
        "fileCountCapped": truncated,
        "diffMayBeTruncated": len(files) > DIFF_FILE_LIMIT,
        "diffPath": str(diff_path),
    }


def list_open_pull_requests(repo: str, limit: int, runner=run_gh) -> list[dict]:
    """Return up to ``limit`` open pull requests with their exact head SHAs.

    GitHub caps ``per_page`` at 100. A larger limit is collected page by page
    instead of being silently truncated to the first page, so the reviewer
    cannot miss pull requests the enumeration was supposed to cover.
    """
    pulls: list[dict] = []
    page = 1
    while len(pulls) < limit:
        query = f"repos/{repo}/pulls?state=open&per_page={FILES_PER_PAGE}"
        if page > 1:
            query += f"&page={page}"
        payload = gh_json([query], runner)
        batch = payload if isinstance(payload, list) else []
        pulls.extend(entry for entry in batch if isinstance(entry, dict))
        if len(batch) < FILES_PER_PAGE:
            break
        page += 1
    return pulls[:limit]


def main() -> int:
    """List open pull requests or snapshot one of them."""
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True, help="repository as owner/repo")
    parser.add_argument("--number", type=int, help="pull request number to snapshot")
    parser.add_argument(
        "--list", action="store_true", help="list open pull requests with their head SHAs"
    )
    parser.add_argument(
        "--out-dir",
        help="directory the diff file is written to (default: a private temporary directory)",
    )
    parser.add_argument("--limit", type=int, default=50, help="how many pull requests to list")
    args = parser.parse_args()

    if args.list and args.number:
        raise SystemExit("--list and --number are mutually exclusive")
    if not args.list and not args.number:
        raise SystemExit("pass --list or --number")

    if args.list:
        for pr in list_open_pull_requests(check_repo(args.repo), args.limit, runner=run_gh):
            head = pr.get("head", {})
            print(
                "\t".join(
                    [
                        str(pr.get("number", "")),
                        str(head.get("sha", "")),
                        str(head.get("ref", "")),
                        str(pr.get("title", "")),
                    ]
                )
            )
        return 0

    out_dir = Path(args.out_dir) if args.out_dir else Path(tempfile.mkdtemp(prefix="pr-snapshot-"))
    report = snapshot(args.repo, args.number, out_dir, runner=run_gh)
    if report["diffMayBeTruncated"]:
        print(
            f"warning: PR #{report['number']} changes {report['fileCount']} files; "
            f"the comparison diff carries at most {DIFF_FILE_LIMIT} of them.",
            file=sys.stderr,
        )
    print(json.dumps(report, indent=2, ensure_ascii=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
