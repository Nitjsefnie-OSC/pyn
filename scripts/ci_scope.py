#!/usr/bin/env python3
"""Says whether a pull request needs the code jobs of CI: prints `code=true`, or `code=false` when it changes only
documentation that no code, test or script reads (docs/ci.md)."""
import os
import subprocess

# Compared with the code, or run, by a test or a script.
READ_BY_CODE = ("docs/cli/", "docs/generated/", "docs/configuration.md", "docs/quickstart.md", "docs/concepts/access/route-reach.md")
PAGES = (".md", ".png", ".svg")


def is_documentation(path: str) -> bool:
    if path.startswith(READ_BY_CODE):
        return False
    return path in ("README.md", "docs/_nav.yml") or (path.startswith("docs/") and path.endswith(PAGES))


def needs_code_jobs(paths: list[str]) -> bool:
    return not paths or not all(map(is_documentation, paths))


def changed() -> list[str]:
    """What the checked out merge commit of a pull request changes; a rename counts as both of its names."""
    cmd = ["git", "diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD"]
    return [p for p in subprocess.run(cmd, check=True, capture_output=True, text=True).stdout.split("\0") if p]


if __name__ == "__main__":
    code = os.environ.get("GITHUB_EVENT_NAME") != "pull_request" or needs_code_jobs(changed())
    print(f"code={str(code).lower()}")
