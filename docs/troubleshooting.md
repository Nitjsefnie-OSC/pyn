---
title: "Troubleshooting"
description: "Server error codes, what they mean and what to do about each."
audience: user
---

# Troubleshooting

Errors from the server arrive as `{code, message, request_id}`; the CLI prints `fatal: <code> (<status>): <message>`,
and the code is what scripts match. A server error (status `500` or above) ends with `(request id: <id>, operation id: <id>)`: give both
to whoever runs the server, as every [log line of the request](configuration.md#request-and-operation-ids) carries them,
and the operation id finds the command's other requests too. `--json` carries them for every refusal. A server from an
earlier release may send only the request id, or neither. Codes are API
surface: they are added, never renamed. A request body that is not valid JSON, lacks a field or has one of the wrong type is
`invalid_request` with the status that names the problem (`400` for syntax, `415` without `Content-Type: application/json`, `422`
for a missing or mistyped field), and the message names the field. A query parameter or a part of the address that does not parse
is `400 invalid_request` too. The usual ones, with what to do.

## Check the setup first

`pyn doctor` checks the folder, the server and its version, the sign-in and when it expires, the repository, its policy and
locks about to end, and says what to do about each problem. It changes nothing and prints no token or password, so its
output can be pasted into an issue (it does show server, account and repository names, and lock paths). It sends nothing to a
server when your user settings cannot be read, when other commands refuse to run in the workspace, or to an address that is
not `http(s)://` or has a user name, password, query, fragment or backslash. With no server set and no user settings file it
reports that as a problem rather than trying the default address. Of a server address it prints only the scheme,
host and port. It exits `1` when it finds a problem, and `0` when there are only warnings. `pyn doctor --json` is [the same report for a script](cli-json.md#doctor).

## Locks and commits

| Code | Meaning | What to do |
| --- | --- | --- |
| `lock_held` | Someone else holds the lock on that path. The message names them and when their lease ends. | Ask them to unlock, wait for the lease, or have a user with `force_unlock` remove it (`pyn unlock --force --reason "..."`). To push your other work meanwhile, [take the file out of your commits](#a-commit-holds-a-file-someone-else-has-locked). |
| `path_collision` | The change adds a path that differs from one on the branch only in extension case or Unicode form. | Use the existing path, or remove the old one in the same change with unchanged bytes ([paths that name one file](concepts/pyn-toml.md#paths-that-name-one-file)). |
| `lock_required` | You changed or deleted an exclusive file, or added one at a path the branch had deleted, without a live lock on it, or your lease lapsed. Another letter case of an existing name counts as that file. | `pyn lock <path>`, then commit again. |
| `not_lock_holder` | You tried to unlock or commit a path locked by someone else, or not locked by you. | `pyn locks` to see the holder. |
| `lock_limit_reached` | You already hold the per-user maximum of locks in this repository (5 by default). | Unlock one first, publish your changes in several pushes, or have the limit raised in the policy ([lock limit](concepts/pyn-toml.md#lock-limit)). |
| `lease_limit_reached` | `pyn lock --renew` named a lock that is already held as long as the policy allows (`meta.max_lease_hours`). | Commit and push, or unlock; then lock the path again ([lease cap](concepts/pyn-toml.md#lease-cap)). |
| `path_is_folder` | You tried to lock a folder (a path with files under it on the branch, in any letter case, and no file spelled exactly so). Locks are per file; the holder of a lock on the path can still renew it. | Lock the files inside it, each on its own (`pyn lock art/a.png art/b.png`). A trailing slash does not change this. |
| `not_exclusive` | You tried to lock a path that is shared. | Nothing to do: edit it freely. To make it exclusive, change `.pyn/pyn.toml`. |
| `stale_base` | The change is based on an older version than the branch has. | `pyn pull`, resolve any conflict, push again. |
| `not_fast_forward` | The push does not build on the branch tip. | `pyn pull` (or `pyn pull --rebase`), then push. |
| `invalid_path` for `.pyn/local_only` at any depth, or `must not be a symbolic link` for a `.pyn` | A change adds or changes local state, or records a `.pyn` link. Adding or changing one is refused; a history that already holds one still works, and the path is only never written to disk (the warning names it). | `pyn rm <path>`, then commit, takes it out of history; a git repository: `pyn rm --cached <path>`. [The `.pyn/` folder](concepts/workspace.md#shared-and-local-files). |
| `this folder wants to use the server ..., which you have not used before` (or the editor, a plain-`http` allowance, or a store setting), exit `128`, `--json` code `not_approved` | The folder's `.pyn/local_only/config.toml` or store configuration names a value you never used on this machine: a clone, a copy or an unpacked archive from someone else, or a changed file. Nothing was contacted or run. | If you trust it, `pyn config trust` shows each value and where it is from and approves it; if you do not know why it is here, do not. A script or container sets `PYN_SERVER`, or signs in with `pyn login`, instead. [Approving what a folder asks for](concepts/workspace.md#approving-what-a-folder-asks-for). |
| `merge_conflict` | A merge found changes it cannot combine. Binary files conflict as whole files. | Resolve, `pyn add` the result, `pyn commit` (or `pyn pull --continue`). `pyn merge --abort` starts over. |
| `merge_stale` | The branch moved while the merge was computed. | Merge again. |

A file you cannot save in your editor is a read-only exclusive file: take the lock first. If the lease ran out during a long edit, the
commit is refused with `lock_required`; lock again and commit before doing anything else. Locks last 8 hours by default; `pyn lock --renew`
(or locking again as the holder) renews the lease, and `pyn locks --watch` shows `lock.expiring` before it ends.

### A commit holds a file someone else has locked

`pyn commit` accepts a change to an exclusive file that somebody else holds, but `pyn push` then refuses the branch until they
release it. To push your other work now and keep the edit, take the file out of the commits:

1. If the branch is not the one you are on, `pyn switch <branch>` first: the reset moves the current branch.
2. `pyn reset --soft HEAD~1` when the last commit has the file. When it is further back, count to it: `HEAD~3` for the third
   from the end. The commits you go back over become one. After a `pyn pull` that merged, use `pyn reset --soft origin/<branch>`,
   but not if you also merged another server branch since your last push: the reset would drop that merge, so wait for the lock.
   When the refused push names the commands, use those.
3. `pyn restore --staged <path>` takes the file out; your edit stays in the folder.
4. `pyn commit`, if `pyn status` lists staged changes, and `pyn push`.

Once the lock is yours, commit the file again. If the holder pushed a new version first, `pyn pull` names the ways to keep one side.

`... is changing this workspace` means that another PYN command is still running in the same folder; the message names it and its
process. Run yours again when it has ended. A command that was stopped or killed leaves nothing to clear
([one command at a time](concepts/workspace.md#one-command-at-a-time)). A message that names a `.lock` file in
`.pyn/local_only/store/` is about a single branch: if no PYN command is running, remove that file.

## Transfers and limits

| Code | Meaning | What to do |
| --- | --- | --- |
| `object_too_large` | One file is over the 16 GiB object limit. | Split or exclude it. |
| `413 Payload Too Large` without a code, "refused ... in front of the pyn server" (or "the LFS server") | A proxy or tunnel before the server (Cloudflare, nginx's `client_max_body_size`) has a request body limit below the request. File content goes up in requests of at most 4 MiB; a packed push, each pack of small files (from `pyn convert --home pyn`, `pyn commit` in a workspace without a local store, or concluding a server merge) and each part of a Git LFS object that `pyn` sends over tus hold up to `upload_part_size` (32 MiB by default). Over the `basic` transfer an LFS object goes up whole. | Allow at least 4 MiB at the front, and set `pyn config set --global upload_part_size 16MiB` (or lower) under a limit below 32 MiB; for LFS objects sent whole, allow the largest file ([request body limits](deployment/operations.md#request-body-limits)). |
| `leftover_upload_limit_reached` | Failed uploads left as many bytes as the repository may hold. | An administrator runs `pyn-server reclaim-failed-uploads` after storage cleanup ([limits](concepts/limits.md#failed-uploads)). |
| `storage_limit_reached`, `repo_storage_limit_reached` | The owner's or repository's storage cap is reached. | An administrator raises the cap or content is removed ([limits](concepts/limits.md)). |
| `uploads_busy` | Too many uploads are in progress for the scope. | Retry shortly. |
| `owner_frozen` | An administrator froze the owner: reads work, writes are refused. | Contact the administrator. |
| `repo_read_only`, `repo_disabled` | An administrator made the repository read-only (reads work) or disabled it (nothing works); the body's `reason` says why. | Contact the administrator ([restricting a repository](concepts/access/roles.md#restricting-a-repository)). |
| `too_many_attempts` | Rate limit on sign-in or a similar action. | Wait the stated seconds. |

An interrupted download or upload resumes: run the same command again.

## Sign-in and setup

| Symptom | Cause |
| --- | --- |
| `invalid_setup_token` | The one-time setup token is wrong. Find it with `docker compose logs server \| grep -A4 "one-time setup token"`, or set `PYN_SETUP_TOKEN` yourself ([getting started](getting-started.md#5-set-up-the-server-first-administrator)). |
| `registration_closed` | The server is invite-only or closed. Ask an administrator for an invitation. |
| `403 origin_not_allowed` at web sign-in | The server does not know the web app's address. Set `PYN_ALLOWED_ORIGINS` ([getting started](getting-started.md#other-shapes)). |
| Refusal or warning about `http://` | Passwords and tokens would travel in clear text. Put TLS in front of the server ([HTTPS](deployment/https.md#https)), or [opt out](configuration.md#plain-http-from-the-cli) on a network you trust. |
| A git-only command prints that pyn does not support it yet | Look the command up in the [command tables](concepts/git/commands.md): a *planned* row is coming later, and [Not planned](concepts/git/commands.md#not-planned) lists what will stay out. |
| A command says it needs a pyn server | You are in a git home; see [which home](concepts/git/git-home.md#which-home). |

## Servers

`cannot connect to the pyn server at ...` means no connection could be made: a wrong or old address, a name that does not
resolve, a server that is down, or a certificate or TLS problem (the cause follows the message). The message says where the
address came from. A repository folder keeps the server it was cloned from, so `pyn login` inside it signs in to that server:
change it there with `pyn config set server <url>`. Elsewhere use `pyn config set --global server <url>`. `--server` and
`PYN_SERVER` override both.

`curl http://localhost:8080/healthz` checks a server. `docker compose logs server` shows why a start failed; `required variable ... is
missing` means an empty setting in `.env`. A server also refuses to start rather than reach a database, bucket or mail relay on
another machine without TLS; see [database connection](configuration.md#database-connection),
[S3-compatible object store](configuration.md#s3-compatible-object-store) and [TLS versions](configuration.md#tls-versions).
Upgrades, backups and restores are in [deployment](deployment.md).

`flat-layout store from an earlier release; use a new bucket or data directory` stops a start (or a `migrate-objects`, backup or
restore command) when the data directory or bucket holds objects but no layout marker: it was written when keys were the content
hash alone. Nothing converts it. Point `PYN_DATA_DIR` at a new directory, or `PYN_S3_BUCKET` (or `PYN_S3_PREFIX`) at an empty place;
see [layout](concepts/storage.md#layout-marker).
