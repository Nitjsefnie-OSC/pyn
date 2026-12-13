---
title: "Lock event payloads"
description: "The payloads of the lock.* events and how to follow a repository's lock changes."
audience: operator
---

# Lock event payloads

Part of [Events](../events.md). The `lock.*` events, their payloads and how to follow a repository's lock changes.

## Lock events

Raised in the same transaction as the lock change, so a refused change (a held path, the lock limit, a release by a non-holder) raises nothing. Every lock event names the repository by `owner` and `repo` (its name), with `owner_id` and `repo_id`, and the locked `path`. A renewal (`POST .../renew`, or checking out again while holding a live lock) raises no event of its own; the next
`lock.expiring` for the lock carries the new `expires_at`.

A person who takes over the lock of their own [agent](../README.md#agents-and-locks) raises `lock.released` and then `lock.acquired`, and an agent token that is revoked or otherwise ended raises `lock.released` for each lock it held. `holder` is the account in every event; nothing in one says that an agent was involved.

`lock.expiring` is raised by the same sweep, for each live lease that ends within `PYN_LOCK_EXPIRING_MINUTES` (30 by default;
0 turns it off) of now. It is raised once per lease: the lock row records which expiry was warned for, in the same
transaction as the event, so a sweep after a restart does not raise it again and several server copies sweeping the same
database raise it once between them. A renewal or a new lock on the path is a new lease and can be warned again. A server
that was down for the whole lead raises it late, as soon as it is back, while the lease is still live; a lease that lapsed
meanwhile gets only `lock.expired`. A lease shorter than the lead is warned as soon as the sweep sees it.

Expiry is raised by whichever of two things removes the lapsed lease first: a sweep that runs on the server every few seconds, or the next checkout of that path (by anyone, the former holder included), which raises it immediately before that checkout's `lock.acquired`. The lease row is removed in the same transaction as the event, so each lapse raises exactly one `lock.expired`, and `expires_at` is when it ran out, not when it was noticed. A check-in or push that consumes the holder's lock (the lock is released with the path's revision, in the same transaction) raises `lock.released` with `reason` `checkin`. A policy change that makes a path shared releases the live locks on it as `lock.forced`, not `lock.released`. Deleting a repository raises no lock events: `repository.deleted` covers the locks it removes.

The actor of `lock.acquired` and `lock.released` is the holder; `lock.forced` names its `actor`; `lock.expiring` and `lock.expired` have none (the clock did it).
When an administrator caused the change while acting as that account in an [access session](../access/tokens.md#administrator-access-sessions), `lock.acquired`, `lock.released` and `lock.forced` carry `acting_admin`, the administrator's name. The field is absent from every other event, never null; a receiver that does not know it ignores it.

## Following a repository's lock changes

`GET /v1/repos/{owner}/{name}/locks/events` returns the repository's lock events from the same outbox, in the same envelope, oldest first. It needs what `GET /v1/repos/{owner}/{name}/locks` needs: read access (`locks:read` for a token), and a public repository is readable like the lock list is. Someone without read access gets the same refusal as the lock list. Someone with no role in a public repository gets the same events with `holder`, `actor` and `acting_admin` left out and a `lock.forced` `reason` of null ([visibility](../repositories.md#visibility)); a webhook delivery always carries them.

It is a cursor long-poll rather than a server-sent stream. A client holds one request open and reconnects with the last cursor it saw, so a dropped connection, a restart or a deploy loses nothing, it works through any proxy a plain request does, and it needs no connection state shared between server replicas: every replica answers from the outbox.

| Query | Meaning |
| --- | --- |
| `after` | The `cursor` of the last event seen. Without it the request returns no events and the `cursor` of now, to start from. |
| `wait` | Seconds to hold the request open when nothing is newer than `after` (default 0, at most 25). It returns as soon as an event exists. |
| `limit` | Most events returned (default 100, at most 500). |

The response is `{"events": [{"cursor", "event"}], "cursor"}`. `event` is the webhook [envelope](../events.md#envelope) (`lock.acquired`, `lock.released`, `lock.expiring`, `lock.expired` or `lock.forced`; ignore a type you do not know). `cursor` on the response is where to resume: the last returned event's, or `after` unchanged when there was none. A cursor is an opaque string that only grows; a malformed one is `invalid_request`. Lock events are visible in cursor order, so resuming from the last cursor never skips an event. Events are kept for 30 days like the rest of the outbox: a cursor older than that resumes at the oldest event still kept. The stream carries only lock events, whatever webhook subscriptions exist, and it does not depend on any being configured.

When the server is shutting down it answers a waiting request at once with the events it has (often none, with `cursor` unchanged) rather than holding the shutdown for the rest of `wait`; the client reconnects, which reaches another copy or the restarted server ([stopping](../../deployment/operations.md#stopping-and-restarting)).

`pyn locks --watch` is the client for it, and what an editor or engine integration should run instead of polling ([CLI JSON output](../../cli-json.md#locks---watch)).

## `lock.acquired`

A path was locked, including by taking over a lapsed lease.

`data`: `owner`, `owner_id`, `repo`, `repo_id`, `path`, `holder`, `expires_at` (when the lease ends); `acting_admin` when an administrator acted as the holder in an access session.

```json
{
  "id": "0f8e6c1a-4b2d-4e7a-9c35-1d6f8a2b7e40",
  "type": "lock.acquired",
  "created_at": "2026-03-04T05:06:07Z",
  "server": "https://pyn.example.com",
  "version": 1,
  "data": {
    "owner": "studio",
    "owner_id": "o7d2e41b90c3a58f6e1d4b7a3",
    "repo": "game",
    "repo_id": "r5e8a0c3f1b7d92460a4c8e15",
    "path": "Content/Maps/Main.umap",
    "holder": "alice",
    "expires_at": "2026-03-05T05:06:07Z"
  }
}
```

## `lock.released`

The holder released the lock, or a check-in or push consumed it.

`data`: `owner`, `owner_id`, `repo`, `repo_id`, `path`, `holder`, `reason` (`checkin` when a revision of the path consumed the lock; null for an explicit release); `acting_admin` as for `lock.acquired`.

## `lock.expiring`

A live lease ends within the server's lead time unless its holder renews it (see above). Raised once per lease.

`data`: `owner`, `owner_id`, `repo`, `repo_id`, `path`, `holder`, `expires_at` (when the lease ends), `renewable_until` (the
latest a renewal can move the lease to under the policy's [lease cap](../pyn-toml.md#lease-cap); null when the policy sets none,
and equal to `expires_at` when renewing can no longer help).

```json
{
  "id": "5a1d9f3e-8c47-4b62-a0e8-7c2f4d9b1a53",
  "type": "lock.expiring",
  "created_at": "2026-03-05T04:36:07Z",
  "server": "https://pyn.example.com",
  "version": 1,
  "data": {
    "owner": "studio",
    "owner_id": "o7d2e41b90c3a58f6e1d4b7a3",
    "repo": "game",
    "repo_id": "r5e8a0c3f1b7d92460a4c8e15",
    "path": "Content/Maps/Main.umap",
    "holder": "alice",
    "expires_at": "2026-03-05T05:06:07Z",
    "renewable_until": null
  }
}
```

## `lock.expired`

A lease ran out and was removed (see above).

`data`: `owner`, `owner_id`, `repo`, `repo_id`, `path`, `holder` (who held the lapsed lease), `expires_at` (when it ran out).

## `lock.forced`

A live lock was removed without its holder: a forced unlock, or a policy change that made the path shared.

`data`: `owner`, `owner_id`, `repo`, `repo_id`, `path`, `holder` (whose lock was removed), `actor` (who removed it), `reason` (the unlock reason; `now shared by policy` for a policy change); `acting_admin` as for `lock.acquired`.

```json
{
  "id": "0f8e6c1a-4b2d-4e7a-9c35-1d6f8a2b7e40",
  "type": "lock.forced",
  "created_at": "2026-03-04T05:06:07Z",
  "server": "https://pyn.example.com",
  "version": 1,
  "data": {
    "owner": "studio",
    "owner_id": "o7d2e41b90c3a58f6e1d4b7a3",
    "repo": "game",
    "repo_id": "r5e8a0c3f1b7d92460a4c8e15",
    "path": "Content/Maps/Main.umap",
    "holder": "alice",
    "actor": "bob",
    "reason": "alice is out sick"
  }
}
```

See also [limits](../limits.md) and [access](../access.md).
