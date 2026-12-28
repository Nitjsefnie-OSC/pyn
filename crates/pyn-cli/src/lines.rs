//! Which revisions of a path a revision builds on. They are numbered across all branches, so only the history of a
//! revision says so. That never changes: an answer is kept in the workspace for as long as it records the file.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::Result;
use pyn_object::ObjectId;
use pyn_proto as api;
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::local_store::{LocalStore, parse_id};
use crate::local_switch;
use crate::workspace::{FileState, Workspace};

/// A revision of a path with those that it builds on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Line {
    pub(crate) commit: String,
    pub(crate) content: String,
    /// Regular for one that an older pyn kept.
    #[serde(default)]
    pub(crate) file_mode: api::FileMode,
    /// The revisions in the history of its commit, by number, with their content.
    upto: BTreeMap<u64, String>,
}

type Files = BTreeMap<String, BTreeMap<u64, Line>>;

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    /// The address of the repository whose revisions these are.
    repo: String,
    files: Files,
}

/// The revisions of paths, each asked for once.
pub(crate) struct Lines<'a> {
    backend: &'a dyn Backend,
    ws: &'a Workspace,
    store: Option<&'a LocalStore>,
    known: Option<Files>,
    /// Asked for, and not in any history the server gave.
    missing: BTreeSet<(String, u64)>,
    /// The revisions of a path at a commit or branch, oldest first; `None` when they cannot be had.
    histories: BTreeMap<(Option<String>, String), Option<Vec<api::Revision>>>,
}

impl<'a> Lines<'a> {
    pub(crate) fn new(
        backend: &'a dyn Backend,
        ws: &'a Workspace,
        store: Option<&'a LocalStore>,
    ) -> Self {
        Self {
            backend,
            ws,
            store,
            known: None,
            missing: BTreeSet::new(),
            histories: BTreeMap::new(),
        }
    }

    /// Whether `revision` is `other` or builds on it; not when the server does not say so, or when `other` has another
    /// `content` by now: a server restored from a backup gives its numbers out again.
    pub(crate) fn includes(
        &mut self,
        path: &str,
        revision: u64,
        (other, content): (u64, Option<&str>),
    ) -> Result<bool> {
        // A revision never builds on one with a higher number.
        if other > revision || other == 0 {
            return Ok(other == 0);
        }
        if self.store.is_some_and(LocalStore::standalone) {
            return Ok(true);
        }
        if other == revision {
            let line = self.line(path, revision);
            return Ok(line.is_none_or(|l| Some(l.content.as_str()) == content));
        }
        let (line, Some(content)) = (self.of(path, revision)?, content) else {
            return Ok(false);
        };
        Ok(line.is_some_and(|l| l.upto.get(&other).is_some_and(|c| c == content)))
    }

    /// Whether the version of `path` at the commit `under` is an earlier one than at `over`, for versions with no number.
    pub(crate) fn older(&mut self, path: &str, under: &str, over: &str) -> Result<bool> {
        let last = self.history(path, Some(under))?.and_then(<[_]>::last);
        let Some(then) = last.map(|r| r.commit.clone()) else {
            return Ok(false);
        };
        let all = self.history(path, Some(over))?.and_then(<[_]>::split_last);
        Ok(all.is_some_and(|(_, before)| before.iter().any(|r| r.commit == then)))
    }

    /// Whether the history of `path` at the commit `at` has had this content and mode; also when it cannot be had.
    pub(crate) fn had(
        &mut self,
        path: &str,
        at: &str,
        (content, file_mode): (&str, api::FileMode),
    ) -> Result<bool> {
        let all = self.history(path, Some(at))?;
        Ok(all.is_none_or(|all| {
            all.iter()
                .any(|r| r.content == content && r.file_mode == file_mode)
        }))
    }

    /// The content id of a revision; `None` as for [`Self::of`].
    pub(crate) fn content(&mut self, path: &str, revision: u64) -> Result<Option<String>> {
        Ok(self.of(path, revision)?.map(|l| l.content.clone()))
    }

    /// Whether [`Self::includes`] answers for `revision` without a request.
    pub(crate) fn knows(&mut self, path: &str, revision: u64) -> bool {
        self.line(path, revision).is_some()
    }

    /// Whether the server's branch has the revision while its commit `at` does not yet; not when the server does not say
    /// so.
    pub(crate) fn came_after(&mut self, path: &str, revision: u64, at: &ObjectId) -> Result<bool> {
        let has = |all: &[api::Revision]| all.iter().any(|r| r.id == Some(revision));
        let then = self.history(path, Some(&at.to_hex()))?.map(has);
        Ok(then == Some(false) && self.history(path, None)?.is_some_and(has))
    }

    /// `None` when no branch of the server that is known here has the revision, or the server does not answer.
    pub(crate) fn of(&mut self, path: &str, revision: u64) -> Result<Option<&Line>> {
        self.find(&[(path.to_string(), revision)], &[])?;
        Ok(self.line(path, revision))
    }

    fn line(&mut self, path: &str, revision: u64) -> Option<&Line> {
        self.files().get(path)?.get(&revision)
    }

    fn files(&mut self) -> &mut Files {
        let (backend, ws) = (self.backend, self.ws);
        self.known.get_or_insert_with(|| load(backend, ws).files)
    }

    /// Finds out about the revisions in `wanted` that are not known yet, with one request for all of them per place
    /// that is looked at: the commits `near`, then the server's branches.
    pub(crate) fn find(&mut self, wanted: &[(String, u64)], near: &[ObjectId]) -> Result<()> {
        let mut left: BTreeSet<(String, u64)> = wanted.iter().cloned().collect();
        left.retain(|(path, revision)| *revision > 0 && !self.knows(path, *revision));
        left.retain(|one| !self.missing.contains(one));
        if left.is_empty() || self.store.is_some_and(LocalStore::standalone) {
            return Ok(());
        }
        let mut found = Files::new();
        let (with, without) = self.branches(&left)?;
        let mut places: Vec<_> = with.into_iter().map(Some).collect();
        places.extend(near.iter().map(|id| Some(id.to_hex())));
        places.push(None);
        places.extend(without.into_iter().map(Some));
        // What was read already costs nothing.
        places.sort_by_key(|at| {
            let read = |(path, _): &(String, u64)| (at.clone(), path.clone());
            !left
                .iter()
                .all(|one| self.histories.contains_key(&read(one)))
        });
        for at in places {
            if left.is_empty() {
                break;
            }
            self.read(at.as_deref(), left.iter().map(|(path, _)| path.as_str()))?;
            for (path, revision) in std::mem::take(&mut left) {
                match self.line_in(&path, revision, at.as_deref())? {
                    Some(line) => {
                        let of_path = found.entry(path).or_default();
                        of_path.insert(revision, line);
                    }
                    None => drop(left.insert((path, revision))),
                }
            }
        }
        self.missing.extend(left);
        for (path, lines) in &found {
            let of_path = self.files().entry(path.clone()).or_default();
            of_path.extend(lines.clone());
        }
        if !found.is_empty() {
            // Without the cache the next command asks again.
            let _ = keep(self.backend, self.ws, found);
        }
        Ok(())
    }

    /// The server's branches: those whose last commit has a wanted file as the workspace records it, and the others.
    fn branches(&self, wanted: &BTreeSet<(String, u64)>) -> Result<(Vec<String>, Vec<String>)> {
        let Some(store) = self.store else {
            return Ok(Default::default());
        };
        let state = self.ws.load_state()?;
        let has = |tip: &ObjectId| {
            wanted.iter().any(|(path, revision)| {
                state
                    .get(path)
                    .filter(|k| k.revision == Some(*revision))
                    .is_some_and(|k| content_at(store, tip, path).as_deref() == Some(&k.hash))
            })
        };
        let (mut with, mut without) = (Vec::new(), Vec::new());
        for (name, tip) in store.remote_heads()? {
            match has(&tip) {
                true => with.push(name),
                false => without.push(name),
            }
        }
        Ok((with, without))
    }

    /// The line of a revision that the history read at `at` has.
    fn line_in(&mut self, path: &str, revision: u64, at: Option<&str>) -> Result<Option<Line>> {
        let store = self.store;
        let Some(all) = self.history(path, at)? else {
            return Ok(None);
        };
        let Some(own) = all.iter().find(|r| r.id == Some(revision)).cloned() else {
            return Ok(None);
        };
        let upto = match before(all, &own).or_else(|| stored(store?, all, &own)) {
            Some(upto) => upto,
            None => match self.history(path, Some(&own.commit))? {
                Some(all) => contents(all),
                None => return Ok(None),
            },
        };
        Ok(Some(Line {
            commit: own.commit,
            content: own.content,
            file_mode: own.file_mode,
            upto,
        }))
    }

    fn history(&mut self, path: &str, at: Option<&str>) -> Result<Option<&[api::Revision]>> {
        self.read(at, [path])?;
        let key = (at.map(str::to_string), path.to_string());
        Ok(self.histories.get(&key).and_then(Option::as_deref))
    }

    /// Takes the whole history of `path` on the workspace's branch, as a command has just received it.
    pub(crate) fn received(&mut self, path: &str, all: Vec<api::Revision>) {
        self.histories.insert((None, path.to_string()), Some(all));
    }

    /// Reads the histories of `paths` at a commit or branch, all with one request.
    fn read<'p>(
        &mut self,
        at: Option<&str>,
        paths: impl IntoIterator<Item = &'p str>,
    ) -> Result<()> {
        let key = |path: &str| (at.map(str::to_string), path.to_string());
        let paths: BTreeSet<&str> = (paths.into_iter())
            .filter(|path| !self.histories.contains_key(&key(path)))
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        let api = self.backend.pyn_server("history")?;
        let paths: Vec<&str> = paths.into_iter().collect();
        let mut all = crate::pyn_server::path_histories_at(api, &paths, at);
        for path in paths {
            self.histories.insert(key(path), all.remove(path));
        }
        Ok(())
    }

    /// Reads, at once, what [`Self::order`] asks about `paths` that the commit `at` does not have.
    pub(crate) fn read_gone(
        &mut self,
        store: &LocalStore,
        at: ObjectId,
        paths: &[&str],
    ) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        for base in local_switch::newest_known(store, &at, &store.on_server()?)? {
            self.read(Some(&base.to_hex()), paths.iter().copied())?;
        }
        Ok(())
    }

    /// The newest revision of `path` in the server's commits that `at` builds on; the outer `None` when the server does
    /// not say.
    fn last_at(
        &mut self,
        store: &LocalStore,
        path: &str,
        at: ObjectId,
    ) -> Result<Option<Option<api::Revision>>> {
        let mut last: Option<api::Revision> = None;
        for base in local_switch::newest_known(store, &at, &store.on_server()?)? {
            let Some(all) = self.history(path, Some(&base.to_hex()))? else {
                return Ok(None);
            };
            last = last
                .into_iter()
                .chain(all.iter().cloned())
                .max_by_key(|r| r.id);
        }
        Ok(Some(last))
    }

    /// How the version `there` of the commit `at` stands to the `taken` one: before it, after it, or neither.
    pub(crate) fn order(
        &mut self,
        store: &LocalStore,
        (at, path, there): (ObjectId, &str, Option<&api::SnapshotEntry>),
        taken: &FileState,
    ) -> Result<Option<Ordering>> {
        let last = match there {
            Some(_) => None,
            None => match self.last_at(store, path, at)? {
                Some(last) => last,
                None => return Ok(None),
            },
        };
        let Some(mine) = taken.revision else {
            return Ok(None);
        };
        let Some(line) = self.of(path, mine)? else {
            return Ok(None);
        };
        let (before, revision) = match (there, &last) {
            _ if line.content != taken.hash => return Ok(None),
            // Content of a commit the server lacks is an edit of the revision it is listed with.
            (Some(there), _) => (
                there.revision != Some(mine)
                    && line.upto.get(&there.revision.unwrap_or_default()) == Some(&there.content),
                there.revision.unwrap_or_default(),
            ),
            (None, Some(last)) => (
                last.deleted
                    && last.id != Some(mine)
                    && line.upto.get(&last.id.unwrap_or_default()) == Some(&last.content),
                last.id.unwrap_or_default(),
            ),
            (None, None) => (true, 0),
        };
        if before {
            return Ok(Some(Ordering::Less));
        }
        let after = revision > 0 && self.includes(path, revision, (mine, Some(&taken.hash)))?;
        Ok(after.then_some(Ordering::Greater))
    }
}

fn contents(all: &[api::Revision]) -> BTreeMap<u64, String> {
    all.iter()
        .filter_map(|r| Some((r.id?, r.content.clone())))
        .collect()
}

/// What `own` builds on, when each revision up to it in `all`, a history that has it, is based on the one before.
fn before(all: &[api::Revision], own: &api::Revision) -> Option<BTreeMap<u64, String>> {
    let mut last = None;
    for r in all.iter().filter(|r| r.id.is_some() && r.id <= own.id) {
        if r.base != last {
            return None;
        }
        last = r.id;
    }
    let mut upto = contents(all);
    upto.retain(|id, _| *id <= own.id.unwrap_or_default());
    Some(upto)
}

/// What `own` builds on of `all`, a history that has it, by the commits here; `None` when one is not here.
fn stored(
    store: &LocalStore,
    all: &[api::Revision],
    own: &api::Revision,
) -> Option<BTreeMap<u64, String>> {
    let here = |r: &api::Revision| {
        let id = parse_id(&r.commit).ok()?;
        store.has(&id).ok()?.then_some(id)
    };
    let below = store.reach(vec![here(own)?]).ok()?;
    let mut upto = BTreeMap::new();
    for (r, id) in all.iter().filter_map(|r| Some((r, r.id?))) {
        if Some(id) <= own.id && below.contains(&here(r)?) {
            upto.insert(id, r.content.clone());
        }
    }
    Some(upto)
}

/// The content id of the file at `path` in a commit of the store.
pub(crate) fn content_at(store: &LocalStore, commit: &ObjectId, path: &str) -> Option<String> {
    version_at(store, commit, path).map(|(content, _)| content)
}

/// The content id and file mode `path` has in `commit`.
pub(crate) fn version_at(
    store: &LocalStore,
    commit: &ObjectId,
    path: &str,
) -> Option<(String, api::FileMode)> {
    let mut id = store.tree_of(Some(*commit)).ok()??;
    let mut mode = None;
    for name in path.split('/') {
        let entries = store.repo().tree(&id).ok()?;
        let found = entries.iter().find(|e| e.name == name.as_bytes())?;
        (id, mode) = (found.id, Some(found.mode));
    }
    Some((id.to_hex(), crate::local_sync::api_mode(mode?).ok()?))
}

fn cache_path(ws: &Workspace) -> PathBuf {
    ws.state_dir().join("lines.json")
}

fn repo_of(backend: &dyn Backend) -> String {
    let api = backend.pyn_server("history").ok();
    api.map_or_else(String::new, |api| {
        format!("{}/{}", api.base, api.repo.as_deref().unwrap_or_default())
    })
}

/// A cache that is missing, damaged or of another repository knows nothing.
fn load(backend: &dyn Backend, ws: &Workspace) -> Cache {
    let repo = repo_of(backend);
    let text = std::fs::read(cache_path(ws)).unwrap_or_default();
    let found: Option<Cache> = serde_json::from_slice(&text).ok();
    let mut cache = found.filter(|c| c.repo == repo).unwrap_or(Cache {
        repo,
        files: Files::new(),
    });
    for lines in cache.files.values_mut() {
        lines.retain(|id, line| line.upto.get(id) == Some(&line.content));
    }
    cache
}

/// Adds `found` to the cache, and drops what neither a file's record nor a local commit names any more.
fn keep(backend: &dyn Backend, ws: &Workspace, found: Files) -> Result<()> {
    let state = ws.load_state()?;
    let mut cache = load(backend, ws);
    for (path, lines) in found {
        cache.files.entry(path).or_default().extend(lines);
    }
    let made_on = crate::edit_base::all_made_on(ws)?;
    cache.files.retain(|path, lines| {
        let recorded = state.get(path).and_then(|k| k.revision);
        lines.retain(|id, _| {
            recorded == Some(*id) || made_on.get(path).is_some_and(|ids| ids.contains(id))
        });
        !lines.is_empty()
    });
    let file = cache_path(ws);
    Ok(crate::platform::write_whole(
        &file,
        &serde_json::to_vec(&cache)?,
    )?)
}

/// Whether the server has `content` under the `revision` that `known` records with other content: one restored from a
/// backup gives its numbers out again. A record of local committed content says nothing about its revision's own.
pub(crate) fn is_replaced(
    ws: &Workspace,
    path: &str,
    known: Option<&FileState>,
    (revision, content): (Option<u64>, &str),
) -> Result<bool> {
    let same_number = |k: &&FileState| !k.legacy && revision.is_some() && k.revision == revision;
    let Some(known) = known.filter(same_number) else {
        return Ok(false);
    };
    Ok(known.hash != content && !crate::edit_base::is_recorded(ws, path, &parse_id(&known.hash)?)?)
}

/// Drops the lines of revisions whose number now records other content, as the server gave it out again, and with each
/// line the number in the records of the commits made on it.
pub(crate) fn drop_replaced(ws: &Workspace) -> Result<()> {
    let text = std::fs::read(cache_path(ws)).unwrap_or_default();
    let Ok(mut cache) = serde_json::from_slice::<Cache>(&text) else {
        return Ok(());
    };
    let state = ws.load_state()?;
    let mut dropped = false;
    for (path, lines) in &mut cache.files {
        let known = state.get(path);
        let Some(mine) = known.and_then(|k| k.revision) else {
            continue;
        };
        let Some(line) = lines.get(&mine) else {
            continue;
        };
        if is_replaced(ws, path, known, (Some(mine), &line.content))? {
            // First: while the line is there, the number does not pass.
            crate::edit_base::forget_revision(ws, path, mine)?;
            lines.remove(&mine);
            dropped = true;
        }
    }
    if dropped {
        crate::platform::write_whole(&cache_path(ws), &serde_json::to_vec(&cache)?)?;
    }
    Ok(())
}

/// Finds out, right after a lock or an update, about the files that it brought in newer than the last commit, so that no
/// later command has to ask. `received` is the history of a path on the branch that came with it.
pub(crate) fn learn(
    backend: &dyn Backend,
    ws: &Workspace,
    received: Option<(&str, Vec<api::Revision>)>,
    near: Option<&str>,
) -> Result<()> {
    let Some(store) = LocalStore::open(ws).filter(|s| !s.standalone()) else {
        return Ok(());
    };
    drop_replaced(ws)?;
    let tip = store.tip(&crate::branch::name(Some(ws)))?;
    let committed = crate::local_merge::flat(&store, tip)?;
    let wanted: Vec<(String, u64)> = (ws.load_state()?.into_iter())
        .filter(|(_, k)| !k.legacy && crate::taken::is_exclusive(k))
        .filter(|(path, k)| !crate::taken::is_at(k, committed.get(path.as_bytes())))
        .filter_map(|(path, k)| Some((path, k.revision?)))
        .collect();
    let mut lines = Lines::new(backend, ws, Some(&store));
    if let Some((path, all)) = received {
        lines.received(path, all);
    }
    let near: Vec<ObjectId> = near.and_then(|id| parse_id(id).ok()).into_iter().collect();
    lines.find(&wanted, &near)
}
