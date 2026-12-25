#!/usr/bin/env python3
"""Generate the contributor badge comment for a contributor's first merged PR.

Prints the Markdown comment body to stdout when the merged PR author has no
prior eligible merged PRs in the repository; prints nothing otherwise. Logs go
to stderr.

Environment:
  GITHUB_TOKEN, GITHUB_REPOSITORY, GITHUB_API_URL,
  PR_NUMBER, PR_AUTHOR, PR_AUTHOR_TYPE, PR_URL
"""

from __future__ import annotations

import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

API = os.environ.get("GITHUB_API_URL", "https://api.github.com").rstrip("/")
REPO = os.environ.get("GITHUB_REPOSITORY", "SakanaAI/SakanaCode")
TOKEN = os.environ.get("GITHUB_TOKEN", "")

BADGE_PATH = "assets/sakana-code-contributor.svg"
BADGE_ALT = "Sakana Code contributor"
OPT_OUT_LABEL = "no-badge"


def log(message: str) -> None:
    print(message, file=sys.stderr)


def api_get(path: str) -> object:
    request = urllib.request.Request(f"{API}{path}")
    request.add_header("Accept", "application/vnd.github+json")
    request.add_header("X-GitHub-Api-Version", "2022-11-28")
    if TOKEN:
        request.add_header("Authorization", f"Bearer {TOKEN}")
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return json.loads(response.read())
    except urllib.error.HTTPError as error:
        raise SystemExit(f"GET {API}{path} failed: {error.code} {error.reason}") from error


def is_opted_out(pull: dict) -> bool:
    return any(label.get("name") == OPT_OUT_LABEL for label in pull.get("labels", []))


def has_prior_eligible_merge(login: str, pr_number: int) -> bool:
    """Return True if the author already has another eligible merged PR."""
    login_lower = login.lower()

    # Check recently updated closed PRs first (strongly consistent against
    # back-to-back merges that may not be indexed by Search yet).
    recent = api_get(
        f"/repos/{REPO}/pulls?state=closed&sort=updated&direction=desc&per_page=100"
    )
    for pull in recent:
        if pull["number"] == pr_number or not pull.get("merged_at"):
            continue
        author = (pull.get("user") or {}).get("login", "")
        if author.lower() == login_lower and not is_opted_out(pull):
            log(f"{login} already merged PR #{pull['number']}, skipping")
            return True

    # Check full repository history in one Search query. Checking for any PR
    # other than pr_number avoids false negatives from Search indexing lag.
    query = urllib.parse.quote(
        f"repo:{REPO} is:pr is:merged author:{login} -label:{OPT_OUT_LABEL}",
        safe="",
    )
    result = api_get(f"/search/issues?q={query}&per_page=5")
    for item in result.get("items", []):
        if item["number"] != pr_number:
            log(f"{login} already merged PR #{item['number']}, skipping")
            return True

    return False


def comment_body(login: str, pr_url: str) -> str:
    badge_url = f"https://raw.githubusercontent.com/{REPO}/main/{BADGE_PATH}"
    badge_md = f"[![{BADGE_ALT}]({badge_url})]({pr_url})"
    return (
        f"Thanks @{login}, your pull request has been merged!\n\n"
        "Here is your Sakana Code contributor badge to paste into your GitHub "
        "profile README or any project README:\n\n"
        f"```md\n{badge_md}\n```\n\n"
        f"{badge_md}\n"
    )


def main() -> int:
    login = os.environ.get("PR_AUTHOR", "").strip()
    if not login:
        raise SystemExit("PR_AUTHOR is not set")

    author_type = os.environ.get("PR_AUTHOR_TYPE", "User")
    if author_type == "Bot" or login.endswith("[bot]"):
        log(f"{login} is a bot, skipping")
        return 0

    pr_number = os.environ.get("PR_NUMBER", "").strip()
    pr_url = os.environ.get("PR_URL", "").strip()
    if not (pr_number.isdigit() and pr_url):
        raise SystemExit("PR_NUMBER and PR_URL are required")

    if has_prior_eligible_merge(login, int(pr_number)):
        return 0

    sys.stdout.write(comment_body(login, pr_url))
    log(f"generated contributor badge comment for {login} (PR #{pr_number})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
