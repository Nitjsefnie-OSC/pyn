---
title: "Work with coding agents"
description: "Give each coding agent its own token, folder and locks, so agents cannot overwrite each other's work on exclusive paths."
audience: user
---

# Work with coding agents

Goal: run one or more coding agents on a repository, alone or beside teammates, and have the server stop them from
overwriting each other on the files that cannot be merged.

This works with any agent that can run commands in a terminal. **PYN** has no agent integration to install and knows nothing
about any model or vendor: an agent is a token, and the commands are the ones you already use.

## Why

Several agents on one project hit the same wall people do. Two of them edit a database migration, a lock file or a scene file;
both commit; one change is lost or the file is corrupted.

Telling an agent "do not touch that file" is an instruction, and an instruction can be ignored or forgotten. A lock is enforced
by the server: a push that changes an exclusive path without the lock is refused, whatever the agent was told.

Locks belong to an account. If your agents all signed in as you, they would share your locks and stop nothing. An **agent
token** gives each agent a name and locks of its own, while its commits stay yours.

## Set up one agent in five minutes

You need a signed-in `pyn` ([install](../install-cli.md)) and a repository you can write to.

1. Create the agent. It is read only unless you say otherwise; `--read-write` lets it write files and take locks:

   ```bash
   pyn token create agent-1 --agent --read-write --repos alice/game > agent-1.token
   ```

   ```text
   agent agent-1 created (read and write); this is the only time its token is shown
   ```

   The secret goes to standard output, so it lands in the file and not on your screen. Keep that file out of the repository.

2. Give the agent its own work tree, a second folder on the repository you already have, and start it there with its token:

   ```bash
   cd game                                        # your clone
   pyn worktree add ../game-agent-1 -b agent-1    # a folder and a branch of its own, no second download
   export PYN_SERVER=http://127.0.0.1:17991
   export PYN_TOKEN=$(cat agent-1.token)
   cd ../game-agent-1
   ```

   Start the agent with `PYN_SERVER` and `PYN_TOKEN` in its environment and that folder as its working directory. The work tree
   does not store the token: locks belong to whoever runs the command, so the same folder opened with your sign-in acts as you.

   `PYN_SERVER` also matters when the agent runs in a sandbox or container with another home folder: a folder's own `server`
   counts only once it was [approved](../concepts/workspace.md#approving-what-a-folder-asks-for) in that home folder, so
   without `PYN_SERVER` the agent's commands stop with exit `128` and `not_approved`, and never ask. Approving is your choice,
   made with `pyn config trust` after you looked at what the folder asks for; an agent should not run it for a folder it found.

3. Check what it is:

   ```bash
   pyn whoami
   ```

   ```text
   alice	read,lock,checkin,restore
   agent agent-1 (read and write)
   repositories: alice/game
   expires: Jan 12 2027 14:34
   ```

   The first line is the account the agent acts as and what it may do; the rest is the agent's own frame.

An agent token lasts 30 days unless you pass `--expires-days`, `--expires` or `--never`, as for any
[token](../concepts/access/tokens.md#tokens).

## One work tree per agent

Each agent gets a work tree of its own. Two agents in one folder write the same files on disk before anything reaches the server,
and the server never sees that, so it cannot protect it. With a folder each, every change goes through the server, where the
locks are.

```bash
pyn worktree add ../game-agent-2 -b agent-2     # with agent-2's token in PYN_TOKEN when it runs there
pyn worktree list
```

The work trees share the repository's history, so a commit one agent makes is visible to the others at once and a new tree costs
only its files. Each has its own branch (a branch is on one work tree at a time), staging and merge state, and a lock taken in one
frees that folder's file only. The folders are ordinary workspaces: you can open any of them with your own sign-in and look at what
is in there. Remove one when the agent is done with `pyn worktree remove ../game-agent-2`; it refuses while the folder holds
changes that no commit has. See [linked work trees](../concepts/workspace.md#linked-work-trees).

A full clone of its own stays the way to go when the agent runs on another machine, or when the workspace has no
[local store](../concepts/workspace.md#the-local-store):

```bash
pyn clone alice/game game-agent-2     # with agent-2's token in PYN_TOKEN
```

## Choose which paths are exclusive

A lock only matters on a path the policy makes `exclusive`. Make a path exclusive when a merge of two edits is wrong or cannot be
done:

- schema migrations (their order and numbers matter)
- lock files such as `Cargo.lock` or `package-lock.json`
- generated code, so it comes from one run of the generator
- shared configuration that everything reads
- art, audio, scenes and other binary files

Everything else stays `shared`: agents edit it at the same time and the server merges it. A starting `.pyn/pyn.toml`:

```toml
[meta]
default = "shared"

[exclusive]
paths = [
  ".pyn/pyn.toml",
  "db/migrations/**",
  "Cargo.lock",
  "src/generated/**",
  "config/shared.toml",
  "art/**",
]
```

The policy is a file in the repository, changed by a commit; take its lock first (`pyn lock .pyn/pyn.toml`), because it is
exclusive itself. See [make a folder exclusive](make-a-folder-exclusive.md) and the
[`pyn.toml` specification](../concepts/pyn-toml.md).

## What it looks like

`agent-1` locks a migration it is about to write:

```text
$ pyn lock db/migrations/002_orders.sql
locked db/migrations/002_orders.sql until Dec 13 2026 22:34
```

`agent-2`, in its own folder, wants the same path:

```text
$ pyn lock db/migrations/002_orders.sql
fatal: lock_held (409): db/migrations/002_orders.sql is locked by agent-1 until Dec 13 2026 22:34
```

If it edits the file anyway and commits, the push is refused and nothing reaches the server:

```text
$ pyn push
 ! [rejected]        main -> main (locked by someone else)
error: failed to push some refs: an exclusive path in your commits needs your lock
  db/migrations/002_orders.sql is locked by your agent agent-1
hint: Wait for the holder to release the path, or ask them; for any path without your lock run `pyn lock <path>`, then push again.
nothing was pushed; the server is unchanged
```

A shared file needs no lock. `agent-2` edited `src/main.rs`, committed and pushed it while `agent-1` held its lock.

You see both agents' locks as yours:

```text
$ pyn locks
OWNER          EXPIRES            PATH
you (agent-1)  Dec 13 2026 22:34  db/migrations/002_orders.sql
```

Other people see only the account: the lock list, the history and the audit log say `alice`, not the agent's name or that an
agent was used. Telling others is your choice.

A lock is released when the commit that changes the file is pushed, or by `pyn unlock <path>`; it also ends by itself when its lease ends (8 hours
by default), and when the agent's token is revoked or expires.

## Instructions to paste into the agent

Put this in the instructions file your agent reads (whatever it is called):

```text
This project is on PYN. Work only in this folder; it is your own work tree.

- Before you edit a file, run `pyn status` or `pyn files` to see whether it is exclusive. Exclusive paths are read-only
  until you lock them.
- For an exclusive path, run `pyn lock <path>` first, then edit. Pushing a commit that changes the file releases the lock.
- If `pyn lock` or `pyn push` says the path is locked, do not work around it: not by copying the file, not by editing it
  anyway. Pick another task, or stop and tell the person which path is held and by whom.
- Commit and push small, often. Run `pyn pull` before you push when the push is refused because the branch moved.
- Release what you no longer need with `pyn unlock <path>`.
- Never use `--force`, and never ask the person for it. If a push is refused, the server has a reason; report it.
- Do not create tokens and do not look for credentials. The one you have is all you need.
```

## How much to allow

Each agent has a ceiling: its person. It can never do more than you can, and it is checked on every request against what you may
do in that repository at that moment. Lose a role and your agents lose it with you.

| Choice | What the agent can do |
| --- | --- |
| Read only (the default) | Read files, history and locks. It cannot push, take a lock or comment. |
| `--read-write` | Read, write files and take locks. |
| `--permissions` | Pick the permissions one by one, such as `contents:write,locks:write`, or `locks:admin` or `policy:write`. |
| `--full-access` | Everything in the daily work on its repositories, including their settings and webhooks, as far as you may. It asks you to confirm, or needs `--yes` without a terminal. |

Which repositories: `--repos alice/game,studio/arena` for chosen ones (they may belong to different owners), or `--all-repos`
for every repository you can use, now and later.

Give an agent only what its task needs. An agent with `locks:admin`, `policy:write` or full access can get around other people's locks
as far as you can, and a forced unlock by it is recorded under your name. Whatever the grant, an agent never deletes, transfers, renames or archives a repository, never changes who
can see it, and never touches organizations, people, roles, credentials, your password, two-factor, SSH keys or other tokens. The
full list is under [agent tokens](../concepts/access/tokens.md#agent-tokens).

### A read-only agent for review and questions

An agent that reads code, answers questions or reviews a change needs no write access:

```bash
pyn token create reviewer --agent --repos alice/game
```

```text
$ pyn lock art/hero.png
fatal: agent reviewer is read only and cannot take locks; create an agent with `--read-write` for that
$ pyn push
fatal: agent reviewer is read only and cannot push; create an agent with `--read-write` for that
```

Both are refused before anything is sent, and the server refuses them too.

## For organizations

An organization owner can turn off **Allow agent tokens** in the organization's settings, or run
`pyn org settings set <org> --agent-tokens off`. It is on by default. While it is off,
the server refuses every request an agent token makes on the organization's repositories, over the API, push and fetch, and Git
LFS, with the code `agent_tokens_blocked` and a message that names the organization. On a public repository an agent
can read what anyone can read and nothing else. A private repository the person cannot see still answers as if it did not exist.
Turning it off also releases the locks agents hold there. The change is in the organization's audit log, which does not say how
many agents or whose were affected.

What it does not stop: a person who gives an agent their own sign-in, or an ordinary token. Those are indistinguishable from the
person working. Block agent tokens to say what the organization allows; it is not a way to detect agents.

## Take over from an agent

You are in charge of your agents' locks. You release them without the `force_unlock` permission, or take one in a single step:

```text
$ pyn lock art/hero.png
fatal: lock_held (409): art/hero.png is locked by your agent agent-1 until Dec 13 2026 22:34
hint: run `pyn unlock art/hero.png` to release it, or `pyn lock --take-over art/hero.png` to take it
$ pyn lock --take-over art/hero.png
locked art/hero.png until Dec 13 2026 22:34
```

An agent cannot do this to you or to another agent. Anyone else's lock still needs `force_unlock`.

Taking a lock over does not take the agent's unpushed work. That stays in the agent's folder, which is why each agent has one: open
it with your own sign-in and `pyn status` shows what it holds, so you can finish it, push it or throw it away. When you revoke an agent,
its locks are released and its folder is left as it was:

```text
$ pyn token revoke 09a964db3820
revoked 09a964db3820
$ pyn locks
no locks
```

Anything the agent committed and did not push is still in that folder.

## Handle the token

- The token is shown once. Keep it in a file only you can read, or the secret store of whatever runs the agent, and pass it in
  `PYN_TOKEN`, not on a command line where `ps` shows it.
- Give each agent a short expiry that suits the job. When the token expires, its locks end with it.
- If it leaks, revoke it: `pyn token list` shows the ids, `pyn token revoke <id>` ends it at once, and its locks are released.
  Create a new agent with a new name. A revoked name is free again.
- An agent cannot create or revoke tokens, so a leaked one cannot make itself permanent.

## What it does not do

- It does not stop two agents from breaking each other's code through different files. Agent 1 changes a function and agent 2 calls it
  the old way: no lock is involved. Tests, review and small pushes still matter; branches and pull requests work for agents as
  for people.
- It does not protect a shared folder. Give each agent its own work tree or clone.
- It does not stop an agent with `locks:admin`, `policy:write` or full access from getting around locks. Grant those on purpose.
- It does not make an agent's work visible to others, and it does not tell your team an agent was involved. Commits, history and
  pull requests are yours.
- It cannot see an agent that uses your own sign-in or an ordinary token. Those share your locks.
- It does not review what an agent writes. The server enforces who may change which path, not whether the change is right.

## Co-author lines

**PYN** never adds one and never asks for one. If you want a co-author line in your commits, add it to the message, or tell the agent
to:

```bash
pyn commit -m "Add notes" -m "Co-authored-by: agent-1 <agent-1@example.com>"
```

It is ordinary message text.

## Related

- [Agent tokens](../concepts/access/tokens.md#agent-tokens): every choice, error code and what others can see.
- [Agents and locks](../concepts/README.md#agents-and-locks): which holder is refused when.
- [Take, renew and release a lock](locks.md) and [create a token for CI](token-for-ci.md).
- [Oversee an organization](oversee-an-organization.md).
