---
title: "What PYN does"
description: "Merge what can be merged, lock what shouldn't be: one system for code and art, with the rules set per folder by the team."
audience: user
---

# What PYN does

Part of [Start here](README.md). A few minutes, no commands.

**PYN** does both ways of sharing in one system: it merges what can be merged and locks what shouldn't be.

## Each folder has a rule

Every file in a **PYN** repository is one of two kinds, and the team decides which:

- **Shared**: anyone can edit it at any time, and changes are merged, as in git. Code, scripts and notes are usually shared.
- **Exclusive**: one person at a time, through a lock, as in Perforce. Art, audio, models and levels are usually exclusive.

The rule is written per folder or per kind of file ("everything under `art/`", "every `.png`") in a small settings file
that lives in the repository itself, the **policy**. A new repository starts with a sensible policy that already makes
common art, audio, video and engine files exclusive, and the team can change it at any time. Because the policy is kept
in the history like any other file, everyone can see when a rule changed and who changed it.

![A repository in the web app: a banner says one exclusive file is locked by qa-erin, folders are marked shared or exclusive, the locked folder shows a count of one lock, and the side panel counts 2 exclusive and 3 shared files.](../images/repository-overview.png)

*A repository in the web app: which folders are shared or exclusive, and who holds a lock right now.*

## The server is the referee

The rules are kept by the server, not by each person's computer. If someone forgets to take a lock, or uses a tool that
does not know about locks, the server still refuses to accept their change to an exclusive file until they hold its lock.
Nobody has to trust that everyone remembered.

Locks also run out on their own after a few hours (8 by default), so a lock left behind by someone on holiday never
blocks a file forever, and an administrator can hand a file back at once when needed.

## Why it helps a mixed team

- Artists never lose work to a clash on a file that cannot be merged: the second person is told at once who has it.
- Programmers keep merging and branching freely on code.
- Everyone uses one system, one history and one set of rules.

## Coding agents follow the same rules

Some people now let a coding agent, a program that writes and changes files for them, work on a project too. In **PYN** each
agent can have a name and locks of its own. An agent that wants an exclusive file someone else is working on is refused, just as
a person would be, and the person it works for can take a file back from it at any time
([work with coding agents](../guides/work-with-coding-agents.md)).

## If your team already uses git

**PYN** also speaks git's language, so people and tools that already use git can keep working the way they know
([coming from git, Perforce or Unity Version Control](../coming-from.md)).

Next: [A day with PYN](a-day-with-pyn.md).
