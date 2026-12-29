---
title: "Pull requests"
description: "Proposing a merge, reviewing and commenting, and merging with lock awareness."
audience: user
---

# Pull requests

A **pull request** (a change request) proposes merging one [branch](branches.md) into another and holds the discussion
about it. It lives in the repository next to branches and [merges](merging.md), under the repository's roles; a self-hosted
server has it with no extra setup. Pull requests are [reviewed](#reviews) on the whole and line by line,
and a repository can require approvals before a merge. Provisional: required checks and the full rulesets are not built yet
(see [what is not here yet](#not-here-yet)).

## The record

A pull request has a number per repository (`!1`, `!2`, ...; [issues](issues.md) number separately and are written `#1`), a `title` (one line, up to 256 characters), a `body` (Markdown, up to
64 KiB), a `draft` flag, the `base` branch that moves when it merges, the `head` branch whose commits it proposes, its author,
its times, and a state:

| State | Meaning |
| --- | --- |
| `open` | proposed; it can be commented on, edited, closed and, unless it is a draft, merged |
| `merged` | the head was merged into the base; final |
| `closed` | withdrawn; it can be reopened |

Rules at opening: the branches must exist and differ, the head must have commits the base lacks (`400 invalid_request`
otherwise), and no other **open** pull request may have the same two branches (`409 pull_request_exists`, naming the
number in the message and as `pull_request` in the error body). The base defaults to the default branch. Renaming a branch keeps its pull requests (they follow the new name).
A pull request keeps pointing at branch names, so while it is open it follows the branches as they move: new commits on the
head appear in it at once.

When a pull request closes or merges, the two branch heads are **frozen** on it (the base as it was before the merge), so its
commits and diff stay readable after the branches move or are deleted. Reopening unfreezes it.

## Who may do what

The rules reuse the repository's [roles and permissions](access.md); nothing new is added.

| Action | Needs |
| --- | --- |
| open a pull request | `checkin` |
| comment | `read` (a signed-in account that can read the repository; a public repository's anonymous readers cannot comment) |
| edit title, body or the draft flag; close; reopen | the pull request's author, or `checkin` |
| merge | `checkin` (the same permission any [merge](merging.md) needs), and `edit_policy` when the merge brings a different policy file into the default branch |
| read, list, see the commits and diff, the reviews and the threads | `read` |
| review with `comment`, comment on a line, reply to a thread | `read` (signed in) |
| review with `approve` or `request_changes` | `checkin`, and not the pull request's author |
| resolve or reopen a thread | the thread's author, the pull request's author, or `checkin` |
| request or withdraw reviewers | the pull request's author, or `checkin`; each reviewer must hold `checkin` |
| list the [reviewer candidates](#reviewer-candidates) | the pull request's author while they have a role in the repository, or `checkin` |
| dismiss a review, set the [review rule](#the-review-rule) | `manage_roles` (repository administrators) |

An author who has lost their access can still edit and close their own pull request while they can read the repository.

## Mergeability

For an open pull request the server previews the merge of the head into the base ([merging](merging.md#the-operation)) and
reports its `outcome`: `up_to_date` (the head is already in the base), `fast_forward`, `merge` or `conflicted`, with the
conflicting paths, why, and each path's `mode` (`shared` or `exclusive`) under the policy the merge is judged by: an
exclusive one needs its lock before it can be resolved. A pull request is never merged with conflicts: merge the base into
the head branch (`pyn merge`) and resolve them there, then push; the pull request follows. Merging a pull request whose head
is already in the base marks it merged with no commit.

![A pull request that cannot merge: "This branch has conflicts", listing art/castle_wall.png as a binary conflict and levels/castle.tscn as a content conflict, with the Merge button disabled.](../images/pull-request-conflict.png)

*Two people changed the same texture and scene on different branches, so the pull request cannot merge; making those paths exclusive would have stopped the second edit at the lock.*

## Merging

Merging writes the merge as `merge` does and then records the pull request as merged, with who merged it and the commit
(`merge_commit`: the merge commit, or the head's own commit for a fast-forward). The request chooses the method through the
existing `fast_forward` setting: `allow` (the default: fast-forward when possible, a merge commit otherwise), `never` (always a
merge commit) or `only` (refuse with `not_fast_forward` unless it fast-forwards). A `message` sets the merge commit's message
(`Merge pull request !N from <head>` by default). `expect_target` and `expect_head` name the commits the caller saw as the
heads of the base and head branches; if either moved, nothing is written and the answer is `409 merge_stale`.

A merge is refused when:

- the pull request is a draft (`409 pull_request_draft`) or not open (`409 pull_request_not_open`);
- the [review rule](#the-review-rule) is not met: a standing request for changes (`409 pull_changes_requested`, naming who),
  or fewer approvals than required (`409 pull_approvals_required`, with the counts);
- it has conflicts (`409 merge_conflict`);
- the base moved since `expect_target` (`409 merge_stale`), or the method cannot be honoured (`409 not_fast_forward`);
- another account holds a live lock on a path the pull request changes (`409 pull_locks_held`, listing the paths and holders).
  A lock held by the merger does not count, and no permission merges over another's: an account with the `force_unlock`
  permission removes the lock first (the separate, audited `unlock --force`), then merges.

### Locks

The [merge](merging.md#exclusive-paths) of an exclusive path needs no lock when one side alone changed the file, or both hold the same. A pull
request goes further, because merging it lands someone's work while another person is editing the same exclusive file: each
pull request reports the live locks (path, holder, lease) on the paths it changes, whoever holds them, and refuses the merge
while others hold any. A path counts when it differs between the merge base and the head (a path changed and changed back does
not).

## Comments and events

Anyone who can read may comment, on a pull request in any state. Each comment, and each state change, is an **event** in one
ordered timeline: `comment` (with the `body`), `merged` (with the `commit`), `closed` and `reopened`, each with the actor and
time. Events are never edited or removed. A pull request counts its comments. The routes list the timeline oldest first; a
client shows it newest first when the reader's [`comment_order` preference](profiles.md#preferences) says so.

## Reviews

A **review** has a state, `comment`, `approve` or `request_changes`, an optional body (needed for `request_changes`, and for a
`comment` that carries no line comments) and the head commit it was given on. It can carry line comments, each starting a
thread. Reviews are only given on an open pull request; the author cannot approve or request changes on their own. A review
may name the head `commit` the reviewer saw; a different head is `409 pull_head_moved`, so nobody approves code they have not
seen.

Every review is kept and listed. What counts is each reviewer's **standing review**: their latest `approve` or
`request_changes`, unless it was dismissed, or otherwise their latest `comment`. A later `comment` does not take back an
approval (as on GitHub); a later approval replaces a request for changes, and the other way around. A review given on an
earlier head commit is **stale**: pushing to the head branch keeps it visible, and the review rule decides whether a stale
approval still counts. Submitting a review answers that reviewer's review request.

A repository administrator can **dismiss** an approval or a request for changes with a message; it stays listed, marked
dismissed, and no longer counts.

### Line comments and threads

A line comment names a `path` the pull request changes (its new name when renamed), a `side` (`right`, the head's file, or
`left`, the merge base's file) and a 1-based `line` in that file; binary and oversized files take no line comments. The comment
starts a **thread** that anyone who can read may reply to, in any state. The thread keeps the commit it started on and the
content of the file on its side, so later pushes move it: when the file changed, the line is followed through a diff of the two
versions, and a thread whose line was changed or removed, or whose path left the diff, is **outdated** (`line` null,
`original_line` kept). A thread is resolved and reopened by its author, the pull request's author, or anyone with `checkin`.

### Review requests

The author, or anyone with `checkin`, can ask people to review (each must hold `checkin`, and not be the author). Requests are
listed on the pull request until withdrawn or answered by a review.

#### Reviewer candidates

The candidates are the active accounts, other than the author, whose [role](access.md) grants `checkin`, however they hold it
(directly, through a team, as an organization owner or by the base role). Each is a public identity: account name, and the
display name and avatar their owner shows. No email address, role or source of access is given; the full
[member list](access.md) still needs `manage_users`.

It takes a signed-in credential. Someone who only reads a public repository is refused, including an author who has since
lost their role there. `q` matches account names and visible display names, and team slugs and names.

In an organization's repository `teams` also names the teams whose role grants `checkin` and that have a candidate, only to a
member of the organization (a token needs the organization's teams read grant); anyone else gets an empty list. Reviews are
requested from people: `team=<slug>` lists that team's candidates, and a slug not in the list is `404 team_not_found`.

The list is a read, so it still answers while the owner is [frozen](limits.md#freezing-an-owner) or the repository is
restricted to read-only; the request itself is then refused.

### The review rule

Provisional, the first piece of the repository rulesets of decision #153: one rule per repository, held by the server (not in
`.pyn/pyn.toml`), changed by repository administrators (`manage_roles`) and audited. Every field defaults to off, so a repository
that sets nothing merges as before. Once it requires approvals, the default branch takes direct writes (check-ins, pushes,
`merge`) only from repository administrators; everyone else goes through an approved pull request
(`409 review_required`, see [write rules](enforcement.md#the-rules)). There is no other bypass list or evaluate-only mode yet.
A merge takes exactly the head commit the rule was judged at, even when the head branch moves on meanwhile.

| Field | Meaning |
| --- | --- |
| `required_approvals` | 0 to 10 approvals, each from a different reviewer other than the author |
| `dismiss_stale_approvals` | only approvals given on the current head commit count |
| `block_on_requested_changes` | a standing request for changes refuses the merge until it is dismissed or replaced |

The pull request's `review` field is the merge box's data: the rule, the approvals that count and the stale ones, who requested
changes, each reviewer's standing review, the open requests, the unresolved threads, and `blocked_by`
(`pull_changes_requested` or `pull_approvals_required`, the code a merge would answer with; null when the rule is met).

### Timeline and audit

The timeline gains `reviewed` (with `review_state`, `review`, the body and the `commit`), `review_dismissed` (the message,
the review and its reviewer as `subject`), `review_requested` and `review_request_removed` (the reviewer as `subject`). Thread
comments are not timeline events; they are read through the threads. The repository audit log records
`pull_review_submitted`, `pull_review_dismissed` and `review_rule_changed`. Opening, closing, reopening, merging and reviewing
a pull request each raise a webhook event; comments, review requests, review dismissals, draft changes and edits raise none.
See [pull request events](events/changes.md) for the names and payloads.

## API

All under `/v1/repos/{owner}/{name}`; reads need `read` (a public repository is readable without credentials), the writes
need the permission in the [table above](#who-may-do-what).

| Request | Returns |
| --- | --- |
| `GET /pulls?state=&base=&head=&author=&before=&limit=` | `{pulls, next_before, total}`, newest first, each a summary: `number`, `title`, `state` (`open`, `merged`, `closed`), `draft`, `author` (a public identity), `base`, `head`, `opened_at`, `closed_at`, `merged_at`, `merged_by`, `comments`. `limit` is 1 to 100 (30 by default); pass `next_before` as `before` for the next page. `total` counts every pull request the filter matches, whatever `before` and `limit` are. The list leaves out the change counts, locks and mergeability, which cost a diff each |
| `POST /pulls` `{title, body?, draft?, base?, head}` | the new pull request (`409 pull_request_exists`, with the existing one's number as `pull_request`) |
| `GET /pulls/{number}` | the summary fields plus `body`, `head_commit` and `base_commit` (the commits an open one would merge, or the frozen ones), `merge_commit`, `commits`, `changed_files`, `additions`, `deletions`, `outcome` and `conflicts` (an open one whose branches exist), `locks` and `participants` |
| `PATCH /pulls/{number}` `{title?, body?, draft?}` | the updated pull request, while it is open |
| `GET /pulls/{number}/commits` | `[{id, message, author, committed_at}]`, the commits the head has and the base lacks, oldest first, at most 1000 |
| `GET /pulls/{number}/diff?context=` | the [diff](diff.md) of the head since the merge base, per path with its mode and lock |
| `GET /pulls/{number}/events?after=&limit=` | `[{id, kind, actor, at, body?, commit?}]`, oldest first; pass the last `id` as `after` |
| `POST /pulls/{number}/comments` `{body}` | the new `comment` event |
| `POST /pulls/{number}/close`, `/reopen` | the pull request (a reopen gets `409 pull_request_exists`, with `pull_request`, when an open one has the same branches) |
| `POST /pulls/{number}/merge` `{fast_forward?, message?, expect_target?, expect_head?}` | the merged pull request |
| `GET /pulls/{number}/reviews` | every review, oldest first: `{id, reviewer, state, body, commit, submitted_at, stale, dismissed?}` |
| `POST /pulls/{number}/reviews` `{state, body?, commit?, comments?: [{path, side, line, body}]}` | the review (at most 100 line comments) |
| `POST /pulls/{number}/reviews/{review}/dismiss` `{message}` | the dismissed review (`404 review_not_found`) |
| `GET /pulls/{number}/threads` | the threads, oldest first: `{id, path, side, line, original_line, commit, outdated, resolved, resolved_by?, resolved_at?, comments}` |
| `POST /pulls/{number}/threads` `{path, side, line, body, commit?}` | the new thread |
| `POST /pulls/{number}/threads/{thread}/replies` `{body}` | the reply (`404 review_thread_not_found`) |
| `POST /pulls/{number}/threads/{thread}/resolve`, `/unresolve` | the thread |
| `GET /pulls/{number}/reviewer-candidates?q=&team=&after=&limit=` | `{reviewers, teams, next_after}`: [who can be asked](#reviewer-candidates), by account name, `limit` 1 to 200 (50 by default); `teams` (`{slug, name}`) is not paged. `409 pull_request_not_open` once closed or merged |
| `POST /pulls/{number}/reviewers` `{reviewers}` | every open request `{reviewer, requested_by, requested_at}` (1 to 20 names) |
| `DELETE /pulls/{number}/reviewers/{reviewer}` | the requests that remain |
| `GET /review-rule`, `PUT /review-rule` `{required_approvals, dismiss_stale_approvals, block_on_requested_changes}` | the rule |

A pull request that does not exist is `404 pull_request_not_found`. The other codes are named in the sections above.

## Command line

`pyn pr` runs against the repository of the workspace (or `--repo owner/name`). A number is taken as `12` or `!12`, and
output writes `!12`. Bash and zsh may read `!` as history expansion, so quote it (`'!12'`) or leave it off. Merge commits
made before this notation keep `#12` in their message.

```
pyn pr create --title "Add b" [--body TEXT | --body-file FILE] [--draft] [--base main] [--head feature]
pyn pr list [--state open|merged|closed|all] [--author NAME] [--base B] [--head H] [--limit N]
pyn pr show 12 [--commits]
pyn pr comment 12 --body "looks good"
pyn pr comment 12 --path Source/a.cpp --line 40 [--side left] --body "why?"
pyn pr comment 12 --reply 7 --body "fixed"
pyn pr review 12 --approve | --request-changes | --comment [--body TEXT | --body-file FILE]
pyn pr reviews 12
pyn pr dismiss 12 3 -m "handled in #14"
pyn pr threads 12
pyn pr resolve 12 7 [--undo]
pyn pr candidates 12 [--search TEXT] [--team SLUG]
pyn pr reviewers 12 bob carol [--remove]
pyn pr rule [--approvals N] [--dismiss-stale on|off] [--block-on-changes on|off]
pyn pr edit 12 [--title TEXT] [--body TEXT | --body-file FILE]
pyn pr ready 12 [--undo]
pyn pr close 12
pyn pr reopen 12
pyn pr merge 12 [--no-ff | --ff-only] [-m MESSAGE]
```

`create` proposes the workspace's branch unless `--head` names another. `list` is a table with the title last. `show` adds the
approvals, each reviewer's standing review, the open review requests and unresolved threads, why the review rule blocks the
merge, and the locks on the changed paths: those held by others, which block the merge (naming `pyn unlock --force` to a
caller with `force_unlock`). `ready` marks a draft ready to merge and `ready --undo` turns it back into a draft;
`merge` refused for a draft names `pyn pr ready`. `edit` changes the title or description; the base branch is fixed once the
pull request is open. `candidates` lists who can be asked to review, then the teams among them. `merge` while others hold locks on changed paths is refused, naming the paths and holders. `rule` with no flags prints the rule.

## Not here yet

Left for later: the full rulesets of #153 (named rulesets, targets, bypass lists, evaluate-only mode, organization rulesets;
the review rule above is their first piece), check results and requiring them (statuses, #155), pending (draft) reviews,
multi-line comments, suggested changes, merge by squash or rebase, and resolving conflicts in the browser.
