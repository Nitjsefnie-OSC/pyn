//! Local commits on the store of a workspace with `local_store` on: the commit is recorded in the store as git
//! encodes it and is not sent to the server.

use std::collections::{BTreeMap, HashSet, VecDeque};

use anyhow::{Context, Result, bail};
use pyn_git::Expect;
use pyn_gitwork::{Entry, Pathspec};
use pyn_object::{
    Commit, FileMode, Kind, ObjectId, RESTORED_FROM, Signature, hash_object, parse_restored,
};
use pyn_proto as api;

use crate::backend::Backend;
use crate::git_home::clean_message;
use crate::local_refs::Reason;
use crate::local_store::{
    ALGORITHM, Files, LocalStore, build_trees, file_mode, refuse_linked_pyn_file,
    refuse_local_state,
};
use crate::policy::Policy;
use crate::restore_notes::{self, Header};
use crate::workspace::{Settings, Workspace};

/// A staged change: the new mode and content of a path, or `None` for its removal.
pub struct Staged {
    pub path: String,
    pub content: Option<(api::FileMode, Vec<u8>)>,
}

pub struct Made {
    pub id: ObjectId,
    pub root: bool,
    pub changed: usize,
}

/// Local commits the server lacks, and the paths they changed.
#[derive(Default)]
pub struct Unpublished {
    pub ahead: usize,
    pub paths: BTreeMap<String, Change>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Added,
    Modified,
    Deleted,
}

impl Change {
    pub fn word(self) -> &'static str {
        match self {
            Change::Added => "added",
            Change::Modified => "modified",
            Change::Deleted => "deleted",
        }
    }
}

fn local_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

/// The reflog message of a commit: what made it and the first line of its message.
pub(crate) fn logged(action: &str, message: &[u8]) -> String {
    let text = String::from_utf8_lossy(message);
    format!("{action}: {}", text.lines().next().unwrap_or_default())
}

fn clean(text: &str) -> Vec<u8> {
    text.chars()
        .filter(|c| !matches!(c, '<' | '>' | '\n' | '\0'))
        .collect::<String>()
        .trim()
        .as_bytes()
        .to_vec()
}

/// The local commit identity at the current time: the account's name with the `email` setting, the server's commit
/// email or the `.invalid` placeholder; with no server, git's `user.name` and `user.email`.
pub fn signature(backend: &dyn Backend, ws: Option<&Workspace>) -> Result<Signature> {
    if let Some(store) = ws.and_then(LocalStore::open).filter(LocalStore::standalone) {
        return configured(&store, "committer");
    }
    let (user, server_email) = backend.commit_identity()?;
    let setting = ws.and_then(|w| w.settings().email).or_else(|| {
        crate::userconfig::path()
            .ok()
            .and_then(|p| Settings::load(&p).ok())
            .and_then(|s| s.email)
    });
    Ok(signature_of(
        &user,
        setting.or(server_email).as_deref(),
        chrono::Utc::now().timestamp(),
    ))
}

/// Who authors a new commit made by `who`: the same person, unless the repository has no server and the environment or
/// configuration names another author.
pub fn author(store: &LocalStore, who: &Signature) -> Result<Signature> {
    match store.standalone() {
        true => configured(store, "author"),
        false => Ok(who.clone()),
    }
}

/// The author of a new commit made by `who`, with `--author` and `--date` applied: a whole `--author` needs no other.
pub fn author_given(
    store: &LocalStore,
    who: &Signature,
    flags: &crate::git_home::GitCommitArgs,
) -> Result<Signature> {
    let base = match flags.author_flag() {
        Some("--author") if store.standalone() => {
            let (time, offset_minutes) = crate::git_home::identity_date("author")?;
            Signature {
                time,
                offset_minutes,
                ..who.clone()
            }
        }
        _ => author(store, who)?,
    };
    flags.server_author(&base)
}

/// Fails in a repository with no server that does not know who commits or who authors; others ask their server later.
pub fn require_identity(store: &LocalStore) -> Result<()> {
    if store.standalone() {
        configured(store, "committer")?;
        configured(store, "author")?;
    }
    Ok(())
}

fn configured(store: &LocalStore, role: &str) -> Result<Signature> {
    let config = crate::git_home::effective_store(&store.config_file())?;
    crate::git_home::identity_in(&config, role)?.context(
        "pyn does not know who you are; set your name and email with `pyn config --global user.name \"Your Name\"` and \
         `pyn config --global user.email you@example.com` (without --global for this repository only)",
    )
}

pub(crate) fn signature_of(user: &str, email: Option<&str>, time: i64) -> Signature {
    let name = clean(user);
    let email = match email.map(clean).filter(|e| !e.is_empty()) {
        Some(e) => e,
        None => [name.as_slice(), b"@pyn.invalid"].concat(),
    };
    Signature {
        name: if name.is_empty() {
            b"unknown".to_vec()
        } else {
            name
        },
        email,
        time,
        offset_minutes: chrono::Local::now().offset().local_minus_utc() / 60,
    }
}

impl LocalStore {
    /// The local branch's tip, if it has one.
    pub fn tip(&self, branch: &str) -> Result<Option<ObjectId>> {
        match self.repo().refs().resolve(&local_ref(branch))? {
            None => self.renaming_tip(branch),
            found => Ok(found),
        }
    }

    /// The tip of the server branch the local branch follows as of the last fetch; for a branch that follows none, the
    /// newest commit of it the server has.
    pub(crate) fn published(&self, branch: &str) -> Result<Option<ObjectId>> {
        self.published_or_base(branch)
    }

    /// What the unpublished commits are measured from: the published tip, or with the upstream gone, what the server's
    /// other branches hold.
    pub(crate) fn compared_to(&self, branch: &str) -> Result<Option<ObjectId>> {
        match self.published(branch)? {
            None => self.newest_on_server(branch),
            published => Ok(published),
        }
    }

    /// The files of the local branch's tip with the mode its policy file gives each; no locks, no revisions.
    pub(crate) fn files_at_tip(&self, branch: &str) -> Result<Vec<api::FileEntry>> {
        let tree = self.tree_of(self.tip(branch)?)?;
        let files = self
            .repo()
            .flatten_work(tree.as_ref(), &Pathspec::default())?;
        let policy = files
            .get(crate::policy::POLICY_PATH.as_bytes())
            .and_then(|e| {
                let blob = self.repo().blob(&e.id).ok()?;
                crate::policy::Policy::parse(&String::from_utf8_lossy(&blob))
            })
            .unwrap_or_else(crate::policy::Policy::shared);
        let entries = files.into_iter().filter_map(|(path, e)| {
            let file_mode = match e.mode {
                FileMode::Regular => api::FileMode::Regular,
                FileMode::Executable => api::FileMode::Executable,
                FileMode::Symlink => api::FileMode::Symlink,
                FileMode::Tree | FileMode::Gitlink => return None,
            };
            let path = String::from_utf8_lossy(&path).into_owned();
            Some(api::FileEntry {
                mode: policy.mode_for(&path),
                path,
                revision: None,
                content: None,
                file_mode,
                lock: None,
            })
        });
        Ok(crate::local_store::without_local_state(
            entries.collect(),
            |e| (&e.path, e.file_mode),
        ))
    }

    /// The policy file at the tip of the local branch; none when the file does not parse.
    pub(crate) fn policy_at_tip(&self, branch: &str) -> Result<Option<crate::policy::Policy>> {
        let tree = self.tree_of(self.tip(branch)?)?;
        let files = self
            .repo()
            .flatten_work(tree.as_ref(), &Pathspec::default())?;
        Ok(match files.get(crate::policy::POLICY_PATH.as_bytes()) {
            Some(e) => self
                .repo()
                .blob(&e.id)
                .ok()
                .and_then(|b| crate::policy::Policy::parse(&String::from_utf8_lossy(&b))),
            None => Some(crate::policy::Policy::none()),
        })
    }

    /// The policy that gives a file the server does not list its mode when two sides are joined, from the policy file
    /// (a blob id) of `ours` and of `theirs`: ours decides, and with one only in theirs every such file is exclusive.
    /// When neither has one, the server's policy for such commits (`unfiled`) decides, and with no server the file is
    /// shared. `None`, which leaves it exclusive, when the policy cannot be read.
    pub(crate) fn unlisted_policy(
        &self,
        backend: &dyn Backend,
        (ours, theirs): (Option<ObjectId>, Option<ObjectId>),
        unfiled: impl FnOnce() -> Result<Option<Policy>>,
    ) -> Result<Option<Policy>> {
        Ok(match (ours, theirs) {
            (Some(file), _) => self
                .blob(backend, &file.to_hex())
                .ok()
                .and_then(|b| Policy::parse(&String::from_utf8_lossy(&b))),
            (None, Some(_)) => Some(Policy::none()),
            (None, None) if self.standalone() => Some(Policy::shared()),
            (None, None) => unfiled()?,
        })
    }

    /// The policy file at the tip of the local branch; none when there is no file or it does not parse.
    pub(crate) fn declared_policy_at_tip(
        &self,
        branch: &str,
    ) -> Result<Option<crate::policy::Policy>> {
        let tree = self.tree_of(self.tip(branch)?)?;
        let files = self
            .repo()
            .flatten_work(tree.as_ref(), &Pathspec::default())?;
        Ok(files
            .get(crate::policy::POLICY_PATH.as_bytes())
            .and_then(|e| {
                let blob = self.repo().blob(&e.id).ok()?;
                crate::policy::Policy::parse(&String::from_utf8_lossy(&blob))
            }))
    }

    /// Points the local branch at `to`, if it still is at `from`, recorded as `reason`.
    pub(crate) fn move_tip(
        &self,
        branch: &str,
        from: ObjectId,
        to: ObjectId,
        reason: Reason,
    ) -> Result<()> {
        // Writing a ref where it already is would end the fast-forward noted for it (`forwarded`).
        if from == to && local_ref(branch) == pyn_gitwork::DETACHED_REF && !reason.chained {
            return Ok(());
        }
        if from == to {
            return self.log_head(&reason);
        }
        self.move_branch((branch, "resetting"), Expect::Id(from), &to, reason)
    }

    /// Records the staged changes as one commit on the local branch; `None` when they change nothing and that is not
    /// allowed.
    /// `before_move` gets the written commit while the branch is still where it was.
    pub fn commit_staged(
        &self,
        branch: &str,
        staged: &[Staged],
        message: &str,
        author: &Signature,
        who: &Signature,
        (headers, allow_empty, before_move): (
            Vec<Header>,
            bool,
            impl FnOnce(&ObjectId) -> Result<()>,
        ),
    ) -> Result<Option<Made>> {
        let parent = self.tip(branch)?;
        let parent_tree = self.tree_of(parent)?;
        let action = match parent {
            Some(_) => "commit",
            None => "commit (initial)",
        };
        self.record(
            (branch, action),
            parent,
            (parent_tree, parent_tree, allow_empty),
            staged,
            |tree| Commit {
                tree,
                parents: parent.into_iter().collect(),
                author: author.clone(),
                committer: who.clone(),
                extra_headers: headers,
                message: clean_message(&[message.to_string()]),
            },
            before_move,
        )
    }

    /// Replaces the unpublished tip `tip` with a commit of its tree and `staged` on the same parents, keeping its
    /// headers but its signature; `None` when the result changes nothing against the first parent.
    pub fn amend_tip(
        &self,
        branch: &str,
        tip: ObjectId,
        staged: &[Staged],
        message: &str,
        (author, who): (&Signature, &Signature),
        (headers, allow_empty, before_move): (
            Vec<Header>,
            bool,
            impl FnOnce(&ObjectId) -> Result<()>,
        ),
    ) -> Result<Option<Made>> {
        let old = self.repo().commit(&tip)?;
        let parent_tree = self.tree_of(old.parents.first().copied())?;
        self.record(
            (branch, "commit (amend)"),
            Some(tip),
            (Some(old.tree), parent_tree, allow_empty),
            staged,
            |tree| {
                let mut kept: Vec<Header> = old
                    .extra_headers
                    .iter()
                    .filter(|(k, _)| {
                        k.as_slice() != b"gpgsig"
                            && k.as_slice() != b"gpgsig-sha256"
                            && k.as_slice() != RESTORED_FROM
                    })
                    .cloned()
                    .collect();
                // What was staged now wins over what the amended commit restored.
                let mut restores = headers;
                restores.extend(
                    restore_notes::carried(
                        self,
                        &old.extra_headers,
                        (tree, parent_tree),
                        Some(old.tree),
                    )
                    .unwrap_or_default(),
                );
                let mut named = HashSet::new();
                restores.retain(|(_, value)| {
                    parse_restored(value).is_ok_and(|(path, _)| named.insert(path))
                });
                kept.extend(restores);
                Commit {
                    tree,
                    parents: old.parents.clone(),
                    author: author.clone(),
                    committer: who.clone(),
                    extra_headers: kept,
                    message: clean_message(&[message.to_string()]),
                }
            },
            before_move,
        )
    }

    /// Writes the commit `make` builds on the tree `base` plus `staged` and moves the branch to it from `from`; `None`
    /// when that tree equals `parent_tree` (or is empty with no parent), the commit merges nothing and `allow_empty` is off. The reflog calls
    /// it `action`.
    fn record(
        &self,
        (branch, action): (&str, &str),
        from: Option<ObjectId>,
        (base, parent_tree, allow_empty): (Option<ObjectId>, Option<ObjectId>, bool),
        staged: &[Staged],
        make: impl FnOnce(ObjectId) -> Commit,
        before_move: impl FnOnce(&ObjectId) -> Result<()>,
    ) -> Result<Option<Made>> {
        let repo = self.repo();
        let mut files: Files = repo.flatten(base.as_ref(), &Pathspec::default())?;
        let objects = repo.objects();
        check_policy(staged)?;
        let bodies: Vec<&[u8]> = staged
            .iter()
            .filter_map(|s| s.content.as_ref().map(|(_, bytes)| bytes.as_slice()))
            .collect();
        let mut ids = objects.write_all(Kind::Blob, &bodies)?.into_iter();
        for s in staged {
            let path = s.path.clone().into_bytes();
            match &s.content {
                Some((mode, _)) => {
                    let id = ids.next().context("a staged file was not written")?;
                    let entry = Entry {
                        mode: file_mode(*mode),
                        id,
                    };
                    if files.get(&path) != Some(&entry) {
                        refuse_local_state([&path])?;
                        refuse_linked_pyn_file(&path, entry.mode == FileMode::Symlink)?;
                    }
                    files.insert(path, entry);
                }
                None => {
                    files.remove(&path);
                }
            }
        }
        let (tree, trees) = build_trees(&files)?;
        let record = make(tree);
        if !allow_empty
            && record.parents.len() < 2
            && (parent_tree == Some(tree) || (parent_tree.is_none() && files.is_empty()))
        {
            return Ok(None);
        }
        for (id, body) in trees {
            let written = objects.write(Kind::Tree, &body)?;
            debug_assert_eq!(written, id);
        }
        let body = record.encode(ALGORITHM)?;
        let id = hash_object(ALGORITHM, Kind::Commit, &body)?;
        objects.write(Kind::Commit, &body)?;
        before_move(&id)?;
        let expect = from.map_or(Expect::Absent, Expect::Id);
        let reason = Reason::new(&id, &logged(action, &record.message));
        self.move_branch((branch, "committing"), expect, &id, reason)?;
        let changed = repo
            .diff_trees(parent_tree.as_ref(), Some(&tree), &Pathspec::default())?
            .len();
        Ok(Some(Made {
            id,
            root: record.parents.is_empty(),
            changed,
        }))
    }

    /// The local commits the server's tip does not have, and the paths whose content they changed in all.
    pub fn unpublished(&self, branch: &str) -> Result<Unpublished> {
        match self.tip(branch)? {
            Some(tip) => self.unpublished_at(branch, tip),
            None => Ok(Unpublished::default()),
        }
    }

    /// [`Self::unpublished`] with the branch at `tip`.
    pub(crate) fn unpublished_at(&self, branch: &str, tip: ObjectId) -> Result<Unpublished> {
        let repo = self.repo();
        let published = self.compared_to(branch)?;
        if Some(tip) == published {
            return Ok(Unpublished::default());
        }
        let mut known = HashSet::new();
        let mut queue: VecDeque<ObjectId> = published.into_iter().collect();
        while let Some(id) = queue.pop_front() {
            if known.insert(id) {
                queue.extend(repo.commit(&id)?.parents);
            }
        }
        let (mut ahead, mut at) = (0, Some(tip));
        let mut base = None;
        while let Some(id) = at {
            if known.contains(&id) {
                base = Some(id);
                break;
            }
            ahead += 1;
            at = repo.commit(&id)?.parents.first().copied();
        }
        if ahead == 0 {
            return Ok(Unpublished::default());
        }
        // A merge that took the server's commits leaves the server's tip as the reference, not the old base.
        if let Some(p) = published
            && self.ancestors(Some(tip))?.contains(&p)
        {
            base = Some(p);
        }
        let tree_of = |id: Option<ObjectId>| -> Result<Option<ObjectId>> {
            Ok(match id {
                Some(id) => Some(repo.commit(&id)?.tree),
                None => None,
            })
        };
        let changes = repo.diff_trees(
            tree_of(base)?.as_ref(),
            tree_of(Some(tip))?.as_ref(),
            &Pathspec::default(),
        )?;
        let paths = changes
            .iter()
            .map(|c| {
                let change = match (&c.old, &c.new) {
                    (None, _) => Change::Added,
                    (_, None) => Change::Deleted,
                    _ => Change::Modified,
                };
                (String::from_utf8_lossy(&c.path).into_owned(), change)
            })
            .collect();
        Ok(Unpublished { ahead, paths })
    }
}

/// Refuses a staged `.pyn/pyn.toml` that does not parse, before the server would at push.
fn check_policy(staged: &[Staged]) -> Result<()> {
    for s in staged
        .iter()
        .filter(|s| s.path == crate::policy::POLICY_PATH)
    {
        if let Some((_, bytes)) = &s.content
            && let Err(why) = crate::policy::Policy::check(&String::from_utf8_lossy(bytes))
        {
            bail!(
                "{} is not a valid policy, so nothing was committed: {why}",
                s.path
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signature_takes_the_email_given_else_the_placeholder() {
        let s = signature_of("al<i>ce\n", None, 0);
        assert_eq!(s.name, b"alice");
        assert_eq!(s.email, b"alice@pyn.invalid");
        assert_eq!(signature_of("<>", None, 0).name, b"unknown");
        let s = signature_of("alice", Some("u1+alice@users.noreply.example.org"), 0);
        assert_eq!(s.email, b"u1+alice@users.noreply.example.org");
    }

    #[test]
    fn changes_are_named_for_status() {
        assert_eq!(Change::Added.word(), "added");
        assert_eq!(Change::Deleted.word(), "deleted");
    }
}
