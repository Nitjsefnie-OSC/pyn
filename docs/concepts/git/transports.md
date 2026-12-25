---
title: "Transports and credentials"
description: "The git wire protocol pyn speaks: URLs, local paths, ssh, smart HTTP, credentials and limits."
audience: user
---

# Transports and credentials

Part of [Git compatibility](../git-compatibility.md). The git wire protocol pyn speaks: URLs, local paths, ssh, smart HTTP, credentials and limits.

Decisions #245 and #255. pyn reaches a git remote without git: the protocol, the pack handling and the credential flow are
implemented in `pyn-gittransport`, `pyn-gitwire` and `pyn-git`. **git does not need to be installed.** pyn never starts a `git`
program; `make boundary-check` fails when non-test source under `crates/` spawns one. The programs pyn can start are the system
`ssh` client, and the credential helpers and askpass programs your own configuration names.

`pyn ls-remote`, `pyn fetch`, `pyn pull`, `pyn push`, `pyn clone <git url>`, the `pyn remote` commands that ask a remote and the
submodule commands that clone or fetch use them. The library functions `fetch_objects` and `push_objects` (thin packs and offset deltas on fetch, a
streamed pack file on push) are what those commands call.

Tests use real git as the oracle server (tests only, never at runtime): `crates/pyn-testkit/src/gitsrv.rs` holds
the shared fixtures (bare repositories, the `GIT_SSH_COMMAND` shim, `git http-backend` behind a test HTTP server), and
`crates/pyn-cli/tests/git_remote_matrix.rs` runs `ls-remote`, `clone`, `fetch`, `pull` and `push` over ssh, HTTP, HTTP with
credentials, a local path and a `file://` URL, each for SHA-1 and SHA-256 repositories. The per-command suites (`git_clone.rs`, `git_fetch.rs`, `git_pull.rs`, `git_push.rs`) go deeper on one command and also run against a local path and a `file://` URL, so
those are compared with real git without a server or an ssh shim; `git_local_remote.rs` covers what only a local repository can do.

Oracle tests assert semantics, not git's exact output: the exit status class (success, usage error 129, other
failure), the facts a result must carry, and the resulting files and refs, using containment and structured checks. Whole-output
equality with git is kept only where the bytes are the contract (plumbing output other tools parse, file formats, on-disk state).
Git releases reword messages, change abbreviation widths and move failure statuses between 1 and 128, so the suite passes on
git 2.55 and 2.56 without branching on the version. The comparators are in `crates/pyn-cli/tests/common/oracle.rs`.

## URLs

| Form | Transport |
| --- | --- |
| `https://host/path`, `http://host/path` | Smart HTTP; `http://` to another machine needs an [opt-out](../../configuration.md#plain-http-from-the-cli) |
| `ssh://[user@]host[:port]/path`, `git+ssh://...`, `ssh+git://...` | System `ssh` |
| `[user@]host:path` (scp-like; `[::1]:path` for IPv6) | System `ssh` |
| `/path`, `./path`, `file:///path` | Served in process, see [Local paths and `file://` URLs](#local-paths-and-file-urls) |
| `git://host/path` | Not supported: unauthenticated and unencrypted |

`url.<base>.insteadOf` and `pushInsteadOf` (longest matching prefix wins; `pushInsteadOf` first when pushing) are applied when
connecting, so `remote -v` still shows what is configured. A password or token in a URL is never printed: messages show the URL
without its user information, and error text from the network layer is redacted the same way.

## Local paths and `file://` URLs

A remote that is a directory on this machine is served by pyn itself, in process: the same upload-pack (protocol v2 `ls-refs` and
`fetch`) and receive-pack (`report-status`, `delete-refs`, `atomic`, `side-band-64k`) exchanges a network remote speaks, answered
from the repository's objects and refs. No `git` program, no child process and no hidden command are involved, so the only
path ever opened is the one the remote names. It must be a git directory or a work tree root (`<path>.git` is tried too), and its
object store must be readable, else `fatal: '<path>' does not appear to be a git repository` (`128`). `file://` takes an empty host
or `localhost`; the path is percent-decoded. `clone` records a relative path as an absolute one, as git does. A relative URL on a remote of a git home (`../remote.git`) is resolved from the work tree root wherever `pyn` runs, for `push`, `fetch`, `pull` and `ls-remote`, as git does.

On a push the served repository decides like `git receive-pack`, with the same refusals and wording: updating or deleting the checked-out
branch of a non-bare repository is refused (`receive.denyCurrentBranch`: `refuse` by default, `ignore`, `warn`), deleting the current branch
of any repository is refused (`receive.denyDeleteCurrent`), and `receive.denyDeletes` and `receive.denyNonFastForwards` are honoured. A new
tip must be connected to objects the repository holds. Configuration is the user's global files under the repository's own.

Refused cleanly, because they need machinery pyn does not run: a repository with an executable `pre-receive`, `update`, `post-receive`,
`post-update`, `push-to-checkout` or `reference-transaction` hook, `receive.fsckObjects` or `transfer.fsckObjects`, any `hideRefs`
setting, and `receive.denyCurrentBranch=updateInstead`. Not done: the served repository gets no reflog entries from a push, a branch
checked out in a linked worktree is not protected, packs are sent without deltas, and the objects of a rejected push stay in the
repository unreferenced (there is no quarantine).

## ssh

pyn runs `ssh` and, on the remote, `git-upload-pack '<path>'` or `git-receive-pack '<path>'` (the remote needs git installed,
as it always does to serve git over ssh). The path is quoted for the remote shell. Your `ssh` does the rest: keys, agent,
`known_hosts`, `~/.ssh/config`, jump hosts and prompts, which appear on your terminal.

- The client is `GIT_SSH_COMMAND` (a shell command line), else `core.sshCommand`, else `GIT_SSH` (a program), else `ssh`.
  A missing client is reported with what to install or set.
- `GIT_SSH_VARIANT` or `ssh.variant` (`ssh`, `simple`, `plink`, `putty`, `tortoiseplink`) says how the client takes a port and
  options; otherwise the name of the program decides, and an unrecognized program is treated as OpenSSH. `ssh` gets `-p <port>`
  and `-o SendEnv=GIT_PROTOCOL`, `plink` and `putty` get `-P <port>`, `simple` gets neither and refuses a port. A host or user
  that starts with `-` is refused.
- Protocol version 2 is requested through `GIT_PROTOCOL=version=2`. A server that does not accept it answers in version 0 and
  pyn carries on; pushes use version 0.
- Exit status `255` is reported as a connection or sign-in failure, `127` as a missing `git-upload-pack` on the remote, and
  any other status as the remote command failing; ssh's own messages come first on standard error.
- With the default `ssh` client (or `GIT_SSH` with an OpenSSH-style client) pyn adds `-o ConnectTimeout=30`,
  `-o ServerAliveInterval=30` and `-o ServerAliveCountMax=4`, so a connect or a silent peer ends after about two minutes. These
  options win over `~/.ssh/config`; set `GIT_SSH_COMMAND` or `core.sshCommand` to manage them yourself.

## Smart HTTP

`GET <url>/info/refs?service=git-upload-pack` (`git-receive-pack` to push) and then one `POST` per request, with git's content
types. The `# service=` line is checked. Dumb HTTP (an `info/refs` that is not a smart advertisement) is not supported and says so.

- Redirects: only the first request follows them (`http.followRedirects`: `initial`, the default, `true` or `false`), the
  repository URL is rebased onto the final location, and a redirect from https to http is refused. Credentials are sent only to
  the host (scheme, name and port) they were found for, never to a host a redirect leads to; `http.extraHeader` is likewise
  sent to the configured host only.
- Request bodies up to 1 MiB are sent whole (fetch requests above 1 KiB are gzipped, as git does); a larger push streams as a
  chunked upload and cannot be retried after a `401`, so the credentials must already be accepted (the `info/refs` request of a push
  normally settles that).
- Settings read: `http.extraHeader`, `http.proxy` (and the proxy environment variables, see below), `http.sslVerify` and
  `GIT_SSL_NO_VERIFY`, `http.sslCAInfo` and `GIT_SSL_CAINFO`, `http.followRedirects`, each also scoped as `http.<url>.<key>`, and
  `http.lowSpeedTime` (see below). Not read: client certificates, `http.cookieFile`, `http.lowSpeedLimit`, `http.version`.
- An empty `http.proxy` turns proxies off. When it is not set, the proxy is the one `https_proxy` or `http_proxy` names, by the
  scheme of the URL, else `all_proxy`. The `no_proxy` hosts are excepted from any proxy. As in git, each lowercase name takes
  precedence over its uppercase one (`NO_PROXY`), even when it is empty, and an empty proxy variable means no proxy. Unlike git,
  pyn also reads `HTTP_PROXY`, and it ignores a variable whose value names no usable proxy.
- Timeouts: connecting waits 30 seconds. There is no total time limit, so large transfers keep working, but a request or a body
  read that receives nothing for 300 seconds fails. `http.lowSpeedTime` sets that wait in seconds (`0` disables it).
- Only HTTP Basic authentication is supported; a server that asks for Digest, Negotiate or NTLM gets a message naming it.
- `User-Agent` is `git/2.0 (pyn/<version>)`. The `git/` prefix is what hosts that gate smart HTTP on a git client look for; GitHub
  accepts any agent, others differ.

## Credentials

The flow is git's, run in process, for HTTP remotes (ssh authenticates itself). On a `401` pyn takes the first source that has
something new, and tries up to three prompts:

1. Credentials in the URL: `https://user:password@host/...`, including `https://x-access-token:<token>@host/...`.
2. `credential.helper` entries, repository config over global, with `credential.<url>.helper` sections that match the remote
   (an empty value forgets the helpers before it), asked with `get`. `credential.username` and `credential.useHttpPath` are honoured.
3. A URL with only a user name, `https://<token>@host/...`, is sent as that user with an empty password, which is how hosts
   such as GitHub take a token.
4. An askpass program (`GIT_ASKPASS`, `core.askPass`, `SSH_ASKPASS`, in that order), else a prompt on the terminal. Terminal
   prompts need a terminal on standard input and are off when `GIT_TERMINAL_PROMPT=0`; with neither, pyn fails with
   `terminal prompts disabled` rather than waiting.

A credential that the server accepts is passed to every helper with `store` (except one that came from the URL, which pyn never
copies into a helper); one that it refuses is passed with `erase`. A password is never logged, printed or sent to another host.

Every credential field (protocol, host, path, user name, password and any other attribute) must be free of newline, carriage
return and NUL characters, whether it comes from the URL (after percent-decoding), configuration, an askpass program, a prompt
or a helper's output. A value that has one is refused with `credential field '<name>' contains a control character` before it is
sent to a helper or used.

| Helper | Behaviour |
| --- | --- |
| `store [--file <path>]` | In process. Reads `~/.git-credentials` then `$XDG_CONFIG_HOME/git/credentials` (or only `<path>`), one URL per line with percent-encoded user and password, as git's `store` does; writes the first file that exists (else `~/.git-credentials`) with mode `0600`. |
| `cache` | There is no daemon in process; `git-credential-cache` is used through the helper protocol when it is on `PATH` and skipped otherwise. |
| `!<command>` | Run through `sh` with `get`, `store` or `erase` appended. |
| `/absolute/path [args]` | Run through `sh` the same way. |
| any other name, such as `osxkeychain` or `manager` | The program `git-credential-<name>` through the helper protocol (`key=value` lines ended by a blank line on standard input; `get` replies on standard output), when it is on `PATH`. A helper that is not installed is skipped silently; one that fails is ignored, as git does. |

Differences from git: no `credential.<url>.*` keys other than `helper`, `username` and `useHttpPath`; no `credential.interactive`,
`credentialCache`, partial `capability` negotiation or `authtype`; no `include` directives in config files.

## Limits

Input from a remote is bounded so that a fetch cannot use unbounded memory, disk or time. Hitting a bound is a clear error
and nothing is stored.

| What | Default | Config key (`pyn.` section, sizes accept `k`, `m`, `g`) |
| --- | --- | --- |
| Objects in a pack | 20,000,000 | `ingestMaxObjects` |
| Size of one object or delta result | 256 MiB | `ingestMaxObjectSize` |
| Delta chain depth (ingest and reading stored packs) | 4096 | `ingestMaxDeltaDepth` |
| Size of a received pack | 64 GiB | `ingestMaxPackSize` |
| Inflated bytes in one fetch, including resolved deltas | 128 GiB | `ingestMaxTotalInflated` |
| A delta result against its base | 256 times the base, unless under the floor | `ingestMaxDeltaRatio` |
| Floor for the ratio check | 4 MiB | `ingestDeltaSizeFloor` |
| Lines in one ref advertisement, listing or push report | 1,000,000 | not configurable |
| Bytes buffered for one of those | 256 MiB | not configurable |
| Directory nesting walked in a tree | 4096 levels | not configurable |

A `*` pattern in an ignore file or pathspec nests at most 1024 groups; a deeper pattern matches nothing.
