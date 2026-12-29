//! The write of an import, the first push to a repository with no commits (decision #2274). Nothing is stored yet, so
//! each commit's state is carried forward in memory and the rows are written in batches.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use pyn_core::path_map::PathMap;
use pyn_core::rules::POLICY_PATH;
use pyn_core::{
    Lock, Mode, ObjectId, PushedCommit, PynError, RepoId, RepoPath, Result, Revision, RevisionHash,
    RevisionId, UserId, collision,
};
use pyn_object::path_key;
use sqlx::{Postgres, Transaction};

use crate::num::{column, column_i32, stored};
use crate::{db, delete_lock, mode_str};

const CHUNK: usize = 2_000;
/// Message and path bytes of the revisions written at once.
const BATCH_BYTES: usize = 8 << 20;

/// What a commit points its paths at, with the counts and policy pointer its row keeps.
#[derive(Clone, Default)]
struct State {
    pointers: PathMap,
    counts: Counts,
}

/// The paths of the import by number, and the numbers of those that are spellings of each other.
#[derive(Default)]
struct Paths {
    numbers: HashMap<RepoPath, u32>,
    names: Vec<(RepoPath, usize)>,
    by_key: HashMap<String, usize>,
    spellings: Vec<Vec<u32>>,
}

fn overflow() -> PynError {
    PynError::Storage("an import is over what its write can number".into())
}

impl Paths {
    /// The path's number, and whether it is new.
    fn number(&mut self, path: &RepoPath) -> Result<(u32, bool)> {
        if let Some(n) = self.numbers.get(path) {
            return Ok((*n, false));
        }
        let n = u32::try_from(self.names.len()).map_err(|_| overflow())?;
        let next = self.spellings.len();
        let key = *self.by_key.entry(path_key(path.as_str())).or_insert(next);
        match self.spellings.get_mut(key) {
            Some(same) => same.push(n),
            None => self.spellings.push(vec![n]),
        }
        self.names.push((path.clone(), key));
        self.numbers.insert(path.clone(), n);
        Ok((n, true))
    }

    /// `collision::check` for a commit over `parent`, merging `other`, whose changed paths are numbered.
    fn check_spellings(
        &self,
        made: &[Revision],
        changes: &[(u32, Option<ObjectId>)],
        parent: &PathMap,
        other: Option<&PathMap>,
    ) -> Result<()> {
        let live = |map: &PathMap, n: u32| {
            let rev = made.get(map.get(n)? as usize)?;
            (!rev.deleted).then_some(rev.content)
        };
        let mut respelled = BTreeSet::new();
        for (n, id) in changes {
            let Some((_, key)) = self.names.get(*n as usize) else {
                return Err(overflow());
            };
            let others = self.spellings.get(*key).is_some_and(|s| s.len() > 1);
            if others && id.is_some() && live(parent, *n).is_none() {
                respelled.insert(*key);
            }
        }
        if respelled.is_empty() {
            return Ok(());
        }
        let related = || {
            let spellings = respelled.iter().filter_map(|key| self.spellings.get(*key));
            spellings
                .flatten()
                .filter_map(|n| Some((*n, &self.names.get(*n as usize)?.0)))
        };
        let contents = |map: &PathMap| -> collision::Contents {
            related()
                .filter_map(|(n, path)| Some((path.clone(), live(map, n)?)))
                .collect()
        };
        let changes: HashMap<u32, Option<ObjectId>> = changes.iter().copied().collect();
        let changed = related()
            .filter_map(|(n, path)| Some((path.clone(), *changes.get(&n)?)))
            .collect();
        collision::check(&changed, &contents(parent), other.map(contents).as_ref())
    }
}

#[derive(Clone, Copy, Default)]
struct Counts {
    files: i64,
    exclusive: i64,
    newest: Option<DateTime<Utc>>,
    /// The commit's tree; none before the first commit.
    tree: Option<ObjectId>,
    policy: Option<ObjectId>,
}

/// Rows waiting to be written, in the order their foreign keys need.
#[derive(Default)]
struct Rows {
    paths: Vec<RepoPath>,
    pushed_by: String,
    /// Places in the list of made revisions, with the content's size and the commit's number.
    revisions: Vec<(usize, u64, u64)>,
    trees: Vec<(ObjectId, Vec<u8>)>,
    commits: Vec<(u64, pyn_core::Commit, Counts)>,
    pointers: Vec<(ObjectId, RepoPath, i64)>,
    lines: Vec<(ObjectId, RepoPath, i64)>,
    /// Bytes of the commits waiting, each with its message twice.
    commit_bytes: usize,
    index: crate::tree_index::Indexer,
}

impl Rows {
    async fn flush(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        repo: &RepoId,
        made: &[Revision],
    ) -> Result<()> {
        for chunk in std::mem::take(&mut self.paths).chunks(CHUNK) {
            let (paths, keys, folds): (Vec<_>, Vec<_>, Vec<_>) = chunk
                .iter()
                .map(|p| {
                    (
                        p.as_str().to_string(),
                        path_key(p.as_str()),
                        pyn_object::fold_key(p.as_str()),
                    )
                })
                .collect();
            sqlx::query(
                "INSERT INTO path_keys (repo, path, key, fold_key)
                 SELECT $1, * FROM UNNEST($2::text[], $3::text[], $4::text[]) ON CONFLICT DO NOTHING",
            )
            .bind(repo.as_str())
            .bind(paths)
            .bind(keys)
            .bind(folds)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        }
        // A batch is bound in bytes as well as rows.
        let mut rows = Vec::new();
        let mut text = 0;
        for (at, size, seq) in std::mem::take(&mut self.revisions) {
            let rev = made.get(at).ok_or_else(overflow)?;
            text += rev.path.as_str().len();
            rows.push((rev, size, seq));
            if rows.len() >= CHUNK || text >= BATCH_BYTES {
                insert_revisions(tx, repo, &std::mem::take(&mut rows)).await?;
                text = 0;
            }
        }
        if !rows.is_empty() {
            insert_revisions(tx, repo, &rows).await?;
        }
        let trees = std::mem::take(&mut self.trees);
        self.index.seed(&trees);
        for chunk in trees.chunks(CHUNK) {
            sqlx::query(
                "INSERT INTO trees (repo, id, body) SELECT $1, * FROM UNNEST($2::text[], $3::bytea[])
                 ON CONFLICT DO NOTHING",
            )
            .bind(repo.as_str())
            .bind(chunk.iter().map(|(id, _)| id.to_hex()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|(_, b)| b.as_slice()).collect::<Vec<_>>())
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        }
        for chunk in std::mem::take(&mut self.pointers).chunks(CHUNK) {
            sqlx::query(
                "INSERT INTO commit_pointers (repo, commit_id, path, revision)
                 SELECT $1, * FROM UNNEST($2::text[], $3::text[], $4::bigint[])",
            )
            .bind(repo.as_str())
            .bind(chunk.iter().map(|(c, _, _)| c.to_hex()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|(_, p, _)| p.as_str()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|(_, _, r)| *r).collect::<Vec<_>>())
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        }
        for chunk in std::mem::take(&mut self.lines).chunks(CHUNK) {
            sqlx::query(
                "INSERT INTO commit_lines (repo, commit_id, path, revision)
                 SELECT $1, * FROM UNNEST($2::text[], $3::text[], $4::bigint[])",
            )
            .bind(repo.as_str())
            .bind(chunk.iter().map(|(c, _, _)| c.to_hex()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|(_, p, _)| p.as_str()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|(_, _, r)| *r).collect::<Vec<_>>())
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        }
        self.commit_bytes = 0;
        for chunk in std::mem::take(&mut self.commits).chunks(CHUNK) {
            insert_commits(tx, repo, &self.pushed_by, chunk).await?;
            let ids: Vec<ObjectId> = chunk.iter().map(|(_, c, _)| c.id).collect();
            self.index.load_restamps(tx, repo, &ids).await?;
            for (seq, c, _) in chunk {
                let indexed = crate::tree_index::Indexed {
                    seq: *seq,
                    id: &c.id,
                    tree: &c.tree,
                    parents: &c.parents,
                    time: c.created_at.timestamp(),
                };
                self.index.index_commit(tx, repo, &indexed).await?;
            }
        }
        self.index.flush(tx, repo).await?;
        Ok(())
    }
}

/// The first revision encoding that leaves its commit's message, author and time to the commit.
const REVISION_V4: u32 = 4;

pub(crate) async fn insert_revisions(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    rows: &[(&Revision, u64, u64)],
) -> Result<()> {
    let mut versions = Vec::with_capacity(rows.len());
    let mut sizes = Vec::with_capacity(rows.len());
    let mut commit_nos = Vec::with_capacity(rows.len());
    let mut ids = Vec::with_capacity(rows.len());
    let mut restored = Vec::with_capacity(rows.len());
    let mut bases = Vec::with_capacity(rows.len());
    for (r, size, seq) in rows {
        if r.hash_version < REVISION_V4 {
            return Err(PynError::Storage(
                "an imported revision keeps no copy of its commit's message, author or time".into(),
            ));
        }
        versions.push(column_i32(r.hash_version, "hash version")?);
        sizes.push(column(*size, "size")?);
        commit_nos.push(column(*seq, "commit number")?);
        ids.push(column(r.id.0, "revision id")?);
        restored.push(
            r.restored_from
                .map(|x| column(x.0, "revision id"))
                .transpose()?,
        );
        bases.push(r.base.map(|x| column(x.0, "revision id")).transpose()?);
    }
    sqlx::query(
        "INSERT INTO revisions (repo, path, id, content, author, message, created_at, restored_from, mode, size, changeset,
                                commit_no, hash, previous_hash, commit_id, file_mode, author_name, author_email, author_offset,
                                hash_version, base_id, deleted)
         SELECT $1, * FROM UNNEST($2::text[], $3::bigint[], $4::text[], $5::text[], $6::text[], $7::timestamptz[],
                                  $8::bigint[], $9::text[], $10::bigint[], $11::text[], $12::bigint[], $13::text[],
                                  $14::text[], $15::text[], $16::text[], $17::text[], $18::text[], $19::int[],
                                  $20::int[], $21::bigint[], $22::bool[])",
    )
    .bind(repo.as_str())
    .bind(rows.iter().map(|(r, _, _)| r.path.as_str()).collect::<Vec<_>>())
    .bind(ids)
    .bind(rows.iter().map(|(r, _, _)| r.content.to_hex()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(r, _, _)| r.author.as_str()).collect::<Vec<_>>())
    .bind(vec![None::<&str>; rows.len()])
    .bind(vec![None::<DateTime<Utc>>; rows.len()])
    .bind(restored)
    .bind(
        rows.iter()
            .map(|(r, _, _)| r.mode.map(mode_str))
            .collect::<Vec<_>>(),
    )
    .bind(sizes)
    .bind(rows.iter().map(|(r, _, _)| r.changeset.as_deref()).collect::<Vec<_>>())
    .bind(commit_nos)
    .bind(rows.iter().map(|(r, _, _)| r.hash.as_str()).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|(r, _, _)| r.previous.as_ref().map(RevisionHash::as_str))
            .collect::<Vec<_>>(),
    )
    .bind(rows.iter().map(|(r, _, _)| r.commit.to_hex()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(r, _, _)| r.file_mode.as_str()).collect::<Vec<_>>())
    .bind(vec![None::<&str>; rows.len()])
    .bind(vec![None::<&str>; rows.len()])
    .bind(vec![None::<i32>; rows.len()])
    .bind(versions)
    .bind(bases)
    .bind(rows.iter().map(|(r, _, _)| r.deleted).collect::<Vec<_>>())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn insert_commits(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    pushed_by: &str,
    rows: &[(u64, pyn_core::Commit, Counts)],
) -> Result<()> {
    let mut seqs = Vec::with_capacity(rows.len());
    for (seq, _, _) in rows {
        seqs.push(column(*seq, "sequence")?);
    }
    // Arrays of arrays are no column type: the parents travel as one comma-joined text each.
    let parents: Vec<String> = rows
        .iter()
        .map(|(_, c, _)| {
            c.parents
                .iter()
                .map(ObjectId::to_hex)
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect();
    sqlx::query(
        "INSERT INTO commits (repo, seq, id, parent, tree, author_name, author_email, author_offset, committer_name,
                              committer_email, committer_offset, created_at, message, signature, changeset, parents, raw,
                              authored_at, file_count, exclusive_count, newest_at, policy_commit, pushed_by)
         SELECT $1, t.seq, t.id, NULLIF(split_part(t.parents, ',', 1), ''), t.tree, t.an, t.ae, t.ao, t.cn, t.ce, t.co,
                t.created_at, t.message, t.signature, t.changeset,
                CASE WHEN t.parents = '' THEN ARRAY[]::text[] ELSE string_to_array(t.parents, ',') END,
                t.raw, t.authored_at, t.files, t.exclusive, t.newest, t.policy, $22
         FROM UNNEST($2::bigint[], $3::text[], $4::text[], $5::text[], $6::text[], $7::int[], $8::text[], $9::text[],
                     $10::int[], $11::timestamptz[], $12::text[], $13::text[], $14::text[], $15::text[], $16::bytea[],
                     $17::timestamptz[], $18::bigint[], $19::bigint[], $20::timestamptz[], $21::text[])
              AS t(seq, id, tree, an, ae, ao, cn, ce, co, created_at, message, signature, changeset, parents, raw,
                   authored_at, files, exclusive, newest, policy)",
    )
    .bind(repo.as_str())
    .bind(seqs)
    .bind(rows.iter().map(|(_, c, _)| c.id.to_hex()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.tree.to_hex()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.author.name.as_ref()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.author.email.as_ref()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.author.offset_minutes).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.committer.name.as_ref()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.committer.email.as_ref()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.committer.offset_minutes).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.created_at).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.message.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.signature.as_deref()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.changeset.as_deref()).collect::<Vec<_>>())
    .bind(parents)
    .bind(rows.iter().map(|(_, c, _)| c.raw.as_slice()).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, c, _)| c.authored_at).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, _, s)| s.files).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, _, s)| s.exclusive).collect::<Vec<_>>())
    .bind(rows.iter().map(|(_, _, s)| s.newest).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|(_, _, s)| s.policy.map(|p| p.to_hex()).unwrap_or_default())
            .collect::<Vec<_>>(),
    )
    .bind(pushed_by)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Checks the pushed commits link up as an import's must: the line starts at a root and each commit follows the one
/// before it, and every other parent comes earlier in the push. Returns the tip.
pub(crate) fn link(
    commits: &[PushedCommit],
    branch: &str,
    created: bool,
) -> Result<Option<ObjectId>> {
    let mut pushed = HashSet::new();
    let mut tip: Option<ObjectId> = None;
    for c in commits {
        let known_before = |p: &ObjectId| pushed.contains(p);
        if c.side {
            if !c.record.parents.iter().all(known_before) || pushed.contains(&c.record.id) {
                return Err(PynError::PushInvalid(format!(
                    "side commit {} does not build on the repository",
                    c.record.id
                )));
            }
            pushed.insert(c.record.id);
            continue;
        }
        if c.record.parents.first().copied() != tip {
            return Err(if created {
                PynError::PushInvalid(
                    "the first commit of a new branch must be a child of a commit the repository has, \
                     or the repository must be empty"
                        .into(),
                )
            } else {
                PynError::NotFastForward(branch.to_string())
            });
        }
        if let Some(other) = c
            .record
            .parents
            .iter()
            .skip(1)
            .find(|o| !pushed.contains(o))
        {
            return Err(PynError::PushInvalid(format!(
                "commit {} merges {other}, which is not in the repository",
                c.record.id
            )));
        }
        if !pushed.insert(c.record.id) {
            return Err(PynError::PushInvalid(format!(
                "commit {} is already in the repository",
                c.record.id
            )));
        }
        tip = Some(c.record.id);
    }
    Ok(tip)
}

/// What an import writes: the revisions in the order made, and the locks it used up.
pub(crate) struct Written {
    pub revisions: Vec<Revision>,
    pub released: Vec<Lock>,
}

/// Writes the commits, numbered from `first_seq`, with revisions above `floor`, and moves `branch` to `tip`. `held` are the pusher's locks on paths
/// the push writes; `last_use` is the index of the last commit that writes an exclusive path.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    branch: &str,
    commits: Vec<PushedCommit>,
    (first_seq, pusher): (u64, &UserId),
    (held, last_use): (&HashSet<String>, &BTreeMap<RepoPath, usize>),
    (tip, floor): (Option<ObjectId>, i64),
) -> Result<Written> {
    if commits.len() > 1 {
        sqlx::query("UPDATE repo_commits SET last = last + $2 WHERE repo = $1")
            .bind(repo.as_str())
            .bind(column(commits.len() as u64 - 1, "commit number")?)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        // A count current at the first commit stays current: the push counts its own versions.
        sqlx::query(
            "UPDATE derived_filled SET at = at + $2 WHERE repo = $1 AND kind = 'path_versions' AND at = $3",
        )
        .bind(repo.as_str())
        .bind(column(commits.len() as u64 - 1, "commit number")?)
        .bind(column(first_seq, "commit number")?)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    // How many commits are still to be written on top of, or merge, each one.
    let mut waiting: HashMap<ObjectId, usize> = HashMap::new();
    for p in commits.iter().flat_map(|c| &c.record.parents) {
        *waiting.entry(*p).or_default() += 1;
    }
    let mut states: HashMap<ObjectId, State> = HashMap::new();
    let mut paths = Paths::default();
    let mut lines: Vec<(i64, Option<RevisionHash>)> = Vec::new();
    let mut made: HashMap<(ObjectId, u32), u32> = HashMap::new();
    let mut out: Vec<Revision> = Vec::new();
    let mut rows = Rows {
        pushed_by: pusher.as_str().to_string(),
        ..Rows::default()
    };
    let mut released_paths = Vec::new();
    for (i, c) in commits.into_iter().enumerate() {
        let seq = first_seq + i as u64;
        let mut parents = c.record.parents.iter().map(|p| {
            let left = waiting.get_mut(p).map_or(0, |n| {
                *n = n.saturating_sub(1);
                *n
            });
            let state = match left {
                0 => states.remove(p),
                _ => states.get(p).cloned(),
            };
            state.ok_or_else(|| PynError::CommitNotFound(p.to_string()))
        });
        let mut at = parents.next().transpose()?.unwrap_or_default();
        let other = parents.next().transpose()?;
        drop(parents);
        let mut pointed: Vec<(u32, u32)> = Vec::with_capacity(c.adopted.len() + c.items.len());
        let mut changes = Vec::with_capacity(pointed.capacity());
        for r in &c.adopted {
            let (n, _) = paths.number(&r.path)?;
            let at = made.get(&(r.commit, n)).ok_or_else(|| {
                PynError::PushInvalid(format!(
                    "commit {} takes a revision of {} the push does not make",
                    c.record.id, r.path
                ))
            })?;
            pointed.push((n, *at));
            changes.push((n, (!r.deleted).then_some(r.content)));
        }
        for item in &c.items {
            let (n, new) = paths.number(&item.path)?;
            if new {
                rows.paths.push(item.path.clone());
                lines.push((0, None));
            }
            changes.push((n, (!item.deleted).then_some(item.content)));
        }
        let merged = other.as_ref().map(|o| &o.pointers);
        paths.check_spellings(&out, &changes, &at.pointers, merged)?;
        drop(other);
        let commit_id = c.record.id;
        for item in c.items {
            let (n, _) = paths.number(&item.path)?;
            let line = lines.get_mut(n as usize).ok_or_else(overflow)?;
            let prior = at.pointers.get(n).and_then(|r| out.get(r as usize));
            let size = item.size;
            let numbered = item.numbered();
            // An import judges every commit by one policy, so a path is numbered in all of them or in none.
            let rev = if numbered {
                let next = line.0.max(floor) + 1;
                let rev = item.create(
                    RevisionId(stored(next, "revision id")?),
                    line.1.take(),
                    prior.map(|r| r.id),
                    commit_id,
                );
                *line = (next, Some(rev.hash.clone()));
                rev
            } else {
                item.unnumbered(commit_id)
            };
            let path = rev.path.as_str();
            if held.contains(path) && last_use.get(path) == Some(&i) {
                released_paths.push(rev.path.clone());
            }
            let index = u32::try_from(out.len()).map_err(|_| overflow())?;
            made.insert((commit_id, n), index);
            pointed.push((n, index));
            if numbered {
                rows.revisions.push((out.len(), size, seq));
            }
            out.push(rev);
        }
        for r in &c.lines {
            let (n, _) = paths.number(&r.path)?;
            let at = made
                .get(&(r.commit, n))
                .and_then(|at| out.get(*at as usize));
            let id = at.ok_or_else(|| {
                PynError::PushInvalid(format!(
                    "commit {commit_id} records a revision of {} the push does not make",
                    r.path
                ))
            })?;
            let id = column(id.id.0, "revision id")?;
            rows.lines.push((commit_id, r.path.clone(), id));
        }
        let mut numbered_here = false;
        for (n, index) in pointed {
            let new = out.get(index as usize).ok_or_else(overflow)?;
            let prior = at.pointers.get(n).and_then(|r| out.get(r as usize));
            let live = |r: &Revision| i64::from(!r.deleted);
            let exclusive = |r: &Revision| i64::from(!r.deleted && r.mode == Some(Mode::Exclusive));
            let id = column(new.id.0, "revision id")?;
            at.counts.files += live(new) - prior.map_or(0, live);
            at.counts.exclusive += exclusive(new) - prior.map_or(0, exclusive);
            if new.numbered() {
                numbered_here = true;
                at.counts.newest = at.counts.newest.max(Some(new.created_at));
            }
            if new.path.as_str() == POLICY_PATH {
                at.counts.policy = Some(new.commit);
            }
            if new.numbered() {
                rows.pointers.push((commit_id, new.path.clone(), id));
            }
            at.pointers.set(n, index).ok_or_else(overflow)?;
        }
        // Without a revision, the commit that changed the tree stands for its files.
        if !numbered_here && at.counts.tree != Some(c.record.tree) {
            at.counts.newest = at.counts.newest.max(Some(c.record.created_at));
        }
        at.counts.tree = Some(c.record.tree);
        rows.trees.extend(c.trees);
        rows.commit_bytes += c.record.raw.len() + c.record.message.len();
        rows.commits.push((seq, c.record, at.counts));
        if waiting.get(&commit_id).is_some_and(|n| *n > 0) {
            states.insert(commit_id, at);
        }
        if rows.revisions.len() >= CHUNK
            || rows.commits.len() >= CHUNK
            || rows.commit_bytes >= BATCH_BYTES
        {
            rows.flush(tx, repo, &out).await?;
        }
    }
    rows.flush(tx, repo, &out).await?;
    if let Some(tip) = tip {
        sqlx::query("UPDATE branches SET head = $3 WHERE repo = $1 AND name = $2")
            .bind(repo.as_str())
            .bind(branch)
            .bind(tip.to_hex())
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    let mut released = Vec::new();
    for path in released_paths {
        released.extend(delete_lock(tx, repo, path.as_str()).await?);
    }
    Ok(Written {
        revisions: out,
        released,
    })
}
