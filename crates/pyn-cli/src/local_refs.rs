//! The reflogs of the local store, in git's own layout (`logs/`). The recorder observes the store's refs, so every move
//! is recorded whoever makes it; the methods here say what a move is for.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use pyn_git::{Appended, Expect, Ref, RefObserver, RefStore, RefUpdate, ReflogEntry, TxState};
use pyn_gitwork::DETACHED_REF;
use pyn_object::ObjectId;

use crate::git_home::{self, stash_list::STASH};
use crate::local_branches::{DETACHED, HEADS, RENAMING};
use crate::local_store::{ALGORITHM, LocalStore};
use crate::merging;
use crate::snapshot::short;
use crate::workspace::Workspace;

/// `pyn reflog` over the local store.
pub fn reflog(ws: &Workspace, args: git_home::ReflogArgs) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        bail!("the reflog is kept in the local store, which this workspace does not have");
    };
    // A rename that was cut off can leave `HEAD` on a name that is gone.
    if let Err(e) = store.recover_renames() {
        let why = crate::fatal_message(&e);
        eprintln!("warning: a branch rename was interrupted and could not be ended: {why}");
    }
    if let Some(why) = store.stuck_head()? {
        eprintln!("warning: {why}");
    }
    let file = store.config_file();
    let config = match args.reads_limits() {
        true => git_home::effective_store(&file)?,
        false => git_home::effective_store_readable(&file),
    };
    git_home::reflog_on_store(&logs(&store, &config), args)
}

/// The store's reflogs for the code the git home shares.
pub(crate) fn logs<'a>(store: &'a LocalStore, config: &'a pyn_git::Config) -> git_home::Logs<'a> {
    git_home::Logs {
        repo: store.repo(),
        config,
        short: Box::new(|id| Ok(short(&id.to_hex()).to_string())),
        set: Box::new(|name, expect, id| store.move_ref(name, expect, id, Reason::default())),
    }
}

/// Reflog lines in order: where each move ends and why it was made.
pub(crate) type Moves = Vec<(ObjectId, String)>;

/// What the next write of a ref is recorded as.
#[derive(Debug, Clone, Default)]
pub(crate) struct Reason {
    /// The lines of the ref itself; none when only `HEAD` moves, as during a rebase.
    own: Moves,
    /// Where the ref's first line starts when that is not its present value.
    own_from: Option<ObjectId>,
    /// The lines of `HEAD` while it is on the ref.
    head: Moves,
    /// Where the first line of `HEAD` starts when the ref it was on is gone.
    head_from: Option<ObjectId>,
    /// Whether the first line of `HEAD` starts where its log ends, after moves only the log knows.
    pub(crate) chained: bool,
    /// Whether the log of a ref that is deleted stays, for a rename to take.
    keeps_log: bool,
    /// Whether `HEAD` goes where the workspace is, from wherever it is by then.
    follows: bool,
}

impl Reason {
    pub(crate) fn new(to: &ObjectId, why: &str) -> Self {
        Self::steps(vec![(*to, why.to_string())])
    }

    /// A move in several steps, each with a line of its own.
    pub(crate) fn steps(moves: Moves) -> Self {
        Self {
            own: moves.clone(),
            head: moves,
            ..Self::default()
        }
    }

    /// Whether this is a move of `HEAD` from `here`; not so for a checkout that another command has put on record since.
    fn leaves(&self, here: &str) -> bool {
        self.head.first().is_none_or(|(_, why)| {
            why.strip_prefix(MOVING)
                .is_none_or(|rest| rest.starts_with(&format!("{here} to ")))
        })
    }

    /// Moves that only `HEAD` makes, from where its log ends.
    pub(crate) fn head_only(head: Moves) -> Self {
        Self {
            head,
            chained: true,
            ..Self::default()
        }
    }

    /// The ref's own lines, from `from`, beside those of `HEAD`.
    pub(crate) fn with_own(mut self, from: ObjectId, own: Moves) -> Self {
        self.own_from = Some(from);
        self.own = own;
        self
    }
}

pub(crate) struct Recorder {
    refs: RefStore,
    config: PathBuf,
    merge_state: PathBuf,
    /// The file that says which branch the workspace is on.
    branch_file: PathBuf,
    /// The message of a local branch's first line when it starts as the server's.
    pub(crate) origin: String,
    reason: Mutex<Option<Reason>>,
    failure: Mutex<Option<anyhow::Error>>,
    /// Whether this process holds the lock of a rename.
    pub(crate) renaming: AtomicBool,
    /// The lines of the move being made, which go again when it fails.
    written: Mutex<Vec<Appended>>,
}

fn held<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(|e| e.into_inner())
}

impl Recorder {
    pub(crate) fn new(
        (git_dir, common): (PathBuf, PathBuf),
        ws: &Workspace,
        origin: String,
    ) -> Arc<Self> {
        let config = common.join("config");
        let mut refs = RefStore::new(git_dir, common, ALGORITHM);
        refs.keep_own_detached_head();
        Arc::new(Self {
            config,
            refs,
            merge_state: merging::state_path(ws),
            branch_file: crate::branch::state_path(ws),
            origin,
            reason: Mutex::new(None),
            failure: Mutex::new(None),
            renaming: AtomicBool::new(false),
            written: Mutex::new(Vec::new()),
        })
    }

    /// Whether the store keeps a log of `name`; as after `git init` it does unless its own settings say otherwise. The log
    /// of `refs/stash` is the list of stashes.
    fn logs(&self, name: &str) -> bool {
        let own = || pyn_git::Config::read(&self.config).unwrap_or_default();
        name == STASH || git_home::logs_ref(&own(), name, false)
    }

    /// Appends `moves` to the log of `name`, the first from `from`; all of them or none.
    fn append(
        &self,
        name: &str,
        from: Option<ObjectId>,
        moves: &[(ObjectId, String)],
    ) -> Result<()> {
        if moves.is_empty() {
            return Ok(());
        }
        let who = git_home::log_identity(&git_home::effective_store_readable(&self.config));
        let mut old = from.unwrap_or_else(|| ObjectId::zero(ALGORITHM));
        let mut lines = Vec::new();
        for (new, why) in moves {
            lines.push(ReflogEntry {
                old,
                new: *new,
                who: who.clone(),
                message: why.clone(),
            });
            old = *new;
        }
        let added = self
            .refs
            .append_reflog_lines(name, &lines, self.logs(name))?;
        held(&self.written).extend(added);
        Ok(())
    }

    fn log_end(&self) -> Result<Option<ObjectId>> {
        let log = self.refs.read_reflog("HEAD")?;
        Ok(log.last().map(|e| e.new))
    }

    fn record(&self, updates: &[RefUpdate]) -> Result<()> {
        let reason = held(&self.reason).clone();
        let follows = updates.iter().any(|u| u.name == "HEAD");
        let detached = updates.iter().any(|u| u.name == DETACHED_REF);
        for update in updates {
            let Some(new) = update.new else { continue };
            let plain = || vec![(new, String::new())];
            let moved = update.old != update.new;
            if update.name == "HEAD" {
                let (moves, chained) = match &reason {
                    // As in git a detached `HEAD` that stays where it is has nothing to record.
                    Some(r) if detached && !moved && !r.chained => continue,
                    Some(r) => (r.head.clone(), r.chained),
                    None if moved => (plain(), false),
                    None => continue,
                };
                let end = if chained { self.log_end()? } else { None };
                self.append("HEAD", end.or(update.old), &moves)?;
            } else if update.name != DETACHED_REF {
                let from = reason.as_ref().and_then(|r| r.own_from);
                if from.is_none()
                    && (!moved || (follows && merging::rebasing_at(&self.merge_state)))
                {
                    continue;
                }
                let moves = reason.as_ref().map_or_else(plain, |r| r.own.clone());
                self.append(&update.name, from.or(update.old), &moves)?;
            }
        }
        Ok(())
    }

    /// The branch `HEAD` is on as a checkout names it, or its commit when it is detached.
    fn here(&self) -> Result<String> {
        let Ref::Symbolic(target) = self.refs.head()? else {
            bail!("the store's HEAD names no branch");
        };
        Ok(match self.refs.resolve(&target)? {
            Some(id) if target == DETACHED_REF => id.to_hex(),
            _ => target.strip_prefix(HEADS).unwrap_or(&target).to_string(),
        })
    }

    /// The ref of the branch that the workspace is on, if it says.
    fn workspace_ref(&self) -> Option<String> {
        let text = std::fs::read_to_string(&self.branch_file).ok()?;
        let full = format!("{HEADS}{}", text.trim());
        pyn_git::check_ref_name(&full).is_ok().then_some(full)
    }

    /// Puts the workspace on the branch `new` if it is on `old`, which has that name now.
    pub(crate) fn move_workspace(&self, old: &str, new: &str) -> Result<()> {
        if self.workspace_ref() != Some(format!("{HEADS}{old}")) {
            return Ok(());
        }
        crate::platform::write_whole(&self.branch_file, format!("{new}\n").as_bytes())
            .with_context(|| format!("writing {}", self.branch_file.display()))
    }

    fn record_head(&self, target: &str) -> Result<()> {
        let reason = held(&self.reason).clone();
        let follows = reason.as_ref().is_some_and(|r| r.follows);
        if follows && self.workspace_ref().as_deref() != Some(target) {
            bail!("the workspace went to another branch meanwhile");
        }
        let Some(to) = self.refs.resolve(target)? else {
            return Ok(());
        };
        let mut from = self.refs.resolve("HEAD")?;
        let there = self.refs.head()? == Ref::Symbolic(target.to_string());
        let moves = match reason {
            _ if follows && !there => {
                let typed = match target {
                    DETACHED_REF => to.to_hex(),
                    _ => target.strip_prefix(HEADS).unwrap_or(target).to_string(),
                };
                vec![(to, moving(&self.here()?, &typed))]
            }
            Some(r) if there && !r.leaves(&self.here()?) => return Ok(()),
            Some(r) => {
                let end = if r.chained { self.log_end()? } else { None };
                from = end.or(r.head_from).or(from);
                r.head
            }
            None if there => return Ok(()),
            None => {
                let typed = target.strip_prefix(HEADS).unwrap_or(target);
                vec![(to, moving(&self.here()?, typed))]
            }
        };
        self.append("HEAD", from, &moves)
    }

    /// Answers for a move about to be made, or takes its lines out again when it was not.
    fn told(&self, state: TxState, record: impl FnOnce() -> Result<()>) -> bool {
        match state {
            TxState::Prepared => match record() {
                Ok(()) => return true,
                Err(e) => *held(&self.failure) = Some(e),
            },
            TxState::Committed => held(&self.written).clear(),
            TxState::Aborted => {
                for added in held(&self.written).drain(..).rev() {
                    self.refs.take_back(&added);
                }
            }
        }
        false
    }
}

const MOVING: &str = "checkout: moving from ";

fn moving(from: &str, to: &str) -> String {
    format!("{MOVING}{from} to {to}")
}

impl RefObserver for Recorder {
    /// As in git the line is written under the ref's lock and before the ref, so a move is never without one.
    fn transaction(&self, state: TxState, updates: &[RefUpdate]) -> bool {
        let keeps = held(&self.reason).as_ref().is_some_and(|r| r.keeps_log);
        if state == TxState::Committed && !keeps {
            for gone in updates.iter().filter(|u| u.new.is_none()) {
                let _ = self.refs.write_reflog(&gone.name, &[]);
            }
        }
        self.told(state, || self.record(updates))
    }

    fn head_points_to(&self, state: TxState, target: &str) -> bool {
        self.told(state, || self.record_head(target))
    }
}

impl LocalStore {
    /// Runs a write of the store's refs that is recorded as `reason`.
    fn recorded<T>(
        &self,
        reason: Reason,
        write: impl FnOnce(&RefStore) -> pyn_git::Result<T>,
    ) -> Result<T> {
        *held(&self.recorder.failure) = None;
        *held(&self.recorder.reason) = Some(reason);
        let done = write(self.repo().refs());
        *held(&self.recorder.reason) = None;
        match (done, held(&self.recorder.failure).take()) {
            (Err(_), Some(why)) => Err(why.context("the move could not be recorded in the reflog")),
            (done, _) => Ok(done?),
        }
    }

    /// Moves the ref `name`, which must be as `expect` says, to `to`.
    pub(crate) fn move_ref(
        &self,
        name: &str,
        expect: Expect,
        to: &ObjectId,
        reason: Reason,
    ) -> Result<()> {
        if name.starts_with(HEADS) {
            self.follow_workspace()?;
        }
        self.recorded(reason, |refs| refs.update_checked(name, expect, to))
    }

    /// [`LocalStore::move_ref`] for a local branch, saying so when somebody else moved it while this was `doing` its part.
    pub(crate) fn move_branch(
        &self,
        (branch, doing): (&str, &str),
        expect: Expect,
        to: &ObjectId,
        reason: Reason,
    ) -> Result<()> {
        let done = self.move_ref(&format!("{HEADS}{branch}"), expect, to, reason);
        done.map_err(|e| match e.downcast_ref::<pyn_git::Error>() {
            Some(pyn_git::Error::RefChanged(_)) => e.context(format!(
                "the local branch moved while {doing}; run the command again"
            )),
            _ => e,
        })
    }

    /// Moves the ref `name` without a line in any log.
    pub(crate) fn put_quietly(&self, name: &str, expect: Expect, to: &ObjectId) -> Result<()> {
        self.recorded(Reason::default(), |refs| {
            refs.update_checked(name, expect, to)
        })
    }

    /// Puts a linked work tree on the branch its `HEAD` names when the one it records is gone: a rename reaches only the
    /// `HEAD` of a tree that was moved by hand, or when it is ended for a command that was killed.
    pub(crate) fn adopt_renamed(&self, ws: &Workspace) -> Result<()> {
        if ws.link().is_none() || self.behind()?.is_none() {
            return Ok(());
        }
        let Some(gone) = crate::branch::current(Some(ws)).filter(|b| b != DETACHED) else {
            return Ok(());
        };
        let Ref::Symbolic(target) = self.repo().refs().head()? else {
            return Ok(());
        };
        let Some(name) = target.strip_prefix(HEADS).filter(|n| *n != DETACHED) else {
            return Ok(());
        };
        if self.tip(&gone)?.is_some() || self.repo().refs().resolve(&target)?.is_none() {
            return Ok(());
        }
        merging::rename_branch(ws, &gone, name)?;
        crate::branch::record(ws, name)
    }

    /// Puts every other work tree that is on the branch `old` on `new`, for a rename that was cut off.
    pub(crate) fn rename_heads_elsewhere(&self, old: &str, new: &str) -> Result<()> {
        let git = self.repo().git();
        let (own, common) = (git.git_dir(), git.common_dir());
        let mut dirs = vec![common.to_path_buf()];
        dirs.extend(
            git_home::worktrees::admin_dirs(common)
                .into_iter()
                .map(|(_, d)| d),
        );
        for dir in dirs.iter().filter(|dir| dir.as_path() != own) {
            let refs = RefStore::new(dir.clone(), common.to_path_buf(), ALGORITHM);
            if !matches!(refs.head(), Ok(Ref::Symbolic(t)) if t == format!("{HEADS}{old}")) {
                continue;
            }
            refs.set_symbolic("HEAD", &format!("{HEADS}{new}"))?;
            // The main workspace goes by its own record alone.
            if dir == common
                && let Some(record) = common.parent().map(|local| local.join("state/branch"))
            {
                crate::platform::write_whole(&record, format!("{new}\n").as_bytes())?;
            }
        }
        Ok(())
    }

    /// Puts `HEAD` on the branch the workspace is on, as commands go by that: a switch that was cut off leaves them
    /// apart, and then the log of `HEAD` would miss what is done next.
    pub(crate) fn follow_workspace(&self) -> Result<()> {
        if self.behind()?.is_none() {
            return Ok(());
        }
        // A rename moves the workspace and then `HEAD`, with a line of its own.
        let _lock = match self.recorder.renaming.load(Ordering::SeqCst) {
            true => None,
            false => Some(self.rename_lock()?),
        };
        self.settle_head()
    }

    /// [`LocalStore::follow_workspace`] for a command that may only read: it leaves the work to the next one when a
    /// rename or anything else that holds `HEAD` is running or was cut off.
    pub(crate) fn follow_if_idle(&self) -> Result<()> {
        let dir = self.repo().git().git_dir();
        if self.behind()?.is_none() || dir.join("HEAD.lock").exists() {
            return Ok(());
        }
        let Some(_lock) = self.try_rename_lock()? else {
            return Ok(());
        };
        match self.rename_pending()? {
            true => Ok(()),
            false => self.settle_head(),
        }
    }

    /// A leftover `HEAD.lock` keeps `HEAD` behind the workspace, so its log lacks the last switch; says what to remove.
    pub(crate) fn stuck_head(&self) -> Result<Option<String>> {
        let lock = self.repo().git().git_dir().join("HEAD.lock");
        Ok((lock.exists() && self.behind()?.is_some()).then(|| {
            format!(
                "HEAD is behind the workspace and {} is left in the store, so the log of HEAD lacks the last switch; \
                 remove it when no pyn command is running",
                lock.display()
            )
        }))
    }

    /// The ref `HEAD` has to go to, when it is not on the branch the workspace is on.
    fn behind(&self) -> Result<Option<String>> {
        // `HEAD` is read first, as a switch running meanwhile writes it last.
        let at = self.repo().refs().head()?;
        let full = self.recorder.workspace_ref();
        Ok(full.filter(|full| at != Ref::Symbolic(full.clone())))
    }

    fn settle_head(&self) -> Result<()> {
        while let Some(full) = self.behind()? {
            let reason = Reason {
                follows: true,
                ..Reason::default()
            };
            let done = self.recorded(reason, |refs| refs.set_symbolic("HEAD", &full));
            // It failed for good, unless the workspace went elsewhere meanwhile.
            if self.recorder.workspace_ref() == Some(full) {
                return done;
            }
        }
        Ok(())
    }

    /// How a fetch that moves a remote-tracking ref from `old` to `new` is recorded.
    pub(crate) fn fetched(&self, old: Option<ObjectId>, new: &ObjectId) -> Result<Reason> {
        let why = match old {
            None => "fetch: storing head",
            Some(old) if self.reaches(*new, &old)? => "fetch: fast-forward",
            Some(_) => "fetch: forced-update",
        };
        Ok(Reason::new(new, why))
    }

    /// Records moves of `HEAD` that no ref makes: the steps of a replay that stopped, or a reset to where it is.
    pub(crate) fn log_head(&self, reason: &Reason) -> Result<()> {
        if reason.head.is_empty() {
            return Ok(());
        }
        self.follow_workspace()?;
        self.logged("HEAD", || {
            let end = match reason.chained {
                true => self.recorder.log_end()?,
                false => None,
            };
            let from = match end {
                None => self.repo().refs().resolve("HEAD")?,
                end => end,
            };
            self.recorder.append("HEAD", from, &reason.head)
        })
    }

    /// Runs `write`, which only adds to the log of `name`, with the locks a move of it would hold.
    fn logged(&self, name: &str, write: impl FnOnce() -> Result<()>) -> Result<()> {
        self.repo()
            .refs()
            .with_log_locked(name, write)
            .context("the move could not be recorded in the reflog")?;
        held(&self.recorder.written).clear();
        Ok(())
    }

    /// Starts the log of a new work tree's `HEAD` as git's `worktree add` does: the commit it starts at, then, when
    /// the files are checked out on a branch, the reset that does it.
    pub(crate) fn start_head_log(&self, at: &ObjectId, checked_out: bool) -> Result<()> {
        let mut lines = vec![(*at, String::new())];
        if checked_out {
            lines.push((*at, "reset: moving to HEAD".to_string()));
        }
        self.logged("HEAD", || self.recorder.append("HEAD", None, &lines))
    }

    /// Records a rebase that was forgotten with `branch` at `at`, where it was at `orig` before.
    pub(crate) fn log_quit(&self, branch: &str, orig: ObjectId, at: ObjectId) -> Result<()> {
        let full = format!("{HEADS}{branch}");
        let back = vec![(at, format!("rebase (quit): returning to {full}"))];
        self.log_head(&Reason::head_only(back))?;
        if at == orig {
            return Ok(());
        }
        let line = [(at, format!("rebase (quit): {full} stays at {at}"))];
        self.logged(&full, || self.recorder.append(&full, Some(orig), &line))
    }

    /// The reflog message of a checkout of `typed` from where `HEAD` is now.
    pub(crate) fn moving_to(&self, typed: &str) -> Result<String> {
        Ok(moving(&self.recorder.here()?, typed))
    }

    /// Puts `HEAD` on `branch`.
    pub(crate) fn point_head(&self, branch: &str, why: &str) -> Result<()> {
        let full = format!("{HEADS}{branch}");
        let refs = self.repo().refs();
        let detached = full == DETACHED_REF && refs.head()? == Ref::Symbolic(full.clone());
        match refs.resolve(&full)? {
            // `set_detached` has already recorded the move.
            Some(_) if detached => Ok(()),
            Some(to) => self.recorded(Reason::new(&to, why), |refs| {
                refs.set_symbolic("HEAD", &full)
            }),
            None => self.recorded(Reason::default(), |refs| refs.set_symbolic("HEAD", &full)),
        }
    }

    /// Moves `HEAD` with a branch that is renamed; git records the old one going and the new one coming.
    pub(crate) fn rename_head(&self, old: &str, new: &str, at: &ObjectId) -> Result<()> {
        let zero = ObjectId::zero(ALGORITHM);
        self.renamed_head(
            (old, new),
            vec![(zero, renaming(old, new)), (*at, renaming(old, new))],
            *at,
        )
    }

    /// [`LocalStore::rename_head`] for a work tree that is not the one renaming, whose log gets the one line git gives it.
    pub(crate) fn rename_head_of_tree(&self, old: &str, new: &str, at: &ObjectId) -> Result<()> {
        let zero = ObjectId::zero(ALGORITHM);
        self.renamed_head((old, new), vec![(*at, renaming(old, new))], zero)
    }

    fn renamed_head(&self, (old, new): (&str, &str), lines: Moves, from: ObjectId) -> Result<()> {
        let to = format!("{HEADS}{new}");
        if old == new || self.repo().refs().head()? != Ref::Symbolic(format!("{HEADS}{old}")) {
            return Ok(());
        }
        let reason = Reason {
            head: lines,
            head_from: Some(from),
            ..Reason::default()
        };
        self.recorded(reason, |refs| refs.set_symbolic("HEAD", &to))
    }

    /// The line of the branch `new`, at `was` until now if it exists, that the branch `old` at `at` replaces.
    pub(crate) fn renamed_to(
        &self,
        (old, new): (&str, &str),
        was: Option<ObjectId>,
        at: &ObjectId,
    ) -> Reason {
        let from = was.unwrap_or_else(|| ObjectId::zero(ALGORITHM));
        Reason::default().with_own(from, vec![(*at, renaming(old, new))])
    }

    /// Gives the log of `HEAD` the commit that landed on `old` while it was renamed, which `HEAD` was not on to record.
    pub(crate) fn log_landed(&self, old: &str, tip: &ObjectId) -> Result<()> {
        let refs = self.repo().refs();
        let full = format!("{HEADS}{old}");
        let Some(now) = refs.resolve(&full)?.filter(|now| now != tip) else {
            return Ok(());
        };
        if self.recorder.log_end()? == Some(now) || refs.head()? != Ref::Symbolic(full.clone()) {
            return Ok(());
        }
        let why = refs
            .read_reflog(&full)?
            .pop()
            .filter(|l| l.new == now)
            .map_or_else(String::new, |l| l.message);
        self.logged("HEAD", || {
            self.recorder
                .append("HEAD", self.recorder.log_end()?, &[(now, why)])
        })
    }

    /// Deletes the ref of a branch that is renamed, if it is at `at`, leaving its log for [`LocalStore::place_log`].
    pub(crate) fn delete_renamed(&self, old: &str, at: &ObjectId) -> Result<()> {
        let reason = Reason {
            keeps_log: true,
            ..Reason::default()
        };
        self.recorded(reason, |refs| {
            refs.delete(&format!("{HEADS}{old}"), Expect::Id(*at))
        })
    }

    /// Writes the log that the branch `old`, at `at`, has once it is called `new`, beside the one it has now.
    pub(crate) fn stage_log(&self, old: &str, new: &str, at: &ObjectId) -> Result<()> {
        let refs = self.repo().refs();
        let full = format!("{HEADS}{old}");
        let mut log = refs.read_reflog(&full)?;
        if !self.recorder.logs(&full) && !refs.has_reflog(&full) {
            return Ok(());
        }
        log.push(ReflogEntry {
            old: *at,
            new: *at,
            who: git_home::log_identity(&git_home::effective_store_readable(&self.recorder.config)),
            message: renaming(old, new),
        });
        refs.write_reflog(&format!("{RENAMING}{old}"), &log)
            .context("the rename could not be recorded in the reflog")
    }

    /// Gives the branch `new` the log staged for it and drops the one of `old`, whose ref is gone.
    pub(crate) fn place_log(&self, old: &str, new: &str) -> Result<()> {
        let refs = self.repo().refs();
        let staged = format!("{RENAMING}{old}");
        refs.write_reflog(&format!("{HEADS}{old}"), &[])?;
        match refs.has_reflog(&staged) {
            true => refs.rename_reflog(&staged, &format!("{HEADS}{new}"))?,
            false => refs.write_reflog(&format!("{HEADS}{new}"), &[])?,
        }
        Ok(())
    }

    /// The branches that have a log staged.
    pub(crate) fn staged_logs(&self) -> Result<Vec<String>> {
        let logs = self.repo().refs().reflogs(RENAMING)?.into_iter();
        Ok(logs
            .filter_map(|n| n.strip_prefix(RENAMING).map(str::to_owned))
            .collect())
    }

    /// Ends what a rename that was cut off left staged for `old`: the new branch takes the log when the old one is gone.
    pub(crate) fn settle_log(&self, old: &str) -> Result<()> {
        let refs = self.repo().refs();
        let staged = format!("{RENAMING}{old}");
        let gone = refs.resolve(&format!("{HEADS}{old}"))?.is_none();
        let last = refs.read_reflog(&staged)?.pop().map(|l| l.message);
        for (new, _) in self.heads()?.into_iter().filter(|_| gone) {
            let log = refs.read_reflog(&format!("{HEADS}{new}"))?;
            // Not by its name, which a disk that ignores case may list in another spelling.
            if last.is_some() && log.last().map(|l| &l.message) == last.as_ref() {
                return self.place_log(old, &new);
            }
        }
        Ok(refs.write_reflog(&staged, &[])?)
    }
}

fn renaming(old: &str, new: &str) -> String {
    format!("Branch: renamed {HEADS}{old} to {HEADS}{new}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Workspace, LocalStore) {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        std::fs::write(ws.config_path(), "local_store = \"true\"\n").unwrap();
        crate::branch::record(&ws, "main").unwrap();
        let store = LocalStore::open_or_create(&ws, "main").unwrap();
        (dir, ws, store)
    }

    fn id(byte: &str) -> ObjectId {
        ObjectId::from_hex(ALGORITHM, &byte.repeat(32)).unwrap()
    }

    fn lines(store: &LocalStore, name: &str) -> Vec<(ObjectId, ObjectId, String)> {
        let log = store.repo().refs().read_reflog(name).unwrap();
        log.into_iter().map(|e| (e.old, e.new, e.message)).collect()
    }

    #[test]
    fn a_write_that_gives_no_reason_is_recorded_all_the_same() {
        let (_dir, _ws, store) = store();
        let refs = store.repo().refs();
        let [one, two] = ["11", "22"].map(id);
        let ends = |name: &str| -> Vec<ObjectId> {
            let log = refs.read_reflog(name).unwrap();
            log.iter().map(|e| e.new).collect()
        };
        refs.update("refs/heads/main", &one).unwrap();
        refs.update("refs/heads/main", &one).unwrap();
        refs.update("refs/heads/side", &two).unwrap();
        refs.set_symbolic("HEAD", "refs/heads/side").unwrap();
        refs.set_symbolic("HEAD", "refs/heads/side").unwrap();
        assert_eq!(ends("refs/heads/main"), [one]);
        assert_eq!(ends("refs/heads/side"), [two]);
        assert_eq!(ends("HEAD"), [one, two]);
        refs.delete("refs/heads/main", Expect::Any).unwrap();
        assert!(!refs.has_reflog("refs/heads/main"));
    }

    #[test]
    fn a_ref_does_not_move_when_its_log_cannot_be_written() {
        let (_dir, ws, store) = store();
        let one = id("11");
        let logs = ws.store_path().join("logs");
        // The line for `HEAD`, which comes first, is written and goes again.
        let heads = logs.join("refs").join("heads");
        std::fs::create_dir_all(heads.join("main").join("x.lock")).unwrap();
        std::fs::write(heads.join("main").join("x.lock").join("y"), "").unwrap();
        let reason = Reason::new(&one, "commit: one");
        let failed = store.move_branch(("main", "committing"), Expect::Absent, &one, reason);
        let said = format!("{:#}", failed.unwrap_err());
        assert!(said.contains("reflog") && !said.contains("moved"), "{said}");
        assert_eq!(store.tip("main").unwrap(), None);
        assert!(!logs.join("HEAD").exists());
        let lock = ws.store_path().join("refs").join("heads").join("main.lock");
        assert!(!lock.exists());
    }

    #[test]
    fn a_branch_that_moved_meanwhile_is_told_from_a_write_that_failed() {
        let (_dir, ws, store) = store();
        let [one, two] = ["11", "22"].map(id);
        let go = |expect| {
            let reason = Reason::new(&two, "commit: two");
            let done = store.move_branch(("main", "committing"), expect, &two, reason);
            format!("{:#}", done.unwrap_err())
        };
        store.repo().refs().update("refs/heads/main", &one).unwrap();
        assert!(go(Expect::Id(two)).contains("moved while committing"));
        let lock = ws.store_path().join("refs").join("heads").join("main.lock");
        std::fs::write(&lock, "").unwrap();
        let said = go(Expect::Id(one));
        assert!(
            said.contains("main.lock") && !said.contains("moved"),
            "{said}"
        );
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(lines(&store, "HEAD").len(), 1);
    }

    #[test]
    fn lines_of_head_alone_wait_for_whoever_prunes_its_log() {
        let (_dir, _ws, store) = store();
        let one = id("11");
        let refs = store.repo().refs();
        refs.update("refs/heads/main", &one).unwrap();
        let line = Reason::new(&one, "reset: moving to HEAD");
        refs.with_log_locked("HEAD", || {
            assert!(store.log_head(&line).is_err());
            anyhow::Ok(())
        })
        .unwrap();
        assert_eq!(lines(&store, "HEAD").len(), 1);
        // The line starts where `HEAD` is, whatever was pruned from its log.
        refs.write_reflog("HEAD", &[]).unwrap();
        store.log_head(&line).unwrap();
        assert_eq!(lines(&store, "HEAD"), [(one, one, line.head[0].1.clone())]);
    }

    #[test]
    fn a_switch_that_another_command_recorded_is_not_recorded_twice() {
        let (_dir, ws, store) = store();
        let [one, two] = ["11", "22"].map(id);
        let refs = store.repo().refs();
        refs.update("refs/heads/main", &one).unwrap();
        refs.update("refs/heads/side", &two).unwrap();
        let why = store.moving_to("side").unwrap();
        crate::branch::set_current(&ws, "side").unwrap();
        let other = LocalStore::open(&ws).unwrap();
        assert_eq!(
            refs.head().unwrap(),
            Ref::Symbolic("refs/heads/side".into())
        );
        store.point_head("side", &why).unwrap();
        let moved = (one, two, "checkout: moving from main to side".to_string());
        assert_eq!(lines(&store, "HEAD")[1..], [moved]);
        // One that stays where it is has a line of its own, as in git.
        let why = other.moving_to("side").unwrap();
        other.point_head("side", &why).unwrap();
        assert_eq!(lines(&store, "HEAD").len(), 3);
    }

    #[test]
    fn a_rename_into_a_folder_of_the_old_name_is_finished() {
        let (_dir, ws, store) = store();
        let one = id("11");
        let refs = store.repo().refs();
        refs.update("refs/heads/main", &one).unwrap();
        store.stage_log("main", "main/a/b", &one).unwrap();
        refs.delete("refs/heads/main", Expect::Any).unwrap();
        for name in ["refs/renaming/main", "refs/heads/main/a/b"] {
            store.put_quietly(name, Expect::Absent, &one).unwrap();
        }
        store.recover_renames().unwrap();
        assert_eq!(crate::branch::name(Some(&ws)), "main/a/b");
        assert_eq!(lines(&store, "refs/heads/main/a/b").len(), 2);
        let ends: Vec<_> = lines(&store, "HEAD")
            .into_iter()
            .map(|l| (l.0, l.1))
            .collect();
        let none = ObjectId::zero(ALGORITHM);
        assert_eq!(ends, [(none, one), (one, none), (none, one)]);
        assert!(refs.list("refs/renaming/").unwrap().is_empty());
        assert!(store.staged_logs().unwrap().is_empty());
    }

    #[test]
    fn a_command_that_may_write_finishes_a_nested_rename_that_was_cut_off() {
        let (_dir, ws, store) = store();
        let one = id("11");
        let refs = store.repo().refs();
        refs.update("refs/heads/main", &one).unwrap();
        store.stage_log("main", "main/a/b", &one).unwrap();
        refs.delete("refs/heads/main", Expect::Any).unwrap();
        for name in ["refs/renaming/main", "refs/heads/main/a/b"] {
            store.put_quietly(name, Expect::Absent, &one).unwrap();
        }
        // A running rename is left alone.
        let lock = store.rename_lock().unwrap();
        let other = LocalStore::open(&ws).unwrap();
        other.recover_if_idle().unwrap();
        assert!(other.rename_pending().unwrap());
        drop(lock);
        other.recover_if_idle().unwrap();
        assert!(!other.rename_pending().unwrap());
        assert_eq!(crate::branch::name(Some(&ws)), "main/a/b");
    }

    #[test]
    fn a_cut_off_rename_is_finished_where_the_disk_lists_another_spelling() {
        let (_dir, _ws, store) = store();
        let one = id("11");
        store
            .put_quietly("refs/heads/topic", Expect::Absent, &one)
            .unwrap();
        let first = Reason::new(&one, "commit: work");
        store
            .recorder
            .append("refs/heads/topic", None, &first.own)
            .unwrap();
        // `FEATURE/x` was asked for, and the disk has a folder `feature`.
        store.stage_log("topic", "FEATURE/x", &one).unwrap();
        let reason = store.renamed_to(("topic", "FEATURE/x"), None, &one);
        store
            .move_ref("refs/heads/feature/x", Expect::Absent, &one, reason)
            .unwrap();
        store.delete_renamed("topic", &one).unwrap();
        store.recover_renames().unwrap();
        let log = lines(&store, "refs/heads/feature/x");
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[0].2, "commit: work");
    }

    #[test]
    fn opening_the_store_leaves_head_to_a_rename_that_is_running() {
        let (_dir, ws, store) = store();
        let one = id("11");
        let refs = store.repo().refs();
        refs.update("refs/heads/main", &one).unwrap();
        let lock = store.rename_lock().unwrap();
        store
            .put_quietly("refs/heads/fresh", Expect::Absent, &one)
            .unwrap();
        crate::branch::set_current(&ws, "fresh").unwrap();
        LocalStore::open(&ws).unwrap();
        assert_eq!(
            refs.head().unwrap(),
            Ref::Symbolic("refs/heads/main".into())
        );
        store.rename_head("main", "fresh", &one).unwrap();
        drop(lock);
        LocalStore::open(&ws).unwrap();
        let log = lines(&store, "HEAD");
        assert_eq!(log.len(), 3);
        assert!(log[1..].iter().all(|l| l.2.starts_with("Branch: renamed")));
    }

    #[test]
    fn opening_the_store_does_not_wait_for_a_lock_that_was_left() {
        let (_dir, ws, store) = store();
        let one = id("11");
        let refs = store.repo().refs();
        refs.update("refs/heads/main", &one).unwrap();
        refs.update("refs/heads/side", &one).unwrap();
        crate::branch::set_current(&ws, "side").unwrap();
        let lock = ws.store_path().join("HEAD.lock");
        std::fs::write(&lock, "").unwrap();
        let begun = std::time::Instant::now();
        for _ in 0..30 {
            LocalStore::open(&ws).unwrap();
        }
        // With a wait of 100 ms each this would take three seconds.
        assert!(begun.elapsed() < std::time::Duration::from_secs(2));
        assert!(store.follow_workspace().is_err());
        std::fs::remove_file(&lock).unwrap();
        LocalStore::open(&ws).unwrap();
        assert_eq!(
            refs.head().unwrap(),
            Ref::Symbolic("refs/heads/side".into())
        );
    }

    #[test]
    fn a_leftover_head_lock_with_head_behind_is_named() {
        let (_dir, ws, store) = store();
        let one = id("11");
        let refs = store.repo().refs();
        refs.update("refs/heads/main", &one).unwrap();
        refs.update("refs/heads/side", &one).unwrap();
        assert!(store.stuck_head().unwrap().is_none());
        crate::branch::set_current(&ws, "side").unwrap();
        assert!(store.stuck_head().unwrap().is_none());
        let lock = ws.store_path().join("HEAD.lock");
        std::fs::write(&lock, "").unwrap();
        let why = store.stuck_head().unwrap().unwrap();
        assert!(why.contains("HEAD.lock"), "{why}");
        let e = crate::local_tags::expand(&store, "HEAD@{1}").err().unwrap();
        assert!(e.to_string().contains("HEAD.lock"), "{e}");
    }

    /// What a rename of `topic` to `fresh` leaves when it is killed with the old ref gone.
    fn cut_off(store: &LocalStore, at: &ObjectId) {
        store.repo().refs().update("refs/heads/topic", at).unwrap();
        store.stage_log("topic", "fresh", at).unwrap();
        let reason = store.renamed_to(("topic", "fresh"), None, at);
        store
            .move_ref("refs/heads/fresh", Expect::Absent, at, reason)
            .unwrap();
    }

    #[test]
    fn a_rename_that_was_cut_off_is_finished_or_forgotten() {
        let renamed = "Branch: renamed refs/heads/topic to refs/heads/fresh";
        let one = id("11");
        let (_dir, _ws, store) = store();
        cut_off(&store, &one);
        store.delete_renamed("topic", &one).unwrap();
        store.recover_renames().unwrap();
        let log = lines(&store, "refs/heads/fresh");
        assert_eq!(log.len(), 2, "the old branch's line and that of the rename");
        assert_eq!(log[1], (one, one, renamed.to_string()));
        let refs = store.repo().refs();
        assert!(!refs.has_reflog("refs/heads/topic"));

        // Killed with both names there: the rename goes on to its end.
        refs.delete("refs/heads/fresh", Expect::Any).unwrap();
        cut_off(&store, &one);
        let undo = store.repo().git().common_dir().join("renaming.undo");
        std::fs::write(&undo, "").unwrap();
        store.recover_renames().unwrap();
        assert!(refs.resolve("refs/heads/topic").unwrap().is_none());
        assert_eq!(lines(&store, "refs/heads/fresh").len(), 2);
        assert!(!refs.has_reflog("refs/heads/topic") && !undo.exists());
        assert!(store.staged_logs().unwrap().is_empty());

        // A commit on the old branch since is no rename to finish: it is left as it is.
        refs.delete("refs/heads/fresh", Expect::Any).unwrap();
        refs.delete("refs/heads/topic", Expect::Any).unwrap();
        cut_off(&store, &one);
        let two = id("22");
        store
            .move_ref(
                "refs/heads/topic",
                Expect::Id(one),
                &two,
                Reason::new(&two, "commit: more"),
            )
            .unwrap();
        store.recover_renames().unwrap();
        assert_eq!(refs.resolve("refs/heads/topic").unwrap(), Some(two));
        assert_eq!(lines(&store, "refs/heads/fresh").len(), 1);
        assert!(store.staged_logs().unwrap().is_empty());
    }

    #[test]
    fn a_rename_into_a_folder_that_was_cut_off_lists_the_new_name_once() {
        let (_dir, _ws, store) = store();
        let one = id("11");
        for name in ["refs/renaming/main", "refs/heads/main/a/b"] {
            store.put_quietly(name, Expect::Absent, &one).unwrap();
        }
        let names: Vec<_> = store.heads().unwrap().into_iter().map(|h| h.0).collect();
        assert_eq!(names, ["main/a/b"]);
        assert_eq!(store.listed_as("main").unwrap(), "main/a/b");
        assert_eq!(store.listed_as("other").unwrap(), "other");
    }

    #[test]
    fn head_resolves_while_the_branch_is_between_its_two_names() {
        let (_dir, _ws, store) = store();
        let one = id("11");
        store
            .put_quietly("refs/renaming/main", Expect::Absent, &one)
            .unwrap();
        // The commit is not stored here; the lookup got as far as its id.
        let e = crate::local_tags::resolve_target(&store, "main", "HEAD").unwrap_err();
        assert!(e.to_string().contains(&one.to_hex()), "{e}");
    }

    #[test]
    fn a_lock_attempt_tells_a_busy_disk_from_one_without_locks() {
        use crate::local_branches::{Attempt, attempt};
        use std::fs::TryLockError;
        assert!(matches!(attempt(Ok(())), Ok(Attempt::Held)));
        assert!(matches!(
            attempt(Err(TryLockError::WouldBlock)),
            Ok(Attempt::Busy)
        ));
        let none = std::io::Error::from(std::io::ErrorKind::Unsupported);
        assert!(matches!(
            attempt(Err(TryLockError::Error(none))),
            Ok(Attempt::Unsupported)
        ));
        #[cfg(target_os = "linux")]
        {
            let enolck = std::io::Error::from_raw_os_error(37);
            assert!(matches!(
                attempt(Err(TryLockError::Error(enolck))),
                Ok(Attempt::Unsupported)
            ));
        }
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(attempt(Err(TryLockError::Error(denied))).is_err());
    }

    #[test]
    fn a_disk_without_file_locks_is_told_from_one_that_is_busy() {
        let e = std::io::Error::from(std::io::ErrorKind::Unsupported);
        assert!(crate::local_branches::no_locks(&e));
        assert!(!crate::local_branches::no_locks(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }
}
