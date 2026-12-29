---
title: "Tags and signing"
description: "Tags, signing and verifying signatures on a git home."
audience: user
---

# Tags and signing

Part of [Git compatibility](../git-compatibility.md). Tags, signing and verifying signatures on a git home.

## Tags

`tag` lists `refs/tags` sorted (`-l <pattern>` filters). `tag <name> [<object>]` writes a lightweight tag at `HEAD` or the object
(a tag name tags the tag object itself); `-a`, or just `-m`, writes an annotated tag: a tag object with the tagger from
`GIT_COMMITTER_*` or `user.name` and `user.email` (an error without them), the object's type, and the cleaned message, byte for
byte as git writes it. There is no editor, so `-a` needs `-m`. `-f` replaces a tag (`Updated tag '<name>' (was <id>)`), `-d` deletes
(`Deleted tag '<name>' (was <id>)`). `-s`, `-u <keyid>`, `--no-sign` and `tag.gpgsign` sign an annotated tag (see [Signing](#signing)). Tags get no reflog unless `core.logAllRefUpdates=always`. As in git, `-a`, `-m`, `-f`, `-s` and `-u` need a tag name and are a usage error (`129`) when listing or with `-d`, and `-l` with `-d` is too; `-d` with no name does nothing.

On a pyn server workspace with `local_store` on, `pyn tag` has the same create, list (`-l`), `-a`/`-m`, `-f` and `-d` forms, with the
tag refs kept in the local store (`refs/tags/` there). The tagger is the signed-in account with the same email as a [local commit](../workspace.md#local-commits), `HEAD` is
the workspace branch's local tip, and the commit is `HEAD~N`, a hash or another tag. `pyn push origin <tag>` and `pyn push --tags` publish tags,
and `pyn fetch`, `pull` and `clone` bring them down; see [server tags](../branches.md#tags) for how that differs from git (a
workspace without the store works on the server's tags directly). `pyn show`, `pyn diff` and `pyn log` accept a tag name
wherever they take a commit (`log v1..v2`, `log v1~2`, `log ^v1 HEAD`). Signing (`-s`, `-u`) needs a git home.

## Signing

pyn makes the signature by running the configured external program, as git does; pyn never links a crypto library and does not
need git installed. It writes the signature as git encodes it, so the object ids agree with git's for the same signature bytes.
A pyn server checks SSH signatures of pushed commits itself, against the keys accounts registered: see
[signed commits](../commits.md#signed-commits).

- `gpg.format` is `openpgp` (default), `x509` or `ssh`; any other value stops with exit `128`. The program is `gpg.openpgp.program`
  then `gpg.program` (default `gpg`) for openpgp, `gpg.x509.program` (default `gpgsm`), or `gpg.ssh.program` (default `ssh-keygen`).
- The key is the `-S<keyid>` or `-u` value, else `user.signingkey`. For openpgp and x509 with neither, it is the committer
  (tagger) `Name <email>`.
- openpgp and x509 run `<program> --status-fd=2 -bsau <key>` with the object on standard input; the signature is standard output,
  and the run counts only if it exits `0` and reports `[GNUPG:] SIG_CREATED` on standard error.
- ssh runs `<program> -Y sign -n git -f <keyfile> <buffer>` and reads `<buffer>.sig`. `user.signingkey` is a private key file
  (`~/` is expanded) or a literal public key (`ssh-...` or `key::...`), signed through ssh-agent with `-U`. Without
  `user.signingkey`, the first line `gpg.ssh.defaultKeyCommand` prints (run with `sh -c`) is the key, as git takes it; a
  command that fails or prints nothing stops signing.
- A commit carries the signature as a `gpgsig` header (`gpgsig-sha256` in a SHA-256 repository) after the other headers, folded
  with a leading space on each continuation line; it signs the commit as it would be without that header. `--amend` signs anew
  (or not) and drops the old signature. A tag carries its signature appended to the message.
- `tag.gpgsign` makes every tag annotated and signed, so it needs `-m`. If the signer fails or is missing, nothing is written
  and the exit status is `128`.

The other commands that create commits sign them the same way and through the same signer:

- `merge` signs the merge commit, `cherry-pick` and `revert` each commit they make, `rebase` (also `-i` and `--rebase-merges`)
  each commit it replays, rewords or merges, and `pull` passes `-S` and `--no-gpg-sign` to its merge or its rebase. A
  commit a rebase or cherry-pick fast-forwards over is reused, not signed again, as in git.
- `-S[<keyid>]`, `--gpg-sign[=<keyid>]` and `--no-gpg-sign` (the last of the two wins) are accepted on all of them and win over
  `commit.gpgsign`, which signs them when set. There is no `rebase.gpgSign` or `merge.gpgSign`, as in git. A stopped
  cherry-pick, revert or rebase keeps the flag (`sequencer/opts`, `gpg_sign_opt`) for `--continue`, so the commits made after the
  conflict are signed too; `pyn commit` and `pyn merge --continue` take their own flags. A pyn server workspace refuses the flags.
- `stash` commits and the empty commit a `rebase --root` builds on are not signed, as in git.
- A signer that fails, or a bad `gpg.format`, writes no commit. The branch does not move and the command stops with `128`,
  leaving a merge, cherry-pick, revert or rebase stopped where it can be retried: `MERGE_HEAD` (merge), `CHERRY_PICK_HEAD` or
  `REVERT_HEAD`, or the failed pick first in the rebase sheet, as git does. Fix the signer and run `pyn commit`,
  `--continue` or the command again.

### Verifying

`verify-commit`, `verify-tag`, `log --show-signature` and `show --show-signature` check a signature by running the same
program as git does, so pyn still links no crypto library. The signature's own text picks the format. A signature
in none of the known formats runs no program and is fatal (`128`), as in git.

- openpgp and x509 run `<program> --keyid-format=long --status-fd=1 --verify <sigfile> -` with the signed object on standard
  input. A signature is good when the program exits `0` and reports `GOODSIG`, and the `TRUST_` level it reports reaches
  `gpg.minTrustLevel` (default `undefined`, so any). `BADSIG`, `ERRSIG`, `EXPSIG`, `EXPKEYSIG` and `REVKEYSIG` are not good.
- ssh needs `gpg.ssh.allowedSignersFile`; without it the check reports the error and fails. pyn runs `ssh-keygen -Y
  find-principals`, then `-Y verify -n git -I <principal>` (with `gpg.ssh.revocationFile` as `-r`) for each principal until one
  holds, passing the commit or tag time as `-Overify-time`, so a signer's `valid-after` and `valid-before` apply at that
  time. With no principal the key is checked by `-Y check-novalidate` and the signature is reported but not good.
- `verify-commit` and `verify-tag` print the program's report on standard error (`--raw` prints the gpg status lines
  instead, `-v` prints the signed object on standard output first) and exit `1` if any named object is unsigned, not good,
  missing, or of the wrong type (`verify-commit v1` on an annotated tag fails, as in git); no name is a usage error (`129`).
  A verifier that cannot be run counts as not good.
- `log` and `show` print the report on standard output right after the `commit` line, nothing for an unsigned commit, and
  `No signature` when an ssh check could not be made. A bad signature does not change their exit status.
- The program's own wording is passed through, so reports differ from git's wherever the installed gpg or ssh-keygen does;
  the tests compare exit status and what the report says, not its bytes. The report is not colored.
