//! Local branches and their upstreams in the store of a workspace with `local_store` on, as git keeps them: `refs/heads`
//! are independent of the remote-tracking refs, and `branch.<name>.remote` and `.merge` say which remote branch a local
//! one follows.

use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use pyn_git::{ConfigFile, Expect};
use pyn_gitwork::DETACHED_REF;
use pyn_object::{Kind, ObjectId, hash_object};

use crate::local_refs::Reason;
use crate::local_store::{ALGORITHM, LocalStore};
use crate::snapshot::short;
use crate::workspace::Workspace;

const REMOTE: &str = "origin";
pub(crate) const HEADS: &str = "refs/heads/";
/// The local ref that holds a detached HEAD's commit; it is not a branch and no user branch may take the name.
pub(crate) const DETACHED: &str = "HEAD";
const REMOTES: &str = "refs/remotes/origin/";

/// Where a rename keeps the commit while neither name has it, and the log for the new name; outside `refs/heads/`, so no
/// branch is called that.
pub(crate) const RENAMING: &str = "refs/renaming/";

/// The last fetched tips of the server's branches deleted from here or made again without them, by their repository
/// ([`deleted_refs`]) and their id: that repository keeps their commits.
pub(crate) const DELETED: &str = "refs/deleted/";

static CONNECTED: OnceLock<String> = OnceLock::new();

/// Names the server's address and the repository of this run, whether they come from a setting, the environment or a flag.
pub fn set_connected(server: &str, repo: &str) {
    let _ = CONNECTED.set(format!("{server}/{repo}"));
}

/// Where such tips of the repository of this run are kept; what another one has says nothing about it.
pub(crate) fn deleted_refs() -> Result<Option<String>> {
    let Some(address) = CONNECTED.get() else {
        return Ok(None);
    };
    let key = hash_object(ALGORITHM, Kind::Blob, address.as_bytes())?;
    Ok(Some(format!("{DELETED}{key}/")))
}

/// How long a rename waits for another one.
const RENAME_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) enum Attempt {
    Held,
    Busy,
    /// The disk has no file locks, so renames cannot be told apart; go on without, as git's ref locks do.
    Unsupported,
}

pub(crate) fn attempt(tried: Result<(), std::fs::TryLockError>) -> std::io::Result<Attempt> {
    match tried {
        Ok(()) => Ok(Attempt::Held),
        Err(std::fs::TryLockError::WouldBlock) => Ok(Attempt::Busy),
        Err(std::fs::TryLockError::Error(e)) if no_locks(&e) => Ok(Attempt::Unsupported),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether the disk has no file locks at all.
pub(crate) fn no_locks(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::Unsupported || e.raw_os_error() == Some(ENOLCK)
}

#[cfg(target_os = "linux")]
const ENOLCK: i32 = 37;
#[cfg(target_os = "macos")]
const ENOLCK: i32 = 77;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const ENOLCK: i32 = -1;

/// Whether the detached HEAD's ref takes the name, or a folder of it, on a disk that ignores case.
fn reserved(name: &str) -> bool {
    let first = name.split('/').next().unwrap_or(name);
    first.eq_ignore_ascii_case(DETACHED)
}

/// Refuses a name that no local pyn branch can have.
pub(crate) fn check_branch_name(name: &str) -> Result<()> {
    if name.starts_with('-')
        || reserved(name)
        || pyn_git::check_ref_name(&format!("{HEADS}{name}")).is_err()
    {
        bail!("'{name}' is not a valid branch name");
    }
    Ok(())
}

fn upstream_in(config: &ConfigFile, branch: &str) -> Option<String> {
    let remote = config.values("branch", Some(branch), "remote");
    let merge = config.values("branch", Some(branch), "merge");
    match (remote.last(), merge.last()) {
        (Some(r), Some(m)) if r == REMOTE => m.strip_prefix(HEADS).map(str::to_owned),
        _ => None,
    }
}

/// Makes the branch follow the server's `upstream`, or nothing.
fn follow(config: &mut ConfigFile, branch: &str, upstream: Option<&str>) -> Result<()> {
    config.remove_section("branch", Some(branch));
    if let Some(up) = upstream {
        config.set("branch", Some(branch), "remote", REMOTE)?;
        config.set("branch", Some(branch), "merge", &format!("{HEADS}{up}"))?;
    }
    Ok(())
}

/// Whether two branch names are one file, on a disk that ignores case (`folds`) or not.
pub(crate) fn same_branch(a: &str, b: &str, folds: bool) -> bool {
    a == b || (folds && a.to_lowercase() == b.to_lowercase())
}

/// Whether one of two names is a folder that the other is in, so that only one of them can exist.
fn nests(a: &str, b: &str) -> bool {
    let inside = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'));
    inside(a, b) || inside(b, a)
}

/// The lock of a rename; what this process does under it does not wait for it again.
pub(crate) struct RenameLock<'a> {
    store: &'a LocalStore,
    _file: std::fs::File,
}

impl<'a> RenameLock<'a> {
    fn new(store: &'a LocalStore, file: std::fs::File) -> Self {
        store.recorder.renaming.store(true, Ordering::SeqCst);
        Self { store, _file: file }
    }
}

impl Drop for RenameLock<'_> {
    fn drop(&mut self) {
        self.store.recorder.renaming.store(false, Ordering::SeqCst);
    }
}

impl LocalStore {
    pub(crate) fn config_file(&self) -> std::path::PathBuf {
        self.repo().git().common_dir().join("config")
    }

    /// The server branch a local branch follows.
    pub fn upstream(&self, branch: &str) -> Result<Option<String>> {
        Ok(upstream_in(&ConfigFile::read(&self.config_file())?, branch))
    }

    pub fn set_upstream(&self, branch: &str, upstream: Option<&str>) -> Result<()> {
        let mut config = ConfigFile::lock(&self.config_file())?;
        follow(&mut config, branch, upstream)?;
        Ok(config.save()?)
    }

    /// Gives `new` the upstream of `old`, which loses it.
    fn move_upstream(&self, old: &str, new: &str) -> Result<()> {
        let mut config = ConfigFile::lock(&self.config_file())?;
        let upstream = upstream_in(&config, old);
        follow(&mut config, new, upstream.as_deref())?;
        follow(&mut config, old, None)?;
        Ok(config.save()?)
    }

    /// Stores made before local branches were independent follow the server branch of the same name.
    pub(crate) fn adopt_upstreams(&self) -> Result<()> {
        let path = self.config_file();
        let adopted = |config: &ConfigFile| !config.values("pyn", None, "upstreams").is_empty();
        if adopted(&ConfigFile::read(&path)?) {
            return Ok(());
        }
        let mut config = ConfigFile::lock(&path)?;
        if adopted(&config) {
            return Ok(());
        }
        let refs = self.repo().refs();
        for (name, _) in self.heads()? {
            if refs.resolve(&format!("{REMOTES}{name}"))?.is_some() {
                follow(&mut config, &name, Some(&name))?;
            }
        }
        config.set("pyn", None, "upstreams", "true")?;
        Ok(config.save()?)
    }

    /// The local branches and their tips, by name; a branch between the two names of a rename is listed under the old.
    pub fn heads(&self) -> Result<Vec<(String, ObjectId)>> {
        let mut heads: Vec<(String, ObjectId)> = self
            .repo()
            .refs()
            .list(HEADS)?
            .into_iter()
            .filter_map(|(n, id)| Some((n.strip_prefix(HEADS)?.to_owned(), id)))
            .filter(|(n, _)| n != DETACHED)
            .collect();
        for (name, id) in self.renaming()? {
            if !heads
                .iter()
                .any(|(n, _)| same_branch(n, &name, true) || nests(n, &name))
            {
                heads.push((name, id));
            }
        }
        heads.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(heads)
    }

    /// The branches whose rename is between its two names, running or killed there.
    fn renaming(&self) -> Result<Vec<(String, ObjectId)>> {
        if !self.repo().git().common_dir().join(RENAMING).is_dir() {
            return Ok(Vec::new());
        }
        let steps = self.repo().refs().list(RENAMING)?.into_iter();
        Ok(steps
            .filter_map(|(n, id)| Some((n.strip_prefix(RENAMING)?.to_owned(), id)))
            .collect())
    }

    /// The name the branch `name` is listed under: its own, or the new one of a rename that was cut off.
    pub(crate) fn listed_as(&self, name: &str) -> Result<String> {
        let heads = self.heads()?;
        if heads.iter().any(|(n, _)| n == name) || self.renaming_tip(name)?.is_none() {
            return Ok(name.to_owned());
        }
        let found = heads
            .iter()
            .find(|(n, _)| same_branch(n, name, true) || nests(n, name));
        Ok(found.map_or_else(|| name.to_owned(), |(n, _)| n.clone()))
    }

    /// The tip of a branch that has no ref because its rename is between its two names.
    pub(crate) fn renaming_tip(&self, name: &str) -> Result<Option<ObjectId>> {
        let mut steps = self.renaming()?.into_iter();
        Ok(steps
            .find(|(n, _)| same_branch(n, name, true))
            .map(|(_, id)| id))
    }

    /// Whether a rename is between its two names, running or killed there.
    pub(crate) fn rename_pending(&self) -> Result<bool> {
        Ok(!self.renaming()?.is_empty())
    }

    fn rename_lock_file(&self) -> Result<std::fs::File> {
        let path = self.repo().git().common_dir().join("renaming.lock");
        std::fs::File::create(&path).with_context(|| format!("locking {}", path.display()))
    }

    /// Held by the process that renames; the system lets go of it when that process ends, however it ends. Says so when
    /// it waits, and gives up after a minute.
    pub(crate) fn rename_lock(&self) -> Result<RenameLock<'_>> {
        let file = self.rename_lock_file()?;
        let begun = std::time::Instant::now();
        let mut said = false;
        loop {
            match attempt(file.try_lock()).context("waiting for a branch rename")? {
                Attempt::Held | Attempt::Unsupported => break,
                Attempt::Busy => {}
            }
            if begun.elapsed() > RENAME_WAIT {
                bail!("another branch rename is still running; try again when it is done");
            }
            if !std::mem::replace(&mut said, true) {
                eprintln!("waiting for another branch rename to finish");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Ok(RenameLock::new(self, file))
    }

    /// [`LocalStore::rename_lock`] if nobody has it.
    pub(crate) fn try_rename_lock(&self) -> Result<Option<RenameLock<'_>>> {
        let file = self.rename_lock_file()?;
        Ok(match attempt(file.try_lock())? {
            Attempt::Busy => None,
            Attempt::Held | Attempt::Unsupported => Some(RenameLock::new(self, file)),
        })
    }

    /// The remote-tracking branches and their tips, by name without `origin/`.
    pub fn remote_heads(&self) -> Result<Vec<(String, ObjectId)>> {
        Ok(self
            .repo()
            .refs()
            .list(REMOTES)?
            .into_iter()
            .filter_map(|(n, id)| Some((n.strip_prefix(REMOTES)?.to_owned(), id)))
            .collect())
    }

    pub fn remote_tip(&self, name: &str) -> Result<Option<ObjectId>> {
        Ok(self.repo().refs().resolve(&format!("{REMOTES}{name}"))?)
    }

    /// Creates the branch at the commit `start` names, as its reflog says, and returns the name it is listed under: a
    /// disk that ignores case keeps the spelling of a folder it already has.
    pub fn create_branch(&self, name: &str, at: &ObjectId, start: &str) -> Result<String> {
        self.check_free(name)?;
        let why = format!("branch: Created from {start}");
        self.put_branch(name, Expect::Absent, at, Reason::new(at, &why))
    }

    /// [`LocalStore::create_branch`] for a branch that follows the server's `upstream`. The settings are locked first, so
    /// that a branch is not left without its upstream when they cannot be written; the rename lock comes first, so
    /// that waiting for a rename never holds the settings.
    pub fn create_following(
        &self,
        name: &str,
        at: &ObjectId,
        start: &str,
        upstream: &str,
    ) -> Result<String> {
        let _renames = match self.recorder.renaming.load(Ordering::SeqCst) {
            true => None,
            false => Some(self.rename_lock()?),
        };
        let mut config = ConfigFile::lock(&self.config_file())?;
        let listed = self.create_branch(name, at, start)?;
        follow(&mut config, &listed, Some(upstream))?;
        config.save()?;
        Ok(listed)
    }

    /// Refuses a name that no branch can have or that one has.
    fn check_free(&self, name: &str) -> Result<()> {
        self.check_name(name)?;
        if self
            .repo()
            .refs()
            .resolve(&format!("{HEADS}{name}"))?
            .is_some()
        {
            bail!("a branch named '{name}' already exists");
        }
        if let Some((other, _)) = self.heads()?.into_iter().find(|(n, _)| nests(n, name)) {
            bail!(
                "cannot lock ref '{HEADS}{name}': '{HEADS}{other}' exists; cannot create '{HEADS}{name}'"
            );
        }
        Ok(())
    }

    /// Points the branch at `at` if it is as `expect` says, and returns the name it is listed under.
    fn put_branch(
        &self,
        name: &str,
        expect: Expect,
        at: &ObjectId,
        reason: Reason,
    ) -> Result<String> {
        self.move_ref(&format!("{HEADS}{name}"), expect, at, reason)?;
        let listed = match self.exact_tip(name)? {
            Some(_) => None,
            None => self.holder(name, true)?,
        };
        Ok(listed.unwrap_or_else(|| name.to_owned()))
    }

    /// Brings back a branch whose rename was killed between its two names; waits for one that is still running.
    pub(crate) fn recover_renames(&self) -> Result<()> {
        if self.renaming()?.is_empty() && self.staged_logs()?.is_empty() {
            return Ok(());
        }
        let _lock = self.rename_lock()?;
        self.recover_locked()
    }

    /// [`LocalStore::recover_renames`] for a command that was not asked to: it leaves a rename that is running alone.
    pub(crate) fn recover_if_idle(&self) -> Result<()> {
        if !self.rename_pending()? && self.staged_logs()?.is_empty() {
            return Ok(());
        }
        // Without file locks a rename that is running cannot be told from one that was killed.
        let file = self.rename_lock_file()?;
        match file.try_lock() {
            Ok(()) => {
                let _lock = RenameLock::new(self, file);
                self.recover_locked()
            }
            Err(_) => Ok(()),
        }
    }

    fn recover_locked(&self) -> Result<()> {
        for (name, id) in self.renaming()? {
            let full = format!("{HEADS}{name}");
            let refs = self.repo().refs();
            if refs.resolve(&full)?.is_none() {
                let mut heads = self.heads()?.into_iter();
                if let Some((new, _)) = heads.find(|(n, _)| nests(n, &name)) {
                    self.finish_rename(&name, &new, &id)?;
                    continue;
                }
                self.put_branch(&name, Expect::Absent, &id, Reason::default())?;
            }
            if !refs.has_reflog(&full) {
                let listed = self.holder(&name, true)?;
                self.place_log(&name, listed.as_deref().unwrap_or(&name))?;
            }
            self.end_rename(&name)?;
        }
        for name in self.staged_logs()? {
            if !self.finish_over(&name)? {
                self.settle_log(&name)?;
            }
        }
        Ok(())
    }

    /// Finishes a rename over another branch that was cut off after the new ref was written: the old ref is still
    /// there at the same commit, and the new branch's log ends with the line of this rename.
    fn finish_over(&self, old: &str) -> Result<bool> {
        let refs = self.repo().refs();
        let Some(staged) = refs.read_reflog(&format!("{RENAMING}{old}"))?.pop() else {
            return Ok(false);
        };
        let prefix = format!("Branch: renamed {HEADS}{old} to {HEADS}");
        let Some(new) = staged.message.strip_prefix(&prefix) else {
            return Ok(false);
        };
        let (tip, new_full) = (staged.new, format!("{HEADS}{new}"));
        let ended = refs
            .read_reflog(&new_full)?
            .pop()
            .map(|l| (l.new, l.message));
        let here = refs.resolve(&format!("{HEADS}{old}"))? == Some(tip)
            && refs.resolve(&new_full)? == Some(tip);
        if !here || ended != Some((tip, staged.message.clone())) {
            return Ok(false);
        }
        self.delete_renamed(old, &tip)?;
        self.finish_rename(old, new, &tip)?;
        match std::fs::remove_file(self.repo().git().common_dir().join("renaming.undo")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(true),
        }
    }

    /// Drops what a rename of `old` keeps between the two names.
    fn end_rename(&self, old: &str) -> Result<()> {
        let refs = self.repo().refs();
        Ok(refs.delete(&format!("{RENAMING}{old}"), Expect::Any)?)
    }

    /// The tip of the local branch of exactly this name, also on a disk that finds it under another spelling.
    pub(crate) fn exact_tip(&self, name: &str) -> Result<Option<ObjectId>> {
        let heads = self.heads()?;
        Ok(heads.into_iter().find(|(n, _)| n == name).map(|(_, id)| id))
    }

    /// The branch whose ref is the file that `name` would be, if there is one.
    pub(crate) fn holder(&self, name: &str, folds: bool) -> Result<Option<String>> {
        let mut names = self.heads()?.into_iter().map(|(n, _)| n);
        Ok(names.find(|n| same_branch(n, name, folds)))
    }

    /// Whether `branch` has no commit yet in a repository with no server, so it exists only as the workspace's branch.
    pub(crate) fn unborn(&self, branch: &str) -> Result<bool> {
        Ok(self.standalone() && self.tip(branch)?.is_none())
    }

    /// Gives the workspace's branch, which has no commit yet, the name `name`.
    pub(crate) fn point_unborn(&self, ws: &Workspace, name: &str) -> Result<()> {
        let full = format!("{HEADS}{name}");
        self.check_name(name)?;
        if self.tip(name)?.is_some() {
            bail!("a branch named '{name}' already exists");
        }
        self.repo().refs().set_symbolic("HEAD", &full)?;
        crate::branch::record(ws, name)
    }

    /// Points the detached HEAD at `at`; `why` is recorded when HEAD is detached already.
    pub(crate) fn set_detached(&self, at: &ObjectId, why: &str) -> Result<()> {
        self.move_ref(DETACHED_REF, Expect::Any, at, Reason::new(at, why))
    }

    /// Drops the detached HEAD's ref once the workspace is on a branch again.
    pub(crate) fn clear_detached(&self) -> Result<()> {
        Ok(self.repo().refs().delete(DETACHED_REF, Expect::Any)?)
    }

    /// How many commits of `old` no branch, tag or detached HEAD reaches.
    pub(crate) fn unreached(&self, old: &ObjectId) -> Result<usize> {
        let mut tips: Vec<ObjectId> = self
            .repo()
            .refs()
            .resolve(DETACHED_REF)?
            .into_iter()
            .collect();
        let mut refs = self.repo().refs().list("refs/")?;
        refs.retain(|(name, _)| !name.starts_with(DELETED));
        for (name, _) in refs {
            // A tag may name something that is not a commit.
            tips.extend(self.repo().resolve(&name));
        }
        Ok(self
            .ancestors(Some(*old))?
            .difference(&self.reach(tips)?)
            .count())
    }

    /// Prints the id of `old`, where a branch was until now, when nothing leads to it any more.
    pub(crate) fn note_unreached(&self, old: &ObjectId) {
        if self.unreached(old).map_or(true, |n| n > 0) {
            let id = short(&old.to_hex()).to_string();
            crate::quiet::say!(
                "The previous tip {id} is still in the store, on no branch or tag; `pyn branch <name> {id}` keeps it"
            );
        }
    }

    /// Deletes the branch if it is still at `tip`, with its settings.
    pub fn delete_branch(&self, name: &str, tip: &ObjectId) -> Result<()> {
        let path = self.config_file();
        let has_settings = ConfigFile::read(&path)?.remove_section("branch", Some(name));
        let config = match has_settings {
            true => Some(ConfigFile::lock(&path)?),
            false => None,
        };
        self.repo()
            .refs()
            .delete(&format!("{HEADS}{name}"), Expect::Id(*tip))?;
        if let Some(mut config) = config
            && config.remove_section("branch", Some(name))
        {
            config.save()?;
        }
        Ok(())
    }

    /// Renames the branch, over one at `replaced` if given, once `ready` allows it under the lock; `moved` is told the
    /// listed name before the old one goes, and a rename that fails leaves the old branch. `folds`: the disk ignores case.
    pub fn rename_branch(
        &self,
        (old, new): (&str, &str),
        replaced: Option<ObjectId>,
        folds: bool,
        (ready, moved): (impl Fn() -> Result<()>, impl Fn(&str) -> Result<()>),
    ) -> Result<()> {
        let _lock = self.rename_lock()?;
        ready()?;
        let missing = || anyhow::anyhow!("no branch named '{old}'");
        let tip = self.exact_tip(old)?.with_context(missing)?;
        // Both names cannot be there at once.
        let through = old != new && (same_branch(old, new, folds) || nests(old, new));
        match replaced {
            None if !through => self.check_free(new)?,
            _ => self.check_name(new)?,
        }
        self.stage_log(old, new, &tip)?;
        let done = match through {
            true => self.rename_through((old, new), &tip, &moved),
            false => self.rename_over((old, new), &tip, (replaced, folds), &moved),
        };
        if done.is_err() && self.renaming()?.is_empty() {
            let _ = self.settle_log(old);
        }
        done
    }

    /// Renames a branch to a name that cannot be beside the old one: a third ref holds the commit between the two.
    fn rename_through(
        &self,
        (old, new): (&str, &str),
        tip: &ObjectId,
        moved: &impl Fn(&str) -> Result<()>,
    ) -> Result<()> {
        self.put_quietly(&format!("{RENAMING}{old}"), Expect::Absent, tip)?;
        if let Err(e) = self.delete_renamed(old, tip) {
            self.end_rename(old)?;
            return Err(e);
        }
        let made = match self.put_branch(new, Expect::Absent, tip, Reason::default()) {
            Ok(made) => made,
            Err(e) => {
                self.put_quietly(&format!("{HEADS}{old}"), Expect::Absent, tip)?;
                self.end_rename(old)?;
                return Err(e);
            }
        };
        let followed = self
            .place_log(old, &made)
            .and_then(|()| self.follow_rename((old, &made), tip, moved));
        if followed.is_ok() || same_branch(old, new, true) {
            self.end_rename(old)?;
        }
        followed.with_context(|| {
            format!("the branch is called '{made}' now, but not all of it followed")
        })
    }

    /// Ends a rename that [`LocalStore::rename_through`] began, with `new` there and `old` gone.
    fn finish_rename(&self, old: &str, new: &str, tip: &ObjectId) -> Result<()> {
        if self.repo().refs().has_reflog(&format!("{RENAMING}{old}")) {
            self.place_log(old, new)?;
        }
        if self.upstream(old)?.is_some() {
            self.move_upstream(old, new)?;
        }
        self.rename_heads_elsewhere(old, new)?;
        self.recorder.move_workspace(old, new)?;
        self.rename_head(old, new, tip)?;
        self.end_rename(old)
    }

    /// Renames the branch to a name that is another ref, which is at `replaced` if it exists.
    fn rename_over(
        &self,
        (old, new): (&str, &str),
        tip: &ObjectId,
        (replaced, folds): (Option<ObjectId>, bool),
        moved: &impl Fn(&str) -> Result<()>,
    ) -> Result<()> {
        let refs = self.repo().refs();
        // The branch replaced may be spelled otherwise than `new`, where the disk ignores case.
        let spelled = self.holder(new, folds)?.unwrap_or_else(|| new.to_owned());
        let (followed, lost) = (self.upstream(old)?, self.upstream(&spelled)?);
        let log_len = refs.reflog_len(&format!("{HEADS}{new}"));
        let kept = refs.keep(
            &format!("{HEADS}{new}"),
            self.repo().git().common_dir().join("renaming.undo"),
        )?;
        let told = std::cell::Cell::new(false);
        let tell = |name: &str| moved(name).inspect(|()| told.set(true));
        let expect = replaced.map_or(Expect::Absent, Expect::Id);
        let made = self.put_branch(new, expect, tip, self.renamed_to((old, new), replaced, tip))?;
        if spelled != made {
            self.set_upstream(&spelled, None)?;
        }
        let done = self
            .follow_rename((old, &made), tip, &tell)
            .and_then(|()| self.delete_renamed(old, tip));
        let Err(e) = done else {
            return self
                .place_log(old, &made)
                .context("the branch is renamed, but its reflog could not be moved with it");
        };
        // As far as it goes: the error to report is the first one.
        let full = format!("{HEADS}{made}");
        let back = (|| {
            if self.exact_tip(old)?.is_none() {
                self.put_quietly(&format!("{HEADS}{old}"), Expect::Absent, tip)?;
            }
            if told.get() {
                moved(old)?;
                let _ = self.rename_head(&made, old, tip);
                let _ = self.log_landed(old, tip);
            }
            refs.put_back(&kept, tip)?;
            let _ = refs.cut_reflog(&full, log_len);
            anyhow::Ok(())
        })();
        let _ = self.set_upstream(old, followed.as_deref());
        if spelled != made {
            let _ = self.set_upstream(&made, None);
        }
        let _ = self.set_upstream(&spelled, lost.as_deref());
        Err(match (back, replaced) {
            (Err(_), Some(was)) => e.context(format!(
                "branch '{made}' was at {was} and could not be put back there"
            )),
            _ => e,
        })
    }

    /// Moves what names the branch `old` to `new`, once that exists.
    fn follow_rename(
        &self,
        (old, new): (&str, &str),
        tip: &ObjectId,
        moved: &impl Fn(&str) -> Result<()>,
    ) -> Result<()> {
        if old != new {
            self.move_upstream(old, new)?;
        }
        moved(new)?;
        self.rename_head(old, new, tip)
    }

    /// `name`, or with a number after it when a local branch is in the way; flattened if a local branch is a folder of it.
    pub(crate) fn free_name(&self, name: &str) -> Result<String> {
        let heads = self.heads()?;
        let taken = |new: &String| {
            let new = new.to_lowercase();
            heads.iter().any(|(head, _)| {
                let head = head.to_lowercase();
                head == new || nests(&head, &new)
            })
        };
        // No number gets a name out of a folder that is a branch.
        let lower = name.to_lowercase();
        let inside = heads.iter().any(|(head, _)| {
            let rest = lower.strip_prefix(&head.to_lowercase()).map(str::to_string);
            rest.is_some_and(|rest| rest.starts_with('/'))
        });
        let name = if inside {
            name.replace('/', "-")
        } else {
            name.to_string()
        };
        let numbered = (2..).map(|n| format!("{name}-{n}"));
        let mut names = std::iter::once(name.clone()).chain(numbered);
        names
            .find(|new| !taken(new))
            .context("no name is free for a branch")
    }

    /// Refuses a name that no branch can have.
    pub(crate) fn check_name(&self, name: &str) -> Result<()> {
        check_branch_name(name)
    }

    /// The server's tip the branch follows, or for a branch with no upstream the newest commit of it the server has.
    pub fn published_or_base(&self, branch: &str) -> Result<Option<ObjectId>> {
        if let Some(up) = self.upstream(branch)? {
            return Ok(self.repo().refs().resolve(&format!("{REMOTES}{up}"))?);
        }
        self.newest_on_server(branch)
    }

    /// The newest commit of the branch's first-parent line that a remote-tracking branch holds.
    pub(crate) fn newest_on_server(&self, branch: &str) -> Result<Option<ObjectId>> {
        let remotes = self.remote_heads()?.into_iter().map(|(_, id)| id).collect();
        let known = self.reach(remotes)?;
        if known.is_empty() {
            return Ok(None);
        }
        let mut at = self.tip(branch)?;
        while let Some(id) = at {
            if known.contains(&id) {
                return Ok(Some(id));
            }
            at = self.repo().commit(&id)?.parents.first().copied();
        }
        Ok(None)
    }

    /// The remote-tracking branches `name` could mean, as git's `checkout <name>` looks for them.
    pub fn remote_matches(&self, name: &str) -> Result<Vec<String>> {
        Ok(self
            .remote_tip(name)?
            .map(|_| name.to_owned())
            .into_iter()
            .collect())
    }
}
