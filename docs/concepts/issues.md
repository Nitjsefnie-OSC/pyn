---
title: "Issues"
description: "Issues over the API: who reads and writes them, internal issues, labels, assignees and limits."
audience: user
---

# Issues

An **issue** records a bug, a task or an idea next to the code of a repository. Issues are reached through the HTTP API (the
Issues routes of the [API reference](../generated/openapi.json)). Provisional: the CLI commands, the web pages, milestones,
sub-issues and search are not built yet.

## The record

An issue has a number per repository (`#1`, `#2`, ...; [pull requests](pull-requests.md) number separately), a `title` (one line,
1 to 256 characters), a `body` (up to 64 KiB), a `type` (`epic`, `issue`, `task` or `bug`), a state (`open` or `closed`, a
closed one with a reason: `completed`, `not_planned` or `duplicate`), its author, up to 10 assignees and up to 50 labels.
Comments and a timeline of changes hang off it.

## Public and internal

An issue or a comment can be **internal**: only people with a role in the repository see it. To everyone else an internal issue
answers `issue_not_found`, and it is left out of lists and counts, as are internal comments. Issue numbers are shared by public
and internal issues, so outsiders can see gaps. What happened to an issue while it was internal stays internal in its timeline.
A comment on an internal issue is stored internal whether or not it asks to be, so publishing the issue does not show it. Only people
with a role can create internal issues and comments; changing an existing issue's visibility needs `checkin`.

## Who may do what

On a public repository anyone, signed out included, reads public issues, their comments, labels and assignees. On a private one a
role is needed.

| Who | May |
| --- | --- |
| signed in and able to read the repository, with or without a role | open issues and comment; edit and close their own issues; reopen their own if they closed it; edit their own comments |
| `checkin` (writer) | label and assign; edit, close and reopen any issue; delete comments; change visibility |
| `edit_policy` (maintainer) | create, edit and delete labels |
| `manage_roles` (admin) | set who may open issues and comment |

Only the author edits a comment; a writer may delete it. A body changed by someone other than the issue's author, or by an
administrator in an [access session](access/tokens.md#administrator-access-sessions) as the author, leaves a `body_edited` event in the timeline, without
the text. An access session cannot edit a comment.

Only someone with a role in the repository can be assigned. A repository setting (`issue-settings`, `open_to`) limits who may open
issues and comment: `everyone` (the default), `members` (people with a role) or `nobody`; a refusal is `403 issues_restricted`.
It also applies to editing text (an issue's title, body or type, or a comment) and to reopening by people without `checkin`.

A [fine-grained token](access/tokens.md) needs the `issues` resource: `read` to read internal issues (and to read at all on a
private repository), `write` to write. The token's person's role then decides what it may do, within the repositories the token
covers. A sign-in token and a full-access agent token have it already.

## Labels

A label has a name (1 to 50 characters, unique in any letter case), a six-digit hex color and a description (up to 256
characters). A repository holds up to 1000.

## Limits

Lists return 30 items by default and 100 at most. One account may open and comment at these rates an hour, past which the answer
is `429 too_many_attempts`. Edits, closes, reopens and comment edits are counted together, apart from new comments, at the
comment rates:

| | without a role | with a role |
| --- | --- | --- |
| issues | 10 (`PYN_RATE_ISSUES_OUTSIDER`) | 60 (`PYN_RATE_ISSUES_MEMBER`) |
| comments | 60 (`PYN_RATE_COMMENTS_OUTSIDER`) | 300 (`PYN_RATE_COMMENTS_MEMBER`) |
| edits, closes and reopens | the comment rate | the comment rate |

`0` turns a limit off. A [frozen owner](access/accounts.md) and a restricted repository refuse every issue write.
