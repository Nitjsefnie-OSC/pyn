//! History as listed: numbered revisions from their records, shared versions from commits and trees.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use pyn_object::{FileMode, ObjectId, TreeEntry as GitEntry, parse_restored, parse_tree};

use super::RepoService;
use crate::error::{PynError, Result};
use crate::history::{
    HISTORY_DEFAULT_LIMIT, HISTORY_MAX_LIMIT, HISTORY_SCAN_BUDGET, HistoryBy, HistoryCommit,
    HistoryCursor, HistoryEntry, HistoryPage, SharedVersion,
};
use crate::integrity::{BreakKind, revision_breaks};
use crate::read_at::{ReadAt, RefKind};
use crate::rules::{Mode, PathFilter};
use crate::types::{Commit, RepoPath, Revision, RevisionId, UserId};

/// Commits read ahead with each read, and paths of one commit read at a time.
const WINDOW: usize = 128;
const CHUNK: usize = 256;
/// Trees and commits kept by one walk before they are dropped and read again.
const KEEP: usize = 4096;
/// Folders read ahead at one depth, and the bytes of one such read.
const AHEAD: usize = 1024;
const AHEAD_BYTES: usize = 8 << 20;

type Held = Option<(FileMode, ObjectId)>;

/// The waiting commits of a walk, newest first: a parent is never taken before a child.
#[derive(Default)]
struct Frontier {
    heap: BinaryHeap<(u64, u64)>,
    /// The waiting commits' ids by number.
    ids: HashMap<u64, ObjectId>,
    queued: HashSet<ObjectId>,
}

impl Frontier {
    /// The order commits are walked and listed in.
    fn rank(commit: &HistoryCommit) -> u64 {
        commit.number
    }

    fn push(&mut self, commit: &HistoryCommit) {
        if self.queued.insert(commit.id) {
            self.ids.insert(commit.number, commit.id);
            self.heap.push((Self::rank(commit), commit.number));
        }
    }

    /// The newest waiting commit, with its rank.
    fn peek(&self) -> Option<(u64, ObjectId)> {
        let (rank, number) = self.heap.peek()?;
        Some((*rank, *self.ids.get(number)?))
    }

    fn pop(&mut self) {
        if let Some((_, number)) = self.heap.pop()
            && let Some(id) = self.ids.remove(&number)
        {
            self.queued.remove(&id);
        }
    }

    fn numbers(&self) -> Vec<u64> {
        let mut all: Vec<u64> = self.ids.keys().copied().collect();
        all.sort_unstable_by(|a, b| b.cmp(a));
        all
    }
}

/// A file a commit adds, changes or removes against its first parent.
struct Change {
    path: RepoPath,
    content: ObjectId,
    file_mode: FileMode,
    deleted: bool,
}

/// An entry of a folder comparison still to be listed.
enum Step {
    Folder(String, Option<ObjectId>, Option<ObjectId>),
    File(Change),
}

struct Walk<'a> {
    service: &'a RepoService,
    commits: HashMap<ObjectId, Arc<HistoryCommit>>,
    trees: HashMap<ObjectId, Arc<Vec<GitEntry>>>,
}

impl<'a> Walk<'a> {
    fn new(service: &'a RepoService) -> Self {
        Self {
            service,
            commits: HashMap::new(),
            trees: HashMap::new(),
        }
    }

    fn keep(&mut self, read: Vec<HistoryCommit>) {
        if self.commits.len() > KEEP {
            self.commits.clear();
        }
        for c in read {
            self.commits.insert(c.id, Arc::new(c));
        }
    }

    async fn commit(&mut self, id: ObjectId) -> Result<Arc<HistoryCommit>> {
        if let Some(c) = self.commits.get(&id) {
            return Ok(c.clone());
        }
        let (meta, repo) = (&self.service.meta, &self.service.repo);
        let read = meta.history_commits(repo, &[id], &[], WINDOW).await?;
        self.keep(read);
        self.commits
            .get(&id)
            .cloned()
            .ok_or_else(|| PynError::CommitNotFound(id.to_string()))
    }

    async fn push(&mut self, frontier: &mut Frontier, id: ObjectId) -> Result<()> {
        if !frontier.queued.contains(&id) {
            frontier.push(self.commit(id).await?.as_ref());
        }
        Ok(())
    }

    /// The walk a cursor goes on with, or one starting at `tip`.
    async fn frontier(
        &mut self,
        tip: ObjectId,
        before: Option<&HistoryCursor>,
    ) -> Result<Frontier> {
        let mut frontier = Frontier::default();
        let Some(cursor) = before else {
            self.push(&mut frontier, tip).await?;
            return Ok(frontier);
        };
        let (meta, repo) = (&self.service.meta, &self.service.repo);
        let read = meta
            .history_commits(repo, &[], &cursor.waiting, WINDOW)
            .await?;
        for number in &cursor.waiting {
            let Some(c) = read.iter().find(|c| c.number == *number) else {
                return Err(PynError::InvalidRequest(
                    "invalid history cursor: unknown commit".into(),
                ));
            };
            frontier.push(c);
        }
        self.keep(read);
        Ok(frontier)
    }

    async fn tree(&mut self, id: ObjectId) -> Result<Arc<Vec<GitEntry>>> {
        if let Some(t) = self.trees.get(&id) {
            return Ok(t.clone());
        }
        let body = self.service.meta.get_tree(&self.service.repo, &id).await?;
        let body = body.ok_or_else(|| PynError::Storage(format!("tree {id} is missing")))?;
        let entries = Arc::new(entries(id, &body)?);
        if self.trees.len() > KEEP {
            self.trees.clear();
        }
        self.trees.insert(id, entries.clone());
        Ok(entries)
    }

    /// Reads the folders that differ in each of `commits` in a few batched reads, a depth at a time.
    async fn read_ahead(
        &mut self,
        commits: &[Arc<HistoryCommit>],
        prefix: Option<&str>,
    ) -> Result<()> {
        if self.trees.len() > KEEP {
            self.trees.clear();
        }
        let mut level: Vec<(String, Option<ObjectId>, ObjectId)> = commits
            .iter()
            .filter_map(|c| match c.parents.first() {
                Some(p) => Some((String::new(), Some(self.commits.get(p)?.tree), c.tree)),
                None => Some((String::new(), None, c.tree)),
            })
            .collect();
        while !level.is_empty() && level.len() <= AHEAD {
            let mut want: Vec<ObjectId> = level
                .iter()
                .filter(|(_, old, new)| *old != Some(*new))
                .flat_map(|(_, old, new)| old.iter().chain([new]))
                .filter(|id| !self.trees.contains_key(id))
                .copied()
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            while !want.is_empty() {
                let repo = &self.service.repo;
                let read = self
                    .service
                    .meta
                    .get_trees(repo, &want, AHEAD_BYTES)
                    .await?;
                if read.is_empty() {
                    break;
                }
                for (id, body) in read {
                    self.trees.insert(id, Arc::new(entries(id, &body)?));
                }
                want.retain(|id| !self.trees.contains_key(id));
            }
            let mut next = Vec::new();
            for (folder, old, new) in level {
                if old == Some(new) {
                    continue;
                }
                let Some(is) = self.trees.get(&new) else {
                    continue;
                };
                let was: HashMap<&[u8], ObjectId> = old
                    .and_then(|id| self.trees.get(&id))
                    .into_iter()
                    .flat_map(|t| t.iter())
                    .filter(|e| e.mode.is_tree())
                    .map(|e| (e.name.as_slice(), e.id))
                    .collect();
                for e in is.iter().filter(|e| e.mode.is_tree()) {
                    let before = was.get(e.name.as_slice()).copied();
                    let Ok(name) = std::str::from_utf8(&e.name) else {
                        continue;
                    };
                    let path = format!("{folder}{name}/");
                    if before != Some(e.id)
                        && prefix.is_none_or(|p| path.starts_with(p) || p.starts_with(&path))
                    {
                        next.push((path, before, e.id));
                    }
                }
            }
            level = next;
        }
        Ok(())
    }

    /// Up to `count` cached commits from `c` down that `by` can match, read ahead; returns their ids.
    async fn read_ahead_from(
        &mut self,
        c: &HistoryCommit,
        by: &HistoryBy,
        count: usize,
    ) -> Result<Vec<ObjectId>> {
        let mut ahead: Vec<Arc<HistoryCommit>> = self
            .commits
            .values()
            .filter(|a| a.number <= c.number && may_match(by, a))
            .cloned()
            .collect();
        ahead.sort_unstable_by_key(|a| std::cmp::Reverse(a.number));
        ahead.truncate(count);
        let prefix = by.path.as_ref().and_then(PathFilter::prefix);
        self.read_ahead(&ahead, prefix).await?;
        Ok(ahead.iter().map(|a| a.id).collect())
    }

    /// The file at `path` under `tree`; `None` for no entry or a folder.
    async fn held(&mut self, tree: ObjectId, path: &RepoPath) -> Result<Held> {
        let mut at = (FileMode::Tree, tree);
        for name in path.as_str().split('/') {
            if !at.0.is_tree() {
                return Ok(None);
            }
            let entries = self.tree(at.1).await?;
            let Some(found) = entries.iter().find(|e| e.name == name.as_bytes()) else {
                return Ok(None);
            };
            at = (found.mode, found.id);
        }
        Ok(at.0.is_file().then_some(at))
    }

    /// At most `limit` files that differ between the trees, by path bytewise descending, from before `below` and
    /// under `prefix`.
    async fn changes(
        &mut self,
        (old, new): (Option<ObjectId>, ObjectId),
        below: Option<&str>,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Change>> {
        let mut out = Vec::new();
        let mut left = vec![Step::Folder(String::new(), old, Some(new))];
        while out.len() < limit {
            let (folder, old, new) = match left.pop() {
                None => break,
                Some(Step::File(change)) => {
                    out.push(change);
                    continue;
                }
                Some(Step::Folder(folder, old, new)) => (folder, old, new),
            };
            if old == new {
                continue;
            }
            // Git's tree order, a folder sorting as `name/`, is the bytewise order of the paths.
            let mut names: BTreeMap<Vec<u8>, [Held; 2]> = BTreeMap::new();
            for (side, id) in [old, new].into_iter().enumerate() {
                let Some(id) = id else { continue };
                for e in self.tree(id).await?.iter() {
                    let mut key = e.name.clone();
                    if e.mode.is_tree() {
                        key.push(b'/');
                    }
                    if e.mode != FileMode::Gitlink
                        && let Some(slot) = names.entry(key).or_default().get_mut(side)
                    {
                        *slot = Some((e.mode, e.id));
                    }
                }
            }
            for (key, [was, is]) in names {
                let Ok(key) = String::from_utf8(key) else {
                    continue;
                };
                let path = format!("{folder}{key}");
                let is_folder = key.ends_with('/');
                let skip = |p: &str| !path.starts_with(p) && !(is_folder && p.starts_with(&path));
                if was == is || prefix.is_some_and(skip) {
                    continue;
                }
                if is_folder {
                    // Every path in a folder sorts after `below` when the folder does and does not hold it.
                    if below.is_some_and(|b| path.as_str() > b && !b.starts_with(&path)) {
                        continue;
                    }
                    left.push(Step::Folder(path, was.map(|e| e.1), is.map(|e| e.1)));
                } else if below.is_none_or(|b| path.as_str() < b)
                    && let Some((file_mode, content)) = is.or(was)
                    && let Ok(path) = RepoPath::from_stored(path)
                {
                    left.push(Step::File(Change {
                        path,
                        content,
                        file_mode,
                        deleted: is.is_none(),
                    }));
                }
            }
        }
        Ok(out)
    }

    async fn first_parent_tree(&mut self, c: &HistoryCommit) -> Result<Option<ObjectId>> {
        match c.parents.first() {
            Some(p) => Ok(Some(self.commit(*p).await?.tree)),
            None => Ok(None),
        }
    }

    /// The paths a merge took from a parent at that parent's numbered revision: its first-parent difference holds
    /// them, but they are not versions of its own.
    async fn adopted(&mut self, c: &HistoryCommit) -> Result<HashSet<RepoPath>> {
        if c.parents.len() < 2 {
            return Ok(HashSet::new());
        }
        let (meta, repo) = (&self.service.meta, &self.service.repo);
        Ok(meta
            .commit_pointers(repo, &c.id)
            .await?
            .into_iter()
            .filter(|r| r.commit != c.id && r.mode != Some(Mode::Shared))
            .map(|r| r.path)
            .collect())
    }

    /// Up to about `CHUNK` versions `c` made, by path descending, from before `below`; with the path to go on from
    /// when there are more.
    async fn versions(
        &mut self,
        c: &HistoryCommit,
        below: Option<&RepoPath>,
        prefix: Option<&str>,
    ) -> Result<(Vec<HistoryEntry>, Option<RepoPath>)> {
        let (meta, repo) = (&self.service.meta, &self.service.repo);
        let rows = match c.numbered {
            true => meta.history_rows(repo, &c.id, below, CHUNK).await?,
            false => Vec::new(),
        };
        let old = self.first_parent_tree(c).await?;
        let under = below.map(RepoPath::as_str);
        let changes = self.changes((old, c.tree), under, prefix, CHUNK).await?;
        let full =
            |n: usize, last: Option<&RepoPath>| (n == CHUNK).then(|| last.cloned()).flatten();
        let bound = full(rows.len(), rows.last().map(|r| &r.path))
            .max(full(changes.len(), changes.last().map(|c| &c.path)));
        let mut all = self.merged(c, rows, changes).await?;
        if let Some(bound) = &bound {
            all = all.split_off(bound);
        }
        Ok((all.into_values().rev().collect(), bound))
    }

    /// The versions of `c`: its numbered revisions, and the other files it changed.
    async fn merged(
        &mut self,
        c: &HistoryCommit,
        rows: Vec<Revision>,
        changes: Vec<Change>,
    ) -> Result<BTreeMap<RepoPath, HistoryEntry>> {
        let adopted = match changes.is_empty() {
            true => HashSet::new(),
            false => self.adopted(c).await?,
        };
        let restores = restores(c);
        let mut all: BTreeMap<RepoPath, HistoryEntry> = changes
            .into_iter()
            .filter(|change| !adopted.contains(&change.path))
            .map(|change| (change.path.clone(), shared(c, &restores, change)))
            .collect();
        for r in rows {
            all.insert(r.path.clone(), HistoryEntry::Numbered(Box::new(r)));
        }
        Ok(all)
    }

    /// One commit of a path's walk: the shared version it made, and the parents to go on to.
    async fn step(
        &mut self,
        c: &HistoryCommit,
        path: &RepoPath,
        events: &mut Option<Vec<u64>>,
    ) -> Result<(Option<HistoryEntry>, Vec<ObjectId>)> {
        let held = self.held(c.tree, path).await?;
        let (meta, repo) = (&self.service.meta, &self.service.repo);
        if held.is_none() && c.indexed {
            if events.is_none() {
                let read = meta.path_events(repo, path).await?;
                let mut numbers: Vec<u64> = read.iter().map(|e| e.seq).collect();
                numbers.sort_unstable();
                numbers.dedup();
                *events = Some(numbers);
            }
            let events = events.as_deref().unwrap_or_default();
            // Without an event a commit holds what its first parent holds, so the next one down them is next.
            if let Err(at) = events.binary_search(&c.number) {
                let older = events.get(..at).unwrap_or_default();
                let next = match older.is_empty() {
                    true => None,
                    false => meta.history_first_parent(repo, &c.id, older).await?,
                };
                return Ok((None, next.into_iter().collect()));
            }
        }
        let change = match held {
            Some((file_mode, content)) => {
                let jump = match c.indexed {
                    true => meta.path_last_change(repo, &c.id, path).await?,
                    false => None,
                };
                match jump {
                    Some(last) if last != c.id => return Ok((None, vec![last])),
                    Some(_) => {}
                    None => {
                        for parent in &c.parents {
                            let tree = self.commit(*parent).await?.tree;
                            if self.held(tree, path).await? == held {
                                return Ok((None, vec![*parent]));
                            }
                        }
                    }
                }
                Change {
                    path: path.clone(),
                    content,
                    file_mode,
                    deleted: false,
                }
            }
            None => {
                let mut removed = None;
                for parent in &c.parents {
                    let tree = self.commit(*parent).await?.tree;
                    match self.held(tree, path).await? {
                        None => return Ok((None, vec![*parent])),
                        was => removed = removed.or(was),
                    }
                }
                let Some((file_mode, content)) = removed else {
                    return Ok((None, Vec::new()));
                };
                Change {
                    path: path.clone(),
                    content,
                    file_mode,
                    deleted: true,
                }
            }
        };
        let entry =
            (!self.adopted(c).await?.contains(path)).then(|| shared(c, &restores(c), change));
        Ok((entry, c.parents.clone()))
    }
}

/// The paths `c`'s restore headers name, each with the revision restored.
fn restores(c: &HistoryCommit) -> HashMap<String, u64> {
    let parsed = c
        .raw
        .as_ref()
        .and_then(|raw| pyn_object::Commit::parse(c.id.algorithm(), raw).ok());
    parsed
        .into_iter()
        .flat_map(|p| p.extra_headers)
        .filter(|(name, _)| name.as_slice() == pyn_object::RESTORED_FROM)
        .filter_map(|(_, value)| parse_restored(&value).ok())
        .collect()
}

fn entries(id: ObjectId, body: &[u8]) -> Result<Vec<GitEntry>> {
    parse_tree(id.algorithm(), body).map_err(|e| PynError::Storage(format!("tree {id}: {e}")))
}

fn shared(c: &HistoryCommit, restores: &HashMap<String, u64>, change: Change) -> HistoryEntry {
    HistoryEntry::Shared(SharedVersion {
        restored_from: restores.get(change.path.as_str()).copied().map(RevisionId),
        path: change.path,
        content: change.content,
        file_mode: change.file_mode,
        deleted: change.deleted,
        author: c.pushed_by.clone().unwrap_or_else(|| UserId::new("")),
        changeset: c.changeset.clone(),
        commit: c.id,
        created_at: c.created_at,
    })
}

/// Whether a revision of `c` can pass the author and time bounds, read before its trees are.
fn may_match(by: &HistoryBy, c: &HistoryCommit) -> bool {
    let by_author = by.authors.is_empty()
        || c.pushed_by
            .as_ref()
            .is_none_or(|p| by.authors.iter().any(|a| a == p.as_str()));
    // A commit's time is whole seconds; the revisions of older encodings carry their own.
    let second = chrono::Duration::seconds(1);
    by_author
        && by.since.is_none_or(|t| c.created_at + second > t)
        && by.until.is_none_or(|t| c.created_at <= t)
}

fn page_size(limit: Option<usize>) -> usize {
    limit
        .unwrap_or(HISTORY_DEFAULT_LIMIT)
        .clamp(1, HISTORY_MAX_LIMIT)
}

fn empty_page() -> HistoryPage {
    HistoryPage {
        revisions: Vec::new(),
        next: None,
    }
}

impl RepoService {
    /// Repository-wide history, newest first; `limit` defaults to 50 and is capped at 200.
    pub async fn repo_history(
        &self,
        filter: Option<&PathFilter>,
        before: Option<&HistoryCursor>,
        limit: Option<usize>,
    ) -> Result<HistoryPage> {
        let default = self.default_branch_name().await?;
        self.repo_history_on(&default, filter, before, limit).await
    }

    /// Like `repo_history`, limited to the history `branch` contains.
    pub async fn repo_history_on(
        &self,
        branch: &str,
        filter: Option<&PathFilter>,
        before: Option<&HistoryCursor>,
        limit: Option<usize>,
    ) -> Result<HistoryPage> {
        let by = HistoryBy {
            path: filter.cloned(),
            ..HistoryBy::default()
        };
        self.repo_history_by_on(branch, &by, before, limit).await
    }

    /// Like `repo_history_on`, narrowed by `by`: path glob, authors and time.
    pub async fn repo_history_by_on(
        &self,
        branch: &str,
        by: &HistoryBy,
        before: Option<&HistoryCursor>,
        limit: Option<usize>,
    ) -> Result<HistoryPage> {
        let at = self.branch_at(branch).await?;
        self.repo_history_by_at(&at, by, before, limit).await
    }

    /// Like `repo_history_by_on`, for the history `at` contains. A page that spent its budget may be short or empty
    /// with a next cursor.
    pub async fn repo_history_by_at(
        &self,
        at: &ReadAt,
        by: &HistoryBy,
        before: Option<&HistoryCursor>,
        limit: Option<usize>,
    ) -> Result<HistoryPage> {
        let limit = page_size(limit);
        let Some(tip) = at.commit else {
            return Ok(empty_page());
        };
        let filter = by.path.as_ref();
        let mut walk = Walk::new(self);
        let mut frontier = walk.frontier(tip, before).await?;
        let mut after = before.and_then(|c| c.after.clone());
        let mut found: Vec<HistoryEntry> = Vec::new();
        let mut spent = 0;
        let mut read_ahead: HashSet<ObjectId> = HashSet::new();
        let cursor = |frontier: &Frontier, after: Option<RepoPath>| HistoryCursor {
            waiting: frontier.numbers(),
            below: None,
            after,
        };
        while let Some((_, id)) = frontier.peek() {
            if spent >= HISTORY_SCAN_BUDGET {
                return self
                    .page_of(false, found, Some(cursor(&frontier, after)))
                    .await;
            }
            spent += 1;
            let c = walk.commit(id).await?;
            if may_match(by, &c) && !read_ahead.contains(&id) {
                // Starts small, since a page often fills within a few commits.
                let count = spent.clamp(4, WINDOW).min(HISTORY_SCAN_BUDGET - spent + 1);
                read_ahead.extend(walk.read_ahead_from(&c, by, count).await?);
            }
            while may_match(by, &c) {
                let prefix = filter.and_then(PathFilter::prefix);
                let (versions, more) = walk.versions(&c, after.as_ref(), prefix).await?;
                for v in versions {
                    if !filter.is_none_or(|f| f.is_match(v.path())) || !by.matches_who_and_when(&v)
                    {
                        continue;
                    }
                    if found.len() == limit {
                        return self
                            .page_of(false, found, Some(cursor(&frontier, after)))
                            .await;
                    }
                    after = Some(v.path().clone());
                    found.push(v);
                }
                let Some(more) = more else { break };
                after = Some(more);
                spent += 1;
                if spent >= HISTORY_SCAN_BUDGET {
                    return self
                        .page_of(false, found, Some(cursor(&frontier, after)))
                        .await;
                }
            }
            frontier.pop();
            after = None;
            for parent in &c.parents {
                walk.push(&mut frontier, *parent).await?;
            }
        }
        self.page_of(false, found, None).await
    }

    /// One page of the versions of `path` in the history `at` contains, newest first: its numbered revisions, and the
    /// shared changes git's `log -- path` would show.
    pub async fn path_log_at(
        &self,
        at: &ReadAt,
        path: &RepoPath,
        before: Option<&HistoryCursor>,
        limit: Option<usize>,
    ) -> Result<HistoryPage> {
        let limit = page_size(limit);
        let Some(tip) = at.commit else {
            return Ok(empty_page());
        };
        let mut walk = Walk::new(self);
        let mut frontier = walk.frontier(tip, before).await?;
        let mut below = before.and_then(|c| c.below);
        let mut rows: VecDeque<(u64, Revision)> = VecDeque::new();
        let mut more_rows = true;
        let mut events = None;
        let mut found: Vec<HistoryEntry> = Vec::new();
        let mut spent = 0;
        let cursor = |frontier: &Frontier, below| HistoryCursor {
            waiting: frontier.numbers(),
            below,
            after: None,
        };
        loop {
            if rows.is_empty() && more_rows {
                let read = self
                    .meta
                    .history_path_rows(&self.repo, path, &tip, below, limit + 1)
                    .await?;
                more_rows = read.len() > limit;
                rows.extend(read);
            }
            let top = frontier.peek();
            let row = rows.front().map(|(n, _)| *n);
            let Some(number) = top.map(|(n, _)| n).max(row) else {
                return self.page_of(true, found, None).await;
            };
            if spent >= HISTORY_SCAN_BUDGET {
                return self
                    .page_of(true, found, Some(cursor(&frontier, below)))
                    .await;
            }
            spent += 1;
            let (mut entry, mut follow, mut walked) = (None, Vec::new(), None);
            if let Some((n, id)) = top
                && n == number
            {
                let c = walk.commit(id).await?;
                (entry, follow) = walk.step(&c, path, &mut events).await?;
                walked = Some(id);
            }
            if row == Some(number) {
                let revision = rows.front().map(|(_, r)| r.clone());
                entry = revision.map(|r| HistoryEntry::Numbered(Box::new(r)));
            }
            if let Some(entry) = entry {
                if found.len() == limit {
                    return self
                        .page_of(true, found, Some(cursor(&frontier, below)))
                        .await;
                }
                found.push(entry);
            }
            if row == Some(number) {
                rows.pop_front();
            }
            below = Some(number);
            if walked.is_some() {
                frontier.pop();
                for parent in follow {
                    walk.push(&mut frontier, parent).await?;
                }
            }
        }
    }

    /// The page, after checking each numbered revision's hash and, with `links`, its link to the one before it.
    async fn page_of(
        &self,
        links: bool,
        revisions: Vec<HistoryEntry>,
        next: Option<HistoryCursor>,
    ) -> Result<HistoryPage> {
        let numbered = |e: &HistoryEntry| match e {
            HistoryEntry::Numbered(r) => Some((r.path.clone(), r.id)),
            HistoryEntry::Shared(_) => None,
        };
        let listed: HashMap<(RepoPath, RevisionId), &Revision> = revisions
            .iter()
            .filter_map(|e| match e {
                HistoryEntry::Numbered(r) => Some((numbered(e)?, r.as_ref())),
                HistoryEntry::Shared(_) => None,
            })
            .collect();
        for r in listed.values() {
            r.verify()?;
            let Some(before) = r.id.0.checked_sub(1).filter(|n| links && *n > 0) else {
                continue;
            };
            let key = (r.path.clone(), RevisionId(before));
            let fetched;
            let pred = match listed.get(&key) {
                Some(p) => Some(*p),
                None => {
                    fetched = self.meta.get_revision(&self.repo, &r.path, key.1).await?;
                    fetched.as_ref()
                }
            };
            // A shared version's record may be gone, so a missing predecessor breaks nothing here.
            let breaks = pred
                .map(|p| revision_breaks(r, Some(p)))
                .unwrap_or_default();
            let based_ahead = r.base.is_some_and(|b| b >= r.id);
            let broken = breaks
                .first()
                .copied()
                .or(based_ahead.then_some(BreakKind::Base));
            if let Some(kind) = broken {
                return Err(PynError::HistoryCorrupt(format!(
                    "{}@r{}: {}",
                    r.path,
                    r.id,
                    kind.as_str()
                )));
            }
        }
        drop(listed);
        Ok(HistoryPage { revisions, next })
    }

    /// The versions each of `commits` made, by path: its numbered revisions, and the other files it changed against
    /// its first parent.
    pub async fn commit_versions(&self, commits: &[Commit]) -> Result<Vec<Vec<HistoryEntry>>> {
        let mut walk = Walk::new(self);
        let ids: Vec<ObjectId> = commits
            .iter()
            .flat_map(|c| [Some(c.id), c.parents.first().copied()])
            .flatten()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        walk.keep(self.meta.history_commits(&self.repo, &ids, &[], 0).await?);
        let mut out = Vec::with_capacity(commits.len());
        for page in commits.chunks(WINDOW) {
            let mut read = Vec::with_capacity(page.len());
            for commit in page {
                read.push(walk.commit(commit.id).await?);
            }
            walk.read_ahead(&read, None).await?;
            for (commit, c) in page.iter().zip(read) {
                let old = walk.first_parent_tree(&c).await?;
                let changes = walk.changes((old, c.tree), None, None, usize::MAX).await?;
                let rows = commit
                    .revisions
                    .iter()
                    .filter(|r| r.mode != Some(Mode::Shared))
                    .cloned()
                    .collect();
                let all = walk.merged(&c, rows, changes).await?;
                out.push(all.into_values().collect());
            }
        }
        Ok(out)
    }

    /// Who pushed the commits `branch` contains, sorted; empty for a branch with no commits.
    pub async fn history_authors_on(&self, branch: &str) -> Result<Vec<String>> {
        let at = self.branch_at(branch).await?;
        self.history_authors_at(&at).await
    }

    /// Like `history_authors_on`, for the history `at` contains. The answer is recorded for a branch's head, and a
    /// later walk stops where it meets a record, so it costs what the branch moved by.
    pub async fn history_authors_at(&self, at: &ReadAt) -> Result<Vec<String>> {
        let Some(tip) = at.commit else {
            return Ok(Vec::new());
        };
        let mut known = self.meta.author_records(&self.repo, &[tip]).await?;
        if let Some(authors) = known.remove(&tip) {
            self.record_authors(at, tip, &authors).await;
            return Ok(authors);
        }
        let mut walk = Walk::new(self);
        let mut frontier = Frontier::default();
        walk.push(&mut frontier, tip).await?;
        let mut records: HashMap<ObjectId, Vec<String>> = HashMap::new();
        let mut asked: HashSet<ObjectId> = HashSet::from([tip]);
        // Commits below a record, and how many waiting commits are not.
        let mut covered: HashSet<ObjectId> = HashSet::new();
        let mut open = 1usize;
        let mut authors: BTreeSet<String> = BTreeSet::new();
        while open > 0
            && let Some((_, id)) = frontier.peek()
        {
            let c = walk.commit(id).await?;
            if !asked.contains(&id) {
                let ids: Vec<ObjectId> = walk
                    .commits
                    .keys()
                    .filter(|i| !asked.contains(i))
                    .copied()
                    .collect();
                records.extend(self.meta.author_records(&self.repo, &ids).await?);
                asked.extend(ids);
            }
            frontier.pop();
            let mut below = covered.remove(&id);
            if !below {
                open -= 1;
                match records.remove(&id) {
                    Some(record) => {
                        authors.extend(record);
                        below = true;
                    }
                    None => authors.extend(c.pushed_by.iter().map(ToString::to_string)),
                }
            }
            for parent in &c.parents {
                let waiting = frontier.queued.contains(parent);
                walk.push(&mut frontier, *parent).await?;
                if below {
                    if covered.insert(*parent) && waiting {
                        open -= 1;
                    }
                } else if !waiting {
                    open += 1;
                }
            }
        }
        let authors: Vec<String> = authors.into_iter().collect();
        self.record_authors(at, tip, &authors).await;
        Ok(authors)
    }

    /// Keeps the answer for a branch read, replacing the branch's last one. It only saves a later walk, so a failed
    /// write does not fail the read.
    async fn record_authors(&self, at: &ReadAt, tip: ObjectId, authors: &[String]) {
        if at.kind != RefKind::Branch {
            return;
        }
        let written = self
            .meta
            .put_author_record(&self.repo, &at.name, &tip, authors)
            .await;
        if let Err(error) = written {
            tracing::warn!(%error, "could not record the authors of a branch");
        }
    }
}
