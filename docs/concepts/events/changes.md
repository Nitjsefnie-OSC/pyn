---
title: "Repository change events"
description: "The payloads of revision.created, policy.changed, member.changed, the branch and pull request events and the test ping."
audience: operator
---

# Repository change events

Part of [Events](../events.md). Repository events other than [locks](locks.md): a branch moved, was created or deleted, the policy changed, access
changed, a pull request opened, reviewed or merged. They go to the [webhooks of the repository](../webhooks.md#repository-webhooks) and to no server subscription.
Every payload names the repository by `owner` and `repo` (its name) with `owner_id` and `repo_id`, and the `actor`.

## `revision.created`

A branch moved to a new head. `kind` is `checkin` (including a bulk changeset), `restore`, `push`, `merge` or `fast_forward`;
`branch` is the branch, `head` its new commit and `previous` its head before, null when it had none. One event per move:
a push of several commits, or a merge that brings many, raises one, and a move that changes nothing raises none. It is
queued in the same transaction as the move, so a refused or rolled-back change raises nothing and a crash loses nothing. A
check-in or push that consumes a lock raises `lock.released` as well; the order between the two events is not promised.
A push by `pyn push` raises it like any push. Creating a branch, deleting one, or tagging moves no
head and raises nothing.

## `policy.changed`

The default branch moved to a head whose policy file (`.pyn/pyn.toml`) is at another revision than before: a check-in, a
push, a merge or a fast-forward changed it. `revision` is the file's revision number at the new head and `commit` the new
head. It is queued in the same transaction as the move, right after the `revision.created` of that move. A policy change
that releases locks also raises `lock.forced` for each, in the step that applies it.

## `member.changed`

Who may do what in the repository changed. Provisional: `change` is the kind and `detail` the audit log's text for it, not a
structured record. `change` is `member_added`, `member_removed`, `role_changed`, `role_permissions_changed`,
`team_access_set`, `team_access_removed` or `base_role_changed`; it is also raised when deleting a team drops its access. It is queued in the
transaction of the change, so a refused change raises nothing. It names people, so accounts
[watching](../repositories.md#watching) the repository never receive it; every other event here, and the lock events, reach
watchers whose level wants them (`all`, or `locks` for the lock events only). Creating a repository, which makes its creator
the administrator, raises none: no webhook exists yet.

## `branch.created`, `branch.deleted` and `branch.renamed`

`branch` is the branch's name (the new one for a rename), `previous_name` the old name of a rename and null otherwise, `head`
the commit it pointed at (null for a branch with none). A push to a name that did not exist creates the branch, so it raises
`branch.created` before its `revision.created`. Deleting a repository raises none of them: `repository.deleted` covers it.
Tags raise nothing.

## `pull.opened`, `pull.closed`, `pull.reopened` and `pull.merged`

`number`, `title`, `base` and `head` (the branch names), the `author` who opened it and the `actor` who did this. `merge_commit`
is the commit a merge wrote, or the head's own for a fast-forward, and null for the others. Merging a pull request also moves
its base branch, so a `revision.created` of kind `merge` or `fast_forward` comes first. Editing, commenting and review
requests raise nothing.

## `pull.reviewed`

A review was submitted: `number`, the `review` id, `state` (`comment`, `approve` or `request_changes`), the head `commit` it
was given on and the `reviewer`. Dismissing a review raises nothing.

## `ping`

A test delivery sent by `POST /v1/repos/{owner}/{name}/webhooks/{id}/ping`, or `POST /v1/orgs/{org}/webhooks/{id}/ping`,
to that webhook alone. `data` holds `owner`, `owner_id`, `repo`, `repo_id`, `webhook_id` and `actor`; an organization's
ping leaves out `repo` and `repo_id`. A webhook cannot list it.

## Not raised

Tag, pull request comment, review request, review dismissal and draft changes, and edits to a pull request raise nothing.
