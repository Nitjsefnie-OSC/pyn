#!/usr/bin/env python3
"""Self-test for ci_scope.py: which changes run the code jobs."""
import pathlib
import re
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from ci_scope import is_documentation, needs_code_jobs  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parent.parent


class Scope(unittest.TestCase):
    def test_documentation_alone_skips_the_code_jobs(self):
        self.assertFalse(needs_code_jobs(["README.md", "docs/concepts/merging.md", "docs/images/locks.png", "docs/_nav.yml"]))

    def test_anything_else_runs_them(self):
        for path in ("crates/pyn-cli/src/main.rs", "docs/cli/log.md", "docs/generated/openapi.json", "docs/quickstart.md",
                     "docs/configuration.md", ".github/workflows/ci.yml", "scripts/install.sh", "Cargo.lock",
                     "deploy/helm/pyn/README.md", "crates/pyn-object/tests/fixtures/README.md", "docs/new.sh"):
            self.assertTrue(needs_code_jobs(["docs/ci.md", path]), path)

    def test_an_empty_change_runs_them(self):
        self.assertTrue(needs_code_jobs([]))

    def test_a_page_that_rust_code_opens_counts_as_code(self):
        opened = re.compile(r'(?:join|include_str!)\(\s*"(?:\.\./)*(docs/[^"]+)"')
        found = {m for f in ROOT.glob("crates/*/**/*.rs") for m in opened.findall(f.read_text(encoding="utf-8"))}
        self.assertIn("docs/configuration.md", found)
        wrong = [p for p in found if (ROOT / p).is_file() and is_documentation(p)]
        self.assertEqual(wrong, [], "add these to READ_BY_CODE in scripts/ci_scope.py")


if __name__ == "__main__":
    unittest.main()
