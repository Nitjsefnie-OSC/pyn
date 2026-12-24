---
title: "Stash"
description: "Putting uncommitted changes aside with pyn stash: what is saved, conflicts, exclusive files and --autostash."
audience: user
---

# Stash

`pyn stash` puts uncommitted changes aside and gives you back the files of the last commit, so you can switch, pull or rebase
and take the changes up again later. It works as in git, in a repository with [no server](workspace.md#working-with-no-server)
and in a workspace of one, and needs the [local store](workspace.md#the-local-store). A stash never leaves it, and the [linked work trees](workspace.md#linked-work-trees) of a repository share one list. In a git
repository see [Stashing](git/stash-and-hunks.md#stashing).

```bash
pyn stash                          # staged and unstaged changes of tracked files
pyn stash push -u -m "half done"   # new files too, with a message
pyn stash list                     # stash@{0} is the newest
pyn stash show -p stash@{1}
pyn stash pop                      # put the newest back and drop it
```

## Saving

`pyn stash push` (or `pyn stash`) takes:

| Option | What it does |
| --- | --- |
| `<path>...` | Only the changes of these paths ([pathspecs](git/files.md#pathspecs)). With a bare `pyn stash`, put `--` before them. |
| `-u` | Untracked files too, which are then removed. Ignored files and the files of a repository inside this one stay. |
| `-k` | Keeps what is staged, in the staging area and on disk. |
| `-S`, `--staged` | Only what is staged. Where a file was edited again in the same lines, the stash is saved but the file is left as it was (exit `1`). |
| `-m <message>` | A message for the list. |
| `-q` | No output but errors; also on `pop`, `apply` and `drop`. |

Executable bits, links, binary files and deletions are saved like any other change (a link is saved as its target, see
[symbolic links](workspace.md#symbolic-links)). A stash is a commit in the local store, on
`refs/stash`, with the staging area and the untracked files as further parents, the way git writes it. It is written and
listed before any file changes, so a command that is interrupted loses nothing: what is gone from your files is in the stash.
A file that another program changes while the command runs is left alone, and the command stops and says so. Stashes never
expire with the [reflogs](workspace.md#the-reflog), unless `pyn reflog expire` is given an age.
A repository with no commit yet cannot stash (exit `1`). `-p` chooses hunks, which needs a git repository, and is refused (exit
`129`).

## Putting back

`pyn stash pop` puts a stash back and drops it, and `pyn stash apply` keeps it. Both take the newest, or the one named as
`stash@{<n>}` or `<n>`. The changes are merged with what was committed or staged since. They come back unstaged, new files
staged; `--index` also stages what was staged.

- **In the way.** A file the stash changes that has unstaged changes, or an untracked file where the stash has a new one, stops
  the command before anything changes.
- **A conflict.** A text file both sides changed gets conflict markers; of a binary file or a link your present version stays,
  and a file that one side deleted is left there. The rest is put back and staged, as in git, the entry stays on the list and
  the exit code is `1`. The conflicted files are unmerged, as in git: `pyn status` lists them, `pyn commit` is refused (exit
  `128`) and so are `stash` and `pop` (exit `1`, `<file>: needs merge`) until each is resolved with `pyn add` or `pyn rm`.
  The commit then has one parent. Then `pyn stash drop` the entry, or go back with `pyn reset --hard`.
- **Untracked files.** One that exists again is not overwritten: the rest is put back, the entry stays, and the exit code is
  `1`, as in git.

`pyn stash branch <name> [<stash>]` makes a branch at the commit the stash was made on and puts it back there, where it always
fits. `pyn stash drop [<stash>]` removes one entry and `pyn stash clear` all of them. `pyn stash show` takes the output
options of `pyn diff`, and `stash@{<n>}` names the stash wherever a commit is accepted.

## Exclusive files

An edit to an exclusive file needs its lock, wherever the edit sits. In a workspace of a server:

- A stash that would take in an exclusive file you changed without holding its lock is refused, and names the file. Lock it
  (`pyn lock <path>`), or stash the other files by name.
- After a stash the exclusive file is as it was committed, or as the [newer revision](workspace.md#working-in-a-workspace)
  your lock brought in, and you still hold the lock. The stash records the version the edit was made on.
- `pop`, `apply` and `branch` refuse to put back an exclusive file whose lock you no longer hold, also when it lapsed or
  somebody else has it. Nothing changes and the entry stays; lock the file and run the command again.
- When somebody published a newer revision in between, an exclusive file is a conflict, never merged or replaced.
- A new file needs no lock (one at a deleted path needs it to be pushed), as [elsewhere](enforcement.md#new-files-need-no-lock).

The server is asked only when an exclusive file is concerned, so stashing shared files works offline. With no server there
are no locks and none is checked.

## Autostash

`pyn rebase`, `pyn merge` and `pyn pull` take `--autostash`: uncommitted changes of tracked files are put aside first and come
back when the command is done, or when it is concluded or given up after a conflict. `rebase.autoStash` and `merge.autoStash`
in the git configuration turn it on (the first also for `pyn pull --rebase`), and `--no-autostash` overrides them.

The changes are on disk, named in `.pyn/local_only/state/autostash`, before any file changes. If they do not apply in the end
they become an ordinary entry, `stash@{0}: autostash`. If the command itself is cut off, or a file they go to was edited since
or cannot be written, they stay aside and `pyn status` says so: `pyn rebase --abort` puts them back, also after a merge or a
pull, and `pyn rebase --quit` moves them to the list. Other commands that could bury them wait until then.

An exclusive file you changed without holding its lock stops `--autostash` as it stops a stash.

## Differences from git

- The unmerged files are recorded apart from a merge, so there is no merge to conclude or abort; `pyn reset --hard` or
  `--mixed` clears them.
  As in git, `pyn commit -a` takes the markers in.
- Two names that differ only in how an accent is written could not be written back: such a stash is refused (exit `1`) before
  anything changes. Ignore one of the files or name the others.
- While a merge, or a rebase or pull that stopped in a conflict, is not concluded, `push`, `pop` and `apply` are refused (exit `128`).
- Conflict markers show the common base too (`|||||||`), as after every merge in a pyn workspace.
- A folder with untracked files in the place of a tracked file, or a file in the place of a folder that the stash writes to,
  stops the command before anything changes. Git deletes such a folder, or puts one of the two back under another name.
- When `pop` or `apply` is refused because of a local change, nothing is put back; git still puts the untracked files back.
- `--index` merges what was staged; git gives up when the same change is staged already.
- `pyn stash branch` is refused before the branch is made when a local change is where the stash goes; git makes the branch
  and fails then.
- A name that matches no file with `-u` is refused before the stash is saved, not after.
- A file taken out of the staging area by `pyn rm --cached` comes back on disk with the stash.
- `--staged` with paths stashes the staged changes of those paths and leaves the rest alone.
- A file renamed since the stash was made is not followed; the change is a conflict with the deleted file.
- `-a`, `stash save`, and options for `stash list` are not there; `stash create` and `stash store` need a git repository.
- `pyn convert --home git` refuses while there are stashes, which it does not carry over.
