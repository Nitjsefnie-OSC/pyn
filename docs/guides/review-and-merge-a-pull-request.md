---
title: "Review and merge a pull request"
description: "Propose a branch, review it, and merge it into the default branch."
audience: user
---

# Review and merge a pull request

Goal: propose the changes on a branch, get them reviewed, and merge them into the default branch.

## Before you start

- A workspace of the repository. The author needs `checkin`; a reviewer needs to be able to read it.
- Every `pyn pr` command acts on the workspace's repository, or on the one `--repo owner/name` names.

## Propose

1. Make the change on a branch and publish it:

   ```bash
   pyn switch -c castle-level
   pyn add levels/castle.tscn
   pyn commit -m "Add the castle level"
   pyn push -u origin castle-level
   ```

   The push prints `* [new branch]      castle-level -> castle-level`.

2. Open the pull request:

   ```bash
   pyn pr create --title "Add the castle level" --body "First pass at the layout."
   ```

   You see `opened !12 castle-level -> main`. `--draft` opens it as a draft, which cannot merge until `pyn pr ready 12`.

3. Optionally, ask for reviews:

   ```bash
   pyn pr candidates 12
   pyn pr reviewers 12 bob carol
   ```

   `candidates` lists who can be asked: everyone but the author who may check in.

## Review

1. Read it:

   ```bash
   pyn pr show 12
   ```

   You see the state, the counts of commits and changed files, a `mergeability:` line (`can be merged by fast-forward`,
   `can be merged with a merge commit` or `has conflicts`), the review status, and the locks others hold on the changed paths.
   The pull request's page in the web app shows the same, with the diff.

2. Comment on a line of a changed file:

   ```bash
   pyn pr comment 12 --path levels/castle.tscn --line 40 --body "Is this door reachable?"
   ```

3. Give a verdict:

   ```bash
   pyn pr review 12 --approve
   pyn pr review 12 --request-changes --body "The door on line 40 is blocked."
   ```

   You see `approved !12 at <commit>` or `requested changes !12 at <commit>`.

## Merge

1. If `pyn pr show` says `has conflicts`, merge the base into the head branch and resolve there:

   ```bash
   pyn switch castle-level
   pyn fetch
   pyn merge origin/main
   pyn push
   ```

   The merge is made in your workspace and `pyn push` publishes it. When it stops on conflicts, resolve them as in
   [Resolve a merge conflict](resolve-a-merge-conflict.md), conclude with `pyn commit`, then push. The pull request follows
   the branch.

2. Merge it:

   ```bash
   pyn pr merge 12
   ```

   You see `merged !12 into main as <commit>`. `--no-ff` always makes a merge commit, `--ff-only` refuses unless it
   fast-forwards, and `-m` sets the message.

   - `pull_locks_held`: someone else holds a lock on a changed path. Wait for them, or, with `force_unlock`, remove the
     lock first with `pyn unlock --force <path> --reason <why>` (audited), then merge.
   - `pull_approvals_required` or `pull_changes_requested`: the repository's review rule is not met yet.
   - `pull_request_draft`: run `pyn pr ready 12` first.

## Related

- [Pull requests](../concepts/pull-requests.md): [mergeability](../concepts/pull-requests.md#mergeability),
  [locks](../concepts/pull-requests.md#locks), [reviews](../concepts/pull-requests.md#reviews), the
  [review rule](../concepts/pull-requests.md#the-review-rule) (`pyn pr rule`), and every
  [command](../concepts/pull-requests.md#command-line).
- [Branches](../concepts/branches.md) and [merging](../concepts/merging.md).
