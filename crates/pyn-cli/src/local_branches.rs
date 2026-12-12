//! Local branches and their upstreams in the store of a workspace with `local_store` on, as git keeps them: `refs/heads`
//! are independent of the remote-tracking refs, and `branch.<name>.remote` and `.merge` say which remote branch a local
//! one follows.

use anyhow::{Context, Result, bail};
use pyn_git::{ConfigFile, Expect};
use pyn_object::ObjectId;

use crate::local_store::LocalStore;
use crate::snapshot::short;
use crate::workspace::Workspace;

const REMOTE: &str = "origin";
const HEADS: &str = "refs/heads/";
/// The local ref that holds a detached HEAD's commit; it is not a branch and no user branch may take the name.
pub(crate) const DETACHED: &str = "HEAD";
const REMOTES: &str = "refs/remotes/origin/";

/// Where a rename keeps the commit while neither name has it; outside `refs/heads/`, so no branch is called that.
const RENAMING: &str = "refs/renaming/";

/// Whether the detached HEAD's ref takes the name, or a folder of it, on a disk that ignores case.
fn reserved(name: &str) -> bool {
    let first = name.split('/').next().unwrap_or(name);
    first.eq_ignore_ascii_case(DETACHED)
}

/// Whether two branch names are one file, on a disk that ignores case (`folds`) or not.
pub(crate) fn same_branch(a: &str, b: &str, folds: bool) -> bool {
    a == b || (folds && a.to_lowercase() == b.to_lowercase())
}

impl LocalStore {
    pub(crate) fn config_file(&self) -> std::path::PathBuf {
        self.repo().git().git_dir().join("config")
    }

    /// The server branch a local branch follows.
    pub fn upstream(&self, branch: &str) -> Result<Option<String>> {
        let config = ConfigFile::read(&self.config_file())?;
        let remote = config.values("branch", Some(branch), "remote");
        let merge = config.values("branch", Some(branch), "merge");
        Ok(match (remote.last(), merge.last()) {
            (Some(r), Some(m)) if r == REMOTE => m.strip_prefix(HEADS).map(str::to_owned),
            _ => None,
        })
    }

    pub fn set_upstream(&self, branch: &str, upstream: Option<&str>) -> Result<()> {
        let path = self.config_file();
        let mut config = ConfigFile::read(&path)?;
        config.remove_section("branch", Some(branch));
        if let Some(up) = upstream {
            config.set("branch", Some(branch), "remote", REMOTE)?;
            config.set("branch", Some(branch), "merge", &format!("{HEADS}{up}"))?;
        }
        config.write(&path)?;
        Ok(())
    }

    /// Stores made before local branches were independent follow the server branch of the same name.
    pub(crate) fn adopt_upstreams(&self) -> Result<()> {
        let path = self.config_file();
        let config = ConfigFile::read(&path)?;
        if !config.values("pyn", None, "upstreams").is_empty() {
            return Ok(());
        }
        let refs = self.repo().refs();
        for (name, _) in self.heads()? {
            if refs.resolve(&format!("{REMOTES}{name}"))?.is_some() {
                self.set_upstream(&name, Some(&name))?;
            }
        }
        let mut config = ConfigFile::read(&path)?;
        config.set("pyn", None, "upstreams", "true")?;
        config.write(&path)?;
        Ok(())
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
            if !heads.iter().any(|(n, _)| same_branch(n, &name, true)) {
                heads.push((name, id));
            }
        }
        heads.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(heads)
    }

    /// The branches whose rename is between its two names, running or killed there.
    fn renaming(&self) -> Result<Vec<(String, ObjectId)>> {
        if !self.repo().git().git_dir().join(RENAMING).is_dir() {
            return Ok(Vec::new());
        }
        let steps = self.repo().refs().list(RENAMING)?.into_iter();
        Ok(steps
            .filter_map(|(n, id)| Some((n.strip_prefix(RENAMING)?.to_owned(), id)))
            .collect())
    }

    /// The tip of a branch that has no ref because its rename is between its two names.
    pub(crate) fn renaming_tip(&self, name: &str) -> Result<Option<ObjectId>> {
        let mut steps = self.renaming()?.into_iter();
        Ok(steps
            .find(|(n, _)| same_branch(n, name, true))
            .map(|(_, id)| id))
    }

    /// Held by the process that renames; the system lets go of it when that process ends, however it ends.
    fn rename_lock(&self) -> Result<std::fs::File> {
        let path = self.repo().git().git_dir().join("renaming.lock");
        let lock = std::fs::File::create(&path)
            .and_then(|f| f.lock().map(|()| f))
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(lock)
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

    /// Creates the branch and returns the name it is listed under: a disk that ignores case keeps the spelling of a
    /// folder it already has.
    pub fn create_branch(&self, name: &str, at: &ObjectId) -> Result<String> {
        let full = format!("{HEADS}{name}");
        self.check_name(name)?;
        if self.repo().refs().resolve(&full)?.is_some() {
            bail!("a branch named '{name}' already exists");
        }
        self.put_branch(name, Expect::Absent, at)
    }

    /// Points the branch at `at` if it is as `expect` says, and returns the name it is listed under.
    fn put_branch(&self, name: &str, expect: Expect, at: &ObjectId) -> Result<String> {
        let full = format!("{HEADS}{name}");
        self.repo().refs().update_checked(&full, expect, at)?;
        let listed = match self.exact_tip(name)? {
            Some(_) => None,
            None => self.holder(name, true)?,
        };
        Ok(listed.unwrap_or_else(|| name.to_owned()))
    }

    /// Brings back a branch whose rename was killed between its two names; waits for one that is still running.
    pub(crate) fn recover_renames(&self) -> Result<()> {
        if self.renaming()?.is_empty() {
            return Ok(());
        }
        let _lock = self.rename_lock()?;
        for (name, id) in self.renaming()? {
            if self
                .repo()
                .refs()
                .resolve(&format!("{HEADS}{name}"))?
                .is_none()
            {
                self.create_branch(&name, &id)?;
            }
            self.end_rename(&name)?;
        }
        Ok(())
    }

    fn end_rename(&self, old: &str) -> Result<()> {
        Ok(self
            .repo()
            .refs()
            .delete(&format!("{RENAMING}{old}"), Expect::Any)?)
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

    /// Points the detached HEAD at `at`.
    pub(crate) fn set_detached(&self, at: &ObjectId) -> Result<()> {
        self.repo()
            .refs()
            .update(&format!("{HEADS}{DETACHED}"), at)?;
        Ok(())
    }

    /// Drops the detached HEAD's ref once the workspace is on a branch again.
    pub(crate) fn clear_detached(&self) -> Result<()> {
        self.repo()
            .refs()
            .delete(&format!("{HEADS}{DETACHED}"), Expect::Any)?;
        Ok(())
    }

    /// How many commits of `old` no branch, tag or detached HEAD reaches.
    pub(crate) fn unreached(&self, old: &ObjectId) -> Result<usize> {
        let mut tips = Vec::new();
        for (name, _) in self.repo().refs().list("refs/")? {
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

    pub fn delete_branch(&self, name: &str) -> Result<()> {
        self.repo()
            .refs()
            .delete(&format!("{HEADS}{name}"), Expect::Any)?;
        let path = self.config_file();
        let mut config = ConfigFile::read(&path)?;
        if config.remove_section("branch", Some(name)) {
            config.write(&path)?;
        }
        Ok(())
    }

    /// Renames the branch, over one at `replaced` if given; `moved` is told the listed name before the old one goes, and
    /// a rename that fails leaves the old branch. `folds` is whether the disk ignores case.
    pub fn rename_branch(
        &self,
        (old, new): (&str, &str),
        replaced: Option<ObjectId>,
        folds: bool,
        moved: impl Fn(&str) -> Result<()>,
    ) -> Result<()> {
        let missing = || anyhow::anyhow!("no branch named '{old}'");
        if old != new && same_branch(old, new, folds) {
            // Both names are one file, so a third ref holds the commit between the two.
            let _lock = self.rename_lock()?;
            let tip = self.exact_tip(old)?.with_context(missing)?;
            let refs = self.repo().refs();
            let full = format!("{HEADS}{old}");
            refs.update_checked(&format!("{RENAMING}{old}"), Expect::Absent, &tip)?;
            if let Err(e) = refs.delete(&full, Expect::Id(tip)) {
                self.end_rename(old)?;
                return Err(e.into());
            }
            let made = self.create_branch(new, &tip);
            if made.is_err() {
                refs.update_checked(&full, Expect::Absent, &tip)?;
            }
            self.end_rename(old)?;
            return self.follow_rename(old, &made?, &moved);
        }
        let tip = self.exact_tip(old)?.with_context(missing)?;
        let (followed, lost) = (self.upstream(old)?, self.upstream(new)?);
        let made = match replaced {
            Some(replaced) => self.put_branch(new, Expect::Id(replaced), &tip)?,
            None => self.create_branch(new, &tip)?,
        };
        let done = self.follow_rename(old, &made, &moved).and_then(|()| {
            let refs = self.repo().refs();
            Ok(refs.delete(&format!("{HEADS}{old}"), Expect::Id(tip))?)
        });
        if done.is_err() {
            // As far as it goes: the error to report is the first one.
            let _ = (|| {
                if self.exact_tip(old)?.is_none() {
                    self.create_branch(old, &tip)?;
                }
                moved(old)?;
                let refs = self.repo().refs();
                match &replaced {
                    Some(replaced) => refs.update(&format!("{HEADS}{made}"), replaced)?,
                    None => refs.delete(&format!("{HEADS}{made}"), Expect::Id(tip))?,
                }
                self.set_upstream(old, followed.as_deref())?;
                self.set_upstream(&made, lost.as_deref())
            })();
        }
        done
    }

    /// Moves what names the branch `old` to `new`, once that exists.
    fn follow_rename(
        &self,
        old: &str,
        new: &str,
        moved: &impl Fn(&str) -> Result<()>,
    ) -> Result<()> {
        if old != new {
            let upstream = self.upstream(old)?;
            self.set_upstream(new, upstream.as_deref())?;
            self.set_upstream(old, None)?;
        }
        moved(new)
    }

    /// Refuses a name that no branch can have.
    pub(crate) fn check_name(&self, name: &str) -> Result<()> {
        if reserved(name) || pyn_git::check_ref_name(&format!("{HEADS}{name}")).is_err() {
            bail!("'{name}' is not a valid branch name");
        }
        Ok(())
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
