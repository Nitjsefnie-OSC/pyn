---
title: "Oversee an organization"
description: "For organization owners: access to the organization's repositories, the organization audit log, teams, requiring two-factor and who may create repositories."
audience: user
---

# Oversee an organization

Goal: know what an owner can see and override, and set the rules for members.

## What an owner gets

An owner of an organization is an implicit `admin` of every repository it owns, with no grant per repository, and a weaker
direct role never lowers that. With the default role definitions, an owner can therefore read each repository's audit log,
force-release locks and manage who has access ([oversee a repository](oversee-a-repository.md)). Only owners rename,
reconfigure and delete the organization's repositories.

Plain members get nothing from membership alone, unless a repository has a
[base role](../concepts/access/roles.md#base-role). Keep more than one owner: the last owner cannot be demoted or removed.

```bash
pyn org member add studio ana        # invites an existing account; she runs `pyn invitation accept studio`
pyn org member list studio
pyn org member set studio ana owner
pyn org member remove studio ana     # also drops her direct and team access
```

## Read the organization audit log

```bash
pyn org audit studio
pyn org audit studio --limit 200 --before <id>
```

Owners only; a token must be owned by the organization and hold `org_audit:read`. In the web app: the organization's
**Settings**, then **Audit log**. It records changes to the organization itself, such as members, invitations, teams and
the creation policy. Locks, check-ins and roles within a repository are in that repository's log.

## Use teams

A team gives a group of members one role per repository.

```bash
pyn team create studio Art
pyn team member add studio/art ana
pyn team grant studio/art studio/game --role writer
pyn team show studio/art
pyn team revoke studio/art studio/game
```

Details: [teams](../concepts/repositories.md#teams).

## Require two-factor authentication

In the web app, open the organization's **Settings** and set **Two-factor authentication**, with a grace period of 0 to 90
days (7 by default). There is no `pyn` command for it; the API route is `PUT /v1/orgs/{org}/two-factor`.

After the grace period, a member without a second factor can do nothing but enrol one when signed in through the web app
or `pyn login`. Fine-grained tokens, SSH keys and service credentials keep working. The rules are in
[requiring two-factor authentication](../concepts/access/sign-in.md#requiring-two-factor-authentication).

## Decide who may create repositories

Owners always may. By default nobody else may.

```bash
pyn org policy show studio
pyn org policy set studio --members private       # none, private or both
pyn org policy allow studio team art --scope private
pyn org policy deny studio user ana               # a deny beats any allow
```

A member who creates a repository becomes its `admin`. To give every member a starting role on new repositories, use
`pyn org settings set studio --base-role reader`; a setting you leave out keeps its value, including one a newer server has added. The command reads the settings first, so a token needs `org_administration:read` as well as `write`, unless the command names all three settings. See the [creation policy](../concepts/repositories.md#repository-creation-policy) and
[organization settings](../concepts/repositories.md#organization-settings).
