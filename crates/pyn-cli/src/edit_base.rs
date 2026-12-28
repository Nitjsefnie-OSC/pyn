//! The revision an exclusive copy's changes build on, against the revision the commit below them has. Recording an
//! edit of an older revision on top of a newer one would replace the newer one unseen, and the server cannot tell: it
//! only sees a commit on its head. So commit and push refuse it until one side is kept.
//!
//! Each local commit's exclusive content is recorded with the revision it was edited from, in the workspace state keyed
//! by path and blob id, so no commit id changes. Where commits have the same content made on different revisions, they
//! are recorded by their ids too, and whatever rewrites a commit records the new one. Push compares it with the server's.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use pyn_gitwork::Pathspec;
use pyn_object::ObjectId;
use pyn_proto as api;
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::lines::{Lines, content_at};
use crate::local_store::{LocalStore, parse_id};
use crate::local_sync::{Outgoing, Written};
use crate::localfile;
use crate::staging::Index;
use crate::workspace::Workspace;

/// An exclusive path whose copy builds on revision `base` (none when it is not known) while the commit below has `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Behind {
    pub path: String,
    pub base: Option<u64>,
    pub head: u64,
}

/// One line per path, saying what it builds on and what `below` has.
pub fn lines(behind: &[Behind], below: &str) -> String {
    behind
        .iter()
        .map(|b| match b.base {
            Some(base) => format!(
                "\n  {}: {}, {below} has revision {}",
                b.path,
                crate::stale_edit::built_on(base),
                b.head
            ),
            None => format!(
                "\n  {}: your copy is not recorded as made on any revision, {below} has revision {}",
                b.path, b.head
            ),
        })
        .collect()
}

const DELETED: &str = "deleted";
const BASES: &str = "state/edit_bases.toml";

/// The revision each local commit's content of an exclusive path was edited from.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Bases {
    /// By path, then blob id (or `deleted`): the revision for every commit that `commits` does not name. It never goes up
    /// while the content is recorded. An older pyn reads only this table and drops the other, and so refuses rather than
    /// overwrites.
    #[serde(default)]
    files: BTreeMap<String, BTreeMap<String, u64>>,
    /// By path, blob id and commit id: the revision of commits that have the same content made on several. A commit not
    /// listed counts by `files`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    commits: BTreeMap<String, BTreeMap<String, BTreeMap<String, u64>>>,
}

/// The content `blob` that `commit` gave `path` was edited from revision `base`.
struct Edit {
    commit: ObjectId,
    path: String,
    blob: String,
    base: u64,
}

impl Bases {
    /// One file for the repository: the store and its branches are shared by every work tree.
    fn file(ws: &Workspace) -> std::path::PathBuf {
        ws.shared_local().join(BASES)
    }

    /// Loads, changes and saves the records while no other command does the same.
    fn edit<T>(ws: &Workspace, run: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        crate::workspace_lock::shared_state(ws, || {
            let mut bases = Self::load(ws)?;
            let out = run(&mut bases)?;
            bases.save(ws)?;
            Ok(out)
        })
    }

    fn load(ws: &Workspace) -> Result<Self> {
        Self::read(&Self::file(ws))
    }

    fn read(file: &Path) -> Result<Self> {
        match std::fs::read_to_string(file) {
            Ok(text) => toml::from_str(&text).with_context(|| {
                format!(
                    "{} is damaged; delete it, and commits made before then are taken as edits of an unknown revision",
                    file.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, ws: &Workspace) -> Result<()> {
        let file = Self::file(ws);
        if self.files.is_empty() {
            return match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        std::fs::create_dir_all(file.parent().context("state folder")?)?;
        crate::platform::write_whole(&file, toml::to_string_pretty(self)?.as_bytes())
            .with_context(|| format!("writing {}", file.display()))
    }

    fn get(&self, path: &str, blob: &str) -> Option<u64> {
        self.files.get(path)?.get(blob).copied()
    }

    fn put(&mut self, path: &str, blob: &str, base: u64) {
        self.files
            .entry(path.to_string())
            .or_default()
            .insert(blob.to_string(), base);
    }

    /// The commits with this content that are recorded by their id.
    fn named(&self, path: &str, blob: &str) -> Option<&BTreeMap<String, u64>> {
        self.commits.get(path)?.get(blob)
    }

    /// The content of `path` at `commit` and what it was made on, if that commit is recorded by its id.
    fn own(&self, path: &str, commit: &ObjectId) -> Option<(&String, u64)> {
        let id = commit.to_hex();
        let mut blobs = self.commits.get(path)?.iter();
        blobs.find_map(|(blob, commits)| Some((blob, *commits.get(&id)?)))
    }

    /// What the content `blob` that `commit` itself gave the path was made on.
    fn of(&self, path: &str, blob: &str, commit: &ObjectId) -> Option<u64> {
        let any = self.get(path, blob)?;
        let own = self.named(path, blob).and_then(|c| c.get(&commit.to_hex()));
        Some(own.copied().unwrap_or(any))
    }

    /// Records `edits`, and leaves what every other local commit with the same content was made on as it is.
    fn record(&mut self, store: &LocalStore, edits: Vec<Edit>) -> Result<()> {
        let made: Vec<ObjectId> = edits.iter().map(|e| e.commit).collect();
        let mut read = None;
        for edit in edits {
            let (path, blob) = (edit.path, edit.blob);
            // `Lineage::origins` passes over a merge that is not named where the commit below it is.
            let commits = self.named(&path, &blob);
            let told = commits.is_none_or(|c| c.contains_key(&edit.commit.to_hex()));
            match self.of(&path, &blob, &edit.commit) {
                Some(had) if had == edit.base && told => continue,
                Some(_) => {}
                None => {
                    self.put(&path, &blob, edit.base);
                    continue;
                }
            }
            let (live, written) = match &mut read {
                Some(read) => read,
                unread => {
                    let live = local_commits(store, made.clone())?;
                    let written = written_by(store, &live)?;
                    unread.insert((live, written))
                }
            };
            let same = (path, blob);
            let others = written.get(&same).into_iter().flatten();
            let (path, blob) = &same;
            let mut each: BTreeMap<String, u64> = others
                .filter_map(|id| Some((id.to_hex(), self.of(path, blob, id)?)))
                .collect();
            // A merge that kept its first side did not write the content, but has a record.
            for (id, base) in self.named(path, blob).into_iter().flatten() {
                if live.contains(&parse_id(id)?) {
                    each.insert(id.clone(), *base);
                }
            }
            each.insert(edit.commit.to_hex(), edit.base);
            // A commit that no branch reaches, as on a detached HEAD, is not among them: what counts for it must not go up.
            let all = each.values().copied().chain(self.get(path, blob));
            let lowest = all.min().unwrap_or(edit.base);
            self.forget(path, blob);
            self.put(path, blob, lowest);
            if each.values().any(|base| *base != lowest) {
                let named = self.commits.entry(path.clone()).or_default();
                named.insert(blob.clone(), each);
            }
        }
        Ok(())
    }

    fn forget(&mut self, path: &str, blob: &str) {
        fn remove<T>(from: &mut BTreeMap<String, BTreeMap<String, T>>, path: &str, blob: &str) {
            if let Some(blobs) = from.get_mut(path) {
                blobs.remove(blob);
                if blobs.is_empty() {
                    from.remove(path);
                }
            }
        }
        remove(&mut self.files, path, blob);
        remove(&mut self.commits, path, blob);
    }
}

/// Whether a local commit is recorded to have made the content `blob` of an exclusive path.
pub fn is_recorded(ws: &Workspace, path: &str, blob: &ObjectId) -> Result<bool> {
    Ok(Bases::load(ws)?.get(path, &blob.to_hex()).is_some())
}

/// Records the local commits made on `revision` of `path` as made on none, once the server has other content under that
/// number: the number would make them pass for edits of that content.
pub(crate) fn forget_revision(ws: &Workspace, path: &str, revision: u64) -> Result<()> {
    Bases::edit(ws, |bases| {
        let any = bases.files.get_mut(path).into_iter();
        let named = bases.commits.get_mut(path).into_iter();
        let named = named.flat_map(BTreeMap::values_mut);
        any.chain(named)
            .flat_map(BTreeMap::values_mut)
            .filter(|base| **base == revision)
            .for_each(|base| *base = 0);
        Ok(())
    })
}

/// The revisions that the local commits here were made on, by path.
pub(crate) fn all_made_on(ws: &Workspace) -> Result<BTreeMap<String, BTreeSet<u64>>> {
    let bases = Bases::load(ws)?;
    let mut all: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    for (path, blobs) in bases.files {
        all.entry(path).or_default().extend(blobs.into_values());
    }
    for (path, blobs) in bases.commits {
        let named = blobs.into_values().flat_map(BTreeMap::into_values);
        all.entry(path).or_default().extend(named);
    }
    Ok(all)
}

/// The revisions that the local commits of a store were made on, read when the first is asked for.
pub(crate) struct MadeOn<'a> {
    store: &'a LocalStore,
    bases: Option<Bases>,
    lineage: Option<Lineage<'a>>,
}

impl<'a> MadeOn<'a> {
    pub(crate) fn new(store: &'a LocalStore) -> Self {
        Self {
            store,
            bases: None,
            lineage: None,
        }
    }

    /// What the `content` that `path` has at the commit `at` was made on, by the commit under it that it is from.
    pub(crate) fn of(&mut self, at: ObjectId, path: &str, content: &str) -> Result<Option<u64>> {
        let bases = Self::read(&mut self.bases, self.store)?;
        let any = bases.get(path, content);
        if bases.named(path, content).is_none() {
            return Ok(any);
        }
        Ok(match self.origin(at, path)? {
            Some(Origin::Local(commit, blob)) if blob == content => {
                Self::read(&mut self.bases, self.store)?.of(path, content, &commit)
            }
            _ => any,
        })
    }

    /// What the local commit that left `path` as it is at the commit `at`, also without a file, made that on; `None`
    /// where the server's own commits left it so, or the commit has no record.
    pub(crate) fn of_local(&mut self, at: ObjectId, path: &str) -> Result<Option<u64>> {
        Ok(match self.origin(at, path)? {
            Some(Origin::Local(commit, blob)) => {
                Self::read(&mut self.bases, self.store)?.of(path, &blob, &commit)
            }
            _ => None,
        })
    }

    fn read<'b>(bases: &'b mut Option<Bases>, store: &LocalStore) -> Result<&'b Bases> {
        Ok(match bases {
            Some(bases) => bases,
            unread => {
                let shared = store.repo().objects().dir().ancestors().nth(2);
                let file = shared.context("the folder of the store")?.join(BASES);
                unread.insert(Bases::read(&file)?)
            }
        })
    }

    fn origin(&mut self, at: ObjectId, path: &str) -> Result<Option<Origin>> {
        let bases = Self::read(&mut self.bases, self.store)?;
        let lineage = match &mut self.lineage {
            Some(lineage) => lineage,
            unread => unread.insert(Lineage::new(self.store)?),
        };
        let mut origins = lineage.origins(bases, at, BTreeSet::from([path.to_string()]))?;
        Ok(origins.remove(path))
    }
}

fn key(blob: Option<&ObjectId>) -> String {
    blob.map_or_else(|| DELETED.to_string(), ObjectId::to_hex)
}

/// Finds out before a commit is made that the records can be read, so a damaged file does not stop it after the branch moved.
pub fn ensure_readable(ws: &Workspace) -> Result<()> {
    Bases::load(ws).map(|_| ())
}

/// What `commit` changes against `parent`: path and content key.
pub fn changes(
    store: &LocalStore,
    parent: Option<ObjectId>,
    commit: &ObjectId,
) -> Result<BTreeMap<String, String>> {
    let (before, after) = (store.tree_of(parent)?, store.tree_of(Some(*commit))?);
    Ok(store
        .repo()
        .diff_trees(before.as_ref(), after.as_ref(), &Pathspec::default())?
        .into_iter()
        .map(|c| {
            (
                String::from_utf8_lossy(&c.path).into_owned(),
                key(c.new.as_ref().map(|e| &e.id)),
            )
        })
        .collect())
}

/// What `id` changes against its first parent.
fn written(store: &LocalStore, id: &ObjectId) -> Result<BTreeMap<String, String>> {
    let first = store.repo().commit(id)?.parents.first().copied();
    changes(store, first, id)
}

/// The commits that the server lacks, under the local branches and `also`.
fn local_commits(store: &LocalStore, also: Vec<ObjectId>) -> Result<HashSet<ObjectId>> {
    let held = store.on_server()?;
    let mut tips = also;
    tips.extend(store.heads()?.into_iter().map(|(_, id)| id));
    let mut found = store.reach(tips)?;
    found.retain(|id| !held.contains(id));
    Ok(found)
}

/// The `commits` by each path and content key they wrote.
fn written_by(
    store: &LocalStore,
    commits: &HashSet<ObjectId>,
) -> Result<HashMap<(String, String), Vec<ObjectId>>> {
    let mut found: HashMap<_, Vec<ObjectId>> = HashMap::new();
    for id in commits {
        for change in written(store, id)? {
            found.entry(change).or_default().push(*id);
        }
    }
    Ok(found)
}

/// What gave a path the content it has at a commit.
enum Origin {
    /// A commit the server has.
    Server(ObjectId),
    /// A commit the server lacks, which left the path with the content of this key.
    Local(ObjectId, String),
}

/// A commit's parents, each with what the commit changes against it.
type Links = Vec<(Option<ObjectId>, BTreeMap<String, String>)>;

/// The local history above the server's commits, each commit read once.
struct Lineage<'a> {
    store: &'a LocalStore,
    held: HashSet<ObjectId>,
    links: HashMap<ObjectId, Links>,
}

impl<'a> Lineage<'a> {
    fn new(store: &'a LocalStore) -> Result<Self> {
        Ok(Self {
            store,
            held: store.on_server()?,
            links: HashMap::new(),
        })
    }

    fn links(&mut self, id: ObjectId) -> Result<&Links> {
        use std::collections::hash_map::Entry;
        Ok(match self.links.entry(id) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let mut parents = self.store.repo().commit(&id)?.parents;
                parents.sort_by_key(|p| !self.held.contains(p));
                let mut parents: Vec<_> = parents.into_iter().map(Some).collect();
                if parents.is_empty() {
                    parents.push(None);
                }
                new.insert(
                    parents
                        .into_iter()
                        .map(|p| Ok((p, changes(self.store, p, &id)?)))
                        .collect::<Result<_>>()?,
                )
            }
        })
    }

    /// Where each of `paths` has its content at `start` from. A merge is followed into the parent it took the path
    /// from, one the server has first: what it takes is no local change. Local content is from the first commit on the
    /// way that `bases` names, such as a merge concluded with it: that choice is what it is made on since. A path no
    /// commit ever had is left out.
    fn origins(
        &mut self,
        bases: &Bases,
        start: ObjectId,
        paths: BTreeSet<String>,
    ) -> Result<BTreeMap<String, Origin>> {
        let mut found = BTreeMap::new();
        let mut named: BTreeMap<String, ObjectId> = BTreeMap::new();
        let mut todo = vec![(start, paths)];
        while let Some((id, mut paths)) = todo.pop() {
            if paths.is_empty() {
                continue;
            }
            if self.held.contains(&id) {
                found.extend(paths.into_iter().map(|p| (p, Origin::Server(id))));
                continue;
            }
            for path in paths.iter().filter(|p| bases.own(p, &id).is_some()) {
                named.entry(path.clone()).or_insert(id);
            }
            let mut left = BTreeMap::new();
            for (parent, changed) in self.links(id)? {
                let (differs, same) = paths.into_iter().partition(|p| changed.contains_key(p));
                todo.extend(parent.map(|parent| (parent, same)));
                paths = differs;
                left = paths
                    .iter()
                    .filter_map(|p| Some((p.clone(), Origin::Local(id, changed.get(p)?.clone()))))
                    .collect();
            }
            found.append(&mut left);
        }
        for (path, first) in named {
            // The content is the same all along the way.
            if let Some(Origin::Local(commit, _)) = found.get_mut(&path) {
                *commit = first;
            }
        }
        Ok(found)
    }
}

/// The paths that local commits under `heads`, which the server lacks, change themselves: a push sends each change.
pub fn changed_locally(store: &LocalStore, heads: &[ObjectId]) -> Result<BTreeSet<String>> {
    let held = store.on_server()?;
    let mut order: Vec<ObjectId> = store.reach(heads.to_vec())?.into_iter().collect();
    order.retain(|id| !held.contains(id));
    store.outgoing_paths(&Outgoing {
        commits: Vec::new(),
        base: None,
        order,
    })
}

/// Records, for the staged paths a new local commit changed, the revision each was edited from (0 for a new file). A path
/// a commit the server lacks already changed, below it or in the `replaced` commit it amends, keeps that commit's record,
/// or none; so does what an amend leaves as it was, staged or not.
pub fn record_commit(
    ws: &Workspace,
    store: &LocalStore,
    made: &ObjectId,
    replaced: Option<ObjectId>,
    index: &Index,
) -> Result<()> {
    // Before this commit has a record: it may be made on the new content of a number given out again.
    crate::lines::drop_replaced(ws)?;
    let state = ws.load_state()?;
    let commit = store.repo().commit(made)?;
    let mut changes = written(store, made)?;
    changes.retain(|path, _| replaced.is_some() || index.entries.contains_key(path));
    let below = match replaced.or(commit.parents.first().copied()) {
        Some(start) => {
            let paths = changes.keys().cloned().collect();
            Lineage::new(store)?.origins(&Bases::load(ws)?, start, paths)?
        }
        None => BTreeMap::new(),
    };
    Bases::edit(ws, |bases| {
        let mut edits = Vec::new();
        // What an amended merge recorded for a file that it has as its first parent does is no change of it.
        if let Some(old) = &replaced {
            for path in bases.commits.keys().filter(|p| !changes.contains_key(*p)) {
                let now = content_at(store, made, path).unwrap_or_else(|| DELETED.to_string());
                let own = bases.own(path, old).filter(|(blob, _)| **blob == now);
                edits.extend(own.map(|(_, base)| Edit {
                    commit: *made,
                    path: path.clone(),
                    blob: now.clone(),
                    base,
                }));
            }
        }
        for (path, blob) in changes {
            let known = state.get(&path);
            let base = match below.get(&path) {
                Some(Origin::Local(under, content)) => bases.of(&path, content, under),
                // A shared version has no number to record, and what is not staged is the server's own.
                _ => index.entries.get(&path).and_then(|staged| {
                    let base = staged.base_revision.or(known.and_then(|k| k.revision));
                    base.or(known.is_none().then_some(0))
                }),
            };
            edits.extend(base.map(|base| Edit {
                commit: *made,
                path,
                blob,
                base,
            }));
        }
        bases.record(store, edits)
    })
}

/// Records what `tip` changed where it is still staged and the workspace does not have it yet, as a killed commit leaves
/// it, one of an earlier release without its record. Nothing is recorded when what made `tip` is not known.
pub fn record_missed(ws: &Workspace, store: &LocalStore, tip: &ObjectId) -> Result<()> {
    fn content(staged: &crate::staging::Entry) -> &str {
        if staged.deleted {
            DELETED
        } else {
            &staged.hash
        }
    }
    let mut missed = Index::load(ws)?;
    if missed.entries.is_empty() {
        return Ok(());
    }
    let (state, written) = (ws.load_state()?, written(store, tip)?);
    missed.entries.retain(|path, staged| {
        let recorded = match state.get(path) {
            Some(k) => !staged.deleted && k.hash == staged.hash && k.file_mode == staged.file_mode,
            None => staged.deleted,
        };
        !recorded && written.get(path).is_some_and(|w| w == content(staged))
    });
    if missed.entries.is_empty() {
        return Ok(());
    }
    let Some((made_by, before)) = logged(store, tip)? else {
        return Ok(());
    };
    // These record what was chosen before the branch moves, so what is recorded is theirs.
    let concluded = ["commit (merge)", "commit (cherry-pick)"]
        .iter()
        .any(|action| made_by.starts_with(action));
    let known = Bases::load(ws)?;
    missed.entries.retain(|path, staged| {
        let Some(had) = known.of(path, content(staged), tip) else {
            return true;
        };
        // This is of `tip`, or of another commit with the same content: of the two revisions the older counts.
        let base = staged.base_revision;
        let base = base.or(state.get(path).and_then(|k| k.revision));
        staged.base_revision = base.map(|base| base.min(had));
        !concluded
    });
    if missed.entries.is_empty() {
        return Ok(());
    }
    let replaced = made_by.starts_with("commit (amend)").then_some(before);
    record_commit(ws, store, tip, replaced, &missed)
}

/// The message with which `HEAD`'s log has the commit `tip` and what `HEAD` was before; `None` when the log does not say.
fn logged(store: &LocalStore, tip: &ObjectId) -> Result<Option<(String, ObjectId)>> {
    let log = store.repo().refs().read_reflog("HEAD")?;
    let made = log
        .into_iter()
        .find(|e| e.new == *tip && e.message.starts_with("commit"));
    Ok(made.map(|e| (e.message, e.old)))
}

/// Records what a commit replayed over `on` changed. Content that a commit in `sources` the server lacks already gave
/// the path stays made on what it was there, or unrecorded. Other content of an exclusive path is recorded with the
/// revision the server commit it lands on has, or the record of the local commit `on` has the path from. Best effort; an
/// unrecorded path is refused at push.
pub fn adopt_replayed(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    branch: &str,
    id: &ObjectId,
    (on, sources): (ObjectId, &[ObjectId]),
) -> Result<()> {
    let state = ws.load_state()?;
    let bases = Bases::load(ws)?;
    let held = store.on_server()?;
    let mut carried: HashMap<(String, String), Vec<ObjectId>> = HashMap::new();
    for source in sources.iter().filter(|s| !held.contains(s)) {
        for change in written(store, source)? {
            carried.entry(change).or_default().push(*source);
        }
    }
    let edit = |path: String, blob: String, base| Edit {
        commit: *id,
        path,
        blob,
        base,
    };
    let (mut edits, mut missing) = (Vec::new(), Vec::new());
    for change in written(store, id)? {
        let from = carried.get(&change);
        let (path, blob) = change;
        if let Some(from) = from {
            // Of two commits made into one, the older revision counts.
            let base = from.iter().filter_map(|c| bases.of(&path, &blob, c)).min();
            // Mostly it counts for the new commit already, and the file need not be written.
            if let Some(base) = base.filter(|b| bases.of(&path, &blob, id) != Some(*b)) {
                edits.push(edit(path, blob, base));
            }
        } else if state.get(&path).is_some_and(|k| k.mode == "exclusive") {
            missing.push((path, blob));
        }
    }
    if !missing.is_empty() {
        let paths = missing.iter().map(|(path, _)| path.clone()).collect();
        let below = Lineage::new(store)?.origins(&bases, on, paths)?;
        let mut landed = Vec::new();
        for (path, blob) in missing {
            match below.get(&path) {
                Some(Origin::Local(under, content)) => {
                    let base = bases.of(&path, content, under);
                    edits.extend(base.map(|base| edit(path, blob, base)));
                }
                _ => landed.push((path, blob)),
            }
        }
        let under = match landed.is_empty() {
            true => Vec::new(),
            false => server_commits_under(store, branch, &[*id])?,
        };
        if !under.is_empty()
            && let Ok(snap) = files_under(backend, store, &under, Some(id))
        {
            let there: HashMap<&str, &api::SnapshotEntry> = snap
                .iter()
                .filter(|e| e.mode == api::Mode::Exclusive)
                .map(|e| (e.path.as_str(), e))
                .collect();
            for (path, blob) in landed {
                let entry = there.get(path.as_str()).filter(|e| e.content != blob);
                if let Some(base) = entry.map(|e| e.revision.unwrap_or_default()) {
                    edits.push(edit(path, blob, base));
                }
            }
        }
    }
    if edits.is_empty() {
        return Ok(());
    }
    Bases::edit(ws, |bases| bases.record(store, edits))
}

/// Records, for the commit `made` out of `ours` and `theirs`, the content the person chose for each conflict on top of
/// `ours`: an edit of the server's revision if one side was the server's (`theirs` only if `made` merges it and it has
/// the server's commit `at`), else what the local commit below has. A side's own content made on a later one stays so.
pub fn record_choices(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (made, [ours, theirs]): (ObjectId, [ObjectId; 2]),
    (merges, at): (bool, Option<ObjectId>),
    chosen: &BTreeMap<String, Option<String>>,
) -> Result<()> {
    if chosen.is_empty() {
        return Ok(());
    }
    let paths: BTreeSet<String> = chosen.keys().cloned().collect();
    let (known, mut lineage) = (Bases::load(ws)?, Lineage::new(store)?);
    let sides = [
        lineage.origins(&known, ours, paths.clone())?,
        lineage.origins(&known, theirs, paths)?,
    ];
    let [mine, other] = &sides;
    let merged = merges && at.map_or(Ok(true), |at| store.reaches(theirs, &at))?;
    let below = |path: &str| {
        let fetched = other.get(path);
        fetched
            .filter(|origin| merged && matches!(origin, Origin::Server(_)))
            .or(mine.get(path))
    };
    let mut snaps = Snapshots::default();
    for path in chosen.keys() {
        if let Some(Origin::Server(id)) = below(path) {
            snaps.load(backend, id)?;
        }
    }
    let mut lines = Lines::new(backend, ws, Some(store));
    Bases::edit(ws, |bases| {
        let mut edits = Vec::new();
        for (path, blob) in chosen {
            let (base, listed) = match below(path) {
                Some(Origin::Server(id)) => {
                    let entry = snaps.get(id, path);
                    (
                        entry.and_then(|e| e.revision),
                        entry.map(|e| e.content.clone()),
                    )
                }
                Some(Origin::Local(under, content)) => (bases.of(path, content, under), None),
                None => (None, None),
            };
            let blob = blob.as_deref().unwrap_or(DELETED);
            let had = sides.iter().filter_map(|side| match side.get(path)? {
                Origin::Local(commit, content) if content == blob => bases.of(path, blob, commit),
                _ => None,
            });
            let had = had.max();
            let Some(base) = base.or(had) else { continue };
            let has_it = match had {
                Some(had) if had > base => {
                    let content = match listed {
                        Some(content) => Some(content),
                        None => lines.content(path, base)?,
                    };
                    lines.includes(path, had, (base, content.as_deref()))?
                }
                _ => false,
            };
            edits.push(Edit {
                commit: made,
                path: path.clone(),
                blob: blob.to_string(),
                base: had.filter(|_| has_it).unwrap_or(base),
            });
        }
        bases.record(store, edits)
    })
}

/// Records the versions at the paths `kept` that a pull kept under the lock in its merge `tip` as edits of the revision
/// the server commit `at` has.
pub fn record_kept(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (tip, at): (ObjectId, &ObjectId),
    kept: &[String],
) -> Result<()> {
    if kept.is_empty() {
        return Ok(());
    }
    let (_, snap) = backend.snapshot(Some(&at.to_hex()))?;
    let paths = kept.iter().cloned().collect();
    let mut origins = Lineage::new(store)?.origins(&Bases::load(ws)?, tip, paths)?;
    let mut edits = Vec::new();
    for entry in snap.iter().filter(|e| e.mode == api::Mode::Exclusive) {
        if let Some(Origin::Local(commit, blob)) = origins.remove(&entry.path) {
            edits.push(Edit {
                commit,
                path: entry.path.clone(),
                blob,
                base: entry.revision.unwrap_or_default(),
            });
        }
    }
    Bases::edit(ws, |bases| bases.record(store, edits))
}

/// Forgets the records of what a push sent, except those of content that a local commit the server still lacks, on any
/// branch, has too.
pub fn forget_pushed(ws: &Workspace, store: &LocalStore, writes: &[Written]) -> Result<()> {
    let needed = written_by(store, &local_commits(store, Vec::new())?)?;
    Bases::edit(ws, |bases| {
        for w in writes {
            for (path, gone) in &w.paths {
                let blob = if *gone {
                    DELETED.to_string()
                } else {
                    key(w.blobs.get(path))
                };
                if !needed.contains_key(&(path.clone(), blob.clone())) {
                    bases.forget(path, &blob);
                }
            }
        }
        Ok(())
    })
}

/// The exclusive entries of server commits, each loaded once.
#[derive(Default)]
struct Snapshots(HashMap<ObjectId, HashMap<String, api::SnapshotEntry>>);

impl Snapshots {
    fn load(&mut self, backend: &dyn Backend, commit: &ObjectId) -> Result<()> {
        if !self.0.contains_key(commit) {
            let (_, snap) = backend.snapshot(Some(&commit.to_hex()))?;
            let map = snap
                .into_iter()
                .filter(|e| e.mode == api::Mode::Exclusive)
                .map(|e| (e.path.clone(), e))
                .collect();
            self.0.insert(*commit, map);
        }
        Ok(())
    }

    fn get(&self, commit: &ObjectId, path: &str) -> Option<&api::SnapshotEntry> {
        self.0.get(commit)?.get(path)
    }
}

/// The exclusive paths the outgoing commits the server lacks change whose content was edited on an older revision than
/// the server commit the path came from below them has, or that have no record (an older pyn made them), unless the
/// content is what the server commit `at` has or the last commit leaves the path as `at` has it. A path a local commit below already changed is judged at that commit.
pub fn stale_in_commits(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    writes: &[Written],
    at: &ObjectId,
) -> Result<Vec<Behind>> {
    let Some(tip) = writes.iter().rfind(|w| !w.side) else {
        return Ok(Vec::new());
    };
    let moved = changes(store, Some(*at), &tip.commit)?;
    if moved.is_empty() {
        return Ok(Vec::new());
    }
    let bases = Bases::load(ws)?;
    let mut lineage = Lineage::new(store)?;
    let mut snaps = Snapshots::default();
    snaps.load(backend, at)?;
    let mut lines = Lines::new(backend, ws, Some(store));
    let (mut made, mut stale) = (Vec::new(), BTreeMap::new());
    for w in writes {
        let Some(below) = store.repo().commit(&w.commit)?.parents.first().copied() else {
            continue;
        };
        if lineage.held.contains(&w.commit) {
            continue;
        }
        let blobs: BTreeMap<String, String> = w
            .paths
            .iter()
            .filter(|(path, _)| moved.contains_key(path))
            .map(|(path, gone)| (path, key(w.blobs.get(path).filter(|_| !gone))))
            .filter(|(path, blob)| snaps.get(at, path).is_some_and(|now| now.content != *blob))
            .map(|(path, blob)| (path.clone(), blob))
            .collect();
        for (path, origin) in lineage.origins(&bases, below, blobs.keys().cloned().collect())? {
            let Origin::Server(server) = origin else {
                continue;
            };
            snaps.load(backend, &server)?;
            let (Some(under), Some(now), Some(blob)) = (
                snaps.get(&server, &path),
                snaps.get(at, &path),
                blobs.get(&path),
            ) else {
                continue;
            };
            let base = bases.of(&path, blob, &w.commit);
            // A version without a number is not judged here.
            let Some(head) = under.revision else {
                continue;
            };
            let content = under.content.clone();
            made.push((Behind { path, base, head }, content, now.revision));
        }
    }
    let bases: Vec<_> = made
        .iter()
        .flat_map(|(b, ..)| asked(std::slice::from_ref(b)))
        .collect();
    lines.find(&bases, &[])?;
    for (b, content, head) in made {
        let has_it = match b.base {
            Some(base) => lines.includes(&b.path, base, (b.head, Some(&content)))?,
            None => false,
        };
        if !has_it {
            stale.entry(b.path.clone()).or_insert(Behind {
                head: head.unwrap_or(b.head),
                ..b
            });
        }
    }
    Ok(stale.into_values().collect())
}

/// Refuses staged new files over a server file of an exclusive path with other content: they are edits of an unknown
/// version of it, and a lock alone would not make them current.
pub fn refuse_untracked(backend: &dyn Backend, ws: &Workspace, index: &Index) -> Result<()> {
    let state = ws.load_state()?;
    let mut fresh: BTreeMap<&String, &str> = index
        .entries
        .iter()
        .filter(|(p, e)| !e.deleted && e.base_revision.is_none() && !state.contains_key(*p))
        .map(|(p, e)| (p, e.hash.as_str()))
        .collect();
    let Some(store) = LocalStore::open(ws).filter(|_| !fresh.is_empty()) else {
        return Ok(());
    };
    let branch = crate::branch::name(Some(ws));
    // A path a commit of the branch already changed, say by deleting it, is not new: that commit has its record.
    if let Some(tip) = store.tip(&branch)? {
        let paths = fresh.keys().map(|p| (*p).clone()).collect();
        let below = Lineage::new(&store)?.origins(&Bases::default(), tip, paths)?;
        fresh.retain(|p, _| !matches!(below.get(*p), Some(Origin::Local(..))));
    }
    let Some(at) = store.published(&branch)?.filter(|_| !fresh.is_empty()) else {
        return Ok(());
    };
    let (_, snap) = backend.snapshot(Some(&at.to_hex()))?;
    let behind: Vec<Behind> = snap
        .into_iter()
        .filter(|e| e.mode == api::Mode::Exclusive)
        .filter(|e| fresh.get(&e.path).is_some_and(|hash| *hash != e.content))
        .map(|e| Behind {
            path: e.path,
            base: None,
            // Exclusive versions always have a number.
            head: e.revision.unwrap_or_default(),
        })
        .collect();
    refuse(&behind, "the server")
}

/// What a lock on `path` should warn about: a local commit of it that was edited on an older revision than the server's.
pub fn committed_behind(
    backend: &dyn Backend,
    ws: &Workspace,
    path: &str,
) -> Result<Option<Behind>> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(None);
    };
    let branch = crate::branch::name(Some(ws));
    let Some(at) = store.published(&branch)? else {
        return Ok(None);
    };
    let Some(outgoing) = store.outgoing_with(store.tip(&branch)?, Some(at), || true)? else {
        return Ok(None);
    };
    let mut writes = store.outgoing_writes(&outgoing)?;
    for w in &mut writes {
        w.paths.retain(|(p, _)| p == path);
    }
    Ok(stale_in_commits(backend, ws, &store, &writes, &at)?.pop())
}

/// The paths of `bases` among the entries `wanted` picks that are `edited` and have a revision there that their base
/// does not build on. The server is asked only about those.
fn behind_in(
    lines: &mut Lines<'_>,
    snap: &[api::SnapshotEntry],
    bases: &BTreeMap<String, u64>,
    (wanted, edited): (
        impl Fn(&api::SnapshotEntry) -> bool,
        impl Fn(&str) -> Result<bool>,
    ),
) -> Result<Vec<Behind>> {
    let mut left = Vec::new();
    for e in snap.iter().filter(|e| wanted(e)) {
        // A shared version has no number to judge by.
        let (Some(base), Some(head)) = (bases.get(&e.path), e.revision) else {
            continue;
        };
        let there = (head, Some(e.content.as_str()));
        let known = *base <= head || lines.knows(&e.path, *base);
        if known && lines.includes(&e.path, *base, there)? {
            continue;
        }
        if edited(&e.path)? {
            let base = Some(*base);
            let path = e.path.clone();
            left.push((Behind { path, base, head }, e.content.as_str()));
        }
    }
    let unsure: Vec<_> = (left.iter())
        .flat_map(|(b, _)| asked(std::slice::from_ref(b)))
        .collect();
    lines.find(&unsure, &[])?;
    let mut out = Vec::new();
    for (b, content) in left {
        let there = (b.head, Some(content));
        if !lines.includes(&b.path, b.base.unwrap_or(0), there)? {
            out.push(b);
        }
    }
    Ok(out)
}

/// The revisions that `all` were made on which may build on the one they are compared with.
fn asked(all: &[Behind]) -> Vec<(String, u64)> {
    all.iter()
        .filter_map(|b| Some((b.path.clone(), b.base.filter(|base| *base > b.head)?)))
        .collect()
}

/// The newest server commits that work on `heads` builds on, along every parent; empty when that cannot be told.
pub fn server_commits_under(
    store: &LocalStore,
    branch: &str,
    heads: &[ObjectId],
) -> Result<Vec<ObjectId>> {
    if store.compared_to(branch)?.is_none() {
        return Ok(Vec::new());
    }
    let known = store.on_server()?;
    let mut found = Vec::new();
    for head in heads {
        for id in crate::local_switch::newest_known(store, head, &known)? {
            if !found.contains(&id) {
                found.push(id);
            }
        }
    }
    Ok(found)
}

/// The files of the server commits `under`: per path the version `head` has, else the one with the highest revision.
fn files_under(
    backend: &dyn Backend,
    store: &LocalStore,
    under: &[ObjectId],
    head: Option<&ObjectId>,
) -> Result<Vec<api::SnapshotEntry>> {
    let mut picked: BTreeMap<String, ((bool, Option<u64>), api::SnapshotEntry)> = BTreeMap::new();
    for at in under {
        let (_, snap) = backend.snapshot(Some(&at.to_hex()))?;
        for entry in snap {
            let held = under.len() > 1
                && head.is_some_and(|head| {
                    content_at(store, head, &entry.path).as_ref() == Some(&entry.content)
                });
            let rank = (held, entry.revision);
            if picked.get(&entry.path).is_none_or(|(best, _)| *best < rank) {
                picked.insert(entry.path.clone(), (rank, entry));
            }
        }
    }
    Ok(picked.into_values().map(|(_, entry)| entry).collect())
}

/// The server commit that work on `heads` lands on: the server's tip of `branch` once they have it, else the newest
/// server commit on the first-parent line of the first head. `None` when that cannot be told.
pub fn server_commit_under(
    store: &LocalStore,
    branch: &str,
    heads: &[ObjectId],
) -> Result<Option<ObjectId>> {
    let Some(published) = store.published(branch)? else {
        return Ok(None);
    };
    if store.reach(heads.to_vec())?.contains(&published) {
        return Ok(Some(published));
    }
    Ok(
        match store.outgoing_to(heads.first().copied(), Some(published)) {
            Ok(Some(out)) => out.base,
            Ok(None) => heads.first().copied(),
            Err(_) => None,
        },
    )
}

fn refuse(behind: &[Behind], below: &str) -> Result<()> {
    if behind.is_empty() {
        return Ok(());
    }
    bail!(
        "an exclusive file has changes made on an older revision than {below} has, so nothing was committed{}\n\
         hint: take the lock and keep one side first: `pyn lock --keep-mine <path>` keeps your changes as the next \
         revision, `pyn lock --take-theirs <path>` takes the newer one and sets yours aside as `<path>.mine`",
        lines(behind, below)
    )
}

/// What a commit takes in: the staged changes (with `all`, the changed tracked files too), or the named paths.
pub enum Taking<'a> {
    Staged { all: bool },
    Paths(&'a BTreeSet<String>),
}

/// Refuses, before anything is staged or written, a local-store commit that takes in an exclusive copy edited on an
/// older revision than the local branch has.
pub fn refuse_commit(backend: &dyn Backend, ws: &Workspace, taking: Taking<'_>) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(());
    };
    let branch = crate::branch::name(Some(ws));
    let Some(tip) = store.tip(&branch)? else {
        return Ok(());
    };
    let state = ws.load_state()?;
    let index = Index::load(ws)?;
    let tree = store.tree_of(Some(tip))?;
    let files = store
        .repo()
        .flatten_work(tree.as_ref(), &Pathspec::default())?;
    let on_tip = |path: &str, known: &crate::workspace::FileState| {
        !known.legacy
            && files
                .get(path.as_bytes())
                .is_some_and(|e| e.id.to_hex() == known.hash)
    };
    let mut suspects = BTreeMap::new();
    let mut unnumbered = BTreeSet::new();
    let (tracked, named) = match taking {
        Taking::Staged { all } => (all, None),
        Taking::Paths(paths) => (true, Some(paths)),
    };
    let taken = |path: &String| named.is_none_or(|n| n.contains(path));
    for (path, staged) in index.entries.iter().filter(|(p, _)| taken(p)) {
        let known = state.get(path);
        if let Some(k) = known.filter(|k| k.mode != "exclusive") {
            // Shared when recorded: only a path that is exclusive now is held to its revision.
            if !k.legacy && !on_tip(path, k) {
                match k.revision {
                    Some(r) => drop(suspects.insert(path.clone(), r)),
                    None => drop(unnumbered.insert(path.clone())),
                }
            }
            continue;
        }
        let Some(base) = staged.base_revision.or(known.and_then(|k| k.revision)) else {
            if known.is_some_and(|k| !on_tip(path, k)) {
                unnumbered.insert(path.clone());
            }
            continue;
        };
        if known.is_some_and(|k| k.revision == Some(base) && on_tip(path, k)) {
            continue;
        }
        suspects.insert(path.clone(), base);
    }
    if tracked {
        for (path, known) in state.iter().filter(|(p, _)| taken(p)) {
            if !index.entries.contains_key(path) && !on_tip(path, known) {
                match known.revision {
                    Some(r) if known.mode == "exclusive" => drop(suspects.insert(path.clone(), r)),
                    _ if known.legacy || !changed(ws, path, Some(known))? => {}
                    Some(r) => drop(suspects.insert(path.clone(), r)),
                    None => drop(unnumbered.insert(path.clone())),
                }
            }
        }
    }
    if suspects.is_empty() && unnumbered.is_empty() {
        return Ok(());
    }
    let under = server_commits_under(&store, &branch, &[tip])?;
    if under.is_empty() {
        return Ok(());
    }
    let snap = files_under(backend, &store, &under, Some(&tip))?;
    let edited =
        |path: &str| Ok(index.entries.contains_key(path) || changed(ws, path, state.get(path))?);
    let mut known = Lines::new(backend, ws, Some(&store));
    let exclusive = |e: &api::SnapshotEntry| e.mode == api::Mode::Exclusive;
    let mut behind = behind_in(&mut known, &snap, &suspects, (exclusive, edited))?;
    // With no number to place it, an exclusive copy that is not the tip's must have the server's content.
    for e in &snap {
        let Some(k) = state.get(&e.path).filter(|_| unnumbered.contains(&e.path)) else {
            continue;
        };
        if exclusive(e) && e.content != k.hash && edited(&e.path)? {
            behind.push(Behind {
                path: e.path.clone(),
                base: None,
                head: e.revision.unwrap_or_default(),
            });
        }
    }
    refuse(&behind, "the local branch")?;
    // A record taken while the file was exclusive still names that older content once the file is shared.
    let mut converted = Vec::new();
    for e in snap.iter().filter(|e| !exclusive(e)) {
        let Some(k) = state.get(&e.path).filter(|k| k.taken_exclusive()) else {
            continue;
        };
        let suspect = suspects.get(&e.path).copied();
        if (suspect.is_none() && !unnumbered.contains(&e.path))
            || (e.content == k.hash && e.file_mode == k.file_mode)
        {
            continue;
        }
        let builds_on = match (suspect, e.revision) {
            (Some(base), Some(head)) => {
                let there = (head, Some(e.content.as_str()));
                known.includes(&e.path, base, there)? || {
                    // The history lists a version from before the path was exclusive by its commit, not by its number.
                    let mine = known.of(&e.path, base)?.filter(|l| l.content == k.hash);
                    let mine = mine.map(|l| l.commit.clone());
                    let mut earlier = false;
                    for at in &under {
                        if let Some(mine) = &mine
                            && content_at(&store, at, &e.path).as_ref() == Some(&e.content)
                        {
                            earlier = earlier || known.older(&e.path, &at.to_hex(), mine)?;
                        }
                    }
                    earlier
                }
            }
            // With no number to order them, the copy is older if what is below has had it.
            (_, None) => {
                let mut older = false;
                for at in &under {
                    older = older || known.had(&e.path, &at.to_hex(), (&k.hash, k.file_mode))?;
                }
                !older
            }
            (None, Some(_)) => false,
        };
        if !builds_on && edited(&e.path)? {
            converted.push(e.path.as_str());
        }
    }
    if converted.is_empty() {
        return Ok(());
    }
    let typed: Result<Vec<String>> = converted
        .iter()
        .map(|p| crate::taken::typed(ws, p))
        .collect();
    let typed = typed?.join(" ");
    let unstage = match converted.iter().any(|p| index.entries.contains_key(*p)) {
        true => format!("run `pyn restore --staged {typed}`, then "),
        false => String::new(),
    };
    bail!(
        "a file that is now shared was edited on an older version than the local branch has, so nothing was \
         committed:\n\t{}\n\
         hint: copy your changes aside, {unstage}run `pyn checkout HEAD -- {typed}` and make them to that one",
        converted.join("\n\t")
    )
}

/// Whether the copy at `path` is missing or differs from the revision it was recorded at.
fn changed(
    ws: &Workspace,
    path: &str,
    known: Option<&crate::workspace::FileState>,
) -> Result<bool> {
    let Some(known) = known else {
        return Ok(false);
    };
    let abs = ws.abs(path);
    if !ws.has(path) {
        return Ok(true);
    }
    let (mode, bytes) = localfile::read(&abs)?;
    Ok(known.changed(mode, &bytes))
}

/// Refuses to conclude a merge whose staged paths, other than the conflicts the person resolved, take in an exclusive
/// copy edited on an older revision than the server commit `at` the merge lands on.
pub fn refuse_merge(
    backend: &dyn Backend,
    ws: &Workspace,
    at: &str,
    resolved: impl Fn(&str) -> bool,
) -> Result<()> {
    let (bases, unnumbered) = staged_bases(ws, resolved)?;
    if bases.is_empty() && unnumbered.is_empty() {
        return Ok(());
    }
    let store = LocalStore::open(ws);
    let mut lines = Lines::new(backend, ws, store.as_ref());
    let (_, snap) = backend.snapshot(Some(at))?;
    let exclusive = |e: &api::SnapshotEntry| e.mode == api::Mode::Exclusive;
    let mut behind = behind_in(&mut lines, &snap, &bases, (exclusive, |_| Ok(true)))?;
    behind.extend(unplaced(&snap, &unnumbered));
    refuse(&behind, "the branch")
}

/// [`refuse_merge`] for a local-store merge of `heads`, whose sides may each build on other server commits.
pub fn refuse_local_merge(
    backend: &dyn Backend,
    ws: &Workspace,
    (branch, heads): (&str, &[ObjectId]),
    resolved: impl Fn(&str) -> bool,
) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(());
    };
    let (bases, unnumbered) = staged_bases(ws, resolved)?;
    let under = server_commits_under(&store, branch, heads)?;
    if (bases.is_empty() && unnumbered.is_empty()) || under.is_empty() {
        return Ok(());
    }
    let snap = files_under(backend, &store, &under, None)?;
    let mut lines = Lines::new(backend, ws, Some(&store));
    let exclusive = |e: &api::SnapshotEntry| e.mode == api::Mode::Exclusive;
    let mut behind = behind_in(&mut lines, &snap, &bases, (exclusive, |_| Ok(true)))?;
    behind.extend(unplaced(&snap, &unnumbered));
    refuse(&behind, "the branch")
}

/// The revision each staged exclusive copy was edited on, and for one with no number the content it was taken as.
fn staged_bases(
    ws: &Workspace,
    resolved: impl Fn(&str) -> bool,
) -> Result<(BTreeMap<String, u64>, BTreeMap<String, String>)> {
    let state = ws.load_state()?;
    let (mut bases, mut unnumbered) = (BTreeMap::new(), BTreeMap::new());
    for (path, staged) in Index::load(ws)?.entries {
        let known = state.get(&path);
        if resolved(&path) || known.is_some_and(|k| k.mode != "exclusive") {
            continue;
        }
        match staged.base_revision.or(known.and_then(|k| k.revision)) {
            Some(base) => drop(bases.insert(path, base)),
            None => drop(unnumbered.insert(path, known.map_or(staged.hash, |k| k.hash.clone()))),
        }
    }
    Ok((bases, unnumbered))
}

/// The exclusive files of `snap` whose unnumbered copy was taken as other content.
fn unplaced(snap: &[api::SnapshotEntry], unnumbered: &BTreeMap<String, String>) -> Vec<Behind> {
    snap.iter()
        .filter(|e| e.mode == api::Mode::Exclusive)
        .filter(|e| {
            unnumbered
                .get(&e.path)
                .is_some_and(|hash| *hash != e.content)
        })
        .map(|e| Behind {
            path: e.path.clone(),
            base: None,
            // Exclusive versions always have a number.
            head: e.revision.unwrap_or_default(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn records_made_at_the_same_time_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        let (begin, begun) = channel();
        let (end, ended) = channel();
        let other = &ws;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                begun.recv().unwrap();
                Bases::edit(other, |bases| {
                    bases.put("b.umap", "b", 2);
                    Ok(())
                })
                .unwrap();
                let _ = end.send(());
            });
            Bases::edit(&ws, |bases| {
                begin.send(()).unwrap();
                // The other one ends within this time only if nothing keeps it out.
                let _ = ended.recv_timeout(Duration::from_millis(500));
                bases.put("a.umap", "a", 1);
                Ok(())
            })
            .unwrap();
        });
        let bases = Bases::load(&ws).unwrap();
        assert_eq!(bases.get("a.umap", "a"), Some(1));
        assert_eq!(bases.get("b.umap", "b"), Some(2));
    }

    #[test]
    fn a_staged_copy_with_no_number_is_judged_by_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        let staged = |hash: &str| crate::staging::Entry {
            hash: hash.into(),
            file_mode: api::FileMode::Regular,
            base_revision: None,
            base_commit: None,
            deleted: false,
        };
        let entries = [("new.umap", "mine"), ("same.umap", "theirs")]
            .map(|(p, h)| (p.to_string(), staged(h)));
        Index {
            entries: entries.into(),
        }
        .save(&ws)
        .unwrap();
        let (bases, unnumbered) = staged_bases(&ws, |_| false).unwrap();
        assert!(bases.is_empty());
        let there = |path: &str| api::SnapshotEntry {
            path: path.into(),
            mode: api::Mode::Exclusive,
            revision: Some(2),
            content: "theirs".into(),
            file_mode: api::FileMode::Regular,
        };
        let behind = unplaced(&[there("new.umap"), there("same.umap")], &unnumbered);
        let paths: Vec<_> = behind.iter().map(|b| b.path.as_str()).collect();
        assert_eq!(paths, ["new.umap"]);
    }
}
