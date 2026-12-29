---
title: "pyn token"
description: "Manage your API tokens."
audience: user
---

# pyn token

Manage your API tokens.

See also: [Tokens](../concepts/access/tokens.md#tokens).

## Usage

```text
pyn token [OPTIONS] <COMMAND>
```

## Subcommands

- [`pyn token create`](#pyn-token-create)
- [`pyn token list`](#pyn-token-list)
- [`pyn token revoke`](#pyn-token-revoke)

## pyn token create

Create a token. It is shown once, and cannot be changed afterwards.

### Usage

```text
pyn token create [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

### Options

- `--permissions <PERMISSIONS>`: Comma-separated resource:level grants, for example contents:write,locks:admin, org_members:read or account_ssh_keys:write. Repository resources: metadata, contents, locks, policy, members, administration, audit, issues. Organization: org_members, org_teams, org_administration, org_audit. Account: account_profile, account_ssh_keys, account_locks. Levels: read and write, and admin for locks; metadata, audit, org_audit and account_locks take read only, policy and account_profile write only.
- `--owner <OWNER>`: The resource owner: your account (the default) or an organization you belong to; taken from --repos when those are given.
- `--access <ACCESS>`: Repository access: public, all (every repository of the owner) or selected. Selected when --repos is given, or when permissions name repository resources; public otherwise.
- `--repos <REPOS>`: Comma-separated repositories (owner/name) of a selected token; the current repository by default. An agent may name repositories of several owners.
- `--agent`: Make an agent token: its name is the agent's, and the locks it takes are its own. Read only unless told otherwise.
- `--all-repos`: An agent that reaches every repository you can use, now and later.
- `--read-write`: An agent that may write files and take locks.
- `--full-access`: An agent that may do everything you may in its repositories, never account management. Asks before it makes one.
- `--yes`: Confirm --full-access without asking, as is needed without a terminal.
- `--expires-days <EXPIRES_DAYS>`: Expire the token after this many days; 30 by default.
- `--expires <EXPIRES>`: Expire the token at the end of this date (YYYY-MM-DD, UTC).
- `--never`: Never expire the token.

## pyn token list

List your tokens, or another user's with --for (needs manage_users in a repository they belong to).

### Usage

```text
pyn token list [OPTIONS]
```

### Options

- `--for <FOR_USER>`

## pyn token revoke

Revoke a token by id.

### Usage

```text
pyn token revoke [OPTIONS] <ID>
```

### Arguments

- `<ID>`
