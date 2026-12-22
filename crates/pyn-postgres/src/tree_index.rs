//! Index records of the stored folder trees (migration 0119, decision #2556), written in the transaction that stores
//! a commit and filled in for older commits in the background.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use pyn_core::tree_index::{
    Answer, Before, PathEvent, Slot, decode, diff_level, encode, join, prefixes, resolve,
};
use pyn_core::{ObjectId, PynError, RepoId, Result};
use pyn_object::{TreeEntry, parse_tree};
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
}

/// What a run of commits keeps between them, so a push of many commits asks the database for little.
#[derive(Default)]
pub(crate) struct Indexer {
    trees: HashMap<String, Arc<Vec<TreeEntry>>>,
    records: HashMap<i64, Arc<Vec<Slot>>>,
    /// Each indexed commit's tree and root record.
    roots: HashMap<String, (ObjectId, i64)>,
    /// Record numbers taken from the sequence and not used yet, and the rows waiting for `flush`.
    spare: Vec<i64>,
    records_waiting: Vec<(i64, String, Vec<u8>)>,
    roots_waiting: Vec<(String, i64)>,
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
            let rows: Vec<(String, String, i64)> = sqlx::query_as(
                "SELECT i.commit_id, c.tree, i.root FROM commit_index i
                 JOIN commits c ON c.repo = i.repo AND c.id = i.commit_id
                 WHERE i.repo = $1 AND i.commit_id = ANY($2)",
            )
            .bind(repo.as_str())
            .bind(&lost)
            .fetch_all(&mut *conn)
            .await
            .map_err(db)?;
            for (id, tree, root) in rows {
                self.roots
                    .insert(id, (object_id(&tree, "commit tree")?, root));
            }
        }
        let mut above = Vec::with_capacity(c.parents.len());
        for parent in c.parents {
            let Some(found) = self.roots.get(&parent.to_hex()) else {
                return Ok(false);
            };
            above.push(*found);
        }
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
            self.build(conn, repo, *c.tree, above, c.seq).await?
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
                self.roots_waiting.push((c.id.to_hex(), SKIPPED));
                self.roots.insert(c.id.to_hex(), (*c.tree, SKIPPED));
            }
            return Ok(false);
        };
        self.roots_waiting.push((c.id.to_hex(), root));
        self.roots.insert(c.id.to_hex(), (*c.tree, root));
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
                "INSERT INTO commit_index (repo, commit_id, root)
                 SELECT $1, * FROM UNNEST($2::text[], $3::bigint[]) ON CONFLICT DO NOTHING",
            )
            .bind(repo.as_str())
            .bind(chunk.iter().map(|r| r.0.as_str()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|r| r.1).collect::<Vec<_>>())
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
        seq: u64,
    ) -> Built<'a> {
        Box::pin(async move {
            if let Some((same, record)) = parents.first()
                && *same == tree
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
                    _ => None,
                });
            }
            drop(before);
            self.prefetch(conn, repo, level, &level_records).await?;
            self.reserve(conn, plan.iter().flatten().count() + 1)
                .await?;
            let mut slots = Vec::with_capacity(entries.len());
            for ((entry, answer), below) in entries.iter().zip(answers).zip(plan) {
                slots.push(match answer {
                    Answer::Kept(slot) => slot,
                    Answer::Rebuilt { last, .. } => {
                        let below = below.unwrap_or_default();
                        let Some(child) = self.build(conn, repo, entry.id, below, seq).await?
                        else {
                            return Ok(None);
                        };
                        Slot {
                            last,
                            child: stored(child, "index record")?,
                        }
                    }
                    Answer::Own { .. } if !entry.mode.is_tree() => Slot {
                        last: seq,
                        child: 0,
                    },
                    Answer::Own { .. } => {
                        let below = below.unwrap_or_default();
                        let Some(child) = self.build(conn, repo, entry.id, below, seq).await?
                        else {
                            return Ok(None);
                        };
                        Slot {
                            last: seq,
                            child: stored(child, "index record")?,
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
        "SELECT c.seq, c.id, c.tree, c.parents FROM commits c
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
    for row in &rows {
        let id = object_id(row.get("id"), "commit id")?;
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
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT path, seq FROM path_events WHERE repo = $1 AND path = ANY($2)
             ORDER BY length(path), seq",
        )
        .bind(repo.as_str())
        .bind(prefixes(path))
        .fetch_all(&self.pool)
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

    /// Indexes the commits no record names yet (the fill of migration 0119); safe beside serving and to run again.
    pub async fn fill_commit_index(&self) -> Result<u64> {
        fill(&self.pool).await
    }

    /// `fill_commit_index` for `batches` committed batches of `size` commits, as a run that was stopped part way.
    pub async fn fill_commit_index_in(&self, size: i64, batches: usize) -> Result<u64> {
        fill_in(&self.pool, size, batches).await
    }
}
