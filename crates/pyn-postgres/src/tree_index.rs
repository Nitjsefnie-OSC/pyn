//! Index records of the stored folder trees (migration 0119, decision #2556), written in the transaction that stores
//! a commit and filled in for older commits in the background.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use pyn_core::range_walk::{RangeGraph, RangeWalk, judge};
use pyn_core::tree_index::{
    Answer, Before, PathEvent, Slot, decode, diff_level, encode, join, prefixes, resolve,
};
use pyn_core::{Mode, ObjectId, PynError, RepoId, Result, Revision};
use pyn_object::{FileMode, TreeEntry, parse_tree};
use sqlx::{PgConnection, PgPool, Row};

use crate::num::stored;
use crate::{db, object_id};

const FILL_BATCH: i64 = 200;

/// The record number of a commit that cannot be indexed, so it is not tried again; its descendants are skipped too.
const SKIPPED: i64 = 0;

/// Raised when a release can index what an earlier one could not; skipped commits are then tried again.
const INDEX_VERSION: i64 = 1;

/// The parts of a commit the index is made from.
pub(crate) struct Indexed<'a> {
    pub seq: u64,
    pub id: &'a ObjectId,
    pub tree: &'a ObjectId,
    pub parents: &'a [ObjectId],
    /// The committer time in seconds.
    pub time: i64,
}

/// What a run of commits keeps between them, so a push of many commits asks the database for little.
#[derive(Default)]
pub(crate) struct Indexer {
    trees: HashMap<String, Arc<Vec<TreeEntry>>>,
    records: HashMap<i64, Arc<Vec<Slot>>>,
    commit_trees: HashMap<ObjectId, ObjectId>,
    /// Each indexed commit's tree, root record and corrected time.
    roots: HashMap<String, (ObjectId, i64, i64)>,
    /// Record numbers taken from the sequence and not used yet, and the rows waiting for `flush`.
    spare: Vec<i64>,
    /// Restamps read ahead for commits not indexed yet, taken as each is.
    restamps: HashMap<ObjectId, Vec<(String, u64)>>,
    records_waiting: Vec<(i64, String, Vec<u8>)>,
    roots_waiting: Vec<(String, i64, i64)>,
    events_waiting: Vec<(String, i64)>,
    /// Set by the background fill alone: a commit it sees fail gets the end state `SKIPPED`; a push leaves it unwritten.
    skip_failed: bool,
}

/// Entries kept per map before it is emptied, to bound memory on a long push.
const KEEP: usize = 4096;

type Built<'a> = Pin<Box<dyn Future<Output = Result<Option<i64>>> + Send + 'a>>;

impl Indexer {
    /// Makes the trees a commit adds known, so they are not read back.
    pub(crate) fn seed(&mut self, trees: &[(ObjectId, Vec<u8>)]) {
        if self.trees.len() > KEEP {
            self.trees.clear();
        }
        for (id, body) in trees {
            if let Ok(entries) = parse_tree(id.algorithm(), body) {
                self.trees.insert(id.to_hex(), Arc::new(entries));
            }
        }
    }

    pub(crate) fn know_commit(&mut self, commit: ObjectId, tree: ObjectId) {
        self.commit_trees.insert(commit, tree);
    }

    /// The root tree of a stored commit; neither ever changes, so each is read once.
    pub(crate) async fn tree_of(
        &mut self,
        conn: &mut PgConnection,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> Result<ObjectId> {
        if let Some(tree) = self.commit_trees.get(commit) {
            return Ok(*tree);
        }
        let tree: String =
            sqlx::query_scalar("SELECT tree FROM commits WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(commit.to_hex())
                .fetch_optional(&mut *conn)
                .await
                .map_err(db)?
                .ok_or_else(|| PynError::CommitNotFound(commit.to_hex()))?;
        let tree = object_id(&tree, "commit tree")?;
        self.commit_trees.insert(*commit, tree);
        Ok(tree)
    }

    /// Those of the trees `ids` that are stored and readable, read once.
    pub(crate) async fn folders(
        &mut self,
        conn: &mut PgConnection,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, Arc<Vec<TreeEntry>>>> {
        self.prefetch(conn, repo, ids.to_vec(), &[]).await?;
        Ok(ids
            .iter()
            .filter_map(|id| Some((*id, self.trees.get(&id.to_hex())?.clone())))
            .collect())
    }

    /// Spares the query for a commit whose pointers hold no exclusive revision.
    pub(crate) fn pointed(&mut self, commit: &ObjectId, pointed: &[Revision]) {
        let exclusive = |r: &Revision| r.mode == Some(Mode::Exclusive) && !r.deleted;
        if !pointed.iter().any(exclusive) {
            self.restamps.insert(*commit, Vec::new());
        }
    }

    /// Reads, in one query, the exclusive files each of `commits` points at a new revision of, with the commit number
    /// that made each.
    pub(crate) async fn load_restamps(
        &mut self,
        conn: &mut PgConnection,
        repo: &RepoId,
        commits: &[ObjectId],
    ) -> Result<()> {
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT p.commit_id, p.path, r.commit_no FROM commit_pointers p
             JOIN revisions r ON r.repo = p.repo AND r.path = p.path AND r.id = p.revision
             WHERE p.repo = $1 AND p.commit_id = ANY($2) AND r.mode = 'exclusive' AND NOT r.deleted",
        )
        .bind(repo.as_str())
        .bind(commits.iter().map(ObjectId::to_hex).collect::<Vec<_>>())
        .fetch_all(conn)
        .await
        .map_err(db)?;
        for commit in commits {
            self.restamps.insert(*commit, Vec::new());
        }
        for (commit, path, seq) in rows {
            let commit = object_id(&commit, "commit id")?;
            let seq = stored(seq, "commit number")?;
            self.restamps.entry(commit).or_default().push((path, seq));
        }
        Ok(())
    }

    /// Writes the record of `c`'s root tree and what it needs below. False, writing nothing, when a parent is not indexed
    /// yet or a tree is missing; the background fill reaches the commit later. The commit's trees must be stored.
    pub(crate) async fn index_commit(
        &mut self,
        conn: &mut PgConnection,
        repo: &RepoId,
        c: &Indexed<'_>,
    ) -> Result<bool> {
        if self.records.len() > KEEP || self.roots.len() > KEEP {
            self.flush(conn, repo).await?;
            self.records.clear();
            self.roots.clear();
        }
        let lost: Vec<String> = c
            .parents
            .iter()
            .map(ObjectId::to_hex)
            .filter(|p| !self.roots.contains_key(p))
            .collect();
        if !lost.is_empty() {
            let rows: Vec<(String, String, i64, i64)> = sqlx::query_as(
                "SELECT i.commit_id, c.tree, i.root, i.log_time FROM commit_index i
                 JOIN commits c ON c.repo = i.repo AND c.id = i.commit_id
                 WHERE i.repo = $1 AND i.commit_id = ANY($2)",
            )
            .bind(repo.as_str())
            .bind(&lost)
            .fetch_all(&mut *conn)
            .await
            .map_err(db)?;
            for (id, tree, root, log_time) in rows {
                let tree = object_id(&tree, "commit tree")?;
                self.roots.insert(id, (tree, root, log_time));
            }
        }
        let mut above = Vec::with_capacity(c.parents.len());
        let mut log_time = c.time;
        for parent in c.parents {
            let Some(&(tree, root, theirs)) = self.roots.get(&parent.to_hex()) else {
                return Ok(false);
            };
            above.push((tree, root));
            log_time = log_time.max(theirs.saturating_add(1));
        }
        if !self.restamps.contains_key(c.id) {
            self.load_restamps(conn, repo, std::slice::from_ref(c.id))
                .await?;
        }
        let stamps = Stamps::new(&self.restamps.remove(c.id).unwrap_or_default());
        let (mark, events_mark) = (self.records_waiting.len(), self.events_waiting.len());
        let first = above.first().map(|(tree, _)| *tree);
        let mut root = if above.iter().any(|(_, record)| *record == SKIPPED) {
            None
        } else {
            self.prefetch(
                conn,
                repo,
                std::iter::once(*c.tree)
                    .chain(above.iter().map(|(t, _)| *t))
                    .collect(),
                &above,
            )
            .await?;
            self.build(conn, repo, *c.tree, above, (c.seq, stamps.as_ref()))
                .await?
        };
        if root.is_some() && !self.presence(conn, repo, first, *c.tree, c.seq).await? {
            root = None;
        }
        let Some(root) = root else {
            for (record, ..) in self.records_waiting.drain(mark..) {
                self.records.remove(&record);
            }
            self.events_waiting.truncate(events_mark);
            if self.skip_failed {
                self.roots_waiting.push((c.id.to_hex(), SKIPPED, log_time));
                self.roots
                    .insert(c.id.to_hex(), (*c.tree, SKIPPED, log_time));
            }
            return Ok(false);
        };
        self.roots_waiting.push((c.id.to_hex(), root, log_time));
        self.roots.insert(c.id.to_hex(), (*c.tree, root, log_time));
        Ok(true)
    }

    /// Queues the presence events of a commit against its first parent's tree: the topmost name of each entry that
    /// appears, vanishes or changes between file and folder. False when a tree cannot be read.
    async fn presence(
        &mut self,
        conn: &mut PgConnection,
        repo: &RepoId,
        old: Option<ObjectId>,
        new: ObjectId,
        seq: u64,
    ) -> Result<bool> {
        let seq: i64 = stored(seq, "commit number")?;
        let mut level = vec![(String::new(), old, new)];
        while !level.is_empty() {
            level.retain(|(_, old, new)| *old != Some(*new));
            let ids = level
                .iter()
                .flat_map(|(_, old, new)| old.iter().chain(std::iter::once(new)))
                .copied()
                .collect();
            self.prefetch(conn, repo, ids, &[]).await?;
            let mut next = Vec::new();
            for (prefix, old, new) in level {
                let Some(now) = self.load_tree(conn, repo, &new).await? else {
                    return Ok(false);
                };
                let before = match old {
                    Some(id) => match self.load_tree(conn, repo, &id).await? {
                        Some(tree) => tree,
                        None => return Ok(false),
                    },
                    None => Arc::default(),
                };
                let step = diff_level(&before, &now);
                for name in &step.changed {
                    if let Some(path) = join(&prefix, name) {
                        self.events_waiting.push((path, seq));
                    }
                }
                for (name, o, n) in step.below {
                    if let Some(path) = join(&prefix, &name) {
                        next.push((path, Some(o), n));
                    }
                }
            }
            level = next;
        }
        Ok(true)
    }

    /// Reads the trees and records of one level with a query each, so a push costs a statement per level and not per
    /// folder. What cannot be read or decoded is left out and found missing when it is used.
    async fn prefetch(
        &mut self,
        conn: &mut PgConnection,
        repo: &RepoId,
        trees: Vec<ObjectId>,
        records: &[(ObjectId, i64)],
    ) -> Result<()> {
        let want: Vec<&ObjectId> = trees
            .iter()
            .filter(|t| !self.trees.contains_key(&t.to_hex()))
            .collect();
        if !want.is_empty() {
            let rows: Vec<(String, Vec<u8>)> =
                sqlx::query_as("SELECT id, body FROM trees WHERE repo = $1 AND id = ANY($2)")
                    .bind(repo.as_str())
                    .bind(want.iter().map(|t| t.to_hex()).collect::<Vec<_>>())
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(db)?;
            for (id, body) in rows {
                if let Ok(oid) = object_id(&id, "tree")
                    && let Ok(entries) = parse_tree(oid.algorithm(), &body)
                {
                    self.trees.insert(id, Arc::new(entries));
                }
            }
        }
        let mut counts: HashMap<i64, usize> = HashMap::new();
        for (tree, record) in records {
            if *record != SKIPPED
                && !self.records.contains_key(record)
                && let Some(entries) = self.trees.get(&tree.to_hex())
            {
                counts.insert(*record, entries.len());
            }
        }
        if counts.is_empty() {
            return Ok(());
        }
        let rows: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT id, body FROM tree_index WHERE repo = $1 AND id = ANY($2)")
                .bind(repo.as_str())
                .bind(counts.keys().copied().collect::<Vec<_>>())
                .fetch_all(&mut *conn)
                .await
                .map_err(db)?;
        for (id, body) in rows {
            if let Some(count) = counts.get(&id)
                && let Ok(slots) = decode(&body, *count)
            {
                self.records.insert(id, Arc::new(slots));
            }
        }
        Ok(())
    }

    /// Writes the rows waiting; the caller does so before its transaction ends.
    pub(crate) async fn flush(&mut self, conn: &mut PgConnection, repo: &RepoId) -> Result<()> {
        for chunk in std::mem::take(&mut self.records_waiting).chunks(500) {
            sqlx::query(
                "INSERT INTO tree_index (repo, id, tree, body)
                 SELECT $1, * FROM UNNEST($2::bigint[], $3::text[], $4::bytea[])",
            )
            .bind(repo.as_str())
            .bind(chunk.iter().map(|r| r.0).collect::<Vec<_>>())
            .bind(chunk.iter().map(|r| r.1.as_str()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|r| r.2.as_slice()).collect::<Vec<_>>())
            .execute(&mut *conn)
            .await
            .map_err(db)?;
        }
        for chunk in std::mem::take(&mut self.roots_waiting).chunks(500) {
            sqlx::query(
                "INSERT INTO commit_index (repo, commit_id, root, log_time)
                 SELECT $1, * FROM UNNEST($2::text[], $3::bigint[], $4::bigint[]) ON CONFLICT DO NOTHING",
            )
            .bind(repo.as_str())
            .bind(chunk.iter().map(|r| r.0.as_str()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|r| r.1).collect::<Vec<_>>())
            .bind(chunk.iter().map(|r| r.2).collect::<Vec<_>>())
            .execute(&mut *conn)
            .await
            .map_err(db)?;
        }
        for chunk in std::mem::take(&mut self.events_waiting).chunks(500) {
            sqlx::query(
                "INSERT INTO path_events (repo, path, seq)
                 SELECT $1, * FROM UNNEST($2::text[], $3::bigint[]) ON CONFLICT DO NOTHING",
            )
            .bind(repo.as_str())
            .bind(chunk.iter().map(|r| r.0.as_str()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|r| r.1).collect::<Vec<_>>())
            .execute(&mut *conn)
            .await
            .map_err(db)?;
        }
        Ok(())
    }

    /// Makes sure `n` record numbers are at hand, taking them from the sequence in one statement.
    async fn reserve(&mut self, conn: &mut PgConnection, n: usize) -> Result<()> {
        if self.spare.len() < n {
            let want = i64::try_from(n.max(64)).unwrap_or(i64::MAX);
            let mut ids: Vec<i64> =
                sqlx::query_scalar("SELECT nextval('tree_index_ids') FROM generate_series(1, $1)")
                    .bind(want)
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(db)?;
            ids.reverse();
            self.spare.splice(0..0, ids);
        }
        Ok(())
    }

    async fn next_record(&mut self, conn: &mut PgConnection) -> Result<i64> {
        self.reserve(conn, 1).await?;
        self.spare
            .pop()
            .ok_or_else(|| PynError::Storage("no index record number".into()))
    }

    fn build<'a>(
        &'a mut self,
        conn: &'a mut PgConnection,
        repo: &'a RepoId,
        tree: ObjectId,
        parents: Vec<(ObjectId, i64)>,
        (seq, stamps): (u64, Option<&'a Stamps>),
    ) -> Built<'a> {
        Box::pin(async move {
            if let Some((same, record)) = parents.first()
                && *same == tree
                && stamps.is_none()
            {
                return Ok(Some(*record));
            }
            let Some(entries) = self.load_tree(conn, repo, &tree).await? else {
                return Ok(None);
            };
            let mut loaded = Vec::with_capacity(parents.len());
            for (id, record) in &parents {
                let Some(theirs) = self.load_tree(conn, repo, id).await? else {
                    return Ok(None);
                };
                let Some(slots) = self.load_record(conn, repo, *record, theirs.len()).await? else {
                    return Ok(None);
                };
                loaded.push((theirs, slots));
            }
            let before: Vec<Before<'_>> = loaded
                .iter()
                .map(|(entries, slots)| Before { entries, slots })
                .collect();
            let answers = resolve(&entries, &before);
            let mut plan: Vec<Option<Vec<(ObjectId, i64)>>> = Vec::with_capacity(entries.len());
            let (mut level, mut level_records) = (Vec::new(), Vec::new());
            for (entry, answer) in entries.iter().zip(&answers) {
                plan.push(match answer {
                    Answer::Own { dirs } | Answer::Rebuilt { dirs, .. } if entry.mode.is_tree() => {
                        let below: Vec<(ObjectId, i64)> = dirs
                            .iter()
                            .filter_map(|&(p, at)| {
                                let (theirs, theirs_slots) = loaded.get(p)?;
                                let child =
                                    stored::<_, i64>(theirs_slots.get(at)?.child, "index record")
                                        .ok()?;
                                let id = theirs.get(at)?.id;
                                (child != 0).then_some((id, child))
                            })
                            .collect();
                        level.push(entry.id);
                        level.extend(below.iter().map(|(t, _)| *t));
                        level_records.extend(below.iter().copied());
                        Some(below)
                    }
                    Answer::Kept(slot)
                        if entry.mode.is_tree()
                            && stamps.is_some_and(|s| s.below(&entry.name).is_some()) =>
                    {
                        let child = stored::<_, i64>(slot.child, "index record")?;
                        level.push(entry.id);
                        level_records.push((entry.id, child));
                        Some(vec![(entry.id, child)])
                    }
                    _ => None,
                });
            }
            drop(before);
            self.prefetch(conn, repo, level, &level_records).await?;
            self.reserve(conn, plan.iter().flatten().count() + 1)
                .await?;
            let mut slots = Vec::with_capacity(entries.len());
            for ((entry, answer), below) in entries.iter().zip(answers).zip(plan) {
                let (last, kept) = match &answer {
                    Answer::Kept(slot) => (slot.last, slot.stamp),
                    Answer::Rebuilt { last, .. } => (*last, 0),
                    Answer::Own { .. } => (seq, 0),
                };
                slots.push(match (answer, below) {
                    (_, Some(below)) => {
                        let stamps = stamps.and_then(|s| s.below(&entry.name));
                        let Some(child) = self
                            .build(conn, repo, entry.id, below, (seq, stamps))
                            .await?
                        else {
                            return Ok(None);
                        };
                        Slot {
                            last,
                            child: stored(child, "index record")?,
                            stamp: 0,
                        }
                    }
                    (Answer::Kept(slot), None) if entry.mode.is_tree() => slot,
                    (answer, None) => {
                        let new = stamps.and_then(|s| s.files.get(entry.name.as_slice()));
                        let stamp = new.copied().unwrap_or(kept);
                        Slot {
                            last,
                            child: match answer {
                                Answer::Kept(slot) => slot.child,
                                _ => 0,
                            },
                            stamp: if stamp == last { 0 } else { stamp },
                        }
                    }
                });
            }
            for ((id, record), (_, theirs)) in parents.iter().zip(&loaded) {
                if *id == tree && **theirs == slots {
                    return Ok(Some(*record));
                }
            }
            let record = self.next_record(conn).await?;
            self.records_waiting
                .push((record, tree.to_hex(), encode(&slots)));
            self.records.insert(record, Arc::new(slots));
            Ok(Some(record))
        })
    }

    async fn load_tree(
        &mut self,
        conn: &mut PgConnection,
        repo: &RepoId,
        id: &ObjectId,
    ) -> Result<Option<Arc<Vec<TreeEntry>>>> {
        let key = id.to_hex();
        if let Some(found) = self.trees.get(&key) {
            return Ok(Some(found.clone()));
        }
        let body: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT body FROM trees WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(&key)
                .fetch_optional(&mut *conn)
                .await
                .map_err(db)?;
        let Some(body) = body else {
            return Ok(None);
        };
        let Ok(entries) = parse_tree(id.algorithm(), &body) else {
            return Ok(None);
        };
        let entries = Arc::new(entries);
        self.trees.insert(key, entries.clone());
        Ok(Some(entries))
    }

    async fn load_record(
        &mut self,
        conn: &mut PgConnection,
        repo: &RepoId,
        record: i64,
        count: usize,
    ) -> Result<Option<Arc<Vec<Slot>>>> {
        if let Some(found) = self.records.get(&record) {
            return Ok(Some(found.clone()));
        }
        let body: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT body FROM tree_index WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(record)
                .fetch_optional(&mut *conn)
                .await
                .map_err(db)?;
        let Some(body) = body else {
            return Ok(None);
        };
        let Ok(slots) = decode(&body, count) else {
            return Ok(None);
        };
        let slots = Arc::new(slots);
        self.records.insert(record, slots.clone());
        Ok(Some(slots))
    }
}

/// A commit's restamped files in one folder, by name, and those below it.
#[derive(Default)]
struct Stamps {
    files: HashMap<Vec<u8>, u64>,
    folders: HashMap<Vec<u8>, Stamps>,
}

impl Stamps {
    fn new(paths: &[(String, u64)]) -> Option<Self> {
        let mut root = Self::default();
        for (path, seq) in paths {
            let mut at = &mut root;
            let mut names = path.split('/').peekable();
            while let Some(name) = names.next() {
                if names.peek().is_some() {
                    at = at.folders.entry(name.into()).or_default();
                } else {
                    at.files.insert(name.into(), *seq);
                }
            }
        }
        (!paths.is_empty()).then_some(root)
    }

    fn below(&self, name: &[u8]) -> Option<&Self> {
        self.folders.get(name)
    }
}

/// Indexes the commits of every repository that have no record, oldest first, a short transaction at a time. A commit
/// whose parent is missing stays unindexed. Returns the commits indexed; every start may run it again.
pub(crate) async fn fill(pool: &PgPool) -> Result<u64> {
    fill_in(pool, FILL_BATCH, usize::MAX).await
}

/// `fill` in batches of `size` commits, stopping after `batches` committed ones.
pub(crate) async fn fill_in(pool: &PgPool, size: i64, batches: usize) -> Result<u64> {
    let repos: Vec<String> = sqlx::query_scalar("SELECT repo FROM repo_commits ORDER BY repo")
        .fetch_all(pool)
        .await
        .map_err(db)?;
    let (mut done, mut left) = (0u64, batches);
    for repo in repos {
        let repo = RepoId::new(repo);
        if let Err(e) = retry_skipped(pool, &repo).await {
            tracing::warn!("preparing the commit index of {repo} failed: {e}");
            continue;
        }
        let mut after = 0i64;
        while left > 0 {
            let step = match fill_batch(pool, &repo, after, size).await {
                Ok(step) => step,
                Err(e) => {
                    tracing::warn!("indexing the commits of {repo} failed: {e}");
                    break;
                }
            };
            let Some((next, indexed)) = step else {
                break;
            };
            (after, done, left) = (next, done + indexed, left - 1);
        }
    }
    Ok(done)
}

/// Forgets the skipped commits of `repo` once when `INDEX_VERSION` is above the one it was last filled under.
async fn retry_skipped(pool: &PgPool, repo: &RepoId) -> Result<()> {
    let mut tx = pool.begin().await.map_err(db)?;
    if !crate::try_hold_repo(&mut tx, repo).await? {
        return Ok(());
    }
    let raised = sqlx::query(
        "INSERT INTO derived_filled (repo, kind, at) VALUES ($1, 'commit_index', $2)
         ON CONFLICT (repo, kind) DO UPDATE SET at = EXCLUDED.at WHERE derived_filled.at < EXCLUDED.at",
    )
    .bind(repo.as_str())
    .bind(INDEX_VERSION)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if raised == 1 {
        sqlx::query("DELETE FROM commit_index WHERE repo = $1 AND root = $2")
            .bind(repo.as_str())
            .bind(SKIPPED)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    tx.commit().await.map_err(db)
}

async fn fill_batch(
    pool: &PgPool,
    repo: &RepoId,
    after: i64,
    size: i64,
) -> Result<Option<(i64, u64)>> {
    let mut attempt = 0;
    loop {
        match fill_once(pool, repo, after, size).await {
            Err(e) if crate::is_deadlock(&e) && attempt < crate::DEADLOCK_RETRIES => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(100 * u64::from(attempt)))
                    .await;
            }
            other => return other,
        }
    }
}

/// None when the repository has nothing past `after` or is gone.
async fn fill_once(
    pool: &PgPool,
    repo: &RepoId,
    after: i64,
    size: i64,
) -> Result<Option<(i64, u64)>> {
    let mut tx = pool.begin().await.map_err(db)?;
    if !crate::try_hold_repo(&mut tx, repo).await? {
        return Ok(None);
    }
    // The row lock every writer of the repository takes first, so none stores a commit beside this batch.
    sqlx::query("SELECT 1 FROM repo_commits WHERE repo = $1 FOR UPDATE")
        .bind(repo.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    let rows = sqlx::query(
        "SELECT c.seq, c.id, c.tree, c.parents, EXTRACT(EPOCH FROM c.created_at)::bigint AS time FROM commits c
         LEFT JOIN commit_index i ON i.repo = c.repo AND i.commit_id = c.id
         WHERE c.repo = $1 AND c.seq > $2 AND i.commit_id IS NULL ORDER BY c.seq LIMIT $3",
    )
    .bind(repo.as_str())
    .bind(after)
    .bind(size)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    let Some(last) = rows.last().map(|r| r.get::<i64, _>("seq")) else {
        return Ok(None);
    };
    let mut indexed = 0u64;
    let mut index = Indexer {
        skip_failed: true,
        ..Indexer::default()
    };
    let ids = rows
        .iter()
        .map(|r| object_id(r.get("id"), "commit id"))
        .collect::<Result<Vec<_>>>()?;
    index.load_restamps(&mut tx, repo, &ids).await?;
    for (row, id) in rows.iter().zip(ids) {
        let tree = object_id(row.get("tree"), "commit tree")?;
        let parents = row
            .get::<Vec<String>, _>("parents")
            .iter()
            .map(|p| object_id(p, "commit parent"))
            .collect::<Result<Vec<_>>>()?;
        let seq = stored(row.get::<i64, _>("seq"), "commit number")?;
        let c = Indexed {
            seq,
            id: &id,
            tree: &tree,
            parents: &parents,
            time: row.get("time"),
        };
        if index.index_commit(&mut tx, repo, &c).await? {
            indexed += 1;
        }
    }
    index.flush(&mut tx, repo).await?;
    tx.commit().await.map_err(db)?;
    Ok(Some((last, indexed)))
}

impl crate::PgMetadataStore {
    /// The presence events of `path` and each folder above it, outermost first, then oldest first.
    pub(crate) async fn path_events_of(&self, repo: &RepoId, path: &str) -> Result<Vec<PathEvent>> {
        read_events(&self.pool, repo, path).await
    }

    /// Indexes the commits no record names yet (the fill of migration 0119); safe beside serving and to run again.
    pub async fn fill_commit_index(&self) -> Result<u64> {
        fill(&self.pool).await
    }

    /// `fill_commit_index` for `batches` committed batches of `size` commits, as a run that was stopped part way.
    pub async fn fill_commit_index_in(&self, size: i64, batches: usize) -> Result<u64> {
        fill_in(&self.pool, size, batches).await
    }
}

/// Where one commit's tree and index record stand, for reading a path down them.
type Node = (String, i64);

/// A commit's number, tree and root record.
type Placed = (i64, String, i64);

/// Each commit's committer time and parents.
pub(crate) type Nodes = HashMap<ObjectId, (i64, Vec<ObjectId>)>;

/// The history of `to` in a range `to..from`, which is left out. Git still counts `to` itself as a parent that can
/// make a commit tree-same, so it is kept apart.
#[derive(Default)]
pub(crate) struct Left {
    pub nodes: Nodes,
    pub bottom: Option<ObjectId>,
}

/// What a path holds at a commit: the entry's id and mode, which is what git compares.
type Held = (String, FileMode);

/// The commits `git log -- path` shows, read newest first from the presence events and the last-change index. Presence
/// of the path is known for the few commits with an event and inherited from the first parent by every other, in
/// memory; only a commit that has the path asks the database, for the commit it last changed at.
///
/// With commits made uninteresting (`to..from`) the walk runs as git's does and reads the entry at the path of each
/// commit it visits and of its parents instead, a window of the range per read. Index reads are windowed; the commit
/// metadata and the walk in memory are proportional to the history of `to` and `from`.
pub(crate) struct PathWalk<'a> {
    pool: &'a PgPool,
    repo: &'a RepoId,
    order: &'a [ObjectId],
    up: Vec<Vec<usize>>,
    reach: Vec<usize>,
    present: HashMap<usize, bool>,
    info: Vec<Placed>,
    by_seq: HashMap<i64, usize>,
    slots: HashMap<usize, Option<Slot>>,
    path: &'a str,
    ahead: BinaryHeap<Reverse<usize>>,
    seen: HashSet<usize>,
    walked: HashSet<usize>,
    ready: BTreeSet<usize>,
    skip: usize,
    /// Positions of `to`'s ancestors, which a range walk does not read ahead; empty for a plain walk.
    out: HashSet<usize>,
    range: Option<RangeWalk>,
    finished: bool,
    held: HashMap<usize, Option<Held>>,
}

const STEP: usize = 64;

/// How many commits' slots one read fetches ahead of the one the walk needs.
const WINDOW: usize = 512;

impl<'a> PathWalk<'a> {
    /// Walks from `tip`; `skip` positions come before the cursor, `extra` are shown whatever the tree says, `left` is
    /// never shown or walked. `None` when the index cannot answer (a commit or parent is missing or unindexed).
    pub(crate) async fn new(
        pool: &'a PgPool,
        repo: &'a RepoId,
        (order, nodes): (&'a [ObjectId], &Nodes),
        (tip, skip): (&ObjectId, usize),
        path: &'a str,
        (extra, left): (&[ObjectId], &Left),
    ) -> Result<Option<Self>> {
        let place: HashMap<&ObjectId, usize> =
            order.iter().enumerate().map(|(i, c)| (c, i)).collect();
        let Some(start) = place.get(tip).copied() else {
            return Ok(None);
        };
        let mut up = Vec::with_capacity(order.len());
        let mut time = Vec::with_capacity(order.len());
        for id in order {
            let Some((at, mine)) = nodes.get(id) else {
                return Ok(None);
            };
            time.push(*at);
            let Some(found) = mine
                .iter()
                .map(|p| place.get(p).copied())
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(None);
            };
            up.push(found);
        }
        let hex: Vec<String> = order.iter().map(ObjectId::to_hex).collect();
        let rows: Vec<(String, i64, String, Option<i64>)> = sqlx::query_as(
            "SELECT c.id, c.seq, c.tree, i.root FROM commits c
             LEFT JOIN commit_index i ON i.repo = c.repo AND i.commit_id = c.id
             WHERE c.repo = $1 AND c.id = ANY($2)",
        )
        .bind(repo.as_str())
        .bind(&hex)
        .fetch_all(pool)
        .await
        .map_err(db)?;
        let mut found: HashMap<String, Placed> = HashMap::with_capacity(rows.len());
        for (id, seq, tree, root) in rows {
            let Some(root) = root.filter(|r| *r > SKIPPED) else {
                return Ok(None);
            };
            found.insert(id, (seq, tree, root));
        }
        let Some(info) = hex
            .iter()
            .map(|h| found.remove(h))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let by_seq = info.iter().enumerate().map(|(i, c)| (c.0, i)).collect();
        let out: HashSet<usize> = left
            .nodes
            .keys()
            .filter_map(|c| place.get(c).copied())
            .collect();
        let (range, reach) = match &left.bottom {
            Some(to) => {
                let (graph, to) = range_graph(&place, (&time, &up), (left, to));
                let reach = lowest_reach(&graph.up);
                (Some(RangeWalk::new(graph, to, &[start])), reach)
            }
            None => (None, lowest_reach(&up)),
        };
        let ready = extra
            .iter()
            .filter_map(|c| place.get(c).copied())
            .filter(|p| *p >= skip && !out.contains(p))
            .collect();
        let mut walk = Self {
            pool,
            repo,
            order,
            reach,
            up,
            present: HashMap::new(),
            info,
            by_seq,
            slots: HashMap::new(),
            path,
            ahead: BinaryHeap::from([Reverse(start)]),
            seen: HashSet::from([start]),
            walked: HashSet::new(),
            ready,
            skip,
            held: HashMap::new(),
            out,
            range,
            finished: false,
        };
        if walk.range.is_some() {
            return Ok(Some(walk));
        }
        Ok(walk.at_events().await?.then_some(walk))
    }

    /// Reads whether the path is there at each commit with an event; false when the database cannot say.
    async fn at_events(&mut self) -> Result<bool> {
        let events = read_events(self.pool, self.repo, self.path).await?;
        let mut at: Vec<usize> = events
            .iter()
            .filter_map(|e| self.by_seq.get(&i64::try_from(e.seq).ok()?).copied())
            .collect();
        at.sort_unstable();
        at.dedup();
        let Some(read) = self.read_slots(&at).await? else {
            return Ok(false);
        };
        for p in at {
            let Some(slot) = read.get(&p) else {
                return Ok(false);
            };
            self.present.insert(p, slot.is_some());
            self.slots.insert(p, *slot);
        }
        Ok(true)
    }

    /// The next `n` shown commits; fewer when the walk ends. `None` when the index cannot answer, so the caller reads
    /// revisions instead.
    pub(crate) async fn next(&mut self, n: usize) -> Result<Option<Vec<String>>> {
        loop {
            if let Some(range) = &self.range {
                self.ready.retain(|p| !range.is_out(*p));
            }
            let waiting: Vec<usize> = match &self.range {
                Some(range) => range.waiting().collect(),
                None => self.ahead.iter().map(|r| r.0).collect(),
            };
            let bound = waiting
                .iter()
                .filter_map(|r| self.reach.get(*r).copied())
                .min()
                .unwrap_or(usize::MAX);
            let done: Vec<usize> = self.ready.range(..bound).take(n).copied().collect();
            let ended = if self.range.is_some() {
                self.finished
            } else {
                self.ahead.is_empty()
            };
            if done.len() == n || ended {
                for p in &done {
                    self.ready.remove(p);
                }
                return Ok(Some(done.iter().map(|p| self.hex(*p)).collect()));
            }
            if !self.step().await? {
                return Ok(None);
            }
        }
    }

    fn push(&mut self, position: usize) {
        if !self.out.contains(&position) && self.seen.insert(position) {
            self.ahead.push(Reverse(position));
        }
    }

    fn show(&mut self, position: usize) {
        if position >= self.skip {
            self.ready.insert(position);
        }
    }

    fn hex(&self, position: usize) -> String {
        self.order
            .get(position)
            .map_or_else(String::new, ObjectId::to_hex)
    }

    /// Whether the path is there at a commit: its own answer when it has an event, else its first parent's, and absent
    /// from a root.
    fn has(&mut self, start: usize) -> bool {
        let mut chain = Vec::new();
        let mut at = start;
        let known = loop {
            if let Some(known) = self.present.get(&at) {
                break *known;
            }
            chain.push(at);
            match self.up.get(at).and_then(|p| p.first()) {
                Some(parent) => at = *parent,
                None => break false,
            }
        };
        for c in chain {
            self.present.insert(c, known);
        }
        known
    }

    /// A commit without the path: one whose parents all have it deleted it and is shown; otherwise the walk follows the
    /// first parent without it. Needs no query.
    fn absent(&mut self, start: usize) {
        let mut at = start;
        while self.walked.insert(at) {
            let parents = self.up.get(at).cloned().unwrap_or_default();
            if parents.is_empty() {
                return;
            }
            let Some(next) = parents.iter().copied().find(|p| !self.has(*p)) else {
                self.show(at);
                for parent in parents {
                    self.push(parent);
                }
                return;
            };
            at = next;
        }
    }

    async fn read_slots(
        &self,
        positions: &[usize],
    ) -> Result<Option<HashMap<usize, Option<Slot>>>> {
        Ok(self.read_hits(positions).await?.map(|hits| {
            hits.into_iter()
                .map(|(p, hit)| (p, hit.map(|(slot, _)| slot)))
                .collect()
        }))
    }

    async fn read_hits(
        &self,
        positions: &[usize],
    ) -> Result<Option<HashMap<usize, Option<(Slot, Held)>>>> {
        let roots: Vec<Node> = positions
            .iter()
            .filter_map(|p| self.info.get(*p).map(|(_, t, r)| (t.clone(), *r)))
            .collect();
        let Some(found) = read_down(self.pool, self.repo, roots, self.path).await? else {
            return Ok(None);
        };
        Ok(Some(
            positions
                .iter()
                .filter_map(|p| {
                    let (_, tree, root) = self.info.get(*p)?;
                    Some((*p, found.get(&(tree.clone(), *root)).cloned().flatten()))
                })
                .collect(),
        ))
    }

    /// Reads the slots missing for `wanted`, and for the next `WINDOW` commits that have the path, in one batch.
    async fn load(&mut self, wanted: &[usize]) -> Result<bool> {
        let mut missing: Vec<usize> = wanted
            .iter()
            .copied()
            .filter(|p| !self.slots.contains_key(p))
            .collect();
        let Some(first) = missing.iter().min().copied() else {
            return Ok(true);
        };
        let mut extra = 0;
        for q in first..self.order.len().min(first + 4 * WINDOW) {
            if extra == WINDOW {
                break;
            }
            if !self.slots.contains_key(&q) && !missing.contains(&q) && self.has(q) {
                missing.push(q);
                extra += 1;
            }
        }
        let Some(read) = self.read_slots(&missing).await? else {
            return Ok(false);
        };
        self.slots.extend(read);
        Ok(true)
    }

    /// Settles the nearest frontier commits. False when the index cannot answer.
    async fn step(&mut self) -> Result<bool> {
        if self.range.is_some() {
            return self.step_range().await;
        }
        let mut at = Vec::new();
        while at.len() < STEP
            && let Some(Reverse(p)) = self.ahead.pop()
        {
            at.push(p);
        }
        let mut here = Vec::new();
        for p in at {
            if self.has(p) {
                here.push(p);
            } else {
                self.absent(p);
            }
        }
        if here.is_empty() {
            return Ok(true);
        }
        if !self.load(&here).await? {
            return Ok(false);
        }
        for p in here {
            let (Some((seq, ..)), Some(Some(slot))) = (self.info.get(p), self.slots.get(&p)) else {
                return Ok(false);
            };
            let Ok(last) = i64::try_from(slot.last) else {
                return Ok(false);
            };
            if last == *seq {
                self.show(p);
                for parent in self.up.get(p).cloned().unwrap_or_default() {
                    self.push(parent);
                }
            } else {
                let Some(q) = self.by_seq.get(&last).copied() else {
                    return Ok(false);
                };
                self.push(q);
            }
        }
        Ok(true)
    }
}

impl PathWalk<'_> {
    /// Runs git's walk for a range over the next `STEP` commits it pops. False when the index cannot answer.
    async fn step_range(&mut self) -> Result<bool> {
        for _ in 0..STEP {
            let Some(range) = self.range.as_mut() else {
                return Ok(false);
            };
            let Some(c) = range.pop() else {
                self.finished = true;
                return Ok(true);
            };
            let parents = range.parents(c);
            let need: Vec<usize> = std::iter::once(c)
                .chain(parents.iter().map(|p| p.0))
                .filter(|q| !self.held.contains_key(q))
                .collect();
            if !need.is_empty() && !self.read_held(need).await? {
                return Ok(false);
            }
            let held = |q: &usize| self.held.get(q).cloned().flatten();
            let seen: Vec<_> = parents.iter().map(|(q, rel)| (*q, *rel, held(q))).collect();
            let verdict = judge(&held(&c), &seen);
            let Some(range) = self.range.as_mut() else {
                return Ok(false);
            };
            range.follow(c, &verdict);
            if verdict.shown {
                self.show(c);
            }
        }
        Ok(true)
    }

    /// Reads the entries of `need` and of the next `WINDOW` commits of the range after the first, in one batch.
    async fn read_held(&mut self, mut need: Vec<usize>) -> Result<bool> {
        if let Some(first) = need.iter().min().copied() {
            let ahead: Vec<usize> = (first..self.order.len())
                .filter(|q| !self.out.contains(q))
                .take(WINDOW)
                .flat_map(|q| {
                    std::iter::once(q).chain(self.up.get(q).into_iter().flatten().copied())
                })
                .filter(|q| !self.held.contains_key(q))
                .collect();
            need.extend(ahead);
        }
        need.sort_unstable();
        need.dedup();
        let Some(read) = self.read_hits(&need).await? else {
            return Ok(false);
        };
        self.held.extend(
            read.into_iter()
                .map(|(p, hit)| (p, hit.map(|(_, held)| held))),
        );
        Ok(true)
    }
}

/// The graph of `from`'s history plus that of `to`, positions of the first as in `place` and the rest after them, and
/// where `to` is.
fn range_graph(
    place: &HashMap<&ObjectId, usize>,
    (time, up): (&[i64], &[Vec<usize>]),
    (left, to): (&Left, &ObjectId),
) -> (RangeGraph, Option<usize>) {
    let mut all: HashMap<&ObjectId, usize> = place.clone();
    let mut graph = RangeGraph {
        time: time.to_vec(),
        up: up.to_vec(),
    };
    let mut extra: Vec<&ObjectId> = left
        .nodes
        .keys()
        .filter(|c| !place.contains_key(c))
        .collect();
    extra.sort_unstable_by_key(|c| c.to_hex());
    for c in &extra {
        all.insert(c, graph.time.len());
        graph.time.push(left.nodes.get(*c).map_or(0, |n| n.0));
        graph.up.push(Vec::new());
    }
    for (at, c) in extra.iter().enumerate() {
        let parents = left.nodes.get(*c).map_or_else(Vec::new, |n| {
            n.1.iter().filter_map(|p| all.get(p).copied()).collect()
        });
        if let Some(slot) = graph.up.get_mut(time.len() + at) {
            *slot = parents;
        }
    }
    let to = all.get(to).copied();
    (graph, to)
}

/// For each position, the lowest position among it and its ancestors. A commit can still be reached from the frontier
/// while any frontier commit has an ancestor at or below it, so none above that bound is final.
fn lowest_reach(up: &[Vec<usize>]) -> Vec<usize> {
    let mut reach: Vec<Option<usize>> = vec![None; up.len()];
    let known = |reach: &[Option<usize>], v: usize| reach.get(v).copied().flatten();
    for start in 0..up.len() {
        let mut stack = vec![start];
        while let Some(&v) = stack.last() {
            let parents = up.get(v).map_or(&[][..], Vec::as_slice);
            if known(&reach, v).is_some() {
                stack.pop();
            } else if let Some(c) = parents.iter().find(|c| known(&reach, **c).is_none()) {
                stack.push(*c);
            } else {
                let low = parents
                    .iter()
                    .filter_map(|c| known(&reach, *c))
                    .fold(v, usize::min);
                if let Some(slot) = reach.get_mut(v) {
                    *slot = Some(low);
                }
                stack.pop();
            }
        }
    }
    reach.into_iter().map(|r| r.unwrap_or(usize::MAX)).collect()
}

/// The slot of `path` under each of `roots`, level by level with a query for the trees and one for the records of a
/// level; `None` when something it needs is missing.
pub(crate) async fn read_down(
    pool: &PgPool,
    repo: &RepoId,
    roots: Vec<Node>,
    path: &str,
) -> Result<Option<HashMap<Node, Option<(Slot, Held)>>>> {
    let names: Vec<&str> = path.split('/').collect();
    let mut at: HashMap<Node, Option<Node>> =
        roots.iter().map(|r| (r.clone(), Some(r.clone()))).collect();
    let mut slot: HashMap<Node, Option<(Slot, Held)>> =
        roots.iter().map(|r| (r.clone(), None)).collect();
    for (depth, name) in names.iter().enumerate() {
        let level: Vec<Node> = {
            let mut v: Vec<Node> = at.values().flatten().cloned().collect();
            v.sort();
            v.dedup();
            v
        };
        let trees: Vec<(String, Vec<u8>)> =
            sqlx::query_as("SELECT id, body FROM trees WHERE repo = $1 AND id = ANY($2)")
                .bind(repo.as_str())
                .bind(level.iter().map(|n| n.0.clone()).collect::<Vec<_>>())
                .fetch_all(pool)
                .await
                .map_err(db)?;
        let records: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT id, body FROM tree_index WHERE repo = $1 AND id = ANY($2)")
                .bind(repo.as_str())
                .bind(level.iter().map(|n| n.1).collect::<Vec<_>>())
                .fetch_all(pool)
                .await
                .map_err(db)?;
        let trees: HashMap<String, Vec<u8>> = trees.into_iter().collect();
        let records: HashMap<i64, Vec<u8>> = records.into_iter().collect();
        let mut step: HashMap<Node, Option<(Slot, Node, FileMode)>> = HashMap::new();
        for node in level {
            let (Some(body), Some(record)) = (trees.get(&node.0), records.get(&node.1)) else {
                return Ok(None);
            };
            let Ok(tree) = object_id(&node.0, "tree") else {
                return Ok(None);
            };
            let Ok(entries) = parse_tree(tree.algorithm(), body) else {
                return Ok(None);
            };
            let Ok(slots) = decode(record, entries.len()) else {
                return Ok(None);
            };
            let hit = entries
                .iter()
                .zip(&slots)
                .find(|(e, _)| e.name.as_slice() == name.as_bytes())
                .map(|(e, s)| (*s, (e.id.to_hex(), s.child, e.mode)));
            let hit = match hit {
                Some((s, (id, child, mode))) => {
                    let below = i64::try_from(child).unwrap_or(0);
                    (depth + 1 == names.len() || (mode.is_tree() && below != 0)).then_some((
                        s,
                        (id, below),
                        mode,
                    ))
                }
                None => None,
            };
            step.insert(node, hit);
        }
        for (root, here) in &mut at {
            let next = here.as_ref().and_then(|n| step.get(n)).cloned().flatten();
            if depth + 1 == names.len() {
                slot.insert(
                    root.clone(),
                    next.as_ref().map(|(s, n, m)| (*s, (n.0.clone(), *m))),
                );
            }
            *here = next.map(|(_, n, _)| n);
        }
    }
    Ok(Some(slot))
}

async fn read_events(pool: &PgPool, repo: &RepoId, path: &str) -> Result<Vec<PathEvent>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT path, seq FROM path_events WHERE repo = $1 AND path = ANY($2)
         ORDER BY length(path), seq",
    )
    .bind(repo.as_str())
    .bind(prefixes(path))
    .fetch_all(pool)
    .await
    .map_err(db)?;
    rows.into_iter()
        .map(|(path, seq)| {
            Ok(PathEvent {
                path,
                seq: stored(seq, "commit number")?,
            })
        })
        .collect()
}
