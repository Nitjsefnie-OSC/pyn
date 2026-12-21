---
title: "pyn repo"
description: "Create, list and delete repositories."
audience: user
---

# pyn repo

Create, list and delete repositories.

See also: [Repositories](../concepts/repositories.md).

## Usage

```text
pyn repo [OPTIONS] <COMMAND>
```

## Subcommands

- [`pyn repo create`](#pyn-repo-create)
- [`pyn repo show`](#pyn-repo-show)
- [`pyn repo edit`](#pyn-repo-edit)
- [`pyn repo icon`](#pyn-repo-icon)
- [`pyn repo icon set`](#pyn-repo-icon-set)
- [`pyn repo icon clear`](#pyn-repo-icon-clear)
- [`pyn repo fork`](#pyn-repo-fork)
- [`pyn repo forks`](#pyn-repo-forks)
- [`pyn repo list`](#pyn-repo-list)
- [`pyn repo explore`](#pyn-repo-explore)
- [`pyn repo star`](#pyn-repo-star)
- [`pyn repo unstar`](#pyn-repo-unstar)
- [`pyn repo starred`](#pyn-repo-starred)
- [`pyn repo visibility`](#pyn-repo-visibility)
- [`pyn repo base-role`](#pyn-repo-base-role)
- [`pyn repo usage`](#pyn-repo-usage)
- [`pyn repo storage-cap`](#pyn-repo-storage-cap)
- [`pyn repo delete`](#pyn-repo-delete)

## pyn repo create

Create a repository in your namespace, or in an organization that lets you; you become its admin.

### Usage

```text
pyn repo create [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `name`, or `owner/name` where owner is you or an organization you may create repositories in.

### Options

- `--visibility <VISIBILITY>`: `public` or `private`; private by default.
- `--lease-hours <LEASE_HOURS>`: How long a lock lasts before it expires unless renewed.
- `--max-locks <MAX_LOCKS>`: Locks one user may hold at once; the server's default if omitted, and a limit in the policy file wins.
- `--policy <POLICY>`: Use this file as the repository's first `.pyn/pyn.toml` instead of the starter policy.
- `--no-policy`: Create the repository without a `.pyn/pyn.toml`; the repository's initial policy applies until one is added.
- `--default <DEFAULT>`: Whether paths no policy entry covers are `shared` or `exclusive` in the starter policy. Asked in a terminal when omitted; `shared` otherwise. Not with `--policy` or `--no-policy`. Values: `shared`, `exclusive`.
- `--description <DESCRIPTION>`: One line describing the repository.
- `--link <LINKS>`: A named http or https link shown with the description, as `NAME=URL`; repeat for a second.
- `--topic <TOPICS>`: A topic; repeat for more.
- `--default-branch <DEFAULT_BRANCH>`: The name of the default branch; `main` if omitted.

## pyn repo show

Show a repository: its description, links, topics, languages, visibility, counts and your role.

### Usage

```text
pyn repo show [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name`.

## pyn repo edit

Change a repository's description, links, topics or default branch; an empty description clears it. Owner and admin only.

### Usage

```text
pyn repo edit [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name`.

### Options

- `--description <DESCRIPTION>`
- `--link <LINKS>`: Replace the links with these, as `NAME=URL`; repeat for a second.
- `--no-links`: Remove every link.
- `--topic <TOPICS>`: Replace the topics with these; repeat for more.
- `--no-topics`: Remove every topic.
- `--allow-private-forks <ALLOW_PRIVATE_FORKS>`: Whether people who can read the repository may fork it while it is private. Values: `true`, `false`.
- `--default-branch <DEFAULT_BRANCH>`: Make this branch the default. It must hold the same `.pyn/pyn.toml` revision as the current default, so changing the default never changes the policy.

## pyn repo icon

Set or clear a repository's icon. Owner and admin only.

### Usage

```text
pyn repo icon [OPTIONS] <COMMAND>
```

## pyn repo icon set

Upload a png, jpeg or webp image of at most 1 MiB as the icon.

### Usage

```text
pyn repo icon set [OPTIONS] <NAME> <FILE>
```

### Arguments

- `<NAME>`: `owner/name`.
- `<FILE>`

## pyn repo icon clear

Remove the icon; the owner's avatar shows instead.

### Usage

```text
pyn repo icon clear [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name`.

## pyn repo fork

Fork a repository you can read into your namespace or an organization: a copy of its default branch with its history and tags, and its policy, without its locks, linked to it as its source.

### Usage

```text
pyn repo fork [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name` of the repository to fork.

### Options

- `--name <NEW_NAME>`: The fork's name; the source's by default.
- `--owner <OWNER>`: An organization to fork into; you by default.
- `--all-branches`: Copy every branch and tag, not only the default branch.

## pyn repo forks

List the forks of a repository that you may see.

### Usage

```text
pyn repo forks [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name`.

## pyn repo list

List the repositories you belong to.

### Usage

```text
pyn repo list [OPTIONS]
```

### Options

- `--owner <OWNER>`: Only this owner's, including its public repositories you have no role in.

## pyn repo explore

List public repositories on the server, including ones you have no role in; works signed out.

### Usage

```text
pyn repo explore [OPTIONS]
```

### Options

- `--limit <LIMIT>`: At most this many repositories. Default: `50`.

## pyn repo star

Star a repository you can read; starring it again changes nothing.

### Usage

```text
pyn repo star [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name`.

## pyn repo unstar

Remove your star from a repository.

### Usage

```text
pyn repo unstar [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name`.

## pyn repo starred

List the repositories someone starred that you may see, newest star first.

### Usage

```text
pyn repo starred [OPTIONS] [USER]
```

### Arguments

- `[<USER>]`: The account; you by default.

## pyn repo visibility

Make a repository public (anyone may read it) or private (members only). Owner and admin only.

### Usage

```text
pyn repo visibility [OPTIONS] <NAME> <VISIBILITY>
```

### Arguments

- `<NAME>`: `owner/name`.
- `<VISIBILITY>`: `public` or `private`.

## pyn repo base-role

Show or set the role every member of the owning organization holds on a repository. Needs `manage_users`.

### Usage

```text
pyn repo base-role [OPTIONS] <NAME> [ROLE]
```

### Arguments

- `<NAME>`: `owner/name` of an organization's repository.
- `[<ROLE>]`: `reader`, `writer`, `maintainer` or `admin`, or `none` to remove it; omit to show it.

## pyn repo usage

Show the stored bytes, cap, files and revisions of a repository.

### Usage

```text
pyn repo usage [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name`.

### Options

- `--breakdown`: Also list stored bytes by top-level folder and the largest paths (repository admins).

## pyn repo storage-cap

Set the most space a repository may use: bytes, or a size like 50G; `default` removes the cap. Owner, server administrator or a service credential with manage_limits.

### Usage

```text
pyn repo storage-cap [OPTIONS] <NAME> <SIZE>
```

### Arguments

- `<NAME>`: `owner/name`.
- `<SIZE>`

## pyn repo delete

Delete a repository with its files, history, locks and access. Its audit log is kept.

### Usage

```text
pyn repo delete [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`: `owner/name`.

### Options

- `--yes`: Skip the typed confirmation.
