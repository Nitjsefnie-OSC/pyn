---
title: "Create a token for CI"
description: "Give a build pipeline its own narrow, expiring token for one repository."
audience: user
---

# Create a token for CI

Goal: a CI job reads (or writes) one repository with a token that can do nothing else, and that you can revoke on its own.

## Before you start

- The `pyn` command, signed in with `pyn login`. Creating a token needs a full-scope sign-in: a token cannot create another.
- The access you grant: a token never holds more than you hold in the repository, now or later.

## Steps

1. Create the token. For a job that only clones and reads:

   ```bash
   pyn token create ci-build --permissions contents:read --repos alice/game --expires-days 90
   ```

   For a job that also commits and locks, grant `contents:write,locks:write` instead. The token is printed alone on standard
   output, and standard error says `token <id> created; this is the only time it is shown`. Without an expiry flag it lasts
   30 days; `--expires 2027-06-30` ends it on a date and `--never` keeps it forever.

2. Store it in the CI system's secret store as `PYN_TOKEN`, and set `PYN_SERVER` to the server's address. Both are read from the
   environment, so the token never appears on a command line or in the process list. A job that works in a checkout it did not
   make itself (a cached workspace, a volume, a container started with another home folder) needs `PYN_SERVER` set: a folder's
   own `server` counts only once it was [approved](../concepts/workspace.md#approving-what-a-folder-asks-for) in that home
   folder, and a job never answers a question, so it stops with exit `128` instead.

3. Use it in the job:

   ```bash
   pyn whoami --repo alice/game
   pyn clone alice/game
   ```

   `whoami` prints the token's user and the permissions it has in that repository, a quick check that the secret is wired up.
   A repository the token does not cover answers as if it did not exist (`repo_not_found`).

4. Check and retire tokens from your own machine:

   ```bash
   pyn token list
   pyn token revoke <id>
   ```

   `list` shows `ID STATE OWNER EXPIRES ACCESS NAME PERMISSIONS`; a revoked token stops working at once. A token cannot be
   edited: to change what it reaches, create a new one and revoke the old.

## Related

- [Tokens](../concepts/access/tokens.md#tokens): repository, organization and account permissions, and every `pyn token create` flag.
- [Full-scope credentials](../concepts/access/tokens.md#full-scope-credentials): what only a sign-in may do.
- [Service credentials](../concepts/access/tokens.md#service-credentials): for server-wide automation run by an administrator.
- [CLI JSON output](../cli-json.md): `--json` for scripts.
