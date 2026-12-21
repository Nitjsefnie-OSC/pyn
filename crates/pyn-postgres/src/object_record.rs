//! The object record (migration 0117): one row per stored piece of content, its totals kept by triggers, and the
//! backfill that names what the revisions already name.

use std::collections::BTreeMap;

use pyn_core::{NewRevision, ObjectId, PynError, RepoId, RepoStorage, Result};
use sqlx::{PgPool, Postgres, Transaction};

use crate::db;
use crate::num::{column, stored};

const BATCH: usize = 5_000;
const BACKFILL_BATCH: i64 = 10_000;
const PIECE: usize = 32;
/// Failed lookups in a row after which `fill_unknown_sizes` gives up until the next start.
const MAX_FAILED_LOOKUPS: u32 = 10;

/// The ids packed one after another, or `None` when one is not a 32-byte id.
pub(crate) fn pack<'a>(ids: impl IntoIterator<Item = &'a ObjectId>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for id in ids {
        if id.as_bytes().len() != PIECE {
            return None;
        }
        out.extend_from_slice(id.as_bytes());
    }
    Some(out)
}

/// The packed list of a file's pieces; `None` for a file stored whole, also when its only piece is itself.
fn list_of<'a>(
    id: &ObjectId,
    pieces: impl IntoIterator<Item = &'a ObjectId> + Clone,
) -> Option<Vec<u8>> {
    if pieces.clone().into_iter().any(|p| p == id) {
        return None;
    }
    pack(pieces).filter(|p| !p.is_empty())
}

/// Takes the repository's totals row before any of its object rows, so writers meet in one order.
pub(crate) async fn lock_totals(tx: &mut Transaction<'_, Postgres>, repo: &RepoId) -> Result<()> {
    lock_totals_of(tx, &[repo.as_str()]).await
}

/// `lock_totals` for several repositories, in the order of their names as the triggers take them.
pub(crate) async fn lock_totals_of(
    tx: &mut Transaction<'_, Postgres>,
    repos: &[&str],
) -> Result<()> {
    sqlx::query(
        "INSERT INTO repo_storage (repo) SELECT DISTINCT r FROM UNNEST($1::text[]) AS r ORDER BY r
         ON CONFLICT (repo) DO UPDATE SET repo = repo_storage.repo",
    )
    .bind(repos)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Locks the rows of `ids` in id order.
async fn lock_rows(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    ids: &[String],
) -> Result<()> {
    sqlx::query(
        "SELECT 1 FROM repo_objects WHERE repo = $1 AND id = ANY($2) ORDER BY id COLLATE \"C\" FOR UPDATE",
    )
    .bind(repo.as_str())
    .bind(ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Records the pieces of `id`: a row for each piece that has none, and the list on `id`'s row when it has none.
pub(crate) async fn record_pieces(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    id: &ObjectId,
    pieces: &[(ObjectId, u64)],
) -> Result<()> {
    let Some(packed) = list_of(id, pieces.iter().map(|(p, _)| p)) else {
        return Ok(());
    };
    let mut sorted: BTreeMap<String, u64> = BTreeMap::new();
    for (piece, len) in pieces {
        sorted.insert(piece.to_hex(), *len);
    }
    let rows: Vec<(String, u64)> = sorted.into_iter().collect();
    for chunk in rows.chunks(BATCH) {
        let mut lens = Vec::with_capacity(chunk.len());
        for (_, len) in chunk {
            lens.push(column(*len, "size")?);
        }
        sqlx::query(
            "INSERT INTO repo_objects (repo, id, size)
             SELECT $1, t.id, t.size FROM UNNEST($2::text[], $3::bigint[]) AS t(id, size)
             ORDER BY t.id COLLATE \"C\" ON CONFLICT DO NOTHING",
        )
        .bind(repo.as_str())
        .bind(chunk.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>())
        .bind(lens)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    set_list(tx, repo, id, packed).await
}

/// Gives the row of an object assembled from `chunks` (rows already) its list.
pub(crate) async fn record_assembled_list(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    id: &ObjectId,
    chunks: &[ObjectId],
) -> Result<()> {
    let Some(packed) = list_of(id, chunks) else {
        return Ok(());
    };
    set_list(tx, repo, id, packed).await
}

/// Sets the list of `id`, whose pieces are rows already, when it has none; the pieces of a file that is already kept
/// take its path, or they would count as unnamed.
async fn set_list(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    id: &ObjectId,
    packed: Vec<u8>,
) -> Result<()> {
    let path: Option<Option<String>> = sqlx::query_scalar(
        "UPDATE repo_objects SET chunks = $3 WHERE repo = $1 AND id = $2 AND chunks IS NULL RETURNING first_path",
    )
    .bind(repo.as_str())
    .bind(id.to_hex())
    .bind(packed)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    match path.flatten() {
        Some(path) => name_pieces(tx, repo, &[(&id.to_hex(), &path)]).await,
        None => Ok(()),
    }
}

/// What the naming step needs of one revision.
pub(crate) struct Named {
    content: ObjectId,
    path: String,
    size: u64,
    from_client: bool,
    pieces: Vec<(ObjectId, u64)>,
}

impl Named {
    pub(crate) fn of<'a>(items: impl IntoIterator<Item = &'a NewRevision>) -> Vec<Named> {
        items
            .into_iter()
            .filter(|i| !i.deleted)
            .map(|i| Named {
                content: i.content,
                path: i.path.as_str().to_string(),
                size: i.size,
                from_client: i.from_client,
                pieces: i.pieces.clone(),
            })
            .collect()
    }
}

/// The naming step of every stored commit, inside its transaction after the repository hold and the owner's storage
/// lock. Blobs the server made itself get their rows and lists; a client's id without a row is `ObjectMissing` and is
/// never inserted. Then `named_at` and `first_path` are set where empty, and `first_path` on the pieces of the lists.
/// Returns the bytes this adds to what the repository's named content counts.
pub(crate) async fn name_objects(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    items: &[Named],
    first_new: u64,
) -> Result<u64> {
    let mut named: BTreeMap<String, &Named> = BTreeMap::new();
    for item in items {
        named.entry(item.content.to_hex()).or_insert(item);
    }
    if named.is_empty() {
        return Ok(0);
    }
    lock_totals(tx, repo).await?;
    // Objects of a v0.4.7 history may not be recorded yet when the backfill has not reached this repository. Only
    // revisions before `first_new`, this transaction's first commit number, count: its own never prove an object.
    let all: Vec<String> = named.keys().cloned().collect();
    for chunk in all.chunks(BATCH) {
        seed_from_revisions(tx, repo, chunk, Some(column(first_new, "commit number")?)).await?;
    }
    let before = named_bytes(tx, repo).await?;
    let clients: Vec<&str> = named
        .iter()
        .filter(|(_, i)| i.from_client)
        .map(|(id, _)| id.as_str())
        .collect();
    if let Some(missing) = sqlx::query_scalar::<_, String>(
        "SELECT c FROM UNNEST($2::text[]) AS c
         WHERE NOT EXISTS (SELECT 1 FROM repo_objects WHERE repo = $1 AND id = c) ORDER BY c LIMIT 1",
    )
    .bind(repo.as_str())
    .bind(&clients)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    {
        return Err(PynError::ObjectMissing(missing));
    }
    let made: Vec<(&String, &&Named)> = named.iter().filter(|(_, i)| !i.from_client).collect();
    for chunk in made.chunks(BATCH) {
        let mut sizes = Vec::with_capacity(chunk.len());
        for (_, i) in chunk {
            sizes.push(column(i.size, "size")?);
        }
        sqlx::query(
            "INSERT INTO repo_objects (repo, id, size) SELECT $1, t.id, t.size
             FROM UNNEST($2::text[], $3::bigint[]) AS t(id, size) ORDER BY t.id COLLATE \"C\" ON CONFLICT DO NOTHING",
        )
        .bind(repo.as_str())
        .bind(chunk.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>())
        .bind(sizes)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    for (_, item) in &made {
        record_pieces(tx, repo, &item.content, &item.pieces).await?;
    }
    let ids: Vec<(&String, &str)> = named.iter().map(|(id, i)| (id, i.path.as_str())).collect();
    for chunk in ids.chunks(BATCH) {
        let hex: Vec<String> = chunk.iter().map(|(id, _)| (*id).clone()).collect();
        lock_rows(tx, repo, &hex).await?;
        sqlx::query(
            "UPDATE repo_objects o SET named_at = now(), first_path = COALESCE(o.first_path, t.path)
             FROM UNNEST($2::text[], $3::text[]) AS t(id, path)
             WHERE o.repo = $1 AND o.id = t.id AND o.named_at IS NULL",
        )
        .bind(repo.as_str())
        .bind(&hex)
        .bind(chunk.iter().map(|(_, p)| *p).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    name_pieces(tx, repo, &ids).await?;
    Ok(named_bytes(tx, repo).await?.saturating_sub(before))
}

async fn named_bytes(tx: &mut Transaction<'_, Postgres>, repo: &RepoId) -> Result<u64> {
    Ok(totals(&mut **tx, repo).await?.named)
}

/// Sets `first_path` on the pieces of the lists of `named` (content id, path), in id order and in batches.
async fn name_pieces(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    named: &[(&String, &str)],
) -> Result<()> {
    let hex: Vec<&str> = named.iter().map(|(id, _)| id.as_str()).collect();
    let lists: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT id, chunks FROM repo_objects WHERE repo = $1 AND id = ANY($2) AND chunks IS NOT NULL",
    )
    .bind(repo.as_str())
    .bind(&hex)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    if lists.is_empty() {
        return Ok(());
    }
    let paths: BTreeMap<&str, &str> = named.iter().map(|(id, p)| (id.as_str(), *p)).collect();
    let mut pieces: BTreeMap<String, &str> = BTreeMap::new();
    for (id, packed) in &lists {
        let path = paths.get(id.as_str()).copied().unwrap_or_default();
        for piece in packed.as_chunks::<PIECE>().0 {
            pieces.entry(hex_of(&piece[..])).or_insert(path);
        }
    }
    let all: Vec<(String, &str)> = pieces.into_iter().collect();
    for chunk in all.chunks(BATCH) {
        let ids: Vec<String> = chunk.iter().map(|(id, _)| id.clone()).collect();
        lock_rows(tx, repo, &ids).await?;
        sqlx::query(
            "UPDATE repo_objects o SET first_path = t.path
             FROM UNNEST($2::text[], $3::text[]) AS t(id, path)
             WHERE o.repo = $1 AND o.id = t.id AND o.first_path IS NULL",
        )
        .bind(repo.as_str())
        .bind(&ids)
        .bind(chunk.iter().map(|(_, p)| *p).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The pieces of LFS object `object` that `repo` has no row for yet, and the list on the object's row.
pub(crate) async fn record_lfs_pieces(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    oid: &str,
    pieces: &[(ObjectId, u64)],
) -> Result<()> {
    let Some(packed) = pack(pieces.iter().map(|(p, _)| p)).filter(|p| !p.is_empty()) else {
        return Ok(());
    };
    let mut sorted: BTreeMap<String, u64> = BTreeMap::new();
    for (piece, len) in pieces {
        sorted.insert(piece.to_hex(), *len);
    }
    let rows: Vec<(String, u64)> = sorted.into_iter().collect();
    for chunk in rows.chunks(BATCH) {
        let mut lens = Vec::with_capacity(chunk.len());
        for (_, len) in chunk {
            lens.push(column(*len, "size")?);
        }
        sqlx::query(
            "INSERT INTO lfs_chunks (repo, id, size)
             SELECT $1, t.id, t.size FROM UNNEST($2::text[], $3::bigint[]) AS t(id, size)
             ORDER BY t.id COLLATE \"C\" ON CONFLICT DO NOTHING",
        )
        .bind(repo.as_str())
        .bind(chunk.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>())
        .bind(lens)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    sqlx::query(
        "UPDATE lfs_objects SET chunks = $3 WHERE repo = $1 AND oid = $2 AND chunks IS NULL",
    )
    .bind(repo.as_str())
    .bind(oid)
    .bind(packed)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

pub(crate) async fn totals<'e>(
    exec: impl sqlx::Executor<'e, Database = Postgres>,
    repo: &RepoId,
) -> Result<RepoStorage> {
    let row: Option<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT named_bytes, unnamed_bytes, lfs_bytes, leftover_bytes FROM repo_storage WHERE repo = $1",
    )
    .bind(repo.as_str())
    .fetch_optional(exec)
    .await
    .map_err(db)?;
    let Some((named, unnamed, lfs, leftover)) = row else {
        return Ok(RepoStorage::default());
    };
    Ok(RepoStorage {
        named: stored(named, "named bytes")?,
        unnamed: stored(unnamed, "unnamed bytes")?,
        lfs: stored(lfs, "lfs bytes")?,
        leftover: stored(leftover, "leftover bytes")?,
    })
}

/// Names what the revisions already name, a committed batch at a time, and returns the contents it handled. A
/// content takes its largest known size, its first path and the time of its first commit; one already named is
/// skipped, so a killed run resumes where it stopped and every start may run it again.
pub(crate) async fn backfill(pool: &PgPool) -> Result<u64> {
    backfill_in(pool, BACKFILL_BATCH, usize::MAX).await
}

/// `backfill` in batches of `size` contents of one repository each, stopping after `batches` committed ones. A batch
/// that deadlocks with an old server's writer is tried again.
pub(crate) async fn backfill_in(pool: &PgPool, size: i64, batches: usize) -> Result<u64> {
    let mut after: (String, String) = (String::new(), String::new());
    let mut handled = 0u64;
    for _ in 0..batches {
        let mut attempt = 0;
        let step = loop {
            match backfill_batch(pool, &after, size).await {
                Err(e) if crate::is_deadlock(&e) && attempt < crate::DEADLOCK_RETRIES => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(100 * u64::from(attempt)))
                        .await;
                }
                other => break other?,
            }
        };
        let Some((last, count)) = step else {
            return Ok(handled);
        };
        handled += count;
        after = last;
    }
    Ok(handled)
}

/// Records the given contents from the revisions that name them, with the original time and first path. With
/// `before`, only contents that have no row yet, from revisions of commit numbers below it.
async fn seed_from_revisions(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    ids: &[String],
    before: Option<i64>,
) -> Result<()> {
    sqlx::query(
        "WITH agg AS (
             SELECT r.repo, r.content, max(r.size) AS size,
                    (array_agg(r.path ORDER BY r.commit_no, r.path COLLATE \"C\", r.id))[1] AS first_path,
                    min(COALESCE(c.created_at, r.created_at, now())) AS at
             FROM revisions r
             LEFT JOIN commits c ON c.repo = r.repo AND c.id = r.commit_id
             WHERE r.repo = $1 AND r.content = ANY($2) AND r.commit_no < COALESCE($3::bigint, r.commit_no + 1)
               AND ($3::bigint IS NULL OR NOT EXISTS (SELECT 1 FROM repo_objects x WHERE x.repo = r.repo AND x.id = r.content))
             GROUP BY r.repo, r.content
         )
         INSERT INTO repo_objects AS o (repo, id, size, named_at, first_path)
         SELECT repo, content, size, at, first_path FROM agg ORDER BY repo, content
         ON CONFLICT (repo, id) DO UPDATE SET size = GREATEST(o.size, EXCLUDED.size),
             named_at = COALESCE(o.named_at, EXCLUDED.named_at),
             first_path = COALESCE(o.first_path, EXCLUDED.first_path)",
    )
    .bind(repo.as_str())
    .bind(ids)
    .bind(before)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Names the next batch after `after` in one repository, in one transaction that holds only that repository's totals.
async fn backfill_batch(
    pool: &PgPool,
    after: &(String, String),
    size: i64,
) -> Result<Option<((String, String), u64)>> {
    let mut tx = pool.begin().await.map_err(db)?;
    let batch: Vec<(String, String)> = sqlx::query_as(
        "WITH nxt AS (
             SELECT r.repo FROM revisions r
             WHERE (r.repo, r.content) > ($1, $2)
               AND NOT EXISTS (SELECT 1 FROM repo_objects o
                               WHERE o.repo = r.repo AND o.id = r.content AND o.named_at IS NOT NULL)
             ORDER BY r.repo, r.content LIMIT 1)
         SELECT r.repo, r.content FROM revisions r JOIN nxt ON nxt.repo = r.repo
         WHERE (r.repo, r.content) > ($1, $2)
           AND NOT EXISTS (SELECT 1 FROM repo_objects o
                           WHERE o.repo = r.repo AND o.id = r.content AND o.named_at IS NOT NULL)
         GROUP BY r.repo, r.content ORDER BY r.repo, r.content LIMIT $3",
    )
    .bind(&after.0)
    .bind(&after.1)
    .bind(size)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    let Some(last) = batch.last().cloned() else {
        return Ok(None);
    };
    let repo = RepoId::new(last.0.clone());
    // A repository being deleted holds the exclusive lock; waiting for it would deadlock with its row deletes.
    if !crate::try_hold_repo(&mut tx, &repo).await? {
        return Ok(Some((last, 0)));
    }
    lock_totals(&mut tx, &repo).await?;
    seed_from_revisions(
        &mut tx,
        &repo,
        &batch.iter().map(|(_, c)| c.clone()).collect::<Vec<_>>(),
        None,
    )
    .await?;
    tx.commit().await.map_err(db)?;
    let count = batch.len() as u64;
    Ok(Some((last, count)))
}

impl crate::PgMetadataStore {
    /// Runs the backfill for `batches` committed batches of `size` contents, as a run that was stopped part way.
    #[doc(hidden)]
    pub async fn backfill_objects_in(&self, size: i64, batches: usize) -> Result<u64> {
        backfill_in(&self.pool, size, batches).await
    }

    /// Names what the revisions already name (the backfill of migration 0117); safe beside serving and to run again.
    pub async fn backfill_object_record(&self) -> Result<u64> {
        backfill(&self.pool).await
    }

    /// Asks `lookup` (repository, its owner, content id) for the length of each named content the backfill left at
    /// size 0, the empty blob aside, and records the ones it finds; returns how many it set. Safe to run again: a
    /// length it cannot read is logged and stays unknown. A store that fails repeatedly stops the run, which the next
    /// start resumes past the failures, so damaged objects cannot hold the rest back.
    pub async fn fill_unknown_sizes<F, Fut>(&self, lookup: F) -> Result<u64>
    where
        F: Fn(RepoId, pyn_core::UserId, ObjectId) -> Fut,
        Fut: std::future::Future<Output = Result<Option<u64>>>,
    {
        let empties: Vec<String> = [pyn_object::Algorithm::Sha1, pyn_object::Algorithm::Sha256]
            .into_iter()
            .map(|a| {
                pyn_object::hash_object(a, pyn_object::Kind::Blob, b"")
                    .map(|id| id.to_hex())
                    .map_err(|e| PynError::Storage(e.to_string()))
            })
            .collect::<Result<_>>()?;
        let saved: Option<(String, String)> =
            sqlx::query_as("SELECT repo, id FROM object_size_scan")
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        let mut after = saved.unwrap_or_default();
        let (mut set, mut failed) = (0u64, 0);
        loop {
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT o.repo, r.owner, o.id FROM repo_objects o JOIN repositories r ON r.id = o.repo
                 WHERE o.size = 0 AND o.chunks IS NULL AND o.named_at IS NOT NULL AND o.id <> ALL($1)
                   AND (o.repo, o.id) > ($2, $3)
                 ORDER BY o.repo, o.id LIMIT 500",
            )
            .bind(&empties)
            .bind(&after.0)
            .bind(&after.1)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
            let Some((repo, _, id)) = rows.last().cloned() else {
                sqlx::query("DELETE FROM object_size_scan")
                    .execute(&self.pool)
                    .await
                    .map_err(db)?;
                return Ok(set);
            };
            for (repo, owner, id) in rows {
                let (repo_id, object) = (RepoId::new(repo), crate::object_id(&id, "an object")?);
                let size = match lookup(repo_id.clone(), pyn_core::UserId::new(owner), object).await
                {
                    Ok(size) => size.unwrap_or_default(),
                    Err(error) => {
                        tracing::warn!(repo = %repo_id, object = %id, %error, "the size of a stored object stays unknown");
                        failed += 1;
                        if failed == MAX_FAILED_LOOKUPS {
                            tracing::warn!(
                                "the object store keeps failing; the other unknown sizes are left for the next start"
                            );
                            self.remember_scan(&repo_id, &id).await?;
                            return Ok(set);
                        }
                        continue;
                    }
                };
                failed = 0;
                if size == 0 {
                    continue;
                }
                let mut tx = self.pool.begin().await.map_err(db)?;
                if !crate::try_hold_repo(&mut tx, &repo_id).await? {
                    continue;
                }
                lock_totals(&mut tx, &repo_id).await?;
                set += sqlx::query(
                    "UPDATE repo_objects SET size = $3 WHERE repo = $1 AND id = $2 AND size = 0",
                )
                .bind(repo_id.as_str())
                .bind(&id)
                .bind(column(size, "size")?)
                .execute(&mut *tx)
                .await
                .map_err(db)?
                .rows_affected();
                tx.commit().await.map_err(db)?;
            }
            after = (repo, id);
        }
    }

    async fn remember_scan(&self, repo: &RepoId, id: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO object_size_scan (one, repo, id) VALUES (true, $1, $2)
             ON CONFLICT (one) DO UPDATE SET repo = $1, id = $2",
        )
        .bind(repo.as_str())
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }
}
