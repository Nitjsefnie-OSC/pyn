---
title: "CLI commands"
description: "Every `pyn` command with its arguments, options and environment variables, and the exit codes they share."
audience: user
---

# CLI commands

One page per `pyn` command, generated from the command's own help by `make cli-docs`; `make check` fails when a page is stale. `pyn <command> --help` prints the same text. Where pyn follows or departs from git, [Git compatibility](../concepts/git-compatibility.md) has the details per area.

## Options for every command

These go before the command (`pyn --server https://pyn.example.com lock a.umap`); `--repo` and `--json` also go after it. `--json` turns the output of the commands that support it into one JSON document: see [CLI JSON output](../cli-json.md).

- `--server <SERVER>`: The server to talk to; falls back to the workspace's setting, then your user setting, then localhost. Environment: `PYN_SERVER`.
- `--token <TOKEN>`: API token to sign in with; defaults to the sign-in saved by `pyn login`. A value on the command line is visible in the process list: pass `-` to read the token from standard input, or use the PYN_TOKEN environment variable. Environment: `PYN_TOKEN`.
- `--user <USER>`: Dev identity sent as X-Pyn-User; only works against a server running with PYN_DEV_AUTH. Environment: `PYN_USER`.
- `--repo <REPO>`: The repository as owner/name; falls back to the workspace's setting, then your user setting. Environment: `PYN_REPO`.
- `--json`: Machine-readable output for whoami, version --check, status, branch, log, locks, lock, unlock, files, ls, summary, activity, issue, label, milestone, audit --collisions and admin access-session; see docs/cli-json.md.
- `--color[=<WHEN>]`: Color the output: `always`, `never` or `auto` (a terminal that can show it); `always` without a value. See docs/concepts/colours.md. Values: `always`, `never`, `auto`, `true`, `false`.
- `--no-color`: Do not color the output.

## Exit codes

Every command shares these, following git (see the [conventions](../concepts/git-compatibility.md#conventions)); a command whose page lists its own exit status adds to them.

| Code | Meaning |
| --- | --- |
| `0` | Success, including when the reader of standard output goes away early (`pyn log \| head -1`). |
| `1` | An unknown command, a git command pyn does not support yet, or a refusal such as a git repository refusing a pyn-server-only command. `diff --exit-code` and `diff --quiet` also exit `1` when there are differences, as in git. |
| `128` | A failure; the message starts with `fatal: `. |
| `129` | A usage error: an unknown flag, a missing argument, or `--json` on a command that does not take it. |

## Commands

In the order `pyn --help` lists them, each followed by its subcommands. A synopsis shows the command's own options and arguments, without the options for every command: `[ ]` is optional, `<VALUE>` is a value to fill in, `...` repeats, `a | b` are alternatives that exclude each other, and `[OPTIONS]` stands for the options a long line leaves out (the command's page lists them all).

| Command | Synopsis | What it does |
| --- | --- | --- |
| [`login`](login.md) | `pyn login [--password-stdin] <USERNAME>` | Sign in with a user name and password and remember it for this server. |
| [`logout`](logout.md) | `pyn logout` | Forget the saved sign-in for this server and end that session. |
| [`register`](register.md) | `pyn register [--invite <INVITE>] [--email <EMAIL>] [--password-stdin] <USERNAME>` | Create an account. Invite-only servers need --invite; open servers that verify addresses need --email. |
| [`account`](account.md) | `pyn account <COMMAND>` | Manage your own account: email addresses, username and deletion. |
| [`account delete`](account.md#pyn-account-delete) | `pyn account delete [--password-stdin]` | Delete your account. It is disabled now and removed for good after the recovery window. |
| [`account restore`](account.md#pyn-account-restore) | `pyn account restore` | Cancel a scheduled deletion and use the account again; sign in first with `pyn login`. |
| [`account status`](account.md#pyn-account-status) | `pyn account status` | Show whether the account is scheduled for deletion and when it is removed. |
| [`account email`](account.md#pyn-account-email) | `pyn account email <COMMAND>` | Add, list and choose your email addresses. |
| [`account email list`](account.md#pyn-account-email-list) | `pyn account email list` | List your addresses. |
| [`account email add`](account.md#pyn-account-email-add) | `pyn account email add <ADDRESS>` | Add an address; a link is mailed to it to verify it. |
| [`account email primary`](account.md#pyn-account-email-primary) | `pyn account email primary <ADDRESS>` | Make a verified address the one the server uses for your account. |
| [`account email remove`](account.md#pyn-account-email-remove) | `pyn account email remove <ADDRESS>` | Remove an address. |
| [`account email resend`](account.md#pyn-account-email-resend) | `pyn account email resend <ADDRESS>` | Mail the verification link again. |
| [`account preferences`](account.md#pyn-account-preferences) | `pyn account preferences [--comment-order <COMMENT_ORDER>]` | Show your preferences, or change the ones given; they follow the account to every device. |
| [`account rename`](account.md#pyn-account-rename) | `pyn account rename [--yes] [--password-stdin] <NEW_NAME>` | Change your username. The old name becomes free for anyone to take. |
| [`password`](password.md) | `pyn password [--password-stdin]` | Change your own password. |
| [`clone`](clone.md) | `pyn clone [--revision <REVISION>] [--local-store \| --no-local-store] [-b <NAME>] [OPTIONS] <SOURCE> [DIR]` | Download a repository into a new folder: from a pyn server, or from a git URL into a git repository. |
| [`repo`](repo.md) | `pyn repo <COMMAND>` | Create, list and delete repositories. |
| [`repo create`](repo.md#pyn-repo-create) | `pyn repo create [--visibility <VISIBILITY>] [--lease-hours <LEASE_HOURS>] [OPTIONS] <NAME>` | Create a repository in your namespace, or in an organization that lets you; you become its admin. |
| [`repo show`](repo.md#pyn-repo-show) | `pyn repo show <NAME>` | Show a repository: its description, links, topics, languages, visibility, counts and your role. |
| [`repo edit`](repo.md#pyn-repo-edit) | `pyn repo edit [--description <DESCRIPTION>] [--link <LINKS>... \| --no-links] [OPTIONS] <NAME>` | Change a repository's description, links, topics or default branch; an empty description clears it. Owner and admin only. |
| [`repo icon`](repo.md#pyn-repo-icon) | `pyn repo icon <COMMAND>` | Set or clear a repository's icon. Owner and admin only. |
| [`repo icon set`](repo.md#pyn-repo-icon-set) | `pyn repo icon set <NAME> <FILE>` | Upload a png, jpeg or webp image of at most 1 MiB as the icon. |
| [`repo icon clear`](repo.md#pyn-repo-icon-clear) | `pyn repo icon clear <NAME>` | Remove the icon; the owner's avatar shows instead. |
| [`repo fork`](repo.md#pyn-repo-fork) | `pyn repo fork [--name <NEW_NAME>] [--owner <OWNER>] [--all-branches] <NAME>` | Fork a repository you can read into your namespace or an organization: a copy of its default branch with its history and tags, and its policy, without its locks, linked to it as its source. |
| [`repo forks`](repo.md#pyn-repo-forks) | `pyn repo forks <NAME>` | List the forks of a repository that you may see. |
| [`repo list`](repo.md#pyn-repo-list) | `pyn repo list [--owner <OWNER>]` | List the repositories you belong to. |
| [`repo explore`](repo.md#pyn-repo-explore) | `pyn repo explore [--limit <LIMIT>]` | List public repositories on the server, including ones you have no role in; works signed out. |
| [`repo star`](repo.md#pyn-repo-star) | `pyn repo star <NAME>` | Star a repository you can read; starring it again changes nothing. |
| [`repo unstar`](repo.md#pyn-repo-unstar) | `pyn repo unstar <NAME>` | Remove your star from a repository. |
| [`repo starred`](repo.md#pyn-repo-starred) | `pyn repo starred [USER]` | List the repositories someone starred that you may see, newest star first. |
| [`repo visibility`](repo.md#pyn-repo-visibility) | `pyn repo visibility <NAME> <VISIBILITY>` | Make a repository public (anyone may read it) or private (members only). Owner and admin only. |
| [`repo base-role`](repo.md#pyn-repo-base-role) | `pyn repo base-role <NAME> [ROLE]` | Show or set the role every member of the owning organization holds on a repository. Needs `manage_users`. |
| [`repo usage`](repo.md#pyn-repo-usage) | `pyn repo usage [--breakdown] <NAME>` | Show the stored bytes, cap, files and revisions of a repository. |
| [`repo storage-cap`](repo.md#pyn-repo-storage-cap) | `pyn repo storage-cap <NAME> <SIZE>` | Set the most space a repository may use: bytes, or a size like 50G; `default` removes the cap. Owner, server administrator or a service credential with manage_limits. |
| [`repo delete`](repo.md#pyn-repo-delete) | `pyn repo delete [--yes] <NAME>` | Delete a repository with its files, history, locks and access. Its audit log is kept. |
| [`org`](org.md) | `pyn org <COMMAND>` | Create, inspect and delete organizations, and manage who belongs to them. |
| [`org create`](org.md#pyn-org-create) | `pyn org create <NAME>` | Create an organization; you become its first owner. |
| [`org list`](org.md#pyn-org-list) | `pyn org list` | List the organizations you belong to. |
| [`org show`](org.md#pyn-org-show) | `pyn org show <NAME>` | Show an organization, and its members if you belong to it. |
| [`org delete`](org.md#pyn-org-delete) | `pyn org delete [--yes] <NAME>` | Delete an organization that owns no repositories. Its audit log is kept. |
| [`org audit`](org.md#pyn-org-audit) | `pyn org audit [--request-id <REQUEST_ID>] [--operation-id <OPERATION_ID>] [--before <BEFORE>] [OPTIONS] <NAME>` | Show an organization's audit log, newest first (owners only). |
| [`org member`](org.md#pyn-org-member) | `pyn org member <COMMAND>` | List and change an organization's members. |
| [`org member list`](org.md#pyn-org-member-list) | `pyn org member list <ORG>` | List an organization's members. |
| [`org member add`](org.md#pyn-org-member-add) | `pyn org member add [--role <ROLE>] <ORG> <USER>` | Invite an existing account to an organization (owners only); a server administrator may be able to add directly. |
| [`org member set`](org.md#pyn-org-member-set) | `pyn org member set <ORG> <USER> <ROLE>` | Change a member's role to `owner` or `member` (owners only). |
| [`org member remove`](org.md#pyn-org-member-remove) | `pyn org member remove <ORG> <USER>` | Remove a member, or leave by naming yourself. Drops their direct roles on the organization's repositories. |
| [`org invitation`](org.md#pyn-org-invitation) | `pyn org invitation <COMMAND>` | List and cancel an organization's pending invitations. |
| [`org invitation list`](org.md#pyn-org-invitation-list) | `pyn org invitation list <ORG>` | List an organization's pending invitations (owners only). |
| [`org invitation cancel`](org.md#pyn-org-invitation-cancel) | `pyn org invitation cancel <ORG> <USER>` | Withdraw a pending invitation (owners only). |
| [`org policy`](org.md#pyn-org-policy) | `pyn org policy <COMMAND>` | Show and change who may create repositories in an organization (owners only). |
| [`org policy show`](org.md#pyn-org-policy-show) | `pyn org policy show <ORG>` | Show the base setting for members and the rules. |
| [`org policy set`](org.md#pyn-org-policy-set) | `pyn org policy set --members <MEMBERS> <ORG>` | Set what members may create when no rule applies. |
| [`org policy allow`](org.md#pyn-org-policy-allow) | `pyn org policy allow [--scope <SCOPE>] <ORG> <KIND> <SUBJECT>` | Let a team, user or role create repositories. |
| [`org policy deny`](org.md#pyn-org-policy-deny) | `pyn org policy deny [--scope <SCOPE>] <ORG> <KIND> <SUBJECT>` | Stop a team, user or role from creating repositories; beats any allow. |
| [`org policy remove`](org.md#pyn-org-policy-remove) | `pyn org policy remove <ORG> <EFFECT> <KIND> <SUBJECT>` | Remove an allow or deny rule. |
| [`org settings`](org.md#pyn-org-settings) | `pyn org settings <COMMAND>` | Show and change an organization's repository defaults (owners only). |
| [`org settings show`](org.md#pyn-org-settings-show) | `pyn org settings show <ORG>` | Show the settings. |
| [`org settings set`](org.md#pyn-org-settings-set) | `pyn org settings set [--exclusive-read-only <EXCLUSIVE_READ_ONLY>] [--base-role <BASE_ROLE>] [OPTIONS] <ORG>` | Change the settings named; the others keep their value. Reading them first needs `org_administration:read`, unless every setting is named. |
| [`org webhook`](org.md#pyn-org-webhook) | `pyn org webhook <ORG> <COMMAND>` | Manage an organization's webhooks: where its events are sent, with signing secrets and a delivery log (owners only). |
| [`org webhook create`](org.md#pyn-org-webhook-create) | `pyn org webhook <ORG> create --url <URL> [--event <EVENTS>...] [--disabled] <NAME>` | Create a subscription. Its signing secret is printed once on stdout. |
| [`org webhook list`](org.md#pyn-org-webhook-list) | `pyn org webhook <ORG> list` | List subscriptions. |
| [`org webhook show`](org.md#pyn-org-webhook-show) | `pyn org webhook <ORG> show <ID>` | Show one subscription and its active secrets (never their values). |
| [`org webhook update`](org.md#pyn-org-webhook-update) | `pyn org webhook <ORG> update [--name <NAME>] [--url <URL>] [--event <EVENTS>... \| --all-events] [OPTIONS] <ID>` | Change a subscription; fields you leave out stay as they are. |
| [`org webhook delete`](org.md#pyn-org-webhook-delete) | `pyn org webhook <ORG> delete <ID>` | Delete a subscription with its secrets and deliveries. |
| [`org webhook rotate`](org.md#pyn-org-webhook-rotate) | `pyn org webhook <ORG> rotate <ID>` | Add a second active secret, printed once on stdout. The old one keeps signing until you retire it. |
| [`org webhook retire`](org.md#pyn-org-webhook-retire) | `pyn org webhook <ORG> retire <ID> <SECRET_ID>` | Stop signing with one active secret, once receivers use the new one. |
| [`org webhook deliveries`](org.md#pyn-org-webhook-deliveries) | `pyn org webhook <ORG> deliveries [--status <STATUS>] [--limit <LIMIT>] [--before <BEFORE>] <ID>` | List a subscription's deliveries, newest event first. |
| [`org webhook redeliver`](org.md#pyn-org-webhook-redeliver) | `pyn org webhook <ORG> redeliver <ID> <DELIVERY_ID>` | Queue a delivery again now. It keeps its delivery id, so receivers can dedupe. |
| [`org webhook ping`](org.md#pyn-org-webhook-ping) | `pyn org webhook <ORG> ping <ID>` | Send a test `ping` to a webhook, whatever event types it lists. |
| [`invitation`](invitation.md) | `pyn invitation <COMMAND>` | List, accept and decline your invitations to organizations. |
| [`invitation list`](invitation.md#pyn-invitation-list) | `pyn invitation list` | List the organization invitations waiting for you. |
| [`invitation accept`](invitation.md#pyn-invitation-accept) | `pyn invitation accept <ORG>` | Accept an invitation and join the organization with the offered role. |
| [`invitation decline`](invitation.md#pyn-invitation-decline) | `pyn invitation decline <ORG>` | Decline an invitation. |
| [`team`](team.md) | `pyn team <COMMAND>` | Create and manage an organization's teams, and grant them roles on its repositories. |
| [`team create`](team.md#pyn-team-create) | `pyn team create [--slug <SLUG>] [--description <DESCRIPTION>] <ORG> <NAME>` | Create a team (organization owners only). |
| [`team list`](team.md#pyn-team-list) | `pyn team list <ORG>` | List an organization's teams. |
| [`team show`](team.md#pyn-team-show) | `pyn team show <TEAM>` | Show a team with its members and the repositories it holds roles in. |
| [`team delete`](team.md#pyn-team-delete) | `pyn team delete [--yes] <TEAM>` | Delete a team, its memberships and its roles on repositories (owners only). |
| [`team member`](team.md#pyn-team-member) | `pyn team member <COMMAND>` | Add or remove team members. |
| [`team member add`](team.md#pyn-team-member-add) | `pyn team member add <TEAM> <USER>` | Add an organization member to a team (owners only). |
| [`team member remove`](team.md#pyn-team-member-remove) | `pyn team member remove <TEAM> <USER>` | Remove a user from a team (owners only). |
| [`team grant`](team.md#pyn-team-grant) | `pyn team grant --role <ROLE> <TEAM> <REPO>` | Give a team a role on one of the organization's repositories. |
| [`team revoke`](team.md#pyn-team-revoke) | `pyn team revoke <TEAM> <REPO>` | Take a team's role on a repository away. |
| [`team access`](team.md#pyn-team-access) | `pyn team access [REPO]` | List the teams that hold a role in a repository. |
| [`branch`](branch.md) | `pyn branch [-d] [-D] [-m] [-M] [-c] [-C] [-f] [-u <UPSTREAM>] [--unset-upstream] [-l] [OPTIONS] [NAMES]...` | List, create, rename or delete branches. |
| [`switch`](switch.md) | `pyn switch [-c <CREATE>] [-C <FORCE_CREATE>] [--orphan <ORPHAN>] [-f] [-d] [OPTIONS] [START]` | Switch the workspace to another branch. |
| [`checkout`](checkout.md) | `pyn checkout [-b <CREATE>] [-B <RESET>] [-f] [--detach] [OPTIONS] [ARGS]... [-- <PATHS>...]` | Switch branches, or restore files from the workspace's revisions or from another commit (`pyn lock` takes a lock). |
| [`merge`](merge.md) | `pyn merge [--abort \| --continue \| --quit] [-m <MESSAGE>...] [OPTIONS] [SOURCE] [MORE_SOURCES]...` | Merge a branch into the current branch. |
| [`pr`](pr.md) | `pyn pr <COMMAND>` | Propose, discuss and merge changes between branches as pull requests. |
| [`pr create`](pr.md#pyn-pr-create) | `pyn pr create -t <TITLE> [-b <BODY> \| -F <BODY_FILE>] [--draft] [--base <BASE>] [--head <HEAD>]` | Propose merging a branch into another; the current branch into the default branch unless told otherwise. |
| [`pr list`](pr.md#pyn-pr-list) | `pyn pr list [--state <STATE>] [--author <AUTHOR>] [--base <BASE>] [--head <HEAD>] [--limit <LIMIT>]` | List pull requests, newest first. |
| [`pr show`](pr.md#pyn-pr-show) | `pyn pr show [--commits] <NUMBER>` | Show a pull request: its state, mergeability, changes, locks, description and discussion. |
| [`pr merge`](pr.md#pyn-pr-merge) | `pyn pr merge [--no-ff \| --ff-only] [-m <MESSAGE>] <NUMBER>` | Merge a pull request into its base branch. |
| [`pr ready`](pr.md#pyn-pr-ready) | `pyn pr ready [--undo] <NUMBER>` | Mark a draft ready for review, or turn a pull request back into a draft with `--undo`. |
| [`pr edit`](pr.md#pyn-pr-edit) | `pyn pr edit [-t <TITLE>] [-b <BODY> \| -F <BODY_FILE>] <NUMBER>` | Change a pull request's title or description. |
| [`pr close`](pr.md#pyn-pr-close) | `pyn pr close <NUMBER>` | Close a pull request without merging. |
| [`pr reopen`](pr.md#pyn-pr-reopen) | `pyn pr reopen <NUMBER>` | Reopen a closed pull request. |
| [`pr comment`](pr.md#pyn-pr-comment) | `pyn pr comment [-b <BODY> \| -F <BODY_FILE>] [--path <PATH> \| --reply <REPLY>] [OPTIONS] <NUMBER>` | Add a comment to a pull request, to one line of its diff (`--path` and `--line`), or to a thread (`--reply`). |
| [`pr review`](pr.md#pyn-pr-review) | `pyn pr review [--approve \| --request-changes \| --comment] [-b <BODY> \| -F <BODY_FILE>] <NUMBER>` | Review a pull request: approve, request changes or comment. |
| [`pr reviews`](pr.md#pyn-pr-reviews) | `pyn pr reviews <NUMBER>` | List a pull request's reviews. |
| [`pr dismiss`](pr.md#pyn-pr-dismiss) | `pyn pr dismiss -m <MESSAGE> <NUMBER> <REVIEW>` | Dismiss an approval or a request for changes. |
| [`pr threads`](pr.md#pyn-pr-threads) | `pyn pr threads <NUMBER>` | List a pull request's line comment threads. |
| [`pr resolve`](pr.md#pyn-pr-resolve) | `pyn pr resolve [--undo] <NUMBER> <THREAD>` | Resolve a line comment thread, or reopen it with `--undo`. |
| [`pr reviewers`](pr.md#pyn-pr-reviewers) | `pyn pr reviewers [--remove] <NUMBER> <USERS>...` | Ask people to review a pull request, or withdraw the request with `--remove`. |
| [`pr candidates`](pr.md#pyn-pr-candidates) | `pyn pr candidates [--search <SEARCH>] [--team <TEAM>] <NUMBER>` | List who can be asked to review a pull request; needs to be its author or have the checkin permission. |
| [`pr rule`](pr.md#pyn-pr-rule) | `pyn pr rule [--approvals <APPROVALS>] [--dismiss-stale <DISMISS_STALE>] [OPTIONS]` | Show the repository's review rule, or change it. |
| [`issue`](issue.md) | `pyn issue <COMMAND>` | Open, discuss and close a repository's issues. |
| [`issue list`](issue.md#pyn-issue-list) | `pyn issue list [-s <STATE>] [-A <AUTHOR>] [-a <ASSIGNEE>] [-l <LABEL>] [--type <TYPE>] [OPTIONS]` | List issues, newest first, or best matches first with `--search`. |
| [`issue view`](issue.md#pyn-issue-view) | `pyn issue view <NUMBER>` | Show an issue: its state, labels, assignees, milestone, description, comments and timeline. |
| [`issue create`](issue.md#pyn-issue-create) | `pyn issue create -t <TITLE> [-b <BODY> \| -F <BODY_FILE>] [--type <TYPE>] [--internal] [OPTIONS]` | Open an issue. |
| [`issue edit`](issue.md#pyn-issue-edit) | `pyn issue edit [-t <TITLE>] [-b <BODY> \| -F <BODY_FILE>] [--type <TYPE>] [OPTIONS] <NUMBER>` | Change an issue's text, type, visibility, labels, assignees or milestone. |
| [`issue close`](issue.md#pyn-issue-close) | `pyn issue close [-r <REASON>] [-c <COMMENT>] <NUMBER>` | Close an issue. |
| [`issue reopen`](issue.md#pyn-issue-reopen) | `pyn issue reopen [-c <COMMENT>] <NUMBER>` | Reopen a closed issue. |
| [`issue comment`](issue.md#pyn-issue-comment) | `pyn issue comment [-b <BODY> \| -F <BODY_FILE>] [--internal] <NUMBER>` | Comment on an issue. |
| [`label`](label.md) | `pyn label <COMMAND>` | List and manage the labels of a repository's issues. |
| [`label list`](label.md#pyn-label-list) | `pyn label list` | List the repository's labels. |
| [`label create`](label.md#pyn-label-create) | `pyn label create [-c <LABEL_COLOR>] [-d <DESCRIPTION>] <NAME>` | Create a label. |
| [`label edit`](label.md#pyn-label-edit) | `pyn label edit [-n <NEW_NAME>] [-c <LABEL_COLOR>] [-d <DESCRIPTION>] <NAME>` | Rename a label, or change its color or description. |
| [`label delete`](label.md#pyn-label-delete) | `pyn label delete [--yes] <NAME>` | Delete a label and take it off every issue. |
| [`milestone`](milestone.md) | `pyn milestone <COMMAND>` | Group a repository's issues into milestones. |
| [`milestone list`](milestone.md#pyn-milestone-list) | `pyn milestone list [-s <STATE>]` | List milestones by due date, the undated last. |
| [`milestone view`](milestone.md#pyn-milestone-view) | `pyn milestone view <MILESTONE>` | Show a milestone: its state, due date, issue counts and description. |
| [`milestone create`](milestone.md#pyn-milestone-create) | `pyn milestone create [-d <DESCRIPTION>] [--due-on <DATE>] <TITLE>` | Create a milestone. |
| [`milestone edit`](milestone.md#pyn-milestone-edit) | `pyn milestone edit [-t <TITLE>] [-d <DESCRIPTION>] [--due-on <DATE> \| --remove-due-on] <MILESTONE>` | Change a milestone's title, description or due date. |
| [`milestone close`](milestone.md#pyn-milestone-close) | `pyn milestone close <MILESTONE>` | Close a milestone. |
| [`milestone reopen`](milestone.md#pyn-milestone-reopen) | `pyn milestone reopen <MILESTONE>` | Reopen a closed milestone. |
| [`milestone delete`](milestone.md#pyn-milestone-delete) | `pyn milestone delete [--yes] <MILESTONE>` | Delete a milestone; its issues stay, in no milestone. |
| [`tag`](tag.md) | `pyn tag [-a] [-m <MESSAGE>...] [-d] [-l] [-f] [-s] [-u <KEYID>] [--no-sign] [NAMES]...` | Create, list and delete tags; on a pyn server `pyn push` publishes them. |
| [`stash`](stash.md) | `pyn stash [-u] [-m <MESSAGE>] [-S] [-q] [-k \| --no-keep-index] [-p] [OPTIONS] [-- <PATHS>...] [COMMAND]` | Save uncommitted changes, list them and put them back. |
| [`stash push`](stash.md#pyn-stash-push) | `pyn stash push [-u] [-m <MESSAGE>] [-S] [-q] [-k \| --no-keep-index] [-p] [OPTIONS] [PATHS]...` | Save the local changes (the default). |
| [`stash list`](stash.md#pyn-stash-list) | `pyn stash list` | List the stashes, newest first. |
| [`stash pop`](stash.md#pyn-stash-pop) | `pyn stash pop [--index] [-q] [STASH]` | Apply a stash and drop it (the newest if none is named). |
| [`stash apply`](stash.md#pyn-stash-apply) | `pyn stash apply [--index] [-q] [STASH]` | Apply a stash and keep it. |
| [`stash drop`](stash.md#pyn-stash-drop) | `pyn stash drop [-q] [STASH]` | Remove a stash. |
| [`stash clear`](stash.md#pyn-stash-clear) | `pyn stash clear` | Remove every stash. |
| [`stash show`](stash.md#pyn-stash-show) | `pyn stash show [-u] [--only-untracked] [-U <N>] [--stat[=<WIDTHS>] \| --raw] [--shortstat] [OPTIONS] [STASH]...` | Show what a stash changed. |
| [`stash branch`](stash.md#pyn-stash-branch) | `pyn stash branch [NAME] [STASH]` | Create a branch at the commit a stash was made on, apply the stash there and drop it. |
| [`stash create`](stash.md#pyn-stash-create) | `pyn stash create [MESSAGE]...` | Make a stash commit without storing it or touching the work tree; prints its id. |
| [`stash store`](stash.md#pyn-stash-store) | `pyn stash store [-m <MESSAGE>] [-q] [COMMIT]...` | Put a commit made by `stash create` on the stash list. |
| [`worktree`](worktree.md) | `pyn worktree <COMMAND>` | Manage linked work trees of a repository (a git repository, or a pyn repository with the local store). |
| [`worktree add`](worktree.md#pyn-worktree-add) | `pyn worktree add [-f...] [-b <new-branch>] [-B <new-branch>] [-d] [OPTIONS] <PATH> [COMMIT_ISH]` | Create a work tree at &lt;path&gt; for a branch or commit. |
| [`worktree list`](worktree.md#pyn-worktree-list) | `pyn worktree list [--porcelain] [-z] [-v] [--expire <EXPIRE>]` | List the repository's work trees. |
| [`worktree lock`](worktree.md#pyn-worktree-lock) | `pyn worktree lock [--reason <REASON>] <WORKTREE>` | Lock a work tree so it is not pruned, moved or removed. |
| [`worktree unlock`](worktree.md#pyn-worktree-unlock) | `pyn worktree unlock <WORKTREE>` | Unlock a work tree. |
| [`worktree move`](worktree.md#pyn-worktree-move) | `pyn worktree move [-f...] <WORKTREE> <NEW_PATH>` | Move a work tree to a new location. |
| [`worktree prune`](worktree.md#pyn-worktree-prune) | `pyn worktree prune [-n] [-v] [--expire <EXPIRE>]` | Remove the administrative files of work trees whose folder is gone. |
| [`worktree remove`](worktree.md#pyn-worktree-remove) | `pyn worktree remove [-f...] <WORKTREE>` | Remove a work tree. |
| [`worktree repair`](worktree.md#pyn-worktree-repair) | `pyn worktree repair [PATHS]...` | Fix the links between the repository and its work trees after either was moved by hand. |
| [`submodule`](submodule.md) | `pyn submodule [--cached] [COMMAND]` | Initialize, update and inspect nested repositories recorded as gitlinks (a git repository only). |
| [`submodule add`](submodule.md#pyn-submodule-add) | `pyn submodule add [-b <BRANCH>] [-f] [--name <NAME>] [--depth <DEPTH>] <REPOSITORY> [PATH]` | Add a repository as a submodule at &lt;path&gt;. |
| [`submodule status`](submodule.md#pyn-submodule-status) | `pyn submodule status [--cached] [--recursive] [PATHS]...` | Show the state of each submodule. |
| [`submodule init`](submodule.md#pyn-submodule-init) | `pyn submodule init [PATHS]...` | Register submodules in the repository configuration. |
| [`submodule deinit`](submodule.md#pyn-submodule-deinit) | `pyn submodule deinit [-f] [--all] [PATHS]...` | Unregister submodules and empty their folders. |
| [`submodule update`](submodule.md#pyn-submodule-update) | `pyn submodule update [--init] [--remote] [--recursive] [--checkout \| --merge \| --rebase] [OPTIONS] [PATHS]...` | Check out the commits the superproject records. |
| [`submodule set-branch`](submodule.md#pyn-submodule-set-branch) | `pyn submodule set-branch [-b <BRANCH> \| -d] <PATH>` | Set or clear the branch `update --remote` follows. |
| [`submodule set-url`](submodule.md#pyn-submodule-set-url) | `pyn submodule set-url <PATH> <URL>` | Change the url of a submodule in `.gitmodules` and synchronize it. |
| [`submodule summary`](submodule.md#pyn-submodule-summary) | `pyn submodule summary [--cached \| --files] [-n <SUMMARY_LIMIT>] [REST]...` | Show the commits between the recorded and the current commit of each submodule. |
| [`submodule foreach`](submodule.md#pyn-submodule-foreach) | `pyn submodule foreach [--recursive] <COMMAND>...` | Run a command in each checked-out submodule. |
| [`submodule sync`](submodule.md#pyn-submodule-sync) | `pyn submodule sync [--recursive] [PATHS]...` | Copy the urls in `.gitmodules` to the configuration and the submodules' remotes. |
| [`submodule absorbgitdirs`](submodule.md#pyn-submodule-absorbgitdirs) | `pyn submodule absorbgitdirs [PATHS]...` | Move the git directories of submodules under the superproject's `.git/modules`. |
| [`clean`](clean.md) | `pyn clean [-n] [-f...] [-d] [-x] [-X] [-i] [-q] [-e <PATTERN>...] [PATHS]...` | Remove untracked files from the work tree (a git repository only). |
| [`grep`](grep.md) | `pyn grep [ARGS]...` | Search the work tree, the index (--cached) or revisions for a pattern, as `git grep` (a git repository only). |
| [`bisect`](bisect.md) | `pyn bisect [ARGS]...` | Find the commit that introduced a change by binary search, as `git bisect` (a git repository only). |
| [`blame`](blame.md) | `pyn blame [ARGS]...` | Show what commit last changed each line of a file, as `git blame`. |
| [`annotate`](annotate.md) | `pyn annotate [ARGS]...` | Like `blame`, in `git annotate`'s layout. |
| [`reflog`](reflog.md) | `pyn reflog [-n <MAX_COUNT>] [NAME] [COMMAND]` | Show, check and prune the reflog: where `HEAD` and each branch have been. |
| [`reflog show`](reflog.md#pyn-reflog-show) | `pyn reflog show [-n <MAX_COUNT>] [NAME]` | Show a ref's reflog, newest first (the default). |
| [`reflog list`](reflog.md#pyn-reflog-list) | `pyn reflog list` | List the refs that have a reflog. |
| [`reflog exists`](reflog.md#pyn-reflog-exists) | `pyn reflog exists <NAME>` | Exit with status 1 unless the full ref name has a reflog. |
| [`reflog expire`](reflog.md#pyn-reflog-expire) | `pyn reflog expire [--expire <EXPIRE>] [--expire-unreachable <EXPIRE_UNREACHABLE>] [--all] [OPTIONS] [REFS]...` | Remove old reflog lines. |
| [`reflog delete`](reflog.md#pyn-reflog-delete) | `pyn reflog delete [-n] [--verbose] [--rewrite] [--updateref] [SELECTORS]...` | Remove single reflog lines, named `<ref>@{<n>}`. |
| [`lfs`](lfs.md) | `pyn lfs <COMMAND>` | Track paths with Git LFS, and fetch, pull, push, list and prune its objects (a git repository only). |
| [`lfs track`](lfs.md#pyn-lfs-track) | `pyn lfs track [PATTERNS]...` | Send new paths through Git LFS by adding them to the root `.gitattributes`; without patterns, list the tracked ones. |
| [`lfs untrack`](lfs.md#pyn-lfs-untrack) | `pyn lfs untrack <PATTERNS>...` | Stop sending patterns through Git LFS by removing them from the root `.gitattributes`. |
| [`lfs ls-files`](lfs.md#pyn-lfs-ls-files) | `pyn lfs ls-files [-l] [-n]` | List the Git LFS pointers in the index; `*` marks an object in the local store and `-` one that is not. |
| [`lfs fetch`](lfs.md#pyn-lfs-fetch) | `pyn lfs fetch [REMOTE] [REVS]...` | Download the objects a revision (default `HEAD`) needs and the local store lacks. |
| [`lfs pull`](lfs.md#pyn-lfs-pull) | `pyn lfs pull [REMOTE]` | Fetch the objects `HEAD` needs, then replace the pointer files in the work tree with them. |
| [`lfs push`](lfs.md#pyn-lfs-push) | `pyn lfs push [REMOTE] [REVS]...` | Offer the objects of every commit reachable from the revisions (default `HEAD`) and upload those the server lacks. |
| [`lfs status`](lfs.md#pyn-lfs-status) | `pyn lfs status` | List the Git LFS paths staged for commit and those changed in the work tree but not staged. |
| [`lfs prune`](lfs.md#pyn-lfs-prune) | `pyn lfs prune [-n] [-v] [--days <DAYS>]` | Delete local objects that no recent or unpushed commit, `HEAD` or the index needs. |
| [`rebase`](rebase.md) | `pyn rebase [--continue \| --edit-todo \| --abort \| --skip \| --quit] [OPTIONS] [UPSTREAM] [BRANCH]` | Reapply the current branch's commits on top of another base. |
| [`migrate`](migrate.md) | `pyn migrate` | Convert a workspace made before local commits to one that keeps them (a pyn server only). |
| [`cherry-pick`](cherry-pick.md) | `pyn cherry-pick [--continue \| --abort \| --skip \| --quit] [-n] [-x] [-s] [-m <PARENT>] [OPTIONS] [COMMITS]...` | Apply the changes of existing commits as new commits on the current branch. |
| [`revert`](revert.md) | `pyn revert [--continue \| --abort \| --skip \| --quit] [-n] [-s] [-m <PARENT>] [--no-edit] [OPTIONS] [COMMITS]...` | Undo the changes of existing commits with new commits on the current branch. |
| [`reset`](reset.md) | `pyn reset [--soft \| --mixed \| --hard \| --keep \| --merge] [-q] [-p] [--yes] [OPTIONS] [REVS]... [-- <PATHS>...]` | Drop unpublished local commits, keeping their changes staged (--soft) or in the files (default), or discarding them (--hard, asks for confirmation). |
| [`remote`](remote.md) | `pyn remote [-v] [COMMAND]` | List and edit remotes; a pyn server has one, `origin`, set by `pyn config`. |
| [`remote add`](remote.md#pyn-remote-add) | `pyn remote add [-f] [--mirror[=<fetch\|push>]] [-t <branch>...] [-m <master>] [OPTIONS] <NAME> <URL>` | Define a remote with one URL and the default fetch refspec. |
| [`remote remove`](remote.md#pyn-remote-remove) | `pyn remote remove <NAME>` | Delete a remote, its remote-tracking branches and the tracking set up for it. |
| [`remote rename`](remote.md#pyn-remote-rename) | `pyn remote rename <OLD> <NEW>` | Rename a remote, its remote-tracking branches and its tracking configuration. |
| [`remote set-url`](remote.md#pyn-remote-set-url) | `pyn remote set-url [--push] [--add] [--delete] <NAME> <URL> [OLD]` | Change, add or delete a remote's URLs. |
| [`remote get-url`](remote.md#pyn-remote-get-url) | `pyn remote get-url [--push] [--all] <NAME>` | Print a remote's URL. |
| [`remote show`](remote.md#pyn-remote-show) | `pyn remote show [-n] [NAMES]...` | Describe a remote: its HEAD, its branches against the local refs, and the pull and push setup. |
| [`remote update`](remote.md#pyn-remote-update) | `pyn remote update [-p] [--no-prune] [NAMES]...` | Fetch the named remotes and groups, or the default set. |
| [`remote prune`](remote.md#pyn-remote-prune) | `pyn remote prune [-n] <NAMES>...` | Delete the remote-tracking refs whose branch the remote no longer has. |
| [`remote set-head`](remote.md#pyn-remote-set-head) | `pyn remote set-head [-a] [-d] <NAME> [BRANCH]` | Set, find or delete `refs/remotes/<name>/HEAD`. |
| [`remote set-branches`](remote.md#pyn-remote-set-branches) | `pyn remote set-branches [--add] <NAME> <BRANCHES>...` | Replace (or with --add, extend) the branches a remote fetches. |
| [`fetch`](fetch.md) | `pyn fetch [--all] [--multiple] [-a] [-p] [--no-prune] [-P] [OPTIONS] [REPOSITORY] [REFSPECS]...` | Download objects and refs from a git remote, or the server's new commits into the local store. |
| [`pull`](pull.md) | `pyn pull [-v...] [-q...] [--progress] [--no-progress] [--dry-run] [-a] [OPTIONS] [REPOSITORY] [REFSPECS]...` | Fetch, then merge the result into the current branch. |
| [`push`](push.md) | `pyn push [-f] [--force-with-lease[=<REF[:EXPECT]>]...] [OPTIONS] [REPOSITORY] [REFSPECS]...` | Upload commits and refs to a git remote, or publish local commits to the pyn server. |
| [`ls-remote`](ls-remote.md) | `pyn ls-remote [--heads] [-t] [--refs] [--symref] [--exit-code] [REPOSITORY] [PATTERNS]...` | List the references in a remote git repository (ssh, smart HTTP or a local path; works anywhere). |
| [`bundle`](bundle.md) | `pyn bundle <COMMAND>` | Create, verify and unpack git bundle files (`list-heads` works anywhere; the rest need a git repository). |
| [`bundle create`](bundle.md#pyn-bundle-create) | `pyn bundle create [--version <VERSION>] [-q] <FILE> [REVISIONS]...` | Write a bundle of the commits and refs the revision arguments select. |
| [`bundle verify`](bundle.md#pyn-bundle-verify) | `pyn bundle verify [-q] <FILE>` | Check that a bundle is valid and that this repository has what it requires. |
| [`bundle list-heads`](bundle.md#pyn-bundle-list-heads) | `pyn bundle list-heads <FILE> [REFNAMES]...` | List the refs a bundle holds. |
| [`bundle unbundle`](bundle.md#pyn-bundle-unbundle) | `pyn bundle unbundle <FILE> [REFNAMES]...` | Store a bundle's objects in this repository and list its refs. |
| [`status`](status.md) | `pyn status [--revision <REVISION>] [-s] [--porcelain[=<PORCELAIN>]] [-b] [OPTIONS] [PATHS]...` | Show what changed in this workspace, and what differs from the server when there is one. |
| [`init`](init.md) | `pyn init [-b <NAME>] [-q] [--create-on-server] [--no-create-on-server] [DIRECTORY]` | Start a pyn repository in a folder that is not tracked yet (`pyn convert` adopts a git repository). |
| [`init-git`](init-git.md) | `pyn init-git [-b <NAME>] [--object-format <FORMAT>] [-q] [--bare] [--separate-git-dir <DIR>] [DIRECTORY]` | Start a new repository used like git: a real `.git` written by pyn, plus pyn's own folder. |
| [`convert`](convert.md) | `pyn convert [--home <HOME>] [-y] [--exclusive <GLOB>...] [--default-branch <BRANCH>] [--default-from <BRANCH>]` | Adopt an existing git repository (hide `.pyn/` from git), or move it between homes keeping its history: `--home git` from a pyn server workspace, `--home pyn` from a git repository. |
| [`update`](update.md) | `pyn update [--revision <REVISION>] [PATHS]...` | Fetch new and newer files; files with local changes are left alone. |
| [`diff`](diff.md) | `pyn diff [-U <N>] [--stat[=<WIDTHS>] \| --raw] [--shortstat] [--numstat] [OPTIONS] [ARGS]... [-- <PATHS>...]` | Show changes between the workspace and a commit, between two commits, or since the last update. |
| [`rev-parse`](rev-parse.md) | `pyn rev-parse [ARG]...` | Print the object ids revisions name, and facts about the repository (a git repository only). |
| [`check-attr`](check-attr.md) | `pyn check-attr [-a] [--cached] [--stdin] [-z] [--source <TREE-ISH>] [ATTR]... [-- <PATH>...]` | Show the attributes that apply to paths (a git repository only). |
| [`ls-files`](ls-files.md) | `pyn ls-files [-c] [-d] [-m] [-o] [-s] [-u] [-i] [--exclude-standard] [-t] [-v] [--sparse] [OPTIONS] [PATHS]...` | Show the files in the index and the work tree (a git repository only). |
| [`ls-tree`](ls-tree.md) | `pyn ls-tree [-d] [-r] [-t] [-l] [-z] [--name-only] [--object-only] [OPTIONS] <TREE_ISH> [PATHS]...` | List the contents of a tree object (a git repository only). |
| [`cat-file`](cat-file.md) | `pyn cat-file [-t] [-s] [-p] [-e] [--batch] [--batch-check] [ARG]...` | Show an object's type, size or content (a git repository only). |
| [`verify-commit`](verify-commit.md) | `pyn verify-commit [-v] [--raw] <COMMIT>...` | Check the signature of commits (a git repository only). |
| [`verify-tag`](verify-tag.md) | `pyn verify-tag [-v] [--raw] <TAG>...` | Check the signature of tags (a git repository only). |
| [`show-ref`](show-ref.md) | `pyn show-ref [--head] [--tags] [--heads] [-d] [-s[=<HASH>]] [--abbrev[=<ABBREV>]] [OPTIONS] [PATTERNS]...` | List the refs and the ids they point at (a git repository only). |
| [`sparse-checkout`](sparse-checkout.md) | `pyn sparse-checkout <COMMAND>` | Choose which tracked files the work tree holds (a git repository only). |
| [`sparse-checkout init`](sparse-checkout.md#pyn-sparse-checkout-init) | `pyn sparse-checkout init [--cone] [--no-cone] [--sparse-index] [--no-sparse-index]` | Turn sparse checkout on, keeping the patterns if there are any (the root files only otherwise). |
| [`sparse-checkout set`](sparse-checkout.md#pyn-sparse-checkout-set) | `pyn sparse-checkout set [--cone] [--no-cone] [--sparse-index] [--no-sparse-index] [OPTIONS] [PATHS]...` | Replace the patterns. |
| [`sparse-checkout add`](sparse-checkout.md#pyn-sparse-checkout-add) | `pyn sparse-checkout add [--cone] [--no-cone] [--sparse-index] [--no-sparse-index] [OPTIONS] [PATHS]...` | Add to the patterns. |
| [`sparse-checkout list`](sparse-checkout.md#pyn-sparse-checkout-list) | `pyn sparse-checkout list` | Show the directories (cone mode) or patterns. |
| [`sparse-checkout reapply`](sparse-checkout.md#pyn-sparse-checkout-reapply) | `pyn sparse-checkout reapply [--cone] [--no-cone] [--sparse-index] [--no-sparse-index]` | Apply the patterns again to the index and work tree. |
| [`sparse-checkout disable`](sparse-checkout.md#pyn-sparse-checkout-disable) | `pyn sparse-checkout disable` | Turn sparse checkout off and restore every file. |
| [`sparse-checkout check-rules`](sparse-checkout.md#pyn-sparse-checkout-check-rules) | `pyn sparse-checkout check-rules [--cone] [--no-cone] [--sparse-index] [--no-sparse-index] [-z] [OPTIONS]` | Print the paths read from standard input that the patterns include. |
| [`count-objects`](count-objects.md) | `pyn count-objects [-v] [-H]` | Count loose objects and packs and the space they take (a git repository only). |
| [`fsck`](fsck.md) | `pyn fsck [--unreachable] [--dangling] [--no-dangling] [--root] [--tags] [--no-reflogs] [OPTIONS] [OBJECTS]...` | Check the connectivity and validity of the objects (a git repository only). |
| [`prune`](prune.md) | `pyn prune [-n] [-v] [--expire <EXPIRE>] [--progress] [HEADS]...` | Remove unreachable loose objects (a git repository only). |
| [`gc`](gc.md) | `pyn gc [--aggressive] [--auto] [-q] [--prune[=<PRUNE>]] [--no-prune] [--force] [--keep-largest-pack] [OPTIONS]` | Clean up and optimize the repository's storage (a git repository only). |
| [`pack-refs`](pack-refs.md) | `pyn pack-refs [--all] [--no-prune] [--prune] [--include <INCLUDE>...] [--exclude <EXCLUDE>...]` | Pack loose refs into one file (a git repository only). |
| [`prune-packed`](prune-packed.md) | `pyn prune-packed [-n] [--no-dry-run] [-q]` | Remove loose objects that a pack also holds (a git repository only). |
| [`pack-objects`](pack-objects.md) | `pyn pack-objects [--stdout] [--revs] [--all] [--incremental] [--local] [-q] [--thin] [OPTIONS] [BASE_NAME]` | Write a pack of the listed objects (a git repository only). |
| [`unpack-objects`](unpack-objects.md) | `pyn unpack-objects [-n] [-q] [--strict] [-r]` | Unpack a pack read from standard input into loose objects (a git repository only). |
| [`maintenance`](maintenance.md) | `pyn maintenance <COMMAND>` | Run housekeeping tasks and register the repository for them (a git repository only). |
| [`maintenance run`](maintenance.md#pyn-maintenance-run) | `pyn maintenance run [--auto] [--quiet] [--no-quiet] [--task <TASKS>...]` | Run the tasks. |
| [`maintenance register`](maintenance.md#pyn-maintenance-register) | `pyn maintenance register` | Add this repository to the list `maintenance.repo` keeps in the user's config. |
| [`maintenance unregister`](maintenance.md#pyn-maintenance-unregister) | `pyn maintenance unregister [--force]` | Remove this repository from that list. |
| [`repack`](repack.md) | `pyn repack [-a] [-A] [-d] [-l] [-f] [-F] [--cruft] [--no-cruft] [OPTIONS]` | Pack objects into packs and drop what they replace (a git repository only). |
| [`shortlog`](shortlog.md) | `pyn shortlog [-n] [-s] [-e] [-c] [REVS]... [-- <PATHS>...]` | Summarize the history by author (a git repository only). |
| [`check-mailmap`](check-mailmap.md) | `pyn check-mailmap [--stdin] [CONTACTS]...` | Show the canonical name and email of contacts (a git repository only). |
| [`describe`](describe.md) | `pyn describe [--tags] [--all] [--always] [--long] [--abbrev[=<ABBREV>]] [OPTIONS] [COMMIT_ISH]...` | Name a commit after the nearest tag it descends from (a git repository only). |
| [`name-rev`](name-rev.md) | `pyn name-rev [--tags] [--name-only] [--no-undefined] [--always] [COMMITS]...` | Name a commit relative to the refs that reach it (a git repository only). |
| [`format-patch`](format-patch.md) | `pyn format-patch [--stdout] [-o <DIR>] [-n] [-N] [--subject-prefix <PREFIX>] [OPTIONS] [REVS]...` | Write commits as patch emails (a git repository only). |
| [`apply`](apply.md) | `pyn apply [--stat] [--numstat] [--summary] [--check] [--apply] [--index] [--cached] [OPTIONS] [PATCHES]...` | Apply a patch to the files and optionally the index (a git repository only). |
| [`am`](am.md) | `pyn am [-r] [--skip] [--abort] [--quit] [--show-current-patch[=<FORMAT>]] [-s] [-3] [OPTIONS] [MBOX]...` | Apply patch emails from a mailbox and commit them (a git repository only). |
| [`show`](show.md) | `pyn show [-s] [--first-parent] [-m] [-c] [--cc] [--dd] [--no-diff-merges] [OPTIONS] [ARGS]... [-- <PATHS>...]` | Show a commit: its message and what it changed (the newest commit if none is named). |
| [`config`](config.md) | `pyn config [-l] [--get] [--get-all] [--add] [--unset] [--unset-all] [OPTIONS] [KEY_VALUE]... [COMMAND]` | Read and write settings, per workspace or for your user; on a git repository also git's `config` flag forms. |
| [`config init`](config.md#pyn-config-init) | `pyn config init` | Ask for the user settings and write them to the user configuration file. |
| [`config list`](config.md#pyn-config-list) | `pyn config list [--global \| --local]` | Show the settings that are set (the effective values unless --global or --local is given). |
| [`config get`](config.md#pyn-config-get) | `pyn config get [--global \| --local] <KEY>` | Show one setting. |
| [`config set`](config.md#pyn-config-set) | `pyn config set [--global \| --local] <KEY> <VALUE>` | Set one setting for this workspace or git repository (--local, the default), or for your user with --global. |
| [`config unset`](config.md#pyn-config-unset) | `pyn config unset [--global \| --local] <KEY>` | Remove one setting of this workspace or git repository (--local, the default), or of your user with --global. |
| [`config trust`](config.md#pyn-config-trust) | `pyn config trust` | Approve the server, editor and store settings this folder asks for, after showing each one and where it is from. |
| [`whoami`](whoami.md) | `pyn whoami` | Show who you are signed in as and, in a repository, what you may do there. |
| [`doctor`](doctor.md) | `pyn doctor` | Check the setup and say what to fix; changes nothing and prints no token. |
| [`version`](version.md) | `pyn version [--check]` | Show the pyn version; with --check, ask the server you are signed in to whether a newer release exists. |
| [`profile`](profile.md) | `pyn profile <COMMAND>` | Show profiles, and edit your own display name, bio, links and avatar. |
| [`profile show`](profile.md#pyn-profile-show) | `pyn profile show [USER]` | Show a user's profile and the repositories and organizations you may see; yours when no user is named. |
| [`profile set`](profile.md#pyn-profile-set) | `pyn profile set [--name <NAME>] [--bio <BIO>] [--location <LOCATION>] [--company <COMPANY>] [OPTIONS]` | Change your profile; fields you leave out stay as they are, and an empty value clears one. |
| [`profile avatar`](profile.md#pyn-profile-avatar) | `pyn profile avatar <COMMAND>` | Set or remove your avatar. |
| [`profile avatar set`](profile.md#pyn-profile-avatar-set) | `pyn profile avatar set <FILE>` | Upload a png, jpeg or webp image of at most 1 MiB. |
| [`profile avatar remove`](profile.md#pyn-profile-avatar-remove) | `pyn profile avatar remove` | Remove your avatar. |
| [`key`](key.md) | `pyn key <COMMAND>` | Link SSH public keys to your account. |
| [`key add`](key.md#pyn-key-add) | `pyn key add [--title <TITLE>] [FILE]` | Add a public key. Without a file, uses ~/.ssh/id_ed25519.pub, id_ecdsa.pub or id_rsa.pub, whichever exists first. |
| [`key list`](key.md#pyn-key-list) | `pyn key list [--for <FOR_USER>]` | List your keys, or another user's with --for (server administrators only). |
| [`key remove`](key.md#pyn-key-remove) | `pyn key remove [--for <FOR_USER>] <ID>` | Remove a key by id. |
| [`invite`](invite.md) | `pyn invite <COMMAND>` | Create, list and revoke invitation codes for a personal repository (needs manage_users). |
| [`invite create`](invite.md#pyn-invite-create) | `pyn invite create [--role <ROLE>] [--hours <HOURS>]` | Create a one-time invitation code. It is shown once. |
| [`invite list`](invite.md#pyn-invite-list) | `pyn invite list` |  |
| [`invite revoke`](invite.md#pyn-invite-revoke) | `pyn invite revoke <ID>` |  |
| [`user`](user.md) | `pyn user <COMMAND>` | Add accounts to the current repository (needs manage_users). |
| [`user add`](user.md#pyn-user-add) | `pyn user add [--role <ROLE>] [--password-stdin] <USERNAME>` | Add an account with an initial password and a role. |
| [`locks`](locks.md) | `pyn locks [--mine \| --all \| --watch] [--owner <OWNER>] [--holder <HOLDER>] [--expiring[ <WITHIN>]] [OPTIONS]` | List live locks in the repository, with --mine yours in every repository, or with --all those across an owner's repositories (--repo then takes a repository name to narrow to). |
| [`files`](files.md) | `pyn files` | List files with their mode, head revision and lock. |
| [`ls`](ls.md) | `pyn ls [--ref <REF>] [PATH]` | List a folder of the repository (the root by default) with each entry's mode, last change and lock. |
| [`summary`](summary.md) | `pyn summary` | Show the repository summary: counts, locks and recent activity. |
| [`lock`](lock.md) | `pyn lock [--base <BASE> \| --keep-mine \| --take-theirs \| --renew] [--take-over] [PATH]...` | Take the lock on exclusive files (not folders), each on its own; with --renew, extend the leases of locks you already hold. |
| [`unlock`](unlock.md) | `pyn unlock [--force] [--reason <REASON>] [--all] [--owner <OWNER>] [--holder <HOLDER>] [OPTIONS] [PATHS]...` | Give up your locks without committing; with --force, remove someone else's (needs force_unlock, and on a pyn server a reason). With --force --all, remove the locks the filters select across an owner's repositories, after confirming. |
| [`edit`](edit.md) | `pyn edit [--yes] <PATHS>...` | Make a read-only exclusive file writable without taking its lock. |
| [`add`](add.md) | `pyn add [--pathspec-from-file <FILE>] [--pathspec-file-nul] [-u \| -A] [-n] [-v] [-f] [-p] [OPTIONS] [PATHS]...` | Stage changes for the next commit: paths, folders or `.`. An exclusive path needs your lock only to publish. |
| [`rm`](rm.md) | `pyn rm [-n] [-q] [--cached] [-f] [-r] [--ignore-unmatch] [--pathspec-from-file <FILE>] [OPTIONS] [PATHS]...` | Remove files from the work tree and stage the removal (`--cached` keeps the files). Exclusive paths need your lock. |
| [`mv`](mv.md) | `pyn mv [-f] [-n] [-k] [-v] <PATHS>...` | Rename or move files and folders; on a pyn server the move is staged as a deletion and an addition. |
| [`commit`](commit.md) | `pyn commit [--file <FILE>] [--base <BASE>] [-m <MESSAGE>...] [-a] [-u] [-F <FILE>] [OPTIONS] [PATHS]...` | Commit the staged changes as one unit of work (or the named paths as they are). On a pyn server the commit is local until `pyn push`, which releases their locks. Only a workspace that opted out (`--no-local-store`) publishes at once. |
| [`get`](get.md) | `pyn get [--rev <REV> \| --commit <COMMIT>] [-o <OUTPUT>] <PATH>` | Fetch a file's content at a revision (the head if omitted). |
| [`policy`](policy.md) | `pyn policy <COMMAND>` | Inspect policy changes before committing them. |
| [`policy preview`](policy.md#pyn-policy-preview) | `pyn policy preview <FILE>` | Show which paths would change mode, and which locks would be released, if this policy file were committed. |
| [`policy lint`](policy.md#pyn-policy-lint) | `pyn policy lint [--policy <POLICY>]` | List tracked paths where `lockable` in `.gitattributes` and `exclusive` in `.pyn/pyn.toml` disagree (git repositories). |
| [`restore`](restore.md) | `pyn restore [--pathspec-from-file <FILE>] [--pathspec-file-nul] [-s <SOURCE>] [-S] [-W] [OPTIONS] [ARGS]...` | Put files back to the last commit or to an older revision, or with --staged take paths out of the staged changes. |
| [`activity`](activity.md) | `pyn activity [--owner <OWNER> \| --repo <REPO>] [--kind <KIND>] [--before <BEFORE>] [--limit <LIMIT>]` | Show recent activity across the repositories you take part in or watch, newest first. |
| [`audit`](audit.md) | `pyn audit [--path <PATH> \| --collisions] [--actor <ACTOR>] [--action <ACTION>] [OPTIONS]` | Show the audit log, newest first (needs the view_audit permission). |
| [`log`](log.md) | `pyn log [--filter <FILTER> \| --commits] [-n <LIMIT>] [OPTIONS] [PATH] [REV_OR_PATH]... [-- <PATH>...]` | Show a path's revisions, or without a path the repository's, newest first: each row's commit, and `rN` for an exclusive path. |
| [`verify`](verify.md) | `pyn verify [-v] [PATH]` | Check that history is intact: every revision's hash and its link to the one before, and the audit log's chain. |
| [`token`](token.md) | `pyn token <COMMAND>` | Manage your API tokens. |
| [`token create`](token.md#pyn-token-create) | `pyn token create [--permissions <PERMISSIONS>... \| --read-write \| --full-access] [OPTIONS] <NAME>` | Create a token. It is shown once, and cannot be changed afterwards. |
| [`token list`](token.md#pyn-token-list) | `pyn token list [--for <FOR_USER>]` | List your tokens, or another user's with --for (needs manage_users in a repository they belong to). |
| [`token revoke`](token.md#pyn-token-revoke) | `pyn token revoke <ID>` | Revoke a token by id. |
| [`setup`](setup.md) | `pyn setup [--setup-token <SETUP_TOKEN>] [--email <EMAIL>] [--server-name <SERVER_NAME>] [OPTIONS] <USERNAME>` | Run first-run setup on a new server: creates the first administrator and records the essentials. |
| [`admin`](admin.md) | `pyn admin <COMMAND>` | Server administration (server administrators and service credentials only). |
| [`admin user`](admin.md#pyn-admin-user) | `pyn admin user <COMMAND>` | List and review accounts. |
| [`admin user list`](admin.md#pyn-admin-user-list) | `pyn admin user list [--status <STATUS>] [--limit <LIMIT>]` | List accounts, oldest first. |
| [`admin user add`](admin.md#pyn-admin-user-add) | `pyn admin user add [--password-stdin] <NAME>` | Add an account with a one-time password the person must change at first sign-in. |
| [`admin user resend-confirmation`](admin.md#pyn-admin-user-resend-confirmation) | `pyn admin user resend-confirmation <USER>` | Send a fresh confirmation link to an account still waiting on its email address. |
| [`admin user approve`](admin.md#pyn-admin-user-approve) | `pyn admin user approve <USER>` | Approve an account that waits for approval. |
| [`admin user disable`](admin.md#pyn-admin-user-disable) | `pyn admin user disable [--reason <REASON>] <USER>` | Disable an account: it cannot sign in and its tokens and keys stop working. |
| [`admin user enable`](admin.md#pyn-admin-user-enable) | `pyn admin user enable <USER>` | Enable a disabled account. |
| [`admin user delete`](admin.md#pyn-admin-user-delete) | `pyn admin user delete [--now] --reason <REASON> <USER>` | Delete a disabled account after the recovery window, or with --now at once. The reason goes in the audit log. |
| [`admin access-session`](admin.md#pyn-admin-access-session) | `pyn admin access-session <COMMAND>` | List and end administrator access sessions; they start in the web app only. |
| [`admin access-session end`](admin.md#pyn-admin-access-session-end) | `pyn admin access-session end <ID>` | End a session now. |
| [`admin access-session list`](admin.md#pyn-admin-access-session-list) | `pyn admin access-session list [--user <USER>] [--limit <LIMIT>]` | List sessions, newest first, with the routes each called. |
| [`admin registration`](admin.md#pyn-admin-registration) | `pyn admin registration [MODE]` | Show who can create an account, or change it. |
| [`admin grant`](admin.md#pyn-admin-grant) | `pyn admin grant <USER>` | Make an active account a server administrator. |
| [`admin revoke`](admin.md#pyn-admin-revoke) | `pyn admin revoke <USER>` | Take the administrator flag away; the last active administrator cannot be revoked. |
| [`admin service-credential`](admin.md#pyn-admin-service-credential) | `pyn admin service-credential <COMMAND>` | Create, list and revoke service credentials for automation. |
| [`admin service-credential create`](admin.md#pyn-admin-service-credential-create) | `pyn admin service-credential create --scopes <SCOPES>... [--expires-at <EXPIRES_AT>] [OPTIONS] <NAME>` | Create a credential. Its secret is shown once. |
| [`admin service-credential list`](admin.md#pyn-admin-service-credential-list) | `pyn admin service-credential list` | List credentials, revoked ones included. |
| [`admin service-credential revoke`](admin.md#pyn-admin-service-credential-revoke) | `pyn admin service-credential revoke <NAME>` | Revoke a credential by name; its name is never reused. |
| [`admin org`](admin.md#pyn-admin-org) | `pyn admin org <COMMAND>` | Create and delete organizations on behalf of an owner. |
| [`admin org create`](admin.md#pyn-admin-org-create) | `pyn admin org create --owner <OWNER> <NAME>` | Create an organization whose first owner is an existing active user. |
| [`admin org delete`](admin.md#pyn-admin-org-delete) | `pyn admin org delete [--yes] <NAME>` | Delete an organization that owns no repositories. Its audit log is kept. |
| [`admin freeze`](admin.md#pyn-admin-freeze) | `pyn admin freeze --reason <REASON> <OWNER>` | Freeze a user or organization: it keeps every byte and stays readable, but every write under it is refused. |
| [`admin unfreeze`](admin.md#pyn-admin-unfreeze) | `pyn admin unfreeze <OWNER>` | Lift a freeze. |
| [`admin frozen`](admin.md#pyn-admin-frozen) | `pyn admin frozen <OWNER>` | Show whether a user or organization is frozen. |
| [`admin repo`](admin.md#pyn-admin-repo) | `pyn admin repo <COMMAND>` | Disable one repository or make it read-only, with a reason its readers see; undo it the same way. |
| [`admin repo disable`](admin.md#pyn-admin-repo-disable) | `pyn admin repo disable --reason <REASON> <REPO>` | Refuse every read and write of the repository; it keeps every byte. |
| [`admin repo read-only`](admin.md#pyn-admin-repo-read-only) | `pyn admin repo read-only --reason <REASON> <REPO>` | Refuse every write of the repository; reads and releasing locks continue. |
| [`admin repo enable`](admin.md#pyn-admin-repo-enable) | `pyn admin repo enable <REPO>` | Lift a restriction. |
| [`admin repo restriction`](admin.md#pyn-admin-repo-restriction) | `pyn admin repo restriction <REPO>` | Show whether the repository is restricted. |
| [`admin limits`](admin.md#pyn-admin-limits) | `pyn admin limits <COMMAND>` | Optional per-owner limits on repositories, members and stored content. |
| [`admin limits list`](admin.md#pyn-admin-limits-list) | `pyn admin limits list` | List the owners that have limits of their own, and the server default when one is set. |
| [`admin limits show`](admin.md#pyn-admin-limits-show) | `pyn admin limits show <OWNER>` | Show one owner's limits and where each comes from. |
| [`admin limits set`](admin.md#pyn-admin-limits-set) | `pyn admin limits set [--repos <REPOS>] [--members <MEMBERS>] [--owned-orgs <OWNED_ORGS>] [OPTIONS] <OWNER>` | Change an owner's own limits; fields you leave out stay as they are. |
| [`admin webhook`](admin.md#pyn-admin-webhook) | `pyn admin webhook <COMMAND>` | Server webhook subscriptions for account, organization and repository lifecycle events, and their signing secrets. |
| [`admin webhook create`](admin.md#pyn-admin-webhook-create) | `pyn admin webhook create --url <URL> [--event <EVENTS>...] [--disabled] <NAME>` | Create a subscription. Its signing secret is printed once on stdout. |
| [`admin webhook list`](admin.md#pyn-admin-webhook-list) | `pyn admin webhook list` | List subscriptions. |
| [`admin webhook show`](admin.md#pyn-admin-webhook-show) | `pyn admin webhook show <ID>` | Show one subscription and its active secrets (never their values). |
| [`admin webhook update`](admin.md#pyn-admin-webhook-update) | `pyn admin webhook update [--name <NAME>] [--url <URL>] [--event <EVENTS>... \| --all-events] [OPTIONS] <ID>` | Change a subscription; fields you leave out stay as they are. |
| [`admin webhook delete`](admin.md#pyn-admin-webhook-delete) | `pyn admin webhook delete <ID>` | Delete a subscription with its secrets and deliveries. |
| [`admin webhook rotate`](admin.md#pyn-admin-webhook-rotate) | `pyn admin webhook rotate <ID>` | Add a second active secret, printed once on stdout. The old one keeps signing until you retire it. |
| [`admin webhook retire`](admin.md#pyn-admin-webhook-retire) | `pyn admin webhook retire <ID> <SECRET_ID>` | Stop signing with one active secret, once receivers use the new one. |
| [`admin webhook deliveries`](admin.md#pyn-admin-webhook-deliveries) | `pyn admin webhook deliveries [--status <STATUS>] [--limit <LIMIT>] [--before <BEFORE>] <ID>` | List a subscription's deliveries, newest event first. |
| [`admin webhook redeliver`](admin.md#pyn-admin-webhook-redeliver) | `pyn admin webhook redeliver <ID> <DELIVERY_ID>` | Queue a delivery again now. It keeps its delivery id, so receivers can dedupe. |
| [`admin invite`](admin.md#pyn-admin-invite) | `pyn admin invite <COMMAND>` | Invitations to the server itself: a one-time code, optionally emailed, with an optional role. |
| [`admin invite create`](admin.md#pyn-admin-invite-create) | `pyn admin invite create [--email <EMAIL>] [--days <DAYS>] [--repo <REPO> \| --org <ORG>] [--role <ROLE>]` | Create an invitation; its code is shown once. |
| [`admin invite list`](admin.md#pyn-admin-invite-list) | `pyn admin invite list` | List invitations, newest first; never their codes. |
| [`admin invite revoke`](admin.md#pyn-admin-invite-revoke) | `pyn admin invite revoke <ID>` | Revoke an unused invitation by its id. |
| [`admin announcement`](admin.md#pyn-admin-announcement) | `pyn admin announcement <COMMAND>` | Short announcements every signed-in user sees, newest first. |
| [`admin announcement add`](admin.md#pyn-admin-announcement-add) | `pyn admin announcement add [--link <LINK>] [-b <BODY> \| -F <BODY_FILE>] [OPTIONS] <TITLE>` | Publish an announcement; it expires in 7 days unless told otherwise. |
| [`admin announcement update`](admin.md#pyn-admin-announcement-update) | `pyn admin announcement update [--title <TITLE>] [--link <LINK>] [-b <BODY> \| -F <BODY_FILE>] [OPTIONS] <ID>` | Edit an announcement; options left out stay as they are. |
| [`admin announcement show`](admin.md#pyn-admin-announcement-show) | `pyn admin announcement show <ID>` | Show one announcement with its whole body. |
| [`admin announcement list`](admin.md#pyn-admin-announcement-list) | `pyn admin announcement list [--limit <LIMIT>] [--all]` | List announcements that have not expired, newest first. |
| [`admin announcement remove`](admin.md#pyn-admin-announcement-remove) | `pyn admin announcement remove <ID>` | Remove an announcement by its id. |
| [`watch`](watch.md) | `pyn watch [--level <LEVEL>] <NAME>` | Watch a repository you can read: hear about all its activity (the default), only its locks, or nothing. |
| [`unwatch`](unwatch.md) | `pyn unwatch <NAME>` | Stop watching a repository. |
| [`watching`](watching.md) | `pyn watching` | List the repositories you watch, with your level in each. |
| [`usage`](usage.md) | `pyn usage [OWNER]` | Show what you or an organization you own use on the server, and any limits that apply. |
| [`webhook`](webhook.md) | `pyn webhook <COMMAND>` | Manage the repository's webhooks: where its events are sent, with signing secrets and a delivery log. |
| [`webhook create`](webhook.md#pyn-webhook-create) | `pyn webhook create --url <URL> [--event <EVENTS>...] [--disabled] <NAME>` | Create a subscription. Its signing secret is printed once on stdout. |
| [`webhook list`](webhook.md#pyn-webhook-list) | `pyn webhook list` | List subscriptions. |
| [`webhook show`](webhook.md#pyn-webhook-show) | `pyn webhook show <ID>` | Show one subscription and its active secrets (never their values). |
| [`webhook update`](webhook.md#pyn-webhook-update) | `pyn webhook update [--name <NAME>] [--url <URL>] [--event <EVENTS>... \| --all-events] [OPTIONS] <ID>` | Change a subscription; fields you leave out stay as they are. |
| [`webhook delete`](webhook.md#pyn-webhook-delete) | `pyn webhook delete <ID>` | Delete a subscription with its secrets and deliveries. |
| [`webhook rotate`](webhook.md#pyn-webhook-rotate) | `pyn webhook rotate <ID>` | Add a second active secret, printed once on stdout. The old one keeps signing until you retire it. |
| [`webhook retire`](webhook.md#pyn-webhook-retire) | `pyn webhook retire <ID> <SECRET_ID>` | Stop signing with one active secret, once receivers use the new one. |
| [`webhook deliveries`](webhook.md#pyn-webhook-deliveries) | `pyn webhook deliveries [--status <STATUS>] [--limit <LIMIT>] [--before <BEFORE>] <ID>` | List a subscription's deliveries, newest event first. |
| [`webhook redeliver`](webhook.md#pyn-webhook-redeliver) | `pyn webhook redeliver <ID> <DELIVERY_ID>` | Queue a delivery again now. It keeps its delivery id, so receivers can dedupe. |
| [`webhook ping`](webhook.md#pyn-webhook-ping) | `pyn webhook ping <ID>` | Send a test `ping` to a webhook, whatever event types it lists. |
| [`member`](member.md) | `pyn member <COMMAND>` | List or change who has which role. |
| [`member list`](member.md#pyn-member-list) | `pyn member list` |  |
| [`member set`](member.md#pyn-member-set) | `pyn member set <USER> <ROLE>` | Give an existing account a role; register new people with `pyn user add` or an invitation. |
| [`member remove`](member.md#pyn-member-remove) | `pyn member remove <USER>` | Take an account's direct role away; access through a team or the organization stays. |
| [`role`](role.md) | `pyn role <COMMAND>` | List or change what each role grants. |
| [`role list`](role.md#pyn-role-list) | `pyn role list` |  |
| [`role set`](role.md#pyn-role-set) | `pyn role set --permissions <PERMISSIONS>... <ROLE>` | Replace what a role grants. |
