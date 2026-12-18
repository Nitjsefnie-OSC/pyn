#!/usr/bin/env python3
"""Self-test for dev_image.py: tag names and which package versions may be removed."""
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from dev_image import children_of, contributor_of, mine, plan_prune, tag_for  # noqa: E402


def version(ident: int, *tags: str) -> dict:
    return {"id": ident, "created_at": f"2026-01-{ident:02d}T00:00:00Z", "metadata": {"container": {"tags": list(tags)}}}


def ids(versions: list[dict]) -> list[int]:
    return sorted(v["id"] for v in versions)


PROTECTED = [
    version(1),
    version(2, "v1.2.3", "latest"),
    version(3, "main"),
    version(4, "sha256-" + "a" * 64),
    version(5, "ann-dev-0000005", "v1.2.4"),
    version(6, "ann-dev-0000006", "latest"),
    version(7, "ann-dev-000007"),
    version(8, "Ann-dev-0000008"),
    version(9, "ann-dev-0000009-extra"),
]


class Names(unittest.TestCase):
    def test_contributor(self):
        self.assertEqual(contributor_of("LunarVagabond"), "lunarvagabond")
        self.assertEqual(contributor_of("dependabot[bot]"), "dependabot-bot")
        self.assertEqual(contributor_of("a_b;$(x)"), "a-b-x")
        self.assertRaises(ValueError, contributor_of, "[]")

    def test_tag(self):
        self.assertEqual(tag_for("Ann"), "ann-dev")


class Prune(unittest.TestCase):
    def test_old_untagged_version_goes_new_stays(self):
        versions = [version(11), version(12, "ann-dev")]
        self.assertEqual(ids(plan_prune(versions, "ann", "ann-dev", {11})), [11])

    def test_same_image_rebuilt_is_kept(self):
        self.assertEqual(plan_prune([version(12, "ann-dev")], "ann", "ann-dev", {12}), [])

    def test_legacy_hash_tags_go(self):
        versions = [version(11, "ann-dev-0000001"), version(12, "ann-dev")]
        self.assertEqual(ids(plan_prune(versions, "ann", "ann-dev", set())), [11])

    def test_never_touches_others(self):
        others = [
            version(20, "bob-dev"),
            version(21, "ann-bee-dev"),
            version(22, "ann-dev", "bob-dev"),
            version(23, "ann-dev-0000001", "v1.0.0"),
        ]
        versions = PROTECTED + others + [version(24, "ann-dev")]
        self.assertEqual(plan_prune(versions, "ann", "ann-dev", set()), [])

    def test_mine_excludes_release_and_untagged(self):
        self.assertEqual(ids(mine(PROTECTED + [version(30, "ann-dev")], "ann")), [30])


class Children(unittest.TestCase):
    def test_untagged_children_only(self):
        versions = [dict(version(31), name="sha256:aa"), dict(version(32), name="sha256:bb"),
                    dict(version(33, "v1.0.0"), name="sha256:cc"), dict(version(34), name="sha256:dd")]
        index = {"manifests": [{"digest": "sha256:aa"}, {"digest": "sha256:cc"}, {"digest": "sha256:bb"}]}
        self.assertEqual(ids(children_of(index, versions)), [31, 32])


if __name__ == "__main__":
    unittest.main()
