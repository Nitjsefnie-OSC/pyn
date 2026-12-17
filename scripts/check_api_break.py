#!/usr/bin/env python3
"""Fail when docs/generated/openapi.json breaks clients of the last release tag (#2502).

Breaks: a removed path or operation, a removed property, a newly required field, a removed enum value.
"""
import json
import os
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SPEC = "docs/generated/openapi.json"


def last_tag():
    tags = subprocess.run(["git", "tag", "--list", "v*"], cwd=ROOT, capture_output=True, text=True).stdout.split()
    rel = [(tuple(map(int, m.groups()[:3])), t) for t in tags if (m := re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)(?:-(.+))?", t)) and not t.endswith("-hotfix")]
    return max(rel)[1] if rel else None


def resolve(doc, node):
    seen = 0
    while isinstance(node, dict) and "$ref" in node and seen < 20:
        cur = doc
        for part in node["$ref"].lstrip("#/").split("/"):
            cur = cur[part]
        node, seen = cur, seen + 1
    return node


def compare(od, nd, old, new, where, out, req=False, depth=0):
    old, new = resolve(od, old), resolve(nd, new)
    if not isinstance(old, dict) or not isinstance(new, dict) or depth > 12:
        return
    for key in ("oneOf", "anyOf", "allOf"):
        if key in old and key in new and len(old[key]) == len(new[key]):
            for i, (a, b) in enumerate(zip(old[key], new[key])):
                compare(od, nd, a, b, f"{where}.{key}[{i}]", out, req, depth + 1)
    if "enum" in old and "enum" in new:
        for v in set(map(json.dumps, old["enum"])) - set(map(json.dumps, new["enum"])):
            out.append(f"{where}: enum value {v} removed")
    oprops, nprops = old.get("properties", {}), new.get("properties", {})
    for name, sub in oprops.items():
        if name not in nprops:
            out.append(f"{where}: property {name} removed")
        else:
            compare(od, nd, sub, nprops[name], f"{where}.{name}", out, req, depth + 1)
    if req:
        for name in set(new.get("required", [])) - set(old.get("required", [])):
            out.append(f"{where}: {name} newly required")
    if "items" in old and "items" in new:
        compare(od, nd, old["items"], new["items"], f"{where}[]", out, req, depth + 1)


def breaks(old, new):
    out = []
    for path, ops in old.get("paths", {}).items():
        for method, op in ops.items():
            nop = new.get("paths", {}).get(path, {}).get(method)
            if nop is None:
                out.append(f"{method.upper()} {path}: removed")
                continue
            where = f"{method.upper()} {path}"
            for p in nop.get("parameters", []):
                p = resolve(new, p)
                before = [resolve(old, q) for q in op.get("parameters", []) if resolve(old, q).get("name") == p["name"] and resolve(old, q).get("in") == p.get("in")]
                if p.get("required") and not any(q.get("required") for q in before):
                    out.append(f"{where}: parameter {p['name']} newly required")
            ob = op.get("requestBody", {}).get("content", {}).get("application/json", {}).get("schema")
            nb = nop.get("requestBody", {}).get("content", {}).get("application/json", {}).get("schema")
            if ob and nb:
                compare(old, new, ob, nb, f"{where} request", out, True)
            for code, resp in op.get("responses", {}).items():
                os_ = resolve(old, resp).get("content", {}).get("application/json", {}).get("schema")
                ns = resolve(new, nop.get("responses", {}).get(code, {})).get("content", {}).get("application/json", {}).get("schema")
                if os_ and ns:
                    compare(old, new, os_, ns, f"{where} {code}", out)
    for name, schema in old.get("components", {}).get("schemas", {}).items():
        if name not in new.get("components", {}).get("schemas", {}):
            out.append(f"schema {name}: removed")
        else:
            compare(old, new, schema, new["components"]["schemas"][name], f"schema {name}", out, True)
    return out


def main():
    tag = last_tag()
    if tag is None:
        print("no release tag found; fetch tags (fetch-depth: 0)" if os.environ.get("CI") else "no release tag found; API break check skipped (fetch tags to enable it)")
        return 1 if os.environ.get("CI") else 0
    shown = subprocess.run(["git", "show", f"{tag}:{SPEC}"], cwd=ROOT, capture_output=True, text=True)
    if shown.returncode:
        print(f"{SPEC} not in {tag}; skipped")
        return 0
    found = breaks(json.loads(shown.stdout), json.loads((ROOT / SPEC).read_text()))
    for line in found:
        print(f"API break against {tag}: {line}")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
