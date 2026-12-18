#!/usr/bin/env python3
"""Dev image tags on ghcr.io: naming and removal of old package versions (docs/ci.md)."""
import argparse
import base64
import json
import os
import re
import subprocess
import sys
import urllib.request

DEV_TAG = re.compile(r"(?P<contributor>[a-z0-9]+(?:-[a-z0-9]+)*)-dev(?:-[0-9a-f]{7})?")
INDEX_TYPES = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json"


def contributor_of(login: str) -> str:
    name = re.sub(r"[^a-z0-9]+", "-", login.lower()).strip("-")
    if not name:
        raise ValueError("login has no usable characters")
    return name


def tag_for(login: str) -> str:
    return f"{contributor_of(login)}-dev"


def tags_of(version: dict) -> list[str]:
    return version.get("metadata", {}).get("container", {}).get("tags", [])


def dev_only(version: dict) -> bool:
    """Untagged versions are excluded: a release's platform images are untagged."""
    tags = tags_of(version)
    return bool(tags) and all(DEV_TAG.fullmatch(t) for t in tags)


def mine(versions: list[dict], contributor: str) -> list[dict]:
    return [
        v for v in versions
        if dev_only(v) and all(DEV_TAG.fullmatch(t)["contributor"] == contributor for t in tags_of(v))
    ]


def plan_prune(versions: list[dict], contributor: str, tag: str, old_ids: set[int]) -> list[dict]:
    """Versions that held the contributor's dev tag before this build (now untagged) and legacy hash tags, except the one holding `tag` now."""
    current = {v["id"] for v in versions if tag in tags_of(v)}
    return [v for v in versions if v["id"] not in current and (v["id"] in old_ids or v in mine(versions, contributor))]


def children_of(index: dict, versions: list[dict]) -> list[dict]:
    """Untagged package versions holding the manifests an image index lists (platform images, attestations)."""
    digests = {m["digest"] for m in index.get("manifests", [])}
    return [v for v in versions if v.get("name") in digests and not tags_of(v)]


def gh(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(["gh", "api", *args], capture_output=True, text=True)


def versions_path(image: str) -> str:
    _, owner, package = image.split("/")
    return f"orgs/{owner}/packages/container/{package}/versions"


def list_versions(image: str) -> list[dict]:
    out = gh("--paginate", f"{versions_path(image)}?per_page=100", "--jq", ".[]")
    if out.returncode != 0:
        sys.exit(f"dev-image: cannot list versions: {out.stderr.strip()}")
    return [json.loads(line) for line in out.stdout.splitlines() if line]


def index_of(image: str, digest: str, token: str) -> dict:
    _, owner, package = image.split("/")
    request = urllib.request.Request(
        f"https://ghcr.io/v2/{owner}/{package}/manifests/{digest}",
        headers={"Authorization": "Bearer " + base64.b64encode(token.encode()).decode(), "Accept": INDEX_TYPES},
    )
    try:
        with urllib.request.urlopen(request) as response:
            return json.load(response)
    except OSError:
        return {}


def with_children(image: str, versions: list[dict], all_versions: list[dict], token: str) -> list[dict]:
    out = list(versions)
    for version in versions:
        out += children_of(index_of(image, version["name"], token), all_versions)
    return out


def delete(image: str, versions: list[dict]) -> None:
    for version in versions:
        out = gh("--method", "DELETE", f"{versions_path(image)}/{version['id']}")
        # A concurrent run may have removed it first.
        if out.returncode != 0 and "HTTP 404" not in out.stderr:
            sys.exit(f"dev-image: cannot delete version {version['id']}: {out.stderr.strip()}")
        print(f"removed {', '.join(tags_of(version)) or version.get('name', version['id'])}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["meta", "snapshot", "prune"])
    command = parser.parse_args().command
    env = os.environ
    if command == "meta":
        print(f"tag={tag_for(env['LOGIN'])}")
        return
    image = env["IMAGE"]
    contributor = contributor_of(env["LOGIN"])
    if command == "snapshot":
        ids = [v["id"] for v in mine(list_versions(image), contributor)]
        print(f"old={json.dumps(ids)}")
        return
    versions = list_versions(image)
    doomed = plan_prune(versions, contributor, env["TAG"], set(json.loads(env["OLD"])))
    delete(image, with_children(image, doomed, versions, env["GH_TOKEN"]))


if __name__ == "__main__":
    main()
