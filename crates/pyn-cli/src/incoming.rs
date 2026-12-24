//! What an update or a pull does to the workspace: every write and delete is planned from one listing, the whole plan is
//! checked before a file or the branch moves, and each file is looked at again right before it is replaced.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use pyn_object::ObjectId;
use pyn_proto as api;

use crate::backend::Backend;
use crate::lines::{Lines, content_at};
use crate::local_commit::Unpublished;
use crate::local_store::{LocalStore, parse_id};
use crate::local_sync::{Pinned, Rejected};
use crate::localfile;
use crate::lock_view::LockView;
use crate::snapshot::short;
use crate::spelling::Names;
use crate::staging::{self, Index};
use crate::sync::{self, Stored, mode_name, wants_read_only};
use crate::taken;
use crate::workspace::{FileState, Workspace, hash_of, set_read_only};

/// The mode and content id of the file that was at a path when a command looked at it, if there was one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen(Option<(api::FileMode, String)>);

impl Seen {
    pub(crate) const NOTHING: Self = Self(None);

    pub(crate) fn at(ws: &Workspace, path: &str) -> Result<Self> {
        if !ws.has(path) {
            return Ok(Self::NOTHING);
        }
        let (mode, bytes) = localfile::read(&ws.abs(path))?;
        Ok(Self(Some((mode, hash_of(&bytes)))))
    }

    /// Whether the file is `content` with `mode`.
    pub(crate) fn is(&self, mode: api::FileMode, content: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|(m, c)| c == content && !localfile::mode_differs(mode, *m))
    }

    /// Whether the file is as the workspace recorded it.
    pub(crate) fn recorded(
        &self,
        ws: &Workspace,
        path: &str,
        known: Option<&FileState>,
    ) -> Result<bool> {
        let Some(known) = known else {
            return Ok(false);
        };
        if known.legacy {
            let (mode, bytes) = localfile::read(&ws.abs(path))?;
            return Ok(!known.changed(mode, &bytes));
        }
        Ok(self.is(known.file_mode, &known.hash))
    }

    pub(crate) fn exists(&self) -> bool {
        self.0.is_some()
    }

    /// Refuses when the path no longer holds what was seen; called right before it is replaced or removed.
    pub(crate) fn check(&self, ws: &Workspace, path: &str) -> Result<()> {
        if Self::at(ws, path)? == *self {
            return Ok(());
        }
        Err(Rejected(format!(
            "error: {path} was changed by something else while this ran; it was left as it is and the rest was not \
             finished; run the command again, which says what is in the way"
        ))
        .into())
    }
}

/// What happens to one path.
enum Act {
    /// The copy is the wanted revision; its mode and read-only bit follow the server.
    Keep(api::FileEntry),
    /// The content is what the workspace has, so only the record moves; an edit on top of it stays one.
    Adopt {
        entry: api::FileEntry,
        content: String,
        edited: bool,
        unstage: bool,
    },
    /// A local commit changed the path and has the wanted revision merged in.
    Merged(Option<u64>),
    Write(api::FileEntry, Seen),
    Remove(Seen),
    /// The path is gone from the server, and its deletion is staged here.
    Forget,
    /// Left alone, with the line that says so; an exclusive path records that it is one, so `pyn commit` checks it.
    Skip {
        why: String,
        exclusive: bool,
    },
    /// Not brought, as its file here is that of the tracked name given, which stays.
    Elsewhere(String),
}

pub(crate) struct Plan {
    acts: BTreeMap<String, Act>,
    blocked: Blocked,
    commit: Option<String>,
    /// Whether the workspace has the local store.
    stored: bool,
    names: Names,
}

/// What a command brings in.
#[derive(Default, Clone, Copy)]
pub(crate) struct Request<'a> {
    /// Every path when empty.
    pub only: &'a [String],
    /// The server's head when none.
    pub commit: Option<&'a str>,
    /// The head as a fetch just listed it.
    pub pinned: Option<&'a Pinned>,
    /// Where the local branch will be, when that is not where it is.
    pub tip: Option<ObjectId>,
    /// Leaves an exclusive file alone that is here at a newer revision, which a lock brought in meanwhile.
    pub keep_newer: bool,
    /// Files edited here that the merge moved to another case of their name, as old and new name.
    pub carried: &'a [(String, String)],
}

/// The content ids of the listed files, read only when a local change has to be compared with them.
struct Contents<'a> {
    backend: &'a dyn Backend,
    commit: Option<&'a str>,
    stored: Option<&'a Stored<'a>>,
    snapshot: Option<BTreeMap<String, (Option<u64>, String)>>,
}

impl Contents<'_> {
    fn of(&mut self, path: &str, revision: Option<u64>) -> Result<Option<String>> {
        if let Some(stored) = self.stored {
            return Ok(stored.content(path));
        }
        if self.snapshot.is_none() {
            let (_, entries) = self.backend.snapshot(self.commit)?;
            self.snapshot = Some(
                entries
                    .into_iter()
                    .map(|e| (e.path, (e.revision, e.content)))
                    .collect(),
            );
        }
        let found = self.snapshot.as_ref().and_then(|s| s.get(path));
        Ok(found
            .filter(|(r, _)| *r == revision)
            .map(|(_, content)| content.clone()))
    }
}

impl Plan {
    pub(crate) fn make(backend: &dyn Backend, ws: &Workspace, want: Request<'_>) -> Result<Self> {
        let pinned = want.pinned.filter(|_| want.commit.is_none());
        let entries = match pinned {
            Some(p) => p.files.clone(),
            None => sync::entries_at(backend, want.commit)?,
        };
        let store = LocalStore::open(ws);
        let stored = match (&store, pinned) {
            (Some(store), Some(p)) => Some(Stored::at(store, p)?),
            _ => None,
        };
        let state = ws.load_state()?;
        let index = Index::load(ws)?;
        let branch = crate::branch::name(Some(ws));
        let held = match (&store, want.tip) {
            (Some(store), Some(tip)) => store.unpublished_at(&branch, tip)?,
            (Some(store), None) => store.unpublished(&branch)?,
            (None, _) => Unpublished::default(),
        }
        .paths;
        let merged_in = match (&store, held.is_empty()) {
            (Some(store), false) => sync::merged_revisions(backend, store, &branch, want.tip)?,
            _ => BTreeMap::new(),
        };
        let mut contents = Contents {
            backend,
            commit: want.commit,
            stored: stored.as_ref(),
            snapshot: None,
        };
        for entry in &entries {
            pyn_gitwork::check_path(entry.path.as_bytes())?;
        }
        let selected = |p: &str| want.only.is_empty() || want.only.iter().any(|o| o == p);
        let mut plan = Self {
            acts: BTreeMap::new(),
            blocked: Blocked::default(),
            commit: want.commit.map(str::to_string),
            stored: store.is_some(),
            names: Names::of(ws, &state, &index)?,
        };
        let tip = match &store {
            Some(store) => store.tip(&branch)?,
            None => None,
        };
        let mut lines = Lines::new(backend, ws, store.as_ref());
        let at = match (pinned, want.commit) {
            (Some(p), _) => Some(p.commit),
            (None, Some(commit)) if want.keep_newer => Some(parse_id(commit)?),
            _ => None,
        };
        let newer = match (&store, at) {
            (Some(store), Some(at)) if want.keep_newer => {
                newer_here(&mut lines, (store, at), &state, &entries)?
            }
            _ => BTreeSet::new(),
        };
        for entry in entries.iter().filter(|e| selected(&e.path)) {
            let path = entry.path.as_str();
            let (known, staged) = (state.get(path), index.entries.get(path));
            if newer.contains(path) {
                plan.act(path, Act::Keep(entry.clone()));
                continue;
            }
            if held.contains_key(path) {
                let merged = merged_in.get(path);
                let mut has = |revision, head| {
                    let same = revision == head && lines.knows(path, revision);
                    let content = match revision > head || same {
                        true => contents.of(path, Some(head))?,
                        false => None,
                    };
                    lines.includes(path, revision, (head, content.as_deref()))
                };
                let exclusive = entry.mode == api::Mode::Exclusive;
                let kept = match (entry.revision, known) {
                    // A local commit of a shared file, or one with no number, builds on the listed version when a
                    // merged or a server commit under it has the same content and mode.
                    (Some(head), Some(k)) if exclusive && k.revision.is_some() => {
                        match k.revision {
                            Some(mine) if has(mine, head)? => Some(Some(mine)),
                            _ => match merged.and_then(|(r, ..)| *r).filter(|r| *r > 0) {
                                Some(merged) if has(merged, head)? => Some(Some(head)),
                                _ => None,
                            },
                        }
                    }
                    (_, Some(_)) if sync::live(entry) => {
                        let built = merged.is_some_and(|(_, c, m)| {
                            entry.content.as_ref() == Some(c) && *m == entry.file_mode
                        }) || match &store {
                            Some(store) => {
                                let under =
                                    sync::versions_under_head(store, &branch, want.tip, path)?;
                                sync::is_under(&under, entry)
                            }
                            None => false,
                        };
                        built.then_some(entry.revision)
                    }
                    _ => None,
                };
                let act = kept.map_or_else(
                    || Act::Skip {
                        why: "committed locally and not yet published".into(),
                        exclusive: false,
                    },
                    Act::Merged,
                );
                plan.acts.insert(path.to_string(), act);
                continue;
            }
            match known {
                _ if sync::live(entry) => {
                    plan.bring(ws, entry, (known, staged), &mut contents)?;
                }
                Some(known) if want.commit.is_some() || want.keep_newer => {
                    plan.drop(ws, path, (known, staged))?;
                    let clean = matches!(plan.acts.get(path), Some(Act::Remove(_)));
                    let locked = entry.lock.is_some() && !locked_by_other(backend, entry)?;
                    if want.keep_newer && clean && locked && is_taken(&store, tip, path, known)? {
                        plan.keep_locked(path);
                    }
                }
                _ => {}
            }
        }
        let listed: BTreeSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        for (path, known) in &state {
            let gone = !listed.contains(path.as_str()) && !newer.contains(path);
            if selected(path) && gone && !held.contains_key(path) {
                plan.drop(ws, path, (known, index.entries.get(path)))?;
            }
        }
        for (old, new) in want.carried {
            let Some(entry) = entries.iter().find(|e| e.path == *new) else {
                continue;
            };
            let content = contents.of(new, entry.revision)?;
            plan.carry(ws, (old, new), (entry, content))?;
        }
        // With no tip the local commits are not merged in yet, so the names they use stay.
        let update = want.tip.is_none();
        plan.leave_kept_names(ws, &entries, |path| update && held.contains_key(path));
        if let (Some(store), Some(tip), false) = (&store, tip, plan.blocked.gone.is_empty()) {
            plan.blocked.put_back = taken::put_back(ws, store, tip, &plan.blocked.gone)?;
        }
        plan.check_places(ws, &state)?;
        Ok(plan)
    }

    /// Plans one file the server has.
    fn bring(
        &mut self,
        ws: &Workspace,
        entry: &api::FileEntry,
        (known, staged): (Option<&FileState>, Option<&staging::Entry>),
        contents: &mut Contents<'_>,
    ) -> Result<()> {
        let (path, head) = (entry.path.as_str(), entry.revision);
        // With the store at hand, a record that claims the revision but holds other content is behind it.
        let current = |k: &FileState, content: Option<&str>| {
            let listed = entry.content.as_deref();
            sync::holds(k, entry.mode, head, listed, entry.file_mode)
                && (k.legacy || content.is_none_or(|c| c == k.hash))
        };
        let at_hand = contents.stored.and_then(|s| s.content(path));
        if known.is_some_and(|k| current(k, at_hand.as_deref())) {
            self.act(path, Act::Keep(entry.clone()));
            return Ok(());
        }
        let seen = self.names.seen(ws, path)?;
        let edited = match known {
            Some(k) => seen.exists() && !seen.recorded(ws, path, Some(k))?,
            None => false,
        };
        if staged.is_none() && !edited && (known.is_some() || !seen.exists()) {
            self.act(path, Act::Write(entry.clone(), seen));
            return Ok(());
        }
        let exclusive = entry.mode == api::Mode::Exclusive;
        let content = contents.of(path, head)?;
        if let Some(content) = content {
            let recorded = known.is_some_and(|k| {
                !k.legacy
                    && k.hash == content
                    && !localfile::mode_differs(entry.file_mode, k.file_mode)
            });
            let unstage = staged.is_some_and(|s| {
                !s.deleted
                    && s.hash == content
                    && !localfile::mode_differs(entry.file_mode, s.file_mode)
            });
            let same = seen.is(entry.file_mode, &content);
            if recorded || unstage || (staged.is_none() && same) {
                let act = Act::Adopt {
                    entry: entry.clone(),
                    content,
                    edited: !same,
                    unstage,
                };
                self.act(path, act);
                return Ok(());
            }
        }
        let why = if staged.is_some() {
            "staged; commit it or `pyn restore --staged` it first".to_string()
        } else if edited {
            head.map_or_else(
                || "local changes; a newer version is available".to_string(),
                |r| format!("local changes; r{r} is available"),
            )
        } else if !exclusive && ws.is_ignored(path)? {
            self.act(path, Act::Write(entry.clone(), seen));
            return Ok(());
        } else {
            "a file is already there that pyn does not track".to_string()
        };
        let held = Held::of(known.is_some(), staged.is_some());
        if exclusive {
            let choice = !locked_by_other(contents.backend, entry)?;
            let blocked = &mut self.blocked.exclusive;
            blocked.insert(path.to_string(), (held, choice));
        } else {
            self.blocked.shared.insert(path.to_string(), held);
        }
        self.act(path, Act::Skip { why, exclusive });
        Ok(())
    }

    /// A file edited here that the merge brings to another case of its name: the old name goes, the new one is recorded,
    /// and the merge writes its content.
    fn carry(
        &mut self,
        ws: &Workspace,
        (old, new): (&str, &str),
        (entry, content): (&api::FileEntry, Option<String>),
    ) -> Result<()> {
        for path in [old, new] {
            self.blocked.shared.remove(path);
            self.blocked.exclusive.remove(path);
        }
        let seen = self.names.seen(ws, old)?;
        self.act(old, Act::Remove(seen));
        let content = content.unwrap_or_default();
        self.act(
            new,
            Act::Adopt {
                entry: entry.clone(),
                content,
                edited: true,
                unstage: false,
            },
        );
        Ok(())
    }

    /// Plans one tracked file the server no longer has.
    fn drop(
        &mut self,
        ws: &Workspace,
        path: &str,
        (known, staged): (&FileState, Option<&staging::Entry>),
    ) -> Result<()> {
        let seen = self.names.seen(ws, path)?;
        let edited = seen.exists() && !seen.recorded(ws, path, Some(known))?;
        let act = match staged {
            Some(s) if s.deleted && !seen.exists() => Act::Forget,
            None if !edited => Act::Remove(seen),
            _ => {
                let exclusive = known.mode == "exclusive";
                let held = Held::of(true, staged.is_some());
                if exclusive {
                    let blocked = &mut self.blocked.exclusive;
                    blocked.insert(path.to_string(), (held, false));
                } else {
                    self.blocked.shared.insert(path.to_string(), held);
                }
                let what = match staged {
                    Some(_) => "staged",
                    None => "local changes",
                };
                let why = match &self.commit {
                    Some(c) => format!("{what}; not in {}", short(c)),
                    None => format!("{what}; it was deleted on the server"),
                };
                Act::Skip { why, exclusive }
            }
        };
        self.act(path, act);
        Ok(())
    }

    /// Blocks on a file that is gone from the server's branch while the person holds its lock for a version of another
    /// branch: only they can say whether it goes or comes back.
    fn keep_locked(&mut self, path: &str) {
        self.blocked.gone.push(path.to_string());
        let why = "you hold its lock; it was deleted on the server".to_string();
        let exclusive = true;
        self.act(path, Act::Skip { why, exclusive });
    }

    fn act(&mut self, path: &str, act: Act) {
        self.acts.insert(path.to_string(), act);
    }

    /// Adds files another part of the same command rewrites and that carry local changes.
    pub(crate) fn block(&mut self, paths: impl IntoIterator<Item = String>) {
        let edited = paths.into_iter().map(|p| (p, Held::Edited));
        self.blocked.shared.extend(edited);
    }

    /// On a disk that ignores case, leaves out a file the server gave another case while the one here stays.
    /// `committed` says whether a local commit changed a path that stays.
    fn leave_kept_names(
        &mut self,
        ws: &Workspace,
        entries: &[api::FileEntry],
        committed: impl Fn(&str) -> bool,
    ) {
        let mut kept = Vec::new();
        for path in self.acts.keys() {
            if let Some(old) = self.names.other(ws, path) {
                let listed = entries.iter().any(|e| e.path == old && sync::live(e));
                let stays = matches!(self.acts.get(old), Some(Act::Skip { .. })) || committed(old);
                let held = matches!(self.acts.get(path), Some(Act::Skip { .. }));
                if !listed && (stays || held) {
                    kept.push((path.clone(), old.to_string()));
                }
            }
        }
        for (path, old) in kept {
            self.blocked.shared.remove(&path);
            self.blocked.exclusive.remove(&path);
            self.acts.insert(path, Act::Elsewhere(old));
        }
    }

    /// Refuses names that are one on this disk and, unless local work is in the way already, files and folders in each
    /// other's place.
    fn check_places(&self, ws: &Workspace, state: &BTreeMap<String, FileState>) -> Result<()> {
        let gone = |a: &Act| matches!(a, Act::Remove(_) | Act::Forget);
        let after: BTreeSet<&str> = state
            .keys()
            .filter(|p| !self.acts.get(*p).is_some_and(gone))
            .chain(
                (self.acts.iter())
                    .filter(|(_, a)| !gone(a) && !matches!(a, Act::Elsewhere(_)))
                    .map(|(p, _)| p),
            )
            .map(String::as_str)
            .collect();
        ws.check_collisions(after)?;
        if !self.blocked.shared.is_empty() {
            return Ok(());
        }
        let picked = |wanted: fn(&Act) -> bool| {
            self.acts
                .iter()
                .filter(move |(_, a)| wanted(a))
                .map(|(p, _)| p.as_str())
        };
        let removed: BTreeSet<&str> =
            picked(|a| matches!(a, Act::Remove(_) | Act::Forget)).collect();
        ws.check_replacing(
            picked(|_| true),
            picked(|a| matches!(a, Act::Write(..))),
            &removed,
        )
    }

    /// The paths whose file or record would be taken from the listing, those that local work is in the way of included.
    pub(crate) fn brings(&self) -> BTreeSet<&str> {
        let acts = self.acts.iter().filter(|(_, act)| {
            matches!(
                act,
                Act::Write(..) | Act::Remove(_) | Act::Adopt { .. } | Act::Forget
            )
        });
        acts.map(|(path, _)| path)
            .chain(self.blocked.shared.keys())
            .chain(self.blocked.exclusive.keys())
            .map(String::as_str)
            .collect()
    }

    /// Refuses, before anything changes, a plan that would overwrite local work; with `exclusive` also one that would
    /// leave a changed exclusive file behind.
    pub(crate) fn refuse(&self, what: &str, exclusive: bool) -> Result<()> {
        if !exclusive && self.blocked.shared.is_empty() {
            return Ok(());
        }
        self.blocked.refuse(what, self.stored)
    }

    /// Carries the plan out, removals first, so a folder can take a file's place or a file a folder's. What was done
    /// before a failure is recorded.
    pub(crate) fn apply(
        self,
        backend: &dyn Backend,
        ws: &Workspace,
        pinned: Option<&Pinned>,
    ) -> Result<Done> {
        let me = backend.whoami()?;
        let paths = |wanted: fn(&Act) -> bool| {
            let acts = self.acts.iter().filter(move |(_, a)| wanted(a));
            acts.map(|(p, _)| p.as_str())
        };
        let removed = paths(|a| matches!(a, Act::Remove(_) | Act::Forget)).collect();
        let written = paths(|a| matches!(a, Act::Write(..) | Act::Adopt { .. }));
        self.names.respell_folders(ws, &removed, written);
        let store = LocalStore::open(ws);
        let stored = match (&store, pinned.filter(|_| self.commit.is_none())) {
            (Some(store), Some(p)) => Some(Stored::at(store, p)?),
            _ => None,
        };
        let mut state = ws.load_state()?;
        let mut index = Index::load(ws)?;
        let mut done = Done::default();
        let (first, rest): (Vec<_>, Vec<_>) = self
            .acts
            .into_iter()
            .partition(|(_, act)| matches!(act, Act::Remove(_)));
        let run = || -> Result<()> {
            for (path, act) in first.into_iter().chain(rest) {
                match act {
                    Act::Keep(entry) => {
                        if ws.has(&path) {
                            set_read_only(&ws.dest(&path)?, wants_read_only(ws, &entry, &me))?;
                        }
                        if let Some(k) = state.get_mut(&path) {
                            k.set_mode(mode_name(entry.mode));
                            if (entry.mode == api::Mode::Shared || k.revision.is_none())
                                && entry.content.as_deref() == Some(&k.hash)
                            {
                                k.revision = entry.revision;
                            }
                        }
                    }
                    Act::Adopt {
                        entry,
                        content,
                        edited,
                        unstage,
                    } => {
                        if ws.has(&path) {
                            set_read_only(&ws.dest(&path)?, wants_read_only(ws, &entry, &me))?;
                        }
                        if unstage {
                            index.entries.remove(&path);
                        } else if let Some(staged) = index.entries.get_mut(&path) {
                            staged.base_revision = entry.revision;
                            staged.base_commit = None;
                        }
                        done.updated += usize::from(!edited);
                        state.insert(
                            path,
                            FileState {
                                revision: entry.revision,
                                hash: content,
                                legacy: false,
                                mode: mode_name(entry.mode).to_string(),
                                file_mode: entry.file_mode,
                                base: None,
                                exclusive_hash: None,
                            },
                        );
                    }
                    Act::Merged(revision) => {
                        if let Some(k) = state.get_mut(&path) {
                            k.revision = revision;
                        }
                    }
                    Act::Write(entry, seen) => {
                        let revision = entry.revision;
                        let placed = match &stored {
                            Some(s) => s.place(ws, &entry, (revision, &seen), &me)?,
                            None => None,
                        };
                        let file = match placed {
                            Some(file) => file,
                            None => sync::fetch(backend, ws, &entry, (revision, &seen), &me)?,
                        };
                        state.insert(path, file);
                        done.updated += 1;
                    }
                    Act::Remove(seen) => {
                        remove(ws, &path, &seen)?;
                        state.remove(&path);
                        done.removed += 1;
                    }
                    Act::Forget => {
                        index.entries.remove(&path);
                        state.remove(&path);
                        done.removed += 1;
                    }
                    Act::Skip { why, exclusive } => {
                        if let Some(k) = state.get_mut(&path).filter(|_| exclusive) {
                            k.set_mode(mode_name(api::Mode::Exclusive));
                        }
                        done.skipped.push(format!("{path}: {why}"));
                    }
                    Act::Elsewhere(old) => {
                        done.skipped.push(format!("{path}: it is here as {old}"));
                    }
                }
            }
            Ok(())
        };
        let result = run();
        // With local commits the last one names the base, unless a file came from beyond it.
        let beyond = store
            .as_ref()
            .is_none_or(|store| !all_at_tip(ws, store, &state).unwrap_or(true));
        if beyond {
            sync::learn_bases(backend, &mut state, self.commit.as_deref());
        }
        ws.save_state(&state)?;
        index.save(ws)?;
        // A line that stays only makes a later command refuse.
        let _ = crate::lines::drop_replaced(ws);
        result.map(|()| done)
    }
}

/// Whether every record is of the version the branch's last commit has.
fn all_at_tip(
    ws: &Workspace,
    store: &LocalStore,
    state: &BTreeMap<String, FileState>,
) -> Result<bool> {
    let tip = store.tip(&crate::branch::name(Some(ws)))?;
    let files = crate::local_merge::flat(store, tip)?;
    Ok(state
        .iter()
        .all(|(path, k)| taken::is_at(k, files.get(path.as_bytes()))))
}

/// Whether an exclusive file is at a version that the last commit `tip` does not have.
fn is_taken(
    store: &Option<LocalStore>,
    tip: Option<ObjectId>,
    path: &str,
    known: &FileState,
) -> Result<bool> {
    let Some(store) = store.as_ref().filter(|_| taken::is_exclusive(known)) else {
        return Ok(false);
    };
    let files = crate::local_merge::flat(store, tip)?;
    Ok(!taken::is_at(known, files.get(path.as_bytes())))
}

/// The exclusive files whose recorded revision builds on what the commit `at`, which has `entries`, has of them.
fn newer_here(
    lines: &mut Lines<'_>,
    (store, at): (&LocalStore, ObjectId),
    state: &BTreeMap<String, FileState>,
    entries: &[api::FileEntry],
) -> Result<BTreeSet<String>> {
    let there: BTreeMap<&str, Option<u64>> = entries
        .iter()
        .map(|e| (e.path.as_str(), e.revision))
        .collect();
    let there = |path: &str| there.get(path).copied().flatten();
    let files = state.iter().filter_map(|(path, k)| {
        let mine = k.revision.filter(|r| *r != 0)?;
        (!k.legacy && taken::is_exclusive(k)).then_some((path, k, mine))
    });
    let files: Vec<(&String, &FileState, u64)> = files.collect();
    let gone = files.iter().filter(|(path, ..)| there(path).is_none());
    let gone: Vec<&str> = gone.map(|(path, ..)| path.as_str()).collect();
    lines.read_gone(store, at, &gone)?;
    let unsure = files
        .iter()
        .filter(|(path, _, mine)| there(path).is_none_or(|r| r < *mine));
    let unsure: Vec<_> = unsure.map(|(p, _, mine)| (p.to_string(), *mine)).collect();
    lines.find(&unsure, &[at])?;
    let mut newer = BTreeSet::new();
    for (path, known, mine) in files {
        let is_newer = match there(path) {
            Some(revision) => {
                mine > revision && {
                    let content = content_at(store, &at, path);
                    lines.includes(path, mine, (revision, content.as_deref()))?
                }
            }
            None => lines.order(store, (at, path, None), known)? == Some(Ordering::Less),
        };
        if is_newer {
            newer.insert(path.clone());
        }
    }
    Ok(newer)
}

/// What a plan did.
#[derive(Default)]
pub(crate) struct Done {
    updated: usize,
    removed: usize,
    skipped: Vec<String>,
}

impl Done {
    pub(crate) fn print(&self) {
        if self.removed > 0 {
            println!("updated {} file(s), removed {}", self.updated, self.removed);
        } else {
            println!("updated {} file(s)", self.updated);
        }
        for line in &self.skipped {
            println!("skipped {line}");
        }
    }
}

/// Removes the file at `path` if it still is what was `seen` there.
pub(crate) fn remove(ws: &Workspace, path: &str, seen: &Seen) -> Result<()> {
    let target = ws.dest(path)?;
    if !seen.exists() {
        return Ok(());
    }
    seen.check(ws, path)?;
    set_read_only(&target, false)?;
    std::fs::remove_file(&target).map_err(|e| anyhow::anyhow!("removing {}: {e}", target.display()))
}

/// How the work that is in the way of an incoming file is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Held {
    Edited,
    Staged,
    /// Staged and not tracked before.
    StagedNew,
    Untracked,
}

impl Held {
    pub(crate) fn of(tracked: bool, staged: bool) -> Self {
        match (tracked, staged) {
            (true, false) => Self::Edited,
            (true, true) => Self::Staged,
            (false, true) => Self::StagedNew,
            (false, false) => Self::Untracked,
        }
    }

    /// How a person who keeps the content elsewhere gets it out of the way.
    pub(crate) fn way_out(self) -> &'static str {
        match self {
            Self::Edited => "copy it aside and put it back with `pyn checkout --yes -- <path>`",
            Self::Staged => {
                "copy it aside, then run `pyn restore --staged <path>` and `pyn checkout --yes -- <path>`"
            }
            Self::StagedNew => "run `pyn restore --staged <path>` and move it away",
            Self::Untracked => "move it away or remove it",
        }
    }
}

/// The paths whose local work a command would overwrite.
#[derive(Default)]
pub(crate) struct Blocked {
    pub shared: BTreeMap<String, Held>,
    /// With each whether `pyn lock` can keep one side: nobody else holds the lock, and the server still has the file.
    pub exclusive: BTreeMap<String, (Held, bool)>,
    /// Unedited files of another branch that the person has locked and the server's branch no longer has.
    gone: Vec<String>,
    /// How to put those back.
    put_back: String,
}

impl Blocked {
    /// The refusal of `what`, which has changed nothing; nothing in the way is no refusal. `stored` is whether the
    /// workspace has the local store, without which there is no stash and a commit needs the newest revision.
    pub(crate) fn refuse(&self, what: &str, stored: bool) -> Result<()> {
        let mut parts = Vec::new();
        for (held, paths) in by_held(self.shared.iter().map(|(p, h)| (p, *h))) {
            let (whose, way) = match held {
                Held::Untracked => ("the following untracked files", held.way_out().to_string()),
                _ if stored => (
                    "your local changes to the following files",
                    format!("commit or stash each, or {}", held.way_out()),
                ),
                _ => (
                    "your local changes to the following files",
                    held.way_out().to_string(),
                ),
            };
            parts.push(format!(
                "error: {whose} would be overwritten by {what}:\n\t{}\n{way}; then run the command again",
                paths.join("\n\t")
            ));
        }
        const BOTH: &str =
            "error: the following exclusive files were changed here and on the server, so";
        let choice: Vec<&str> = (self.exclusive.iter())
            .filter(|(_, (_, choice))| *choice)
            .map(|(path, _)| path.as_str())
            .collect();
        if !choice.is_empty() {
            parts.push(format!(
                "{BOTH} {what} cannot bring them:\n\t{}\n\
                 keep one side of each with `pyn lock --keep-mine <path>` or `pyn lock --take-theirs <path>`, and run the \
                 command again",
                choice.join("\n\t")
            ));
        }
        let rest = (self.exclusive.iter())
            .filter(|(_, (_, choice))| !choice)
            .map(|(path, (held, _))| (path, *held));
        for (held, paths) in by_held(rest) {
            parts.push(format!(
                "{BOTH} {what} cannot bring them, and no side can be chosen while somebody else holds the lock or once \
                 the file was deleted on the server:\n\t{}\n{}; then run the command again",
                paths.join("\n\t"),
                held.way_out()
            ));
        }
        if !self.gone.is_empty() {
            parts.push(format!(
                "error: you hold the lock of the following files, which were deleted on the server, so {what} would \
                 remove them:\n\t{}\n{}",
                self.gone.join("\n\t"),
                self.put_back
            ));
        }
        if parts.is_empty() {
            return Ok(());
        }
        Err(Rejected(format!("{}\nnothing was changed", parts.join("\n"))).into())
    }
}

fn by_held<'a>(paths: impl Iterator<Item = (&'a String, Held)>) -> BTreeMap<Held, Vec<&'a str>> {
    let mut by: BTreeMap<Held, Vec<&str>> = BTreeMap::new();
    for (path, held) in paths {
        by.entry(held).or_default().push(path);
    }
    by
}

/// Whether the lock on `entry`, if there is one, is somebody else's.
pub(crate) fn locked_by_other(backend: &dyn Backend, entry: &api::FileEntry) -> Result<bool> {
    Ok(match &entry.lock {
        Some(lock) => !lock.held_by(&backend.whoami()?),
        None => false,
    })
}
