---
title: "pyn org"
description: "Create, inspect and delete organizations, and manage who belongs to them."
audience: user
---

# pyn org

Create, inspect and delete organizations, and manage who belongs to them.

See also: [Organizations](../concepts/repositories.md#organizations).

## Usage

```text
pyn org [OPTIONS] <COMMAND>
```

## Subcommands

- [`pyn org create`](#pyn-org-create)
- [`pyn org list`](#pyn-org-list)
- [`pyn org show`](#pyn-org-show)
- [`pyn org delete`](#pyn-org-delete)
- [`pyn org audit`](#pyn-org-audit)
- [`pyn org member`](#pyn-org-member)
- [`pyn org member list`](#pyn-org-member-list)
- [`pyn org member add`](#pyn-org-member-add)
- [`pyn org member set`](#pyn-org-member-set)
- [`pyn org member remove`](#pyn-org-member-remove)
- [`pyn org invitation`](#pyn-org-invitation)
- [`pyn org invitation list`](#pyn-org-invitation-list)
- [`pyn org invitation cancel`](#pyn-org-invitation-cancel)
- [`pyn org policy`](#pyn-org-policy)
- [`pyn org policy show`](#pyn-org-policy-show)
- [`pyn org policy set`](#pyn-org-policy-set)
- [`pyn org policy allow`](#pyn-org-policy-allow)
- [`pyn org policy deny`](#pyn-org-policy-deny)
- [`pyn org policy remove`](#pyn-org-policy-remove)
- [`pyn org settings`](#pyn-org-settings)
- [`pyn org settings show`](#pyn-org-settings-show)
- [`pyn org settings set`](#pyn-org-settings-set)
- [`pyn org webhook`](#pyn-org-webhook)
- [`pyn org webhook create`](#pyn-org-webhook-create)
- [`pyn org webhook list`](#pyn-org-webhook-list)
- [`pyn org webhook show`](#pyn-org-webhook-show)
- [`pyn org webhook update`](#pyn-org-webhook-update)
- [`pyn org webhook delete`](#pyn-org-webhook-delete)
- [`pyn org webhook rotate`](#pyn-org-webhook-rotate)
- [`pyn org webhook retire`](#pyn-org-webhook-retire)
- [`pyn org webhook deliveries`](#pyn-org-webhook-deliveries)
- [`pyn org webhook redeliver`](#pyn-org-webhook-redeliver)
- [`pyn org webhook ping`](#pyn-org-webhook-ping)

## pyn org create

Create an organization; you become its first owner.

### Usage

```text
pyn org create [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

## pyn org list

List the organizations you belong to.

### Usage

```text
pyn org list [OPTIONS]
```

## pyn org show

Show an organization, and its members if you belong to it.

### Usage

```text
pyn org show [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

## pyn org delete

Delete an organization that owns no repositories. Its audit log is kept.

### Usage

```text
pyn org delete [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

### Options

- `--yes`: Skip the typed confirmation.

## pyn org audit

Show an organization's audit log, newest first (owners only).

### Usage

```text
pyn org audit [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

### Options

- `--request-id <REQUEST_ID>`: Only events this request caused.
- `--operation-id <OPERATION_ID>`: Only events of this operation: one command, or one action in the web app.
- `--before <BEFORE>`: Only entries older than this id.
- `--limit <LIMIT>`: Default: `50`.

## pyn org member

List and change an organization's members.

### Usage

```text
pyn org member [OPTIONS] <COMMAND>
```

## pyn org member list

List an organization's members.

### Usage

```text
pyn org member list [OPTIONS] <ORG>
```

### Arguments

- `<ORG>`

## pyn org member add

Invite an existing account to an organization (owners only); a server administrator may be able to add directly.

### Usage

```text
pyn org member add [OPTIONS] <ORG> <USER>
```

### Arguments

- `<ORG>`
- `<USER>`

### Options

- `--role <ROLE>`: `owner` or `member`; member by default.

## pyn org member set

Change a member's role to `owner` or `member` (owners only).

### Usage

```text
pyn org member set [OPTIONS] <ORG> <USER> <ROLE>
```

### Arguments

- `<ORG>`
- `<USER>`
- `<ROLE>`

## pyn org member remove

Remove a member, or leave by naming yourself. Drops their direct roles on the organization's repositories.

### Usage

```text
pyn org member remove [OPTIONS] <ORG> <USER>
```

### Arguments

- `<ORG>`
- `<USER>`

## pyn org invitation

List and cancel an organization's pending invitations.

### Usage

```text
pyn org invitation [OPTIONS] <COMMAND>
```

## pyn org invitation list

List an organization's pending invitations (owners only).

### Usage

```text
pyn org invitation list [OPTIONS] <ORG>
```

### Arguments

- `<ORG>`

## pyn org invitation cancel

Withdraw a pending invitation (owners only).

### Usage

```text
pyn org invitation cancel [OPTIONS] <ORG> <USER>
```

### Arguments

- `<ORG>`
- `<USER>`

## pyn org policy

Show and change who may create repositories in an organization (owners only).

### Usage

```text
pyn org policy [OPTIONS] <COMMAND>
```

## pyn org policy show

Show the base setting for members and the rules.

### Usage

```text
pyn org policy show [OPTIONS] <ORG>
```

### Arguments

- `<ORG>`

## pyn org policy set

Set what members may create when no rule applies.

### Usage

```text
pyn org policy set [OPTIONS] --members <MEMBERS> <ORG>
```

### Arguments

- `<ORG>`

### Options

- `--members <MEMBERS>`: `none`, `private` or `both`.

## pyn org policy allow

Let a team, user or role create repositories.

### Usage

```text
pyn org policy allow [OPTIONS] <ORG> <KIND> <SUBJECT>
```

### Arguments

- `<ORG>`
- `<KIND>`: `team`, `user` or `role`.
- `<SUBJECT>`: A team slug, a user name, or `owner` or `member` for a role.

### Options

- `--scope <SCOPE>`: `public`, `private` or `both`. Default: `both`.

## pyn org policy deny

Stop a team, user or role from creating repositories; beats any allow.

### Usage

```text
pyn org policy deny [OPTIONS] <ORG> <KIND> <SUBJECT>
```

### Arguments

- `<ORG>`
- `<KIND>`
- `<SUBJECT>`

### Options

- `--scope <SCOPE>`: Default: `both`.

## pyn org policy remove

Remove an allow or deny rule.

### Usage

```text
pyn org policy remove [OPTIONS] <ORG> <EFFECT> <KIND> <SUBJECT>
```

### Arguments

- `<ORG>`
- `<EFFECT>`: `allow` or `deny`.
- `<KIND>`
- `<SUBJECT>`

## pyn org settings

Show and change an organization's repository defaults (owners only).

### Usage

```text
pyn org settings [OPTIONS] <COMMAND>
```

## pyn org settings show

Show the settings.

### Usage

```text
pyn org settings show [OPTIONS] <ORG>
```

### Arguments

- `<ORG>`

## pyn org settings set

Change the settings named; the others keep their value. Reading them first needs `org_administration:read`, unless every setting is named.

### Usage

```text
pyn org settings set [OPTIONS] <ORG>
```

### Arguments

- `<ORG>`

### Options

- `--exclusive-read-only <EXCLUSIVE_READ_ONLY>`: Whether exclusive files are read-only until their lock is held, for repositories whose `.pyn/pyn.toml` does not say. `unset` clears it to the built-in default (on). Values: `on`, `off`, `unset`.
- `--base-role <BASE_ROLE>`: The base role new repositories start with: `reader`, `writer`, `maintainer` or `admin`; `none` for none. Existing repositories keep theirs.
- `--agent-tokens <AGENT_TOKENS>`: Whether agent tokens may reach the organization's repositories. `off` also releases the locks agents hold there. `unset` is the same as `on`. Values: `on`, `off`, `unset`.

## pyn org webhook

Manage an organization's webhooks: where its events are sent, with signing secrets and a delivery log (owners only).

### Usage

```text
pyn org webhook [OPTIONS] <ORG> <COMMAND>
```

### Arguments

- `<ORG>`

## pyn org webhook create

Create a subscription. Its signing secret is printed once on stdout.

### Usage

```text
pyn org webhook <ORG> create [OPTIONS] --url <URL> <NAME>
```

### Arguments

- `<NAME>`

### Options

- `--url <URL>`: Where deliveries are sent: https only, no user name or password.
- `--event <EVENTS>`: Event types to deliver, comma-separated or repeated; every type when left out.
- `--disabled`: Create it turned off.

## pyn org webhook list

List subscriptions.

### Usage

```text
pyn org webhook <ORG> list [OPTIONS]
```

## pyn org webhook show

Show one subscription and its active secrets (never their values).

### Usage

```text
pyn org webhook <ORG> show [OPTIONS] <ID>
```

### Arguments

- `<ID>`

## pyn org webhook update

Change a subscription; fields you leave out stay as they are.

### Usage

```text
pyn org webhook <ORG> update [OPTIONS] <ID>
```

### Arguments

- `<ID>`

### Options

- `--name <NAME>`
- `--url <URL>`
- `--event <EVENTS>`: Replace the event types, comma-separated or repeated.
- `--all-events`: Deliver every event type.
- `--enable`
- `--disable`

## pyn org webhook delete

Delete a subscription with its secrets and deliveries.

### Usage

```text
pyn org webhook <ORG> delete [OPTIONS] <ID>
```

### Arguments

- `<ID>`

## pyn org webhook rotate

Add a second active secret, printed once on stdout. The old one keeps signing until you retire it.

### Usage

```text
pyn org webhook <ORG> rotate [OPTIONS] <ID>
```

### Arguments

- `<ID>`

## pyn org webhook retire

Stop signing with one active secret, once receivers use the new one.

### Usage

```text
pyn org webhook <ORG> retire [OPTIONS] <ID> <SECRET_ID>
```

### Arguments

- `<ID>`
- `<SECRET_ID>`

## pyn org webhook deliveries

List a subscription's deliveries, newest event first.

### Usage

```text
pyn org webhook <ORG> deliveries [OPTIONS] <ID>
```

### Arguments

- `<ID>`

### Options

- `--status <STATUS>`: Only this status: pending, delivered or failed.
- `--limit <LIMIT>`: Page size (server default 50, at most 200).
- `--before <BEFORE>`: Continue after a page: the event id printed at its end.

## pyn org webhook redeliver

Queue a delivery again now. It keeps its delivery id, so receivers can dedupe.

### Usage

```text
pyn org webhook <ORG> redeliver [OPTIONS] <ID> <DELIVERY_ID>
```

### Arguments

- `<ID>`
- `<DELIVERY_ID>`

## pyn org webhook ping

Send a test `ping` to a webhook, whatever event types it lists.

### Usage

```text
pyn org webhook <ORG> ping [OPTIONS] <ID>
```

### Arguments

- `<ID>`
