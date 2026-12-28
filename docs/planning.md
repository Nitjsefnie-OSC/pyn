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
| **Milestone** | The goal of one release, such as `v0.5.0`. Only the next release has one. Afterwards it is the record of what shipped together. |
| **Decision** | An issue labeled `decision`. Open means it is being discussed, closed means it is decided. A decision that changes gets a new issue that names the old one. |
| **Roadmap** | A view of the [PYN Contributor Board](https://github.com/orgs/avalon-initiative/projects/4) that shows the epics as Now, Next and Later. |

Releases go out on a fixed schedule; work is not held to one. The roadmap shows an order, not a promise.

## From idea to release

1. **Write it down.** Open an issue in the repository the work belongs to, with the issue template. Say what is wrong or
   missing and how to tell that it is done. An open question about the design gets a `decision` issue first.
2. **Sort it.** A maintainer adds a `type:` label and a `priority:` label, and attaches the issue to an epic if it belongs to
   one. A small issue that stands alone needs no epic. An issue a newcomer can finish gets `good first issue`.
3. **Claim it.** Whoever starts comments `/claim`, which assigns the issue. Only issues in the board's Ready column
   (`status: ready`: specified, with no open dependency) can be claimed. Claim issues, not epics.
4. **Give it a milestone.** The next release's milestone starts empty: a maintainer puts what must ship in it, and other
   work joins when someone starts it. Contributors cannot set milestones: ask in a comment if one is missing.
5. **Land it.** The pull request says `Closes #<issue>`, is reviewed, passes its checks and is squash-merged to `main`. Work
   is done when it is on `main`, not when it is written.

An issue may join or leave a milestone at any time. Changing the plan is normal; leaving it wrong is not.

## Choosing what to do next

1. Issues labeled `release-blocker` in the current milestone.
2. The rest of the current milestone.
3. The board's Ready column, top first. It is kept in the order of work: bugs before features, with lost or damaged work
   and security first.

Issues labeled `good first issue` are left for newcomers, unless one blocks a release.

## Keeping the queue filled

Once a week a maintainer goes through new issues and refused claims, moves what is specified and unblocked to Ready, and keeps
the queue at the top of that column, above the starter issues. A contributor's pull request gets a first review within three
days.

## When a release goes out

A release goes out every two weeks, on a Thursday for now, starting with `v0.5.0` on January 14, 2027
([decision](https://github.com/avalon-initiative/pyn/issues/2879)). What is merged ships; unfinished work waits for the next
one. Each scheduled release is the next minor version, and a patch version only repairs the last release.

Only a must-ship that repairs lost data or a security hole holds a release. Any other unfinished one moves to the next.

In release week, feature merges stop on Tuesday, the release candidate on `main` runs on the dev server on Wednesday and the
release goes out on Thursday. What merges after the cut-off waits for the next release; a fix for the release itself does not.

1. Move what did not make it out of the milestone. Nothing is dropped without a word: an issue that is no longer wanted is
   closed with the reason.
2. Release as described in [Releasing](releasing.md), and close the milestone.
3. Bring the board up to date: the filter of the **Current release** view and the next release named in the board's README.

`pyn`, the web app, the component library and the extensions have their own versions, so a milestone
belongs to one repository. An epic may have sub-issues in several repositories.

## A large goal

A goal that spans several releases or repositories, such as being ready for outside testers, is an epic that lists what must
be done first. The goal is reached when the list is complete, not on a date.
