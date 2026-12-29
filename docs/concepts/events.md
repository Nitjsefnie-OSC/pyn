---
title: "Events"
description: "The schema of lifecycle events: the JSON body of every webhook delivery."
audience: operator
---

# Events

pyn can tell other systems when something happens on the server: an account is approved, a repository is created, an
owner reaches a limit. This page is the schema of those events, the JSON body of a webhook delivery. Signing and delivery are separate, and
[subscriptions and their secrets](webhooks.md) are administered through the API, by the server's administrators for the server's events, by an organization's owners for the organization's and by a repository's administrators for the repository's. The schema lives in `pyn-proto` and is part of the OpenAPI document
(`docs/generated/openapi.json`, schemas `Event` and `*Data`).

## Envelope

Every event is one JSON object:

| Field | Meaning |
| --- | --- |
| `id` | A UUID, unique per event; a redelivery keeps it, so receivers can deduplicate on it. |
| `type` | A dotted name such as `repository.created`. |
| `created_at` | When the event happened, RFC 3339 in UTC. |
| `server` | The server's public base URL: the one recorded at first-run setup, else `PYN_PUBLIC_URL`. |
| `version` | The envelope version, `1` today. |
| `request_id`, `operation_id` | The request that caused the event and the user action it was part of ([request and operation ids](../configuration.md#request-and-operation-ids)). Left out for background work, for a value that is not a UUID or 32 hex digits, with `PYN_OUTBOUND_IDS=false`, and in the lock stream for a caller with no role in the repository. |
| `data` | The payload for `type`, described below. |

## Event types

The set is closed for subscriptions: a [webhook](webhooks.md) lists only these types, and the server refuses any other.
`GET /v1/admin/webhooks/event-types` and `GET /v1/repos/{owner}/{name}/webhooks/event-types` return each scope's types with
the one-line descriptions below, and the OpenAPI schema `WebhookEventType` is the enum of both, so a client never has to
type a name.

Each type belongs to one [scope](webhooks.md#scopes). The `lock.*`, `revision.*`, `policy.*`, `member.*`, `branch.*` and `pull.*` types are
repository events, delivered to the webhooks of the repository they happened in and never to a server subscription; every
other type is a server event. An organization's webhooks may list the server events about their organization
([which](webhooks.md#organization-webhooks)). A `ping` is a test
delivery that a repository administrator or an organization owner asks for and is not listed.

| Type | Raised when (each has a section on the page of its family) |
| --- | --- |
| `account.created` | An account was created (sign-up, first external sign-in or by an administrator). |
| `account.approved` | An administrator approved a pending account. |
| `account.disabled` | An administrator disabled an account. |
| `account.enabled` | An administrator enabled a disabled account. |
| `account.deletion_scheduled` | An account was scheduled for deletion. |
| `account.deletion_restored` | A scheduled account deletion was cancelled. |
| `account.deleted` | An account was deleted for good. |
| `account.renamed` | An account changed its name. |
| `organization.created` | An organization was created. |
| `organization.deleted` | An organization was deleted. |
| `repository.created` | A repository was created. |
| `repository.renamed` | A repository was renamed. |
| `repository.deleted` | A repository was deleted. |
| `repository.storage_cap_changed` | A repository's storage cap was set or cleared. |
| `owner.limits_changed` | An owner's limits were changed. |
| `owner.frozen` | An owner was frozen: it can read but not write. |
| `owner.unfrozen` | A frozen owner was unfrozen. |
| `owner.limit_reached` | An operation was refused because an owner reached a limit. |
| `lock.acquired` | A path was locked. |
| `lock.released` | A lock was released, or consumed by a check-in. |
| `lock.expiring` | A lock's lease ends soon unless its holder renews it. |
| `lock.expired` | A lock lapsed and its lease ended. |
| `lock.forced` | An administrator or a policy change broke a lock. |
| `revision.created` | A branch moved to a new head by a check-in, restore, push, merge or fast-forward. |
| `policy.changed` | A policy revision was recorded and applied. |
| `member.changed` | Who may do what in the repository changed: a member, a role, a team or the base role. |
| `branch.created` | A branch was created, by a request or by a push to a new name. |
| `branch.deleted` | A branch was deleted. |
| `branch.renamed` | A branch was renamed. |
| `pull.opened` | A pull request was opened. |
| `pull.closed` | A pull request was closed without merging. |
| `pull.reopened` | A closed pull request was reopened. |
| `pull.merged` | A pull request was merged. |
| `pull.reviewed` | A review was submitted on a pull request. |

## Pages

| Page | Covers |
| --- | --- |
| [Delivery and receiving](events/receiving.md) | When events are written, what a receiver does with each request, open types and versioning, and stable ids. |
| [Account events](events/accounts.md) | The `account.*` payloads. |
| [Organization and repository events](events/repositories.md) | The `organization.*` and `repository.*` payloads. |
| [Owner limit events](events/owners.md) | The `owner.*` payloads. |
| [Lock event payloads](events/locks.md) | Lock events, following a repository's lock changes, and the `lock.*` payloads. |
| [Repository change events](events/changes.md) | The `revision.created`, `policy.changed`, `member.changed`, `branch.*` and `pull.*` payloads, and the test `ping`. |

## Where sections moved

Each section of this page moved to a per-task page under the same heading, so its anchor is unchanged there. The
sections of single event types were under `Events` and are top-level sections on their new pages.

| Former section | Now |
| --- | --- |
| When events are written, Receiving events, Open types and versioning, Stable ids | [receiving.md](events/receiving.md) |
| `account.*` | [accounts.md](events/accounts.md) |
| `organization.*`, `repository.*` | [repositories.md](events/repositories.md) |
| `owner.*` | [owners.md](events/owners.md) |
| Lock events, Following a repository's lock changes, `lock.*` | [locks.md](events/locks.md) |
