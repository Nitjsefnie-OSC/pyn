---
title: "pyn activity"
description: "Show recent activity across the repositories you take part in or watch, newest first."
audience: user
---

# pyn activity

Show recent activity across the repositories you take part in or watch, newest first.

Takes `--json`: see [CLI JSON output](../cli-json.md#success) for the document it prints.

See also: [Recent activity](../concepts/repositories.md#recent-activity).

## Usage

```text
pyn activity [OPTIONS]
```

## Options

- `--owner <OWNER>`: Only repositories of this user or organization.
- `--repo <REPO>`: Only this repository, `owner/name`.
- `--kind <KIND>`: Values: `push`, `branch`, `tag`, `lock`, `access`, `pull`.
- `--before <BEFORE>`: Show entries older than this id.
- `--limit <LIMIT>`: Default: `50`.
