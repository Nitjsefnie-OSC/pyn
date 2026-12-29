---
title: "Issues"
description: "Issues from the CLI and the API: who reads and writes them, internal issues, labels, milestones, assignees and limits."
audience: user
---

# Issues

An **issue** records a bug, a task or an idea next to the code of a repository. Issues are reached with [`pyn issue`](../cli/issue.md),
[`pyn label`](../cli/label.md) and [`pyn milestone`](../cli/milestone.md), or through the HTTP API (the Issues routes of the
[API reference](../generated/openapi.json)). Provisional: the web pages and sub-issues are not built yet.

## Command line

```sh
pyn issue create -t "Crash on start" -F report.md --type bug -l ui -a @me
pyn issue list                      # open issues; --state closed|all, --author, --assignee, --label, --type, --limit
pyn issue list --search "crash -linux" --state all
pyn issue view 12                   # or '#12', quoted so the shell does not read a comment
pyn issue comment 12 -b "Seen on Linux too"
pyn issue comment 12 -b "Ours to fix first" --internal
pyn issue edit 12 --add-label bug --remove-assignee @me
pyn issue close 12 --reason "not planned" --comment "Works as intended"
pyn issue reopen 12
pyn label create bug -c d73a4a -d "Something is broken"
pyn milestone create v1.0 -d "First release" --due-on 2027-03-01
pyn milestone list                  # open ones; --state closed|all
pyn milestone view v1.0             # by number or title
pyn issue edit 12 --milestone v1.0  # or --remove-milestone; also `issue create -m`
pyn issue list --milestone v1.0     # or none, or '*' for any
pyn milestone close v1.0
```

The names and options follow `gh issue` and `gh label` (`pyn milestone` follows `pyn label`; `gh` has no such command), with these differences:

- A label's color is `--label-color`, because `--color` colors pyn's output. A new label is `ededed` unless given one.
- `--label` filters a list by one label.
- `--search` takes the words of [Search](#search), not GitHub's `is:` or `label:` qualifiers; use the options for those.
- `--internal` (and `--public` on `edit`) sets who sees an issue or a comment.
- `create` takes its title and description from the options; it opens no editor.
- A milestone is named by its number or its title, in any letter case. All digits are read as a number, and `none` and `*`
  given to `issue list --milestone` mean no milestone and any.

Labels, assignees and the milestone are set after the issue is opened or edited, one at a time. When the server refuses one, the command
fails and says so; the issue and the changes made before it stay.

The commands work with a sign-in from `pyn login` and with a token that has the `issues` resource. They need a pyn server
with issues: an older one (v0.4.8 and before) answers that it does not have them, and one without milestones says the same
of `pyn milestone` and `--milestone`. With `--json` they print the documents
in [CLI JSON output](../cli-json.md).

## The record

An issue has a number per repository (`#1`, `#2`, ...; [pull requests](pull-requests.md) number separately and are written `!1`), a `title` (one line,
1 to 256 characters), a `body` (up to 64 KiB), a `type` (`epic`, `issue`, `task` or `bug`), a state (`open` or `closed`, a
closed one with a reason: `completed`, `not_planned` or `duplicate`), its author, up to 10 assignees, up to 50 labels and at
most one milestone.
Comments and a timeline of changes hang off it.

## Search

`?q=` on the issue list, or `pyn issue list --search`, finds words in titles, descriptions and comments, together with the
other filters:

| Written | Finds issues |
| --- | --- |
| `crash start` | with both words, anywhere in their text |
| `"on start"` | with the words next to each other |
| `crash or hang` | with either |
| `crash -linux` | with `crash` and without `linux` |

Words are runs of letters and digits, compared without regard to case: `main.rs` is the phrase `main rs`, and there is no
stemming, so `crash` does not find `crashes`. Issues with the words in their title come first, then those with them in the
description, then those found by a comment, newest first among equals; `before` continues after the last issue of a page.
A search reads only the issues and comments its caller can see, and so does its `total`. It is at most 256 characters and
16 words and phrases, and counts against a [rate limit](#limits). A search that runs past 5 seconds is refused with
`invalid_request`; search for fewer or less common words.

A phrase, including a word with punctuation such as `main.rs`, can miss matches deep in a very long text: Postgres keeps
a word's position only up to 16,383 words into a title and description, or a comment, and at most 255 positions of the
same word. Single words are still found anywhere.

## Public and internal

An issue or a comment can be **internal**: only people with a role in the repository see it. To everyone else an internal issue
answers `issue_not_found`, and it is left out of lists and counts, as are internal comments. Issue numbers are shared by public
and internal issues, so outsiders can see gaps. What happened to an issue while it was internal stays internal in its timeline.
A comment on an internal issue is stored internal whether or not it asks to be, so publishing the issue does not show it. Only people
with a role can create internal issues and comments; changing an existing issue's visibility needs `checkin`.

## Who may do what

On a public repository anyone, signed out included, reads public issues, their comments, labels, milestones and assignees. On a private one a
role is needed.

| Who | May |
| --- | --- |
| signed in and able to read the repository, with or without a role | open issues and comment; edit and close their own issues; reopen their own if they closed it; edit their own comments |
| `checkin` (writer) | label, assign and set an issue's milestone; create, edit, close, reopen and delete milestones; edit, close and reopen any issue; delete comments; change visibility |
| `edit_policy` (maintainer) | create, edit and delete labels |
| `manage_roles` (admin) | set who may open issues and comment |

Only the author edits a comment; a writer may delete it. A body changed by someone other than the issue's author, or by an
administrator in an [access session](access/tokens.md#administrator-access-sessions) as the author, leaves a `body_edited` event in the timeline, without
the text. An access session cannot edit a comment.

Only someone with a role in the repository can be assigned. Whoever may assign can list those accounts with `/assignees`
(`?q=` keeps the names and display names that start with the text; pages continue with `?after=`); a token needs `issues`
write. A repository setting (`issue-settings`, `open_to`) limits who may open
issues and comment: `everyone` (the default), `members` (people with a role) or `nobody`; a refusal is `403 issues_restricted`.
It also applies to editing text (an issue's title, body or type, or a comment) and to reopening by people without `checkin`.

A [fine-grained token](access/tokens.md) needs the `issues` resource: `read` to read internal issues (and to read at all on a
private repository), `write` to write. The token's person's role then decides what it may do, within the repositories the token
covers. A sign-in token and a full-access agent token have it already.

## Labels

A label has a name (1 to 50 characters, unique in any letter case), a six-digit hex color and a description (up to 256
characters). A repository holds up to 1000.

## Milestones

A milestone has a number per repository, apart from issue and pull request numbers and never given twice, a title (1 to 256
characters, unique in any letter case), a description (up to 4096 bytes), an optional due date (`due_on`, a day such as
`2027-03-01`) and a state, `open` or `closed`. A repository holds up to 1000.

`/milestones` lists the open ones by due date, the undated last (`?state=closed` or `all` for the others), in pages that
`?after=` continues from `next_after`, and `PATCH` edits,
closes or reopens one. `PUT /issues/{number}/milestone/{milestone}` moves an issue into a milestone and
`DELETE /issues/{number}/milestone` takes it out; the timeline records `milestoned` and `demilestoned` with the title. The
issue list filters with `?milestone=` a number, `none` or `*` (any). Deleting a milestone takes its issues out of it and
keeps them, with no timeline entry.

A milestone shows how many of its issues are open and closed, counting only the issues the reader can see. As on GitHub,
writers manage milestones (labels need a maintainer). Creating, changing and deleting one is written to the audit log.

## Limits

Lists return 30 items by default and 100 at most. One account may open and comment at these rates an hour, past which the answer
is `429 too_many_attempts`. Edits, closes, reopens, comment edits, milestone writes and setting an
issue's labels or milestone are counted together, apart from new comments, at the
comment rates:

| | without a role | with a role |
| --- | --- | --- |
| issues | 10 (`PYN_RATE_ISSUES_OUTSIDER`) | 60 (`PYN_RATE_ISSUES_MEMBER`) |
| comments | 60 (`PYN_RATE_COMMENTS_OUTSIDER`) | 300 (`PYN_RATE_COMMENTS_MEMBER`) |
| edits, closes and reopens | the comment rate | the comment rate |

`0` turns a limit off. One account, or one client address when signed out, may search 120 times a minute
(`PYN_RATE_SEARCH_CALLER`); lists without a search are not counted. A [frozen owner](access/accounts.md) and a restricted repository refuse every issue write.
