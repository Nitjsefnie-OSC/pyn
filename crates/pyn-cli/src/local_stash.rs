//! `pyn stash` on the local store: uncommitted changes saved as commits on `refs/stash`, as git keeps them. With a
//! server an exclusive file needs its lock to be saved and to be put back; the stash itself never leaves the store.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use pyn_git::Expect;
use pyn_gitwork::{Entry, Pathspec};
use pyn_object::{Commit, FileMode, Kind, ObjectId, Signature, hash_object};
use pyn_proto as api;

use crate::backend::Backend;
use crate::diff;
use crate::git_home::stash_list::{self, INDEX_CONFLICT, KEPT, Located, STASH, Saved};
use crate::git_home::{
    Exits, Logs, PushStash, ShowStash, StashAction, StashArgs, identity_date, identity_in,
};
use crate::local_merge::{flat, write_trees};
use crate::local_refs::Reason;
use crate::local_store::{ALGORITHM, Files, LocalStore, file_mode, parse_id};
use crate::local_sync::{Judge, Step, api_mode, merge_modes};
use crate::lockcheck::Locks;
use crate::snapshot::short;
use crate::staging::{self, Index};
use crate::taken;
use crate::workspace::{FileState, Workspace, set_read_only};
use crate::{branch, local_switch, local_view, localfile, merging};

/// How much is stored at a time, so that a stash of many files does not hold them all in memory.
const BATCH_BYTES: usize = 64 << 20;
const BATCH_FILES: usize = 1024;

type State = BTreeMap<String, FileState>;
/// What paths are to be on disk; none for a file that goes.
type Targets = BTreeMap<Vec<u8>, Option<Entry>>;

/// Whether `dir` is the top of a git or pyn repository of its own.
fn is_repository(dir: &Path) -> bool {
    let git = dir.join(".git");
    git.is_file() || git.join("HEAD").exists() || dir.join(".pyn").join("local_only").is_dir()
}

const BACK: &str = "the changes are back, but the stash could not be dropped";

fn name(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn fails(message: impl Into<String>) -> anyhow::Error {
    Exits(1, message.into()).into()
}

pub fn stash(backend: &dyn Backend, ws: &Workspace, cwd: &Path, args: StashArgs) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        bail!("a stash is kept in the local store, which this workspace does not have");
    };
    let on = Stashes {
        backend,
        ws,
        store: &store,
    };
    let repo = store.repo();
    let args = args.into_action();
    if matches!(
        args,
        StashAction::Push(_) | StashAction::Pop { .. } | StashAction::Apply { .. }
    ) && !merging::is_paused(ws)
    {
        merging::refuse_during_merge(ws, "stash")?;
        crate::unmerged::refuse(ws)?;
    }
    let config = crate::git_home::effective_store(&store.config_file())?;
    let logs = crate::local_refs::logs(&store, &config);
    match args {
        StashAction::Push(p) => on.push(cwd, p.args()),
        StashAction::List => stash_list::list(repo),
        StashAction::Pop {
            index,
            quiet,
            stash,
        } => {
            let found = stash_list::find(repo, stash.as_deref())?;
            on.put_back(&found.id, index, quiet).inspect_err(|_| {
                println!("{KEPT}");
            })?;
            stash_list::drop_found(&logs, &found, quiet).context(BACK)
        }
        StashAction::Apply {
            index,
            quiet,
            stash,
        } => {
            let found = stash_list::locate(repo, stash.as_deref())?;
            on.put_back(&found.id, index, quiet)
        }
        StashAction::Drop { quiet, stash } => {
            stash_list::drop_named(&logs, stash.as_deref(), quiet)
        }
        StashAction::Clear { extra } if !extra.is_empty() => {
            Err(fails("git stash clear with arguments is unimplemented"))
        }
        StashAction::Clear { .. } => stash_list::clear(repo),
        StashAction::Show(a) => on.show(&a),
        StashAction::Branch { name, stash } => {
            let name = name.ok_or_else(|| fails("No branch name specified"))?;
            let found = stash_list::locate(repo, stash.as_deref())?;
            on.branch(&logs, &name, &found)
        }
        StashAction::Create { .. } | StashAction::Store { .. } => crate::usage_error(
            "`pyn stash create` and `store` need a git repository; `pyn stash push` saves the changes here",
        ),
    }
}

pub(crate) struct Stashes<'a> {
    pub backend: &'a dyn Backend,
    pub ws: &'a Workspace,
    pub store: &'a LocalStore,
}

/// What the workspace holds next to its last commit, read once.
struct Local {
    head: ObjectId,
    /// The last commit's files, but those that are here at a newer revision as that revision has them: changes to them
    /// are made on it.
    committed: Files,
    /// The newer ones among them.
    newer: State,
    /// The files as they are staged.
    staged: Files,
    /// The tracked files whose copy on disk is not the staged one; none for a deleted file.
    disk: Targets,
    /// Changed files whose copy was made from another revision than the last commit has.
    behind: BTreeSet<Vec<u8>>,
    /// Files nobody edited that are on disk as another revision than the last commit has.
    elsewhere: BTreeMap<Vec<u8>, Entry>,
    index: Index,
    state: State,
}

impl Local {
    /// Whether neither the staging area nor the disk changes `path`.
    fn clean(&self, path: &[u8]) -> bool {
        self.staged.get(path) == self.committed.get(path) && !self.disk.contains_key(path)
    }

    /// The file on disk when this was read; none for one that was missing or is not tracked.
    fn seen(&self, path: &[u8]) -> Option<Entry> {
        match self.disk.get(path) {
            Some(copy) => *copy,
            None => self
                .elsewhere
                .get(path)
                .or_else(|| self.staged.get(path))
                .copied(),
        }
    }

    fn changed(&self) -> BTreeSet<Vec<u8>> {
        let all = self.committed.keys().chain(self.staged.keys());
        all.filter(|p| !self.clean(p)).cloned().collect()
    }
}

/// What a stash saves of the changes.
#[derive(Default, Clone, Copy)]
pub(crate) struct Choice<'a> {
    pub untracked: bool,
    pub keep_index: bool,
    /// Only what is staged.
    pub staged: bool,
    pub message: Option<&'a str>,
}

/// A stash commit that is written but on no list, and how the workspace loses what it holds.
pub(crate) struct Made {
    pub id: ObjectId,
    pub message: String,
    head: ObjectId,
    /// What each changed path becomes on disk.
    targets: Targets,
    /// What each of them was on disk when it was saved.
    seen: Targets,
    /// What stays staged.
    index: Index,
    /// Staged files whose copy on disk changed in the same place, so that only the staged part cannot be taken out.
    tangled: Vec<String>,
}

impl Made {
    pub(crate) fn count(&self) -> usize {
        self.targets.len()
    }
}

impl Stashes<'_> {
    fn write_blob(&self, bytes: &[u8]) -> Result<ObjectId> {
        Ok(self.store.repo().objects().write(Kind::Blob, bytes)?)
    }

    /// Stores many blobs in batches, each synced before this returns.
    fn write_blobs(&self, bodies: impl Iterator<Item = Result<Vec<u8>>>) -> Result<Vec<ObjectId>> {
        let objects = self.store.repo().objects();
        let (mut ids, mut batch, mut held) = (Vec::new(), Vec::new(), 0);
        let mut flush = |batch: &mut Vec<Vec<u8>>| -> Result<()> {
            let bodies: Vec<&[u8]> = batch.iter().map(Vec::as_slice).collect();
            ids.extend(objects.write_all(Kind::Blob, &bodies)?);
            batch.clear();
            Ok(())
        };
        for body in bodies {
            let body = body?;
            held += body.len();
            batch.push(body);
            if held > BATCH_BYTES || batch.len() == BATCH_FILES {
                flush(&mut batch)?;
                held = 0;
            }
        }
        flush(&mut batch)?;
        Ok(ids)
    }

    /// The staged files: the last commit's with the staged changes over them, their content kept in the store.
    fn staged_files(&self, committed: &Files, index: &Index) -> Result<Files> {
        let mut files = committed.clone();
        let (gone, kept): (Vec<_>, Vec<_>) = index.entries.iter().partition(|(_, s)| s.deleted);
        for (path, _) in gone {
            files.remove(path.as_bytes());
        }
        let ids = self.write_blobs(kept.iter().map(|(path, staged)| {
            std::fs::read(staging::content_path(self.ws, &staged.hash))
                .with_context(|| format!("reading the staged content of {path}"))
        }))?;
        for ((path, staged), id) in kept.into_iter().zip(ids) {
            let mode = file_mode(staged.file_mode);
            files.insert(path.clone().into_bytes(), Entry { mode, id });
        }
        Ok(files)
    }

    fn look(&self) -> Result<Local> {
        let here = branch::name(Some(self.ws));
        let Some(head) = self.store.tip(&here)? else {
            return Err(fails("You do not have the initial commit yet"));
        };
        let mut committed = flat(self.store, Some(head))?;
        let (index, state) = (Index::load(self.ws)?, self.ws.load_state()?);
        let at = (head, &committed);
        let mut lines = crate::lines::Lines::new(self.backend, self.ws, Some(self.store));
        let newer = taken::newer(
            (self.backend, &mut lines),
            self.store,
            &state,
            at,
            |_, _| true,
        )?;
        for (path, known) in &newer {
            committed.insert(path.clone().into_bytes(), taken::entry_of(known)?);
        }
        let staged = self.staged_files(&committed, &index)?;
        let mut disk = BTreeMap::new();
        let (mut behind, mut elsewhere) = (BTreeSet::new(), BTreeMap::new());
        let paths: BTreeSet<&String> = state.keys().chain(index.entries.keys()).collect();
        for path in paths {
            let key = path.clone().into_bytes();
            let in_index = index.entries.contains_key(path);
            let file = self.ws.abs(path);
            let found = match self.ws.has(path) {
                true => Some(localfile::read(&file)?),
                false => None,
            };
            let known = state.get(path);
            let as_recorded = match (&found, known) {
                (Some((mode, bytes)), Some(known)) => !known.changed(*mode, bytes),
                _ => false,
            };
            if as_recorded && !in_index {
                let last = committed.get(&key);
                if let (Some((mode, bytes)), Some(last)) = (&found, last)
                    && known.is_some_and(|k| k.hash != last.id.to_hex())
                {
                    let id = hash_object(ALGORITHM, Kind::Blob, bytes)?;
                    if id != last.id {
                        let mode = shown_mode(last, *mode)?;
                        elsewhere.insert(key, Entry { mode, id });
                    }
                }
                continue;
            }
            // Such a change saved over the last commit would undo the revision in between.
            let base = committed.get(&key).map(|e| e.id.to_hex());
            if known.is_some_and(|k| k.legacy || Some(&k.hash) != base.as_ref()) {
                behind.insert(key.clone());
            }
            let kept = staged.get(&key).copied();
            let copy = match found {
                Some((mode, bytes)) => Some(Entry {
                    mode: kept.map_or(Ok(file_mode(mode)), |k| shown_mode(&k, mode))?,
                    id: hash_object(ALGORITHM, Kind::Blob, &bytes)?,
                }),
                None => None,
            };
            if kept != copy {
                disk.insert(key, copy);
            }
        }
        Ok(Local {
            head,
            committed,
            newer,
            staged,
            disk,
            behind,
            elsewhere,
            index,
            state,
        })
    }

    fn untracked(&self, local: &Local) -> Result<Vec<Vec<u8>>> {
        let known = |p: &String| {
            local.committed.contains_key(p.as_bytes()) || local.staged.contains_key(p.as_bytes())
        };
        // As git, the files of a repository inside this one are its own.
        let mut seen: BTreeMap<String, bool> = BTreeMap::new();
        let mut nested = |path: &String| {
            path.match_indices('/').any(|(at, _)| {
                let Some(dir) = path.get(..at) else {
                    return false;
                };
                if let Some(known) = seen.get(dir) {
                    return *known;
                }
                let found = is_repository(&self.ws.abs(dir));
                seen.insert(dir.to_string(), found);
                found
            })
        };
        let found = (self.ws.scan()?.into_iter()).filter(|p| !known(p) && !nested(p));
        Ok(found.map(String::into_bytes).collect())
    }

    fn push(&self, cwd: &Path, args: &PushStash) -> Result<()> {
        if args.patch {
            crate::usage_error(
                "`pyn stash -p` chooses hunks, which needs a git repository; name whole files: `pyn stash push -- <path>`",
            );
        }
        if args.staged && args.include_untracked {
            return Err(fails(
                "Can't use --staged and --include-untracked at the same time",
            ));
        }
        let spec = crate::pathspec::parse(
            self.ws,
            cwd,
            &args.paths,
            Default::default(),
            false,
            crate::usage_error,
        )?;
        let choice = Choice {
            untracked: args.include_untracked,
            keep_index: args.keep_index,
            staged: args.staged,
            message: args.message.as_deref(),
        };
        let spec = (!args.paths.is_empty()).then_some(&spec);
        let Some(made) = self.make(spec, choice)? else {
            if !args.quiet {
                println!("No local changes to save");
            }
            return Ok(());
        };
        store_entry(self.store, &made.id, &made.message)?;
        if !args.quiet {
            println!("Saved working directory and index state {}", made.message);
        }
        if !made.tangled.is_empty() {
            return Err(fails(format!(
                "Cannot remove worktree changes: these files were changed again where they are staged:\n\t{}\n\
                 the stash is saved, and the files are as they were",
                made.tangled.join("\n\t")
            )));
        }
        self.take_out(&made).context(
            "the changes are saved as stash@{0}, but not every file could be put back to the last commit",
        )?;
        if spec.is_none() && !args.staged {
            self.log_reset(made.head);
        }
        Ok(())
    }

    /// The line git's reset leaves in the log of `HEAD`. All is done by now, so a full disk is only told.
    fn log_reset(&self, head: ObjectId) {
        let reason = Reason::new(&head, "reset: moving to HEAD");
        if let Err(e) = self.store.log_head(&reason) {
            eprintln!("warning: {e:#}");
        }
    }

    /// Writes the stash commit for the changes under `spec` (all without one); nothing else changes. `None` when there
    /// is nothing to save.
    pub(crate) fn make(&self, spec: Option<&Pathspec>, choice: Choice<'_>) -> Result<Option<Made>> {
        let local = self.look()?;
        let inside = |p: &[u8]| spec.is_none_or(|s| s.matches(p));
        let every_untracked = match choice.untracked {
            true => self.untracked(&local)?,
            false => Vec::new(),
        };
        let untracked: Vec<Vec<u8>> = (every_untracked.iter().filter(|p| inside(p)))
            .cloned()
            .collect();
        let mut changed: Vec<Vec<u8>> = (local.changed().into_iter())
            .filter(|p| inside(p))
            .collect();
        let nothing = changed.is_empty() && untracked.is_empty();
        // As git, a name that matches nothing is no error while untracked files are asked for and nothing changed.
        if let Some(spec) = spec.filter(|_| !(choice.untracked && nothing)) {
            let known = local.committed.keys().chain(local.staged.keys());
            let missing = spec.first_unmatched(known.chain(&every_untracked).map(Vec::as_slice));
            if let Some(arg) = missing {
                return Err(fails(format!(
                    "pathspec '{}' did not match any file(s) known to pyn; nothing was saved",
                    name(arg)
                )));
            }
        }
        if nothing {
            return Ok(None);
        }
        if choice.staged {
            changed.retain(|p| local.staged.get(p) != local.committed.get(p));
            if changed.is_empty() {
                return Err(fails("No staged changes"));
            }
        }

        let behind: Vec<String> = (changed.iter())
            .filter(|p| local.behind.contains(*p))
            .map(|p| name(p))
            .collect();
        if !behind.is_empty() {
            return Err(fails(format!(
                "these files were changed on another revision than the last commit has, so a stash would undo what came \
                 in between:\n\t{}\nkeep one side first (`pyn status` says how); nothing was changed",
                behind.join("\n\t")
            )));
        }

        let mut work = match choice.staged {
            true => local.committed.clone(),
            false => local.staged.clone(),
        };
        let mut edited: Vec<(&Vec<u8>, Entry)> = Vec::new();
        for path in &changed {
            let on_disk = local.disk.get(path).filter(|_| !choice.staged);
            match (on_disk, local.staged.get(path)) {
                (Some(Some(entry)), _) => edited.push((path, *entry)),
                // As git, a new file that is staged and gone from disk is saved as it was staged.
                (Some(None), _) if local.committed.contains_key(path) => {
                    work.remove(path);
                }
                (_, Some(entry)) => {
                    work.insert(path.clone(), *entry);
                }
                (_, None) => {
                    work.remove(path);
                }
            }
        }
        for (path, entry) in self.save_files(edited)? {
            work.insert(path.clone(), entry);
        }
        let index = match choice.staged {
            true => &work,
            false => &local.staged,
        };
        let extra = untracked.iter().cloned();
        let extra: Files = extra.zip(self.save_disk(&untracked)?).collect();
        self.check_locks(
            &local,
            self.differing(&local.committed, &[index, &work])
                .chain(extra.keys().cloned())
                .collect(),
            "stash them",
        )?;

        let mut tangled = Vec::new();
        let mut targets: Targets = BTreeMap::new();
        for path in &changed {
            let base = local.committed.get(path).copied();
            let target = if choice.staged {
                let staged = local.staged.get(path).copied();
                match local.disk.get(path) {
                    None => base,
                    Some(disk) => match self.without_staged(path, (staged, *disk, base))? {
                        Some(left) => left,
                        None => {
                            tangled.push(name(path));
                            continue;
                        }
                    },
                }
            } else if choice.keep_index {
                local.staged.get(path).copied()
            } else {
                base
            };
            targets.insert(path.clone(), target);
        }
        targets.extend(untracked.into_iter().map(|p| (p, None)));
        self.check_targets(&targets)?;
        self.ws
            .check_collisions((work.keys()).chain(extra.keys()))
            .map_err(|e| fails(format!("{e:#}")))?;
        let seen = targets.keys().map(|path| {
            let entry = extra.get(path).copied().or_else(|| local.seen(path));
            (path.clone(), entry)
        });
        let seen = seen.collect();

        let mut left = local.index;
        if !choice.keep_index {
            left.entries.retain(|p, _| !inside(p.as_bytes()));
        }
        let here = branch::name(Some(self.ws));
        // While a rebase is stopped `HEAD` is on no branch in git.
        let detached = branch::is_detached(Some(self.ws)) || merging::is_paused(self.ws);
        let branch = match detached {
            true => "(no branch)",
            false => &here,
        };
        let subject = self.store.repo().commit(&local.head)?.message;
        let subject = crate::commit_format::subject_and_body(&name(&subject)).0;
        let saved = Saved {
            head: local.head,
            index: write_trees(self.store, index)?,
            work: write_trees(self.store, &work)?,
            untracked: match extra.is_empty() {
                true => None,
                false => Some(write_trees(self.store, &extra)?),
            },
            branch,
            at: &format!("{} {subject}", short(&local.head.to_hex())),
            message: choice.message,
            headers: base_headers(&local.newer),
        };
        let by = identity(self.store)?;
        let (id, message) = stash_list::write_commits(self.store.repo(), &saved, by)?;
        Ok(Some(Made {
            id,
            message,
            head: local.head,
            targets,
            seen,
            index: left,
            tangled,
        }))
    }

    /// The files on disk stored as blobs, as long as each still is what was seen of it.
    fn save_files<'p>(&self, seen: Vec<(&'p Vec<u8>, Entry)>) -> Result<Vec<(&'p Vec<u8>, Entry)>> {
        let paths: Vec<&Vec<u8>> = seen.iter().map(|(p, _)| *p).collect();
        for ((path, seen), saved) in seen.iter().zip(self.save_disk(&paths)?) {
            if saved.id != seen.id {
                bail!(
                    "{} changed while it was being saved; nothing was changed, run the command again",
                    name(path)
                );
            }
        }
        Ok(seen)
    }

    fn save_disk(&self, paths: &[impl AsRef<[u8]>]) -> Result<Vec<Entry>> {
        let mut modes = Vec::new();
        let ids = self.write_blobs(paths.iter().map(|path| {
            let path = name(path.as_ref());
            pyn_gitwork::check_path(path.as_bytes())?;
            let (mode, bytes) = localfile::read(&self.ws.abs(&path))?;
            modes.push(file_mode(mode));
            Ok(bytes)
        }))?;
        let entries = modes.into_iter().zip(ids);
        Ok(entries.map(|(mode, id)| Entry { mode, id }).collect())
    }

    /// The paths where any of `others` differs from `base`.
    fn differing<'f>(
        &self,
        base: &'f Files,
        others: &[&'f Files],
    ) -> impl Iterator<Item = Vec<u8>> + use<'f> {
        let mut out = BTreeSet::new();
        for files in others {
            for path in base.keys().chain(files.keys()) {
                if base.get(path) != files.get(path) {
                    out.insert(path.clone());
                }
            }
        }
        out.into_iter()
    }

    /// The file on disk without its staged change; `None` when both touch the same place.
    fn without_staged(
        &self,
        path: &[u8],
        (staged, disk, base): (Option<Entry>, Option<Entry>, Option<Entry>),
    ) -> Result<Option<Option<Entry>>> {
        let Some(copy) = disk else { return Ok(None) };
        let path_of = path.to_vec();
        self.save_files(vec![(&path_of, copy)])?;
        let mut judge = self.judge(&[path])?;
        let sides = (staged, Some(copy), base);
        let labels = ("disk", "commit");
        let step = (self.store).join_path(self.backend, &mut judge, path, sides, true, labels)?;
        Ok(match step {
            Step::Take(entry) => Some(entry),
            _ => None,
        })
    }

    /// Answers which of `paths` are shared from what the workspace knows, so no server is asked; an exclusive file is
    /// never merged.
    fn judge(&self, paths: &[&[u8]]) -> Result<Judge<'_>> {
        let exclusive = self.exclusive()?;
        let mut judge = Judge::new(self.backend, ObjectId::zero(ALGORITHM));
        judge.preset(
            paths
                .iter()
                .map(|p| (name(p), !exclusive(&name(p))))
                .collect(),
        );
        Ok(judge)
    }

    /// Whether a path is exclusive: as the workspace records it, or for a new file by the policy of the last commit.
    fn exclusive(&self) -> Result<impl Fn(&str) -> bool + use<>> {
        let alone = self.store.standalone();
        let state = self.ws.load_state()?;
        let policy = match alone {
            true => None,
            false => self.store.policy_at_tip(&branch::name(Some(self.ws)))?,
        };
        Ok(move |path: &str| {
            let declared = || policy.as_ref().map(|p| p.mode_for(path));
            !alone
                && match state.get(path) {
                    Some(known) => known.mode == "exclusive",
                    None => declared() == Some(api::Mode::Exclusive),
                }
        })
    }

    /// Refuses when one of `paths` is an exclusive file whose lock is not held; a new file needs none.
    fn check_locks(&self, local: &Local, paths: BTreeSet<Vec<u8>>, to: &str) -> Result<()> {
        let exclusive = self.exclusive()?;
        let touched: Vec<String> = (paths.iter().map(|p| name(p)))
            .filter(|p| exclusive(p))
            .collect();
        if touched.is_empty() {
            return Ok(());
        }
        let locks = Locks::fetch(self.backend)
            .context("the locks of exclusive files could not be read; nothing was changed")?;
        let there = crate::lockcheck::fold_keys(
            (local.committed.keys()).filter_map(|p| std::str::from_utf8(p).ok()),
        );
        let gaps: Vec<String> = touched
            .iter()
            .filter_map(|p| {
                let new = !there.contains(&pyn_object::fold_key(p));
                locks.gap(p, Some(api::Mode::Exclusive), new)
            })
            .map(|gap| gap.describe())
            .collect();
        if gaps.is_empty() {
            return Ok(());
        }
        Err(fails(format!(
            "an exclusive file needs your lock to {to}:\n\t{}\ntake it with `pyn lock <path>`; nothing was changed",
            gaps.join("\n\t")
        )))
    }

    /// Checks that every target can be written and brings the content it needs into the store.
    fn check_targets(&self, targets: &Targets) -> Result<()> {
        let named: Vec<(String, bool)> = targets
            .iter()
            .map(|(p, e)| (name(p), e.is_some()))
            .collect();
        let of = |kept: bool| {
            let some = named.iter().filter(move |(_, k)| *k == kept);
            some.map(|(p, _)| p.as_str())
        };
        self.ws
            .check_replacing(
                named.iter().map(|(p, _)| p.as_str()),
                of(true),
                &of(false).collect(),
            )
            .map_err(|e| fails(format!("{e:#}")))?;
        for entry in targets.values().flatten() {
            self.store.blob(self.backend, &entry.id.to_hex())?;
        }
        Ok(())
    }

    /// Removes from the workspace what the stash holds, once it is recorded.
    pub(crate) fn take_out(&self, made: &Made) -> Result<()> {
        self.write(&made.targets, &made.seen)?;
        made.index.save(self.ws)
    }

    /// Whether every file that [`Self::take_out`] changes still is on disk as it was saved.
    pub(crate) fn untouched(&self, made: &Made) -> bool {
        let mut seen = made.seen.iter();
        seen.all(|(path, entry)| self.unchanged(path, entry).unwrap_or(false))
    }

    fn on_disk(&self, path: &[u8]) -> Result<Option<Entry>> {
        let path = name(path);
        let file = self.ws.abs(&path);
        if !self.ws.has(&path) {
            return Ok(None);
        }
        let (mode, bytes) = localfile::read(&file)?;
        Ok(Some(Entry {
            mode: file_mode(mode),
            id: hash_object(ALGORITHM, Kind::Blob, &bytes)?,
        }))
    }

    /// Whether the file on disk is `seen`, or missing when that is none.
    fn unchanged(&self, path: &[u8], seen: &Option<Entry>) -> Result<bool> {
        Ok(match (self.on_disk(path)?, seen) {
            (Some(found), Some(seen)) => {
                found.id == seen.id && shown_mode(seen, api_mode(found.mode)?)? == seen.mode
            }
            (found, seen) => found.is_none() && seen.is_none(),
        })
    }

    /// Whether a file is at `path`, or a folder that keeps files once those in `gone` are removed.
    fn is_taken(&self, path: &str, gone: &BTreeSet<&str>) -> bool {
        match std::fs::symlink_metadata(self.ws.abs(path)) {
            Ok(_) if self.ws.beyond_link(path) => false,
            Ok(meta) => !meta.is_dir() || (self.ws.check_replacing([path], [path], gone)).is_err(),
            Err(_) => false,
        }
    }

    /// Brings each file on disk to its target, removals first; a read-only file stays read-only. A file that is no
    /// longer what was `seen` of it is never written over.
    fn write(&self, targets: &Targets, seen: &Targets) -> Result<()> {
        let check = |path: &Vec<u8>| -> Result<()> {
            if self.unchanged(path, seen.get(path).unwrap_or(&None))? {
                return Ok(());
            }
            bail!(
                "{} was changed by something else while this ran; it was left as it is, and the files after it were not \
                 changed",
                name(path)
            )
        };
        for key in targets.iter().filter(|(_, e)| e.is_none()).map(|(p, _)| p) {
            let path = name(key);
            let file = self.ws.dest(&path)?;
            if localfile::exists(&file) {
                check(key)?;
                set_read_only(&file, false)?;
                std::fs::remove_file(&file).with_context(|| format!("removing {path}"))?;
                prune_empty_folders(self.ws, &path);
            }
        }
        for (key, entry) in targets {
            let Some(entry) = entry else { continue };
            let path = name(key);
            let bytes = self.store.blob(self.backend, &entry.id.to_hex())?;
            let file = self.ws.dest_with_parents(&path)?;
            check(key)?;
            let read_only = localfile::exists(&file)
                && !localfile::is_symlink(&file)
                && std::fs::metadata(&file)?.permissions().readonly();
            set_read_only(&file, false)?;
            self.ws.write_file(&path, &bytes)?;
            localfile::apply(&file, &path, api_mode(entry.mode)?)?;
            if read_only {
                set_read_only(&file, true)?;
            }
        }
        Ok(())
    }

    /// The staging area that holds `wanted` over the last commit.
    fn index_of(&self, local: &Local, wanted: &Files) -> Result<Index> {
        let mut index = Index::default();
        for path in self.differing(&local.committed, &[wanted]) {
            let key = name(&path);
            let (base, base_commit) = match local.index.entries.get(&key) {
                Some(staged) => (staged.base_revision, staged.base_commit.clone()),
                None => {
                    let known = local.state.get(&key);
                    (
                        known.and_then(|k| k.revision),
                        known.and_then(FileState::shared_base),
                    )
                }
            };
            let entry = match (wanted.get(&path), local.committed.get(&path)) {
                (Some(e), _) => {
                    let bytes = self.store.blob(self.backend, &e.id.to_hex())?;
                    let hash = e.id.to_hex();
                    staging::store(self.ws, &hash, &bytes)?;
                    staging::Entry {
                        hash,
                        file_mode: api_mode(e.mode)?,
                        base_revision: base,
                        base_commit: base_commit.clone(),
                        deleted: false,
                    }
                }
                (None, Some(old)) => staging::Entry {
                    hash: String::new(),
                    file_mode: api_mode(old.mode)?,
                    base_revision: base,
                    base_commit: base_commit.clone(),
                    deleted: true,
                },
                (None, None) => continue,
            };
            index.entries.insert(key, entry);
        }
        Ok(index)
    }

    fn trees(&self, stash: &Commit) -> Result<(Files, Files, Files, Files)> {
        let of = |n: usize| -> Result<Files> { flat(self.store, stash.parents.get(n).copied()) };
        stash_list::stash_parent(stash, 1)?;
        let work = (self.store.repo()).flatten(Some(&stash.tree), &Pathspec::default())?;
        Ok((self.base(stash)?, of(1)?, work, of(2)?))
    }

    /// The files a stash's changes were made on.
    fn base(&self, stash: &Commit) -> Result<Files> {
        let mut files = flat(self.store, stash.parents.first().copied())?;
        for (name, value) in &stash.extra_headers {
            if name == BASE_HEADER {
                let (path, entry) = parse_base(value)?;
                files.insert(path, entry);
            }
        }
        Ok(files)
    }

    /// The paths putting a stash back would write.
    fn incoming(&self, stash: &Commit) -> Result<BTreeSet<Vec<u8>>> {
        let (base, index, work, untracked) = self.trees(stash)?;
        let changed = self.differing(&base, &[&index, &work]);
        Ok(changed.chain(untracked.into_keys()).collect())
    }

    /// Merges the changes a stash holds onto the workspace, with `with_index` what was staged too. Anything in the way
    /// is refused before a file changes; a conflict leaves markers in the file. Both fail, so the entry stays.
    pub(crate) fn put_back(&self, id: &ObjectId, with_index: bool, quiet: bool) -> Result<()> {
        self.restore(id, (with_index, quiet), false)
    }

    /// Puts back changes that were put aside. Files that were back already, or never left, are fine; a stash that does
    /// not apply fails with [`Exits`], any other failure leaves something to try again.
    pub(crate) fn resume(&self, id: &ObjectId) -> Result<()> {
        self.restore(id, (false, true), true)
    }

    fn restore(
        &self,
        id: &ObjectId,
        (with_index, quiet): (bool, bool),
        resumed: bool,
    ) -> Result<()> {
        let stash = self.store.repo().commit(id)?;
        let (base, saved_index, theirs, untracked) = self.trees(&stash)?;
        let local = self.look()?;
        self.check_locks(&local, self.incoming(&stash)?, "put it back")?;

        let restaged = match with_index && saved_index != base && saved_index != local.staged {
            true => {
                let merged = self.merge(&base, &local.staged, &saved_index)?;
                if !merged.conflicts.is_empty() {
                    return Err(fails(INDEX_CONFLICT));
                }
                Some(merged.files)
            }
            false => None,
        };
        // The changes were cut off on their way out, and what was staged still is.
        let cut_off = resumed && local.committed == base && local.staged == saved_index;
        let ours = match cut_off {
            true => &local.committed,
            false => &local.staged,
        };
        let merged = self.merge(&base, ours, &theirs)?;
        let mut targets: Targets = self
            .differing(ours, &[&merged.files])
            .map(|p| {
                let entry = merged.files.get(&p).copied();
                (p, entry)
            })
            .collect();
        targets.extend(
            merged
                .conflicts
                .iter()
                .filter_map(|(p, c)| Some((p.clone(), Some((*c)?)))),
        );
        let mut seen = Targets::new();
        let mut blocked = BTreeSet::new();
        for (path, target) in &targets {
            let found = match local.staged.contains_key(path) {
                true => local.seen(path),
                false => self.on_disk(path)?,
            };
            let of = |files: &Files| files.get(path).copied();
            let base = of(&base);
            // A file is written before it gets its mode, which a command that was cut off left undone.
            let unfinished = |entry: Option<Entry>| {
                entry.is_some_and(|e| {
                    let plain = Entry {
                        mode: FileMode::Regular,
                        ..e
                    };
                    let new = base.is_none_or(|b| b.id != e.id);
                    found == Some(plain) && (new || e.mode == FileMode::Symlink)
                })
            };
            let held = || {
                let ends = [base, of(&theirs), *target];
                found == of(&saved_index)
                    || ends.contains(&found)
                    || ends.into_iter().any(unfinished)
            };
            if found.is_some()
                && (found != of(&local.staged) || local.behind.contains(path))
                && !(resumed && held())
            {
                blocked.insert(path.clone());
            }
            seen.insert(path.clone(), found);
        }
        if !blocked.is_empty() {
            let why = in_the_way(&local, &blocked);
            return Err(match resumed {
                true => anyhow::anyhow!("{why}move them away first; nothing was changed"),
                false => fails(format!(
                    "{why}commit, stash or move them away first; nothing was changed"
                )),
            });
        }
        let gone = targets.iter().filter(|(_, e)| e.is_none());
        let gone: Vec<String> = gone.map(|(p, _)| name(p)).collect();
        let gone: BTreeSet<&str> = gone.iter().map(String::as_str).collect();
        let (taken, free): (Files, Files) =
            (untracked.into_iter()).partition(|(p, _)| self.is_taken(&name(p), &gone));
        let mut free: Targets = free.into_iter().map(|(p, e)| (p, Some(e))).collect();
        // A file taken out of the staging area but left as it was is no change to merge; it goes where it is missing.
        let unstaged = (theirs.iter())
            .filter(|(p, e)| base.get(*p) == Some(*e) && !saved_index.contains_key(*p))
            .filter(|(p, e)| {
                let there = local.staged.contains_key(*p) || self.is_taken(&name(p), &gone);
                !there && local.committed.get(*p) == Some(*e)
            });
        free.extend(unstaged.map(|(p, e)| (p.clone(), Some(*e))));
        self.ws
            .check_collisions((merged.files.keys()).chain(free.keys()))
            .map_err(|e| fails(format!("{e:#}")))?;
        // Together, as an untracked file may go below a tracked one that the stash removes.
        let mut all = targets.clone();
        all.extend(free.iter().map(|(p, e)| (p.clone(), *e)));
        self.check_targets(&all)?;

        let conflicted = !merged.conflicts.is_empty();
        let index = match &restaged {
            Some(files) if !conflicted => self.index_of(&local, files)?,
            _ if conflicted => {
                let mut index = self.index_of(&local, &merged.files)?;
                index
                    .entries
                    .retain(|p, _| !merged.conflicts.contains_key(p.as_bytes()));
                index
            }
            _ => {
                // Nothing but the staging area says that a new file is tracked.
                let mut files = local.staged.clone();
                for (path, entry) in &targets {
                    if let Some(entry) = entry.filter(|_| !files.contains_key(path)) {
                        make_room(&mut files, path);
                        files.insert(path.clone(), entry);
                    }
                }
                self.index_of(&local, &files)?
            }
        };
        let mut missing = targets.clone();
        missing.retain(|path, entry| seen.get(path) != Some(entry));
        (self.write(&missing, &seen))
            .and_then(|()| self.write(&free, &Targets::new()))
            .and_then(|()| match cut_off {
                true => Ok(()),
                false => index.save(self.ws),
            })
            .context("not everything could be put back; the stash still has it all")?;
        if restaged.is_some() && !conflicted {
            self.log_reset(local.head);
        }
        if !quiet {
            for (path, entry) in targets.iter().chain(&free) {
                let what = match entry {
                    _ if merged.conflicts.contains_key(path) => "CONFLICT",
                    Some(_) => "restored",
                    None => "deleted",
                };
                println!("{what:<8}  {}", name(path));
            }
        }
        let mut wrong = Vec::new();
        if conflicted {
            let why = |p: &Vec<u8>| match (base.get(p), ours.get(p), theirs.get(p)) {
                (_, None, _) => "deleted by us",
                (_, _, None) => "deleted by them",
                (None, ..) => "both added",
                _ => "both modified",
            };
            let marked = merged
                .conflicts
                .keys()
                .map(|p| (name(p), why(p).to_string()));
            crate::unmerged::record(self.ws, marked.collect())?;
            let paths: Vec<String> = merged.conflicts.keys().map(|p| name(p)).collect();
            wrong.push(format!(
                "these files were changed here and in the stash, and need to be merged by hand:\n\t{}",
                paths.join("\n\t")
            ));
            if restaged.is_some() {
                wrong.push("what was staged was not staged again".to_string());
            }
        }
        if !taken.is_empty() {
            let paths: Vec<String> = taken.keys().map(|p| name(p)).collect();
            wrong.push(format!(
                "could not restore untracked files from stash; these already exist:\n\t{}",
                paths.join("\n\t")
            ));
        }
        match wrong.is_empty() {
            true => Ok(()),
            false => Err(fails(wrong.join("\n"))),
        }
    }

    fn merge(&self, base: &Files, ours: &Files, theirs: &Files) -> Result<Merged> {
        let paths: Vec<Vec<u8>> = self.differing(base, &[theirs]).collect();
        let named: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
        let mut judge = self.judge(&named)?;
        let mut out = Merged {
            files: ours.clone(),
            conflicts: BTreeMap::new(),
        };
        for path in &paths {
            let side = |files: &Files| files.get(path).copied();
            let sides = (side(base), side(ours), side(theirs));
            let labels = ("Updated upstream", "Stashed changes");
            let sides = merge_modes(sides);
            let step =
                (self.store).join_path(self.backend, &mut judge, path, sides, true, labels)?;
            match step {
                Step::Take(Some(entry)) | Step::Kept(Some(entry)) => {
                    out.files.insert(path.clone(), entry);
                }
                Step::Take(None) | Step::Kept(None) => {
                    out.files.remove(path);
                }
                Step::Conflict(c) => {
                    let shown = match (c.working, c.ours, c.theirs) {
                        (Some(marked), Some(ours), _) => Some(Entry {
                            mode: ours.mode,
                            id: self.write_blob(&marked)?,
                        }),
                        (_, None, theirs) => theirs,
                        _ => None,
                    };
                    out.conflicts.insert(path.clone(), shown);
                }
            }
        }
        Ok(out)
    }

    /// Refuses when a local change or an untracked file is where a stash would go after a switch to its commit. Tracked
    /// files without changes give way: the switch or the stash takes out those that are in the way.
    fn check_room(&self, local: &Local, stash: &Commit, incoming: BTreeSet<Vec<u8>>) -> Result<()> {
        let (base, saved_index, theirs, untracked) = self.trees(stash)?;
        let mut ours = base.clone();
        for path in &incoming {
            let staged = local.staged.get(path);
            match staged {
                _ if staged == local.committed.get(path) => {}
                Some(entry) => drop(ours.insert(path.clone(), *entry)),
                None => drop(ours.remove(path)),
            }
        }
        let Merged {
            files,
            mut conflicts,
        } = self.merge(&base, &ours, &theirs)?;
        conflicts.extend(self.merge(&base, &ours, &saved_index)?.conflicts);

        let leaving: Vec<String> = (local.committed.keys())
            .filter(|p| local.clean(p))
            .map(|p| name(p))
            .collect();
        let leaving: BTreeSet<&str> = leaving.iter().map(String::as_str).collect();
        let mut blocked = incoming;
        blocked.retain(|p| {
            let path = name(p);
            let new = untracked.contains_key(p);
            if !new && files.get(p) == ours.get(p) {
                return conflicts.contains_key(p);
            }
            let in_place = match local.seen(p) {
                Some(_) => local.disk.contains_key(p) || new && !local.clean(p),
                None => {
                    self.is_taken(&path, &leaving)
                        || (self.ws.check_replacing([path.as_str()], [], &leaving)).is_err()
                }
            };
            in_place || conflicts.contains_key(p)
        });
        if blocked.is_empty() {
            return Ok(());
        }
        Err(fails(format!(
            "{}commit, stash or move them away first; nothing was changed",
            in_the_way(local, &blocked)
        )))
    }

    fn branch(&self, logs: &Logs<'_>, new: &str, found: &Located) -> Result<()> {
        let stash = self.store.repo().commit(&found.id)?;
        let base = stash_list::stash_parent(&stash, 0)?.to_hex();
        merging::refuse_during_merge(self.ws, "switch")?;
        let (local, incoming) = (self.look()?, self.incoming(&stash)?);
        self.check_locks(&local, incoming.clone(), "put it back")?;
        self.check_room(&local, &stash, incoming)?;
        let start = (new, Some(base.as_str()));
        local_switch::create_and_go(self.backend, self.ws, self.store, start, false)
            .map_err(|e| fails(format!("{e:#}")))?;
        self.put_back(&found.id, true, false).map_err(|e| {
            let text =
                format!("you are on the new branch '{new}', where the stash did not fit: {e:#}");
            match e.is::<Exits>() {
                true => fails(text),
                false => anyhow::anyhow!(text),
            }
        })?;
        match found.n {
            Some(_) => stash_list::drop_found(logs, found, false).context(BACK),
            None => Ok(()),
        }
    }

    fn show(&self, args: &ShowStash) -> Result<()> {
        let repo = self.store.repo();
        let found = stash_list::locate(repo, args.named()?)?;
        let stash = repo.commit(&found.id)?;
        let config = crate::git_home::effective_store(&self.store.config_file())?;
        let base = write_trees(self.store, &self.base(&stash)?)?;
        let (mut old, mut new) = (diff::Tree::new(), diff::Tree::new());
        if !args.only_untracked() {
            old = local_view::tree_of(self.store, Some(base))?;
            new = local_view::tree_of(self.store, Some(stash.tree))?;
        }
        if args.untracked(&config)
            && let Some(id) = stash.parents.get(2)
        {
            let tree = repo.commit(id)?.tree;
            new.extend(local_view::tree_of(self.store, Some(tree))?);
        }
        args.print(self.backend, &config, (&old, &new))
    }
}

/// The header of a stash commit that names a file its changes were made on and that its first parent has another
/// version of: `<mode> <blob> <path>`.
const BASE_HEADER: &[u8] = b"pyn-base";

fn base_headers(newer: &State) -> Vec<(Vec<u8>, Vec<u8>)> {
    let line = |(path, known): (&String, &FileState)| {
        let mode = match known.file_mode {
            api::FileMode::Regular => "100644",
            api::FileMode::Executable => "100755",
            api::FileMode::Symlink => "120000",
        };
        let value = format!("{mode} {} {path}", known.hash);
        (BASE_HEADER.to_vec(), value.into_bytes())
    };
    newer.iter().map(line).collect()
}

fn parse_base(value: &[u8]) -> Result<(Vec<u8>, Entry)> {
    let mut parts = value.splitn(3, |b| *b == b' ');
    let found = (|| {
        let mode = match parts.next()? {
            b"100644" => FileMode::Regular,
            b"100755" => FileMode::Executable,
            b"120000" => FileMode::Symlink,
            _ => return None,
        };
        let id = parse_id(std::str::from_utf8(parts.next()?).ok()?).ok()?;
        Some((parts.next()?.to_vec(), Entry { mode, id }))
    })();
    found.context("the stash names a file it was made on in a way this pyn does not know")
}

/// A stash on no list of `edited` over the commit `tip`, with its new files staged.
pub(crate) fn from_files(store: &LocalStore, tip: ObjectId, edited: &Files) -> Result<ObjectId> {
    let at = tip.to_hex();
    let committed = flat(store, Some(tip))?;
    let mut staged = committed.clone();
    for (path, entry) in edited.iter().filter(|(p, _)| !committed.contains_key(*p)) {
        make_room(&mut staged, path);
        staged.insert(path.clone(), *entry);
    }
    let saved = Saved {
        head: tip,
        index: write_trees(store, &staged)?,
        work: write_trees(store, edited)?,
        untracked: None,
        branch: "(no branch)",
        at: short(&at),
        message: None,
        headers: Vec::new(),
    };
    Ok(stash_list::write_commits(store.repo(), &saved, identity(store)?)?.0)
}

/// Puts a stash commit on the list as the newest entry; another work tree that stashes meanwhile is waited out.
pub(crate) fn store_entry(store: &LocalStore, id: &ObjectId, message: &str) -> Result<()> {
    let mut tries = 0;
    loop {
        let old = store.repo().refs().resolve(STASH)?;
        let expect = old.map_or(Expect::Absent, Expect::Id);
        let done = store.move_ref(STASH, expect, id, Reason::new(id, message));
        // A lock that another stash holds through its fsyncs is waited out like a ref it moved.
        let changed = match done
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<pyn_git::Error>())
        {
            Some(pyn_git::Error::RefChanged(_)) => true,
            Some(pyn_git::Error::Io { source, .. }) => {
                source.kind() == std::io::ErrorKind::AlreadyExists
            }
            _ => false,
        };
        tries += 1;
        if !changed || tries >= 50 {
            return done.context("recording the stash; nothing was changed");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Who saves a stash: the configured identity, or as git a made-up one, since a stash is never published.
fn identity(store: &LocalStore) -> Result<(Signature, Signature)> {
    let config = crate::git_home::effective_store(&store.config_file())?;
    let who = |role| -> Result<Signature> {
        if let Some(who) = identity_in(&config, role)? {
            return Ok(who);
        }
        let (time, offset_minutes) = identity_date(role)?;
        Ok(Signature {
            name: b"pyn".to_vec(),
            email: b"pyn@stash".to_vec(),
            time,
            offset_minutes,
        })
    };
    Ok((who("author")?, who("committer")?))
}

/// Removes the empty folders in the folder of `path`, and the folders above it that end up empty, as `git clean -d` does.
fn prune_empty_folders(ws: &Workspace, path: &str) {
    fn prune(dir: &Path, keep: &Path) -> bool {
        if keep.starts_with(dir) {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        let mut empty = true;
        for entry in entries.flatten() {
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            let reserved = entry.file_name() == ".pyn" || entry.file_name() == ".git";
            if !is_dir || reserved || !prune(&entry.path(), keep) {
                empty = false;
            }
        }
        empty && std::fs::remove_dir(dir).is_ok()
    }
    let keep = std::env::current_dir().unwrap_or_default();
    let mut dir = ws.abs(path);
    while dir.pop() && dir != ws.root && dir.starts_with(&ws.root) {
        if !prune(&dir, &keep) {
            break;
        }
    }
}

/// Says which of `paths` have changes that are not staged and which are untracked files.
fn in_the_way(local: &Local, paths: &BTreeSet<Vec<u8>>) -> String {
    let (edited, untracked): (Vec<_>, Vec<_>) =
        (paths.iter()).partition(|p| local.staged.contains_key(*p));
    let (moved, edited): (Vec<_>, Vec<_>) =
        (edited.into_iter()).partition(|p| local.elsewhere.contains_key(*p));
    let mut text = String::new();
    for (what, paths) in [
        ("your local changes to the following files", edited),
        ("the following untracked files", untracked),
        (
            "the following files of another revision than the last commit has",
            moved,
        ),
    ] {
        if !paths.is_empty() {
            let paths: Vec<String> = paths.iter().map(|p| name(p)).collect();
            let list = paths.join("\n\t");
            text.push_str(&format!("{what} would be overwritten:\n\t{list}\n"));
        }
    }
    text
}

/// Takes the files out that stand where `path` needs a folder, and those below `path`.
fn make_room(files: &mut Files, path: &[u8]) {
    for (at, _) in path.iter().enumerate().filter(|(_, b)| **b == b'/') {
        files.remove(path.get(..at).unwrap_or_default());
    }
    let folder = [path, b"/"].concat();
    let below: Vec<Vec<u8>> = (files.range(folder.clone()..).map(|(p, _)| p))
        .take_while(|p| p.starts_with(&folder))
        .cloned()
        .collect();
    for path in below {
        files.remove(&path);
    }
}

struct Merged {
    files: Files,
    /// What each path both sides changed shows on disk; none leaves the file as it is.
    conflicts: Targets,
}

/// The mode of a file that is `mode` on disk and recorded as `known`: a system without modes cannot change it.
fn shown_mode(known: &Entry, mode: api::FileMode) -> Result<FileMode> {
    Ok(match localfile::mode_differs(api_mode(known.mode)?, mode) {
        true => file_mode(mode),
        false => known.mode,
    })
}
