---
title: "How work is planned"
description: "From an idea to a release: epics, issues, milestones, the roadmap and who does what."
audience: maintainer
---

# How work is planned

Everything is on GitHub, in the open: there is no other list to ask for. This page is for anybody who wants to know how a
piece of work gets into a release. To send a change, start with the
[contributing guide](https://github.com/avalon-initiative/.github/blob/main/CONTRIBUTING.md).

## The parts

| Part | What it is |
| --- | --- |
| **Issue** | One piece of work that one pull request can finish. |
| **Epic** | A larger theme, labeled `epic`. Its issues are attached as sub-issues, and GitHub counts how many are done. |
| **Milestone** | The goal of one release, such as `v0.4.8`. Its description says the goal in a sentence. Afterwards it is the record of what shipped together. |
| **Decision** | An issue labeled `decision`. Open means it is being discussed, closed means it is decided. A decision that changes gets a new issue that names the old one. |
| **Roadmap** | A view of the [PYN Contributor Board](https://github.com/orgs/avalon-initiative/projects/4) that shows the epics as Now, Next and Later. |

Work is done at a steady pace and not to a date. The roadmap shows an order, not a promise.

## From idea to release

1. **Write it down.** Open an issue in the repository the work belongs to, with the issue template. Say what is wrong or
   missing and how to tell that it is done. An open question about the design gets a `decision` issue first.
2. **Sort it.** A maintainer adds a `type:` label and a `priority:` label, and attaches the issue to an epic if it belongs to
   one. A small issue that stands alone needs no epic. An issue a newcomer can finish gets `good first issue`.
3. **Claim it.** Whoever starts comments `/claim`, which assigns the issue. Claim issues, not epics.
4. **Give it a milestone.** When an issue is picked up and is meant to land in a release, a maintainer sets that release's
   milestone. An issue without a milestone is not planned yet, which is fine. Contributors cannot set milestones: ask in a
   comment if one is missing.
5. **Land it.** The pull request says `Closes #<issue>`, is reviewed, passes its checks and is squash-merged to `main`. Work
   is done when it is on `main`, not when it is written.

An issue may join or leave a milestone at any time. Changing the plan is normal; leaving it wrong is not.

## Choosing what to do next

1. Issues labeled `release-blocker` in the current milestone.
2. Bugs, before features. Lost or damaged work and security come first.
3. The rest of the current milestone: `priority: high`, then medium, then low.
4. The next milestone.

Issues labeled `good first issue` are left for newcomers, unless one blocks a release.

## When a release goes out

A release goes out when its milestone has no open issues left: each one is either finished or moved.

1. Move what will not make it to the next milestone. Nothing is dropped without a word: an issue that is no longer wanted is
   closed with the reason.
2. Release as described in [Releasing](releasing.md), and close the milestone.
3. Bring the board up to date: the filter of the **Current release** view, the releases named in the board's README, and the
   **Horizon** (Now, Next or Later) of every epic that moved.

`pyn`, the web app, the component library and the extensions have their own versions, so a milestone
belongs to one repository. An epic may have sub-issues in several repositories.

Regular release slots every two weeks are [decided](https://github.com/avalon-initiative/pyn/issues/2184) and not in use yet.
When they start, this page changes with them: what misses a slot moves to the next one.

## A large goal

A goal that spans several releases or repositories, such as being ready for outside testers, is an epic that lists what must
be done first. The goal is reached when the list is complete, not on a date.
