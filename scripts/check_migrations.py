#!/usr/bin/env python3
"""Lint migrations added since the last release tag for statements that lock a large table for long (#2502).

A file opts out with a `-- lock-ok: <reason>` line. Only the large tables are checked.
"""
import os
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
DIR = "crates/pyn-postgres/migrations"
LARGE = "revisions|commits|audit_events|path_keys|locks|commit_pointers|trees"
TBL = rf"(?:\"?public\"?\.)?\"?(?:{LARGE})\"?\b"
ONLY = r"(?:if\s+exists\s+)?(?:only\s+)?"
RULES = [
    (rf"\bupdate\s+(?:only\s+)?{TBL}", "UPDATE of a large table in one statement; batch it (LIMIT) or do it after start"),
    (rf"\bdelete\s+from\s+(?:only\s+)?{TBL}", "DELETE from a large table in one statement; batch it or do it after start"),
    (rf"\balter\s+table\s+{ONLY}{TBL}.*\balter\s+(?:column\s+)?\S+\s+(?:set\s+data\s+)?type\b", "ALTER COLUMN TYPE rewrites the table"),
    (rf"\balter\s+table\s+{ONLY}{TBL}.*\bset\s+not\s+null\b", "SET NOT NULL scans the table under lock"),
    (rf"\balter\s+table\s+{ONLY}{TBL}.*\badd\s+(?:constraint\b|foreign\s+key|check\b|unique\b)(?!.*\bnot\s+valid\b)", "ADD CONSTRAINT without NOT VALID scans the table under lock"),
    (rf"\bcreate\s+(?:unique\s+)?index\s+(?!concurrently\b)(?:if\s+not\s+exists\s+)?(?:\S+\s+)?on\s+(?:only\s+)?{TBL}", "CREATE INDEX without CONCURRENTLY blocks writes"),
]


def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True)


def last_tag():
    tags = git("tag", "--list", "v*").stdout.split()
    rel = [(tuple(map(int, m.groups()[:3])), t) for t in tags if (m := re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)(?:-(.+))?", t)) and not t.endswith("-hotfix")]
    return max(rel)[1] if rel else None


def statements(sql):
    sql = re.sub(r"/\*.*?\*/", " ", sql, flags=re.S)
    sql = re.sub(r"--[^\n]*", "", sql)
    for stmt in sql.split(";"):
        stmt = " ".join(stmt.split())
        if stmt:
            yield stmt


def lint(sql):
    if re.search(r"^--\s*lock-ok:\s*\S", sql, re.M):
        return []
    found = [msg for stmt in statements(sql) for pat, msg in RULES if re.search(pat, stmt, re.I)]
    if re.search(r"\bconcurrently\b", "\n".join(statements(sql)), re.I) and not re.match(r"\s*--\s*no-transaction\b", sql):
        found.append("CONCURRENTLY needs the file to start with `-- no-transaction`")
    return found


def main():
    tag = last_tag()
    if tag is None:
        print("no release tag found; fetch tags (fetch-depth: 0)" if os.environ.get("CI") else "no release tag found; migration lint skipped (fetch tags to enable it)")
        return 1 if os.environ.get("CI") else 0
    old = {pathlib.PurePath(p).name for p in git("ls-tree", "--name-only", tag, f"{DIR}/").stdout.split()}
    failed = False
    for path in sorted((ROOT / DIR).glob("*.sql")):
        if path.name in old:
            continue
        for msg in lint(path.read_text()):
            print(f"{DIR}/{path.name}: {msg} (add `-- lock-ok: <reason>` if it is safe)")
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
