---
title: "Audit logs"
description: "What the repository, organization and server audit logs record."
audience: user
---

# Audit logs

Part of [Access](../access.md). What is recorded where: the repository, organization and server audit logs.

## Audit

Organization events (created, deleted, members invited, added, removed or changed, teams and their members, profile, settings, two-factor requirement and repository-creation policy changes) are kept in a separate [organization log](../repositories.md#organizations) for its
owners (`pyn org audit <org>`). Adding a member (by an admin, by registration or as the creator of a repository), changing a member's role, changing what a
role grants, giving a team a role or taking it away, creating or revoking a token or an invitation (never its code), and creating, changing or deleting the repository itself are recorded in that
repository's audit log with the actor and what changed, and are visible to `view_audit`. Server-wide account actions and service credential changes go to
the [server audit log](joining.md#protecting-open-registration), and so do [administrator access sessions](tokens.md#administrator-access-sessions), which are also written to a security log of the affected account. Work in a repository is recorded in its log too: locks taken, released and forced, check-ins, restores and deletions, policy changes, branches,
tags, merges and pull request reviews. A token limited to selected repositories is logged in each of them; any other token in the
organization log of the organization that owns it, or in the server log when its owner is the account itself or that
organization has been deleted. Token secrets are never recorded, and neither are sign-in sessions.

An organization's log holds its own entries, the oldest being those written as it was created. A deleted organization's
entries are kept, but they are not listed or verified for a later organization of the same name, and nobody reads them
through the API. Entries that v0.4.7 wrote into a later organization's log for a deleted one's token are not listed
either; verification still checks them.

An entry's `detail` says what happened in words. Times it names are not written into the text but carried in `times`, a map
from name to an RFC 3339 time that clients format for the reader (`pyn audit` shows them after the detail in local time);
it is absent when there are none. The names: `expires_at` (a lock's lease on `checkout`, a token, a service credential,
an invitation of any kind, an administrator access session), `purge_at` (`account_deletion_scheduled`) and `written_at` (the
stranded revision of `version_stranded`). `times` is covered by the entry's [hash](../integrity.md). Entries written before the
field existed keep their times in `detail` (for example `until 2026-11-26 02:53:07.796343 UTC`) and are never rewritten.

Each log is a hash chain that can be [verified](../integrity.md#where-hashes-are-checked): a repository's with `pyn verify`, an
organization's with `GET /v1/orgs/{org}/audit/verify`, the server's with `GET /v1/admin/audit/verify` and the signed-in
account's own security log with `GET /v1/me/audit/verify`.

## Request and operation ids

An entry names the request that caused it (`request_id`) and the user action that request was part of
(`operation_id`): see [request and operation ids](../../configuration.md#request-and-operation-ids). The repository,
organization and server logs filter on both (`?request_id=` and `?operation_id=`; `pyn audit` and `pyn org audit` take
`--request-id` and `--operation-id`), so a failure's ids lead to what it changed. An entry from background work has no
request id, and one written by an earlier release has neither. The ids are not covered by the entry's hash. A client
chooses them, so they are a way to find entries, never proof of who did something.
