//! The write of a push onto a repository that has history: each commit's revisions, trees, pointers and counts go in
//! as a few batched statements, and what the next commit needs is carried forward in memory.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use pyn_core::commit_record::CommitDraft;
use pyn_core::rules::POLICY_PATH;
use pyn_core::{
    Mode, NewRevision, ObjectId, RepoId, RepoPath, Result, Revision, RevisionHash, RevisionId,
    UserId,
};
use pyn_object::{fold_key, path_key};
use sqlx::{Postgres, Row, Transaction};

use crate::import::insert_revisions;
use crate::num::stored;
use crate::tree_lookup;
use crate::{db, insert_commit, insert_pointers};

const CHUNK: usize = 2_000;

/// What a commit's row keeps besides the commit: the counts of its snapshot and its policy pointer.
#[derive(Clone, Copy)]
pub(crate) struct Kept {
    pub counts: Option<(i64, i64)>,
    pub newest: Option<DateTime<Utc>>,
    /// `None` while unknown; `Some(None)` for no policy file.
    pub policy: Option<Option<ObjectId>>,
}

/// The state of a push in progress, for the commits that follow.
#[derive(Default)]
pub(crate) struct Pushed {
    floor: i64,
    /// A path's newest revision number and hash.
    lines: HashMap<String, (i64, Option<RevisionHash>)>,
    /// Whether a revision is a deletion, and whether it is exclusive.
    shapes: HashMap<(String, i64), (bool, bool)>,
    kept: HashMap<ObjectId, Kept>,
    pub(crate) index: crate::tree_index::Indexer,
}

/// The revisions a commit points at, the numbers they replace, and the paths whose numbers end with it.
pub(crate) type Pointed<'a> = (
    &'a [Revision],
    &'a [Option<i64>],
    &'a [(RepoPath, Option<i64>)],
);

impl Pushed {
    /// A push whose new revisions are numbered above `floor`.
    pub(crate) fn above(floor: i64) -> Self {
        Self {
            floor,
            ..Self::default()
        }
    }

    /// Writes the index rows the commits stored so far left waiting.
    pub(crate) async fn finish(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        repo: &RepoId,
    ) -> Result<()> {
        self.index.flush(tx, repo).await
    }

    /// Stores the revisions of one commit, numbered after the newest of each path.
    pub(crate) async fn revisions(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        repo: &RepoId,
        items: Vec<NewRevision>,
        at: &HashMap<String, i64>,
        (seq, commit): (u64, ObjectId),
    ) -> Result<Vec<Revision>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        self.load_lines(tx, repo, &items).await?;
        let mut made = Vec::with_capacity(items.len());
        let mut sizes = Vec::with_capacity(items.len());
        let mut unnumbered = Vec::new();
        for item in items {
            if !item.numbered() {
                unnumbered.push(item.unnumbered(commit));
                continue;
            }
            let size = item.size;
            let path = item.path.as_str().to_string();
            let line = self.lines.entry(path.clone()).or_default();
            let next = line.0.max(self.floor) + 1;
            let expected = at
                .get(&path)
                .and_then(|r| u64::try_from(*r).ok())
                .map(RevisionId);
            let rev = item.create(
                RevisionId(stored(next, "revision id")?),
                line.1.take(),
                expected,
                commit,
            );
            *line = (next, Some(rev.hash.clone()));
            self.shapes
                .insert((path, next), (rev.deleted, is_exclusive(&rev)));
            sizes.push(size);
            made.push(rev);
        }
        let written: Vec<&Revision> = made.iter().chain(&unnumbered).collect();
        for chunk in written.chunks(CHUNK) {
            let keys: Vec<(&str, String, String)> = chunk
                .iter()
                .map(|r| {
                    let p = r.path.as_str();
                    (p, path_key(p), fold_key(p))
                })
                .collect();
            sqlx::query(
                "INSERT INTO path_keys (repo, path, key, fold_key)
                 SELECT $1, * FROM UNNEST($2::text[], $3::text[], $4::text[]) ON CONFLICT DO NOTHING",
            )
            .bind(repo.as_str())
            .bind(keys.iter().map(|k| k.0).collect::<Vec<_>>())
            .bind(keys.iter().map(|k| k.1.as_str()).collect::<Vec<_>>())
            .bind(keys.iter().map(|k| k.2.as_str()).collect::<Vec<_>>())
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        }
        for (revs, sizes) in made.chunks(CHUNK).zip(sizes.chunks(CHUNK)) {
            let batch: Vec<(&Revision, u64, u64)> = revs
                .iter()
                .zip(sizes)
                .map(|(r, size)| (r, *size, seq))
                .collect();
            insert_revisions(tx, repo, &batch).await?;
        }
        made.extend(unnumbered);
        made.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(made)
    }

    /// Reads the newest revision of the paths no earlier commit of the push has touched.
    async fn load_lines(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        repo: &RepoId,
        items: &[NewRevision],
    ) -> Result<()> {
        let missing: Vec<&str> = items
            .iter()
            .map(|i| i.path.as_str())
            .filter(|p| !self.lines.contains_key(*p))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let rows = sqlx::query(
            "SELECT r.path, r.id, r.hash FROM UNNEST($2::text[]) AS p(path)
             CROSS JOIN LATERAL (SELECT path, id, hash FROM revisions
                 WHERE repo = $1 AND path = p.path ORDER BY id DESC LIMIT 1) r",
        )
        .bind(repo.as_str())
        .bind(&missing)
        .fetch_all(&mut **tx)
        .await
        .map_err(db)?;
        for p in missing {
            self.lines.entry(p.to_string()).or_default();
        }
        for row in rows {
            let hash: Option<String> = row.get("hash");
            self.lines.insert(
                row.get("path"),
                (row.get("id"), hash.map(RevisionHash::new)),
            );
        }
        Ok(())
    }

    /// Stores the commit with its trees and pointers. `priors` are the revision numbers each of `pointed` replaces
    /// in the snapshot of the commit's first parent.
    pub(crate) async fn commit(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        repo: &RepoId,
        (seq, pushed_by): (u64, &UserId),
        draft: &CommitDraft,
        (pointed, priors, ended): Pointed<'_>,
    ) -> Result<()> {
        for chunk in draft.trees.chunks(CHUNK) {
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
        let gone: Vec<RepoPath> = ended.iter().map(|(p, _)| p.clone()).collect();
        insert_pointers(tx, repo, &draft.record.id, pointed, &gone).await?;
        self.index.seed(&draft.trees);
        self.index.know_commit(draft.record.id, draft.record.tree);
        let kept = self
            .count(tx, repo, draft, (pointed, priors), ended)
            .await?;
        self.index.pointed(&draft.record.id, pointed);
        insert_commit(
            tx,
            repo,
            (seq, pushed_by),
            &draft.record,
            Some(&kept),
            &mut self.index,
        )
        .await?;
        self.kept.insert(draft.record.id, kept);
        Ok(())
    }

    /// The commit's counts and policy pointer, from its first parent's and the pointers it writes.
    async fn count(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        repo: &RepoId,
        draft: &CommitDraft,
        (pointed, priors): (&[Revision], &[Option<i64>]),
        ended: &[(RepoPath, Option<i64>)],
    ) -> Result<Kept> {
        let parent = match draft.record.parents.first() {
            None => Kept {
                counts: Some((0, 0)),
                newest: None,
                policy: Some(None),
            },
            Some(p) => self.parent(tx, repo, p).await?,
        };
        let replaced = pointed.iter().zip(priors);
        let replaced = replaced
            .filter_map(|(r, n)| Some((r.path.as_str().to_string(), (*n)?)))
            .chain(
                ended
                    .iter()
                    .filter_map(|(p, n)| Some((p.as_str().to_string(), (*n)?))),
            );
        self.load_shapes(tx, repo, replaced.collect()).await?;
        let mut exclusive = 0;
        let mut newest = parent.newest;
        let mut policy = parent.policy;
        for (r, prior) in pointed.iter().zip(priors) {
            let before = prior
                .and_then(|n| self.shapes.get(&(r.path.as_str().to_string(), n)))
                .copied();
            exclusive += i64::from(!r.deleted && is_exclusive(r))
                - before.map_or(0, |(d, x)| i64::from(!d && x));
            newest = newest.max(Some(r.created_at));
            if r.path.as_str() == POLICY_PATH {
                policy = Some(Some(r.commit));
            }
        }
        for (path, prior) in ended.iter().filter_map(|(p, n)| Some((p, (*n)?))) {
            let before = self.shapes.get(&(path.as_str().to_string(), prior));
            exclusive -= before.map_or(0, |(d, x)| i64::from(!d && *x));
        }
        // A shared file may change with no pointer, so files are counted from the trees.
        let before = match draft.record.parents.first() {
            Some(p) => Some(self.index.tree_of(tx, repo, p).await?),
            None => None,
        };
        let new = draft.record.tree;
        let delta = tree_lookup::file_delta(tx, repo, &mut self.index, before, new).await?;
        if pointed.is_empty() && before != Some(draft.record.tree) {
            newest = newest.max(Some(draft.record.created_at));
        }
        Ok(Kept {
            counts: parent
                .counts
                .zip(delta)
                .map(|((f, x), files)| (f + files, x + exclusive)),
            newest,
            policy,
        })
    }

    async fn parent(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        repo: &RepoId,
        id: &ObjectId,
    ) -> Result<Kept> {
        if let Some(kept) = self.kept.get(id) {
            return Ok(*kept);
        }
        let row = sqlx::query(
            "SELECT file_count, exclusive_count, newest_at, policy_commit FROM commits
             WHERE repo = $1 AND id = $2",
        )
        .bind(repo.as_str())
        .bind(id.to_hex())
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
        let files: Option<i64> = row.get("file_count");
        let exclusive: Option<i64> = row.get("exclusive_count");
        let kept = Kept {
            counts: files.zip(exclusive),
            newest: row.get("newest_at"),
            policy: row
                .get::<Option<String>, _>("policy_commit")
                .map(|c| {
                    (!c.is_empty())
                        .then(|| crate::object_id(&c, "policy commit"))
                        .transpose()
                })
                .transpose()?,
        };
        self.kept.insert(*id, kept);
        Ok(kept)
    }

    /// Reads the shape of the prior revisions no earlier step has seen.
    async fn load_shapes(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        repo: &RepoId,
        replaced: Vec<(String, i64)>,
    ) -> Result<()> {
        let wanted: HashSet<(String, i64)> = replaced
            .into_iter()
            .filter(|key| !self.shapes.contains_key(key))
            .collect();
        let wanted: Vec<(String, i64)> = wanted.into_iter().collect();
        for chunk in wanted.chunks(CHUNK * 5) {
            let rows = sqlx::query(
                "SELECT r.path, r.id, r.deleted, COALESCE(r.mode = 'exclusive', false) AS exclusive
                 FROM UNNEST($2::text[], $3::bigint[]) AS t(path, id)
                 JOIN revisions r ON r.repo = $1 AND r.path = t.path AND r.id = t.id",
            )
            .bind(repo.as_str())
            .bind(chunk.iter().map(|k| k.0.as_str()).collect::<Vec<_>>())
            .bind(chunk.iter().map(|k| k.1).collect::<Vec<_>>())
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?;
            for row in rows {
                self.shapes.insert(
                    (row.get("path"), row.get("id")),
                    (row.get("deleted"), row.get("exclusive")),
                );
            }
        }
        Ok(())
    }
}

fn is_exclusive(r: &Revision) -> bool {
    r.mode == Some(Mode::Exclusive)
}
