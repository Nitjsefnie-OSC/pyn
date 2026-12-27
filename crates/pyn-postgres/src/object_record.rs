//! The object record (migration 0117): one row per stored piece of content, its totals kept by triggers, and the
//! backfill that names what the revisions already name.

use std::collections::{BTreeMap, HashMap};

use pyn_core::tree_index::changed_files;
use pyn_core::{
    AccountId, Area, NewRevision, ObjectBackend, ObjectId, ObjectStore, PynError, RepoId,
    RepoScope, RepoStorage, Result, Space, StoredKind, UserId,
};
use pyn_object::parse_tree;
use sqlx::{PgPool, Postgres, Transaction};

use crate::num::{column, stored};
use crate::{db, object_id};

const BATCH: usize = 5_000;
const BACKFILL_BATCH: i64 = 10_000;
const PIECE: usize = 32;
/// Failed lookups in a row after which `fill_unknown_sizes` gives up until the next start.
const MAX_FAILED_LOOKUPS: u32 = 10;
const STORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Most record faults one kind reports.
const MAX_FAULTS: i64 = 1_000;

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
    deleted: bool,
    pieces: Vec<(ObjectId, u64)>,
}

impl Named {
    pub(crate) fn of<'a>(items: impl IntoIterator<Item = &'a NewRevision>) -> Vec<Named> {
        items
            .into_iter()
            .map(|i| Named {
                content: i.content,
                path: i.path.as_str().to_string(),
                size: i.size,
                from_client: i.from_client,
                deleted: i.deleted,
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
    count_versions(tx, repo, items).await?;
    let mut named: BTreeMap<String, &Named> = BTreeMap::new();
    for item in items.iter().filter(|i| !i.deleted) {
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

/// Adds one version to each path of `items`, deletions included, in path order.
async fn count_versions(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    items: &[Named],
) -> Result<()> {
    let mut per_path: BTreeMap<&str, i64> = BTreeMap::new();
    for item in items {
        *per_path.entry(item.path.as_str()).or_default() += 1;
    }
    let all: Vec<(&str, i64)> = per_path.into_iter().collect();
    for chunk in all.chunks(BATCH) {
        sqlx::query(
            "INSERT INTO path_versions AS v (repo, path, versions)
             SELECT $1, t.path, t.n FROM UNNEST($2::text[], $3::bigint[]) AS t(path, n) ORDER BY t.path COLLATE \"C\"
             ON CONFLICT (repo, path) DO UPDATE SET versions = v.versions + EXCLUDED.versions",
        )
        .bind(repo.as_str())
        .bind(chunk.iter().map(|(p, _)| *p).collect::<Vec<_>>())
        .bind(chunk.iter().map(|(_, n)| *n).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// Counts each repository not marked as of its last commit (from before the counts, or written by an older server since),
/// one transaction each under the writers' row lock. Returns the repositories filled.
pub(crate) async fn fill_path_versions(pool: &PgPool) -> Result<u64> {
    let repos: Vec<String> = sqlx::query_scalar(
        "SELECT r.id FROM repositories r
         LEFT JOIN derived_filled f ON f.repo = r.id AND f.kind = 'path_versions'
         LEFT JOIN repo_commits c ON c.repo = r.id
         WHERE f.repo IS NULL OR f.at < COALESCE(c.last, 0)
         ORDER BY r.id",
    )
    .fetch_all(pool)
    .await
    .map_err(db)?;
    let mut done = 0;
    for repo in repos {
        let repo = RepoId::new(repo);
        let mut attempt = 0;
        loop {
            match fill_paths_of(pool, &repo).await {
                Err(e) if crate::is_deadlock(&e) && attempt < crate::DEADLOCK_RETRIES => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(100 * u64::from(attempt)))
                        .await;
                }
                Err(e) => {
                    tracing::warn!("counting the versions of {repo} failed: {e}");
                    break;
                }
                Ok(filled) => {
                    done += u64::from(filled);
                    break;
                }
            }
        }
    }
    Ok(done)
}

async fn fill_paths_of(pool: &PgPool, repo: &RepoId) -> Result<bool> {
    let mut tx = pool.begin().await.map_err(db)?;
    if !crate::try_hold_repo(&mut tx, repo).await? {
        return Ok(false);
    }
    let last: i64 = sqlx::query_scalar(
        "INSERT INTO repo_commits (repo, last) VALUES ($1, 0)
         ON CONFLICT (repo) DO UPDATE SET last = repo_commits.last RETURNING last",
    )
    .bind(repo.as_str())
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let marked = sqlx::query(
        "INSERT INTO derived_filled (repo, kind, at) VALUES ($1, 'path_versions', $2)
         ON CONFLICT (repo, kind) DO UPDATE SET at = EXCLUDED.at WHERE derived_filled.at < EXCLUDED.at",
    )
    .bind(repo.as_str())
    .bind(last)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if marked == 1 {
        count_revisions(&mut tx, repo).await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(marked == 1)
}

/// Counts what is stored ahead of commit `n`'s own versions and marks the count current.
pub(crate) async fn count_before_write(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    n: i64,
) -> Result<()> {
    count_revisions(tx, repo).await?;
    sqlx::query(
        "INSERT INTO derived_filled (repo, kind, at) VALUES ($1, 'path_versions', $2)
         ON CONFLICT (repo, kind) DO UPDATE SET at = EXCLUDED.at",
    )
    .bind(repo.as_str())
    .bind(n)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Raises each path's count to its number of revisions; never lowers one, as not every version has a revision.
async fn count_revisions(tx: &mut Transaction<'_, Postgres>, repo: &RepoId) -> Result<()> {
    sqlx::query(
        "INSERT INTO path_versions AS v (repo, path, versions)
         SELECT repo, path, count(*) FROM revisions WHERE repo = $1 GROUP BY repo, path ORDER BY path COLLATE \"C\"
         ON CONFLICT (repo, path) DO UPDATE SET versions = GREATEST(v.versions, EXCLUDED.versions)",
    )
    .bind(repo.as_str())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Marks a new repository as counted: every later write counts its own versions.
pub(crate) async fn mark_counted(tx: &mut Transaction<'_, Postgres>, repo: &RepoId) -> Result<()> {
    sqlx::query(
        "INSERT INTO derived_filled (repo, kind, at)
         VALUES ($1, 'path_versions', COALESCE((SELECT last FROM repo_commits WHERE repo = $1), 0))
         ON CONFLICT (repo, kind) DO UPDATE SET at = EXCLUDED.at",
    )
    .bind(repo.as_str())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// The number of `commits` of `repo` that changed each path, read from their trees.
async fn count_commits(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    commits: &[String],
) -> Result<()> {
    let rows: Vec<(String, String, Vec<String>)> = sqlx::query_as(
        "SELECT c.id, c.tree, ARRAY(SELECT p.tree FROM unnest(c.parents) AS u(id)
             JOIN commits p ON p.repo = $1 AND p.id = u.id)
         FROM commits c WHERE c.repo = $1 AND c.id = ANY($2)",
    )
    .bind(repo.as_str())
    .bind(commits)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let bodies: HashMap<String, Vec<u8>> =
        sqlx::query_as("SELECT id, body FROM trees WHERE repo = $1")
            .bind(repo.as_str())
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?
            .into_iter()
            .collect();
    let mut trees = |id: &ObjectId| parse_tree(id.algorithm(), bodies.get(&id.to_hex())?).ok();
    let mut per_path: BTreeMap<String, i64> = BTreeMap::new();
    for (id, tree, parents) in rows {
        let parents = parents
            .iter()
            .map(|p| object_id(p, "commit tree"))
            .collect::<Result<Vec<_>>>()?;
        let changed = changed_files(object_id(&tree, "commit tree")?, &parents, &mut trees)
            .ok_or_else(|| PynError::Storage(format!("a tree of commit {id} cannot be read")))?;
        for path in changed {
            *per_path.entry(path).or_default() += 1;
        }
    }
    let all: Vec<(String, i64)> = per_path.into_iter().collect();
    for chunk in all.chunks(BATCH) {
        sqlx::query(
            "INSERT INTO path_versions (repo, path, versions)
             SELECT $1, t.path, t.n FROM UNNEST($2::text[], $3::bigint[]) AS t(path, n)",
        )
        .bind(repo.as_str())
        .bind(chunk.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>())
        .bind(chunk.iter().map(|(_, n)| *n).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// Counts a fork's versions. A copy of everything takes the source's counts; one branch's is counted from the trees of
/// its `branch` commits, raised to its revisions, as not every revision changed a tree.
pub(crate) async fn count_fork(
    tx: &mut Transaction<'_, Postgres>,
    source: &RepoId,
    fork: &RepoId,
    branch: Option<&[String]>,
) -> Result<()> {
    if let Some(commits) = branch {
        count_commits(tx, fork, commits).await?;
    } else {
        sqlx::query(
            "INSERT INTO path_versions (repo, path, versions)
             SELECT $2, path, versions FROM path_versions WHERE repo = $1 ORDER BY path COLLATE \"C\"",
        )
        .bind(source.as_str())
        .bind(fork.as_str())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    count_revisions(tx, fork).await?;
    mark_counted(tx, fork).await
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

/// A store call that does not answer is a failure.
async fn in_time<T>(call: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(STORE_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| Err(PynError::Storage("the object store did not answer".into())))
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
               AND EXISTS (SELECT 1 FROM repositories p WHERE p.id = r.repo)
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

    /// Counts the versions of each path of the repositories not counted yet (migration 0119); safe beside serving and to
    /// run again.
    pub async fn fill_path_versions(&self) -> Result<u64> {
        fill_path_versions(&self.pool).await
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

    /// Reads the piece lists of the manifests in the store for every repository whose lists are unread, one short
    /// transaction per file, and returns how many it recorded. Safe to stop and run again. A repository with an
    /// unreadable manifest or a large file the store lacks stays unread.
    pub async fn read_piece_lists<F, Fut>(
        &self,
        backend: &dyn ObjectBackend,
        account_of: F,
    ) -> Result<u64>
    where
        F: Fn(UserId) -> Fut,
        Fut: std::future::Future<Output = Result<Option<AccountId>>>,
    {
        let mut unfinished: Vec<String> = Vec::new();
        let (mut recorded, mut failures) = (0u64, 0u32);
        loop {
            let next: Option<(String, String)> = sqlx::query_as(
                "SELECT s.repo, r.owner FROM repo_storage s JOIN repositories r ON r.id = s.repo
                 WHERE s.pieces_read_at IS NULL AND s.repo <> ALL($1) ORDER BY s.repo LIMIT 1",
            )
            .bind(&unfinished)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
            let Some((repo, owner)) = next else {
                return Ok(recorded);
            };
            let repo_id = RepoId::new(repo.clone());
            let Some(account) = account_of(UserId::new(owner)).await? else {
                tracing::warn!(repo = %repo_id, "the owner has no account; its piece lists stay unread");
                unfinished.push(repo);
                continue;
            };
            let scope = RepoScope::new(account, repo_id.clone());
            let mut complete = true;
            for area in [Area::Content, Area::Lfs] {
                let store = backend.store(&Space::repo(&scope, area));
                complete &= self
                    .read_area(&repo_id, area, store.as_ref(), &mut recorded, &mut failures)
                    .await?;
                if failures >= MAX_FAILED_LOOKUPS {
                    tracing::warn!(
                        "the object store keeps failing; the other piece lists are left for the next start"
                    );
                    return Ok(recorded);
                }
            }
            if complete && self.mark_pieces_read(&repo_id).await? {
                continue;
            }
            unfinished.push(repo);
        }
    }

    /// The lists of one area; `false` when one could not be read.
    async fn read_area(
        &self,
        repo: &RepoId,
        area: Area,
        store: &dyn ObjectStore,
        recorded: &mut u64,
        failures: &mut u32,
    ) -> Result<bool> {
        let unlisted = match area {
            Area::Lfs => {
                "SELECT oid, object FROM lfs_objects WHERE repo = $1 AND object = ANY($2) AND chunks IS NULL"
            }
            _ => {
                "SELECT id, id FROM repo_objects WHERE repo = $1 AND id = ANY($2) AND chunks IS NULL"
            }
        };
        let (mut after, mut complete) = (None::<String>, true);
        loop {
            let page = match in_time(store.list_keys(after.as_deref(), 1_000)).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(repo = %repo, %error, "listing the stored manifests failed");
                    *failures += 1;
                    return Ok(false);
                }
            };
            let manifests: Vec<String> = page
                .keys
                .iter()
                .filter(|k| k.kind == StoredKind::Manifest)
                .map(|k| k.id.to_hex())
                .collect();
            let rows: Vec<(String, String)> = sqlx::query_as(unlisted)
                .bind(repo.as_str())
                .bind(&manifests)
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
            for (key, id) in rows {
                let object = crate::object_id(&id, "an object")?;
                let pieces = match in_time(store.pieces_of(&object)).await {
                    Ok(pieces) => pieces,
                    Err(error) => {
                        tracing::warn!(repo = %repo, object = %id, %error, "a manifest cannot be read");
                        complete = false;
                        continue;
                    }
                };
                *failures = 0;
                let mut tx = self.pool.begin().await.map_err(db)?;
                if !crate::try_hold_repo(&mut tx, repo).await? {
                    return Ok(false);
                }
                lock_totals(&mut tx, repo).await?;
                match area {
                    Area::Lfs => record_lfs_pieces(&mut tx, repo, &key, &pieces).await?,
                    _ => record_pieces(&mut tx, repo, &object, &pieces).await?,
                }
                tx.commit().await.map_err(db)?;
                *recorded += 1;
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        Ok(complete && self.large_files_stored(repo, area, store).await?)
    }

    /// Whether the store has every large file left without a list, so a missing manifest is not taken for a whole file.
    async fn large_files_stored(
        &self,
        repo: &RepoId,
        area: Area,
        store: &dyn ObjectStore,
    ) -> Result<bool> {
        let large = match area {
            Area::Lfs => {
                "SELECT object FROM lfs_objects WHERE repo = $1 AND chunks IS NULL AND size > $2 AND object > $3
                 ORDER BY object LIMIT 500"
            }
            _ => {
                "SELECT id FROM repo_objects WHERE repo = $1 AND chunks IS NULL AND size > $2 AND id > $3
                 ORDER BY id LIMIT 500"
            }
        };
        let mut after = String::new();
        loop {
            let ids: Vec<String> = sqlx::query_scalar(large)
                .bind(repo.as_str())
                .bind(column(pyn_core::chunking::SMALL_OBJECT as u64, "size")?)
                .bind(&after)
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
            let Some(last) = ids.last().cloned() else {
                return Ok(true);
            };
            for id in ids {
                let object = crate::object_id(&id, "an object")?;
                if !matches!(in_time(store.exists(&object)).await, Ok(true)) {
                    tracing::warn!(repo = %repo, object = %id, "a large file is not in the store");
                    return Ok(false);
                }
            }
            after = last;
        }
    }

    async fn mark_pieces_read(&self, repo: &RepoId) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if !crate::try_hold_repo(&mut tx, repo).await? {
            return Ok(false);
        }
        sqlx::query("UPDATE repo_storage SET pieces_read_at = now() WHERE repo = $1")
            .bind(repo.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    /// The pieces the record lists for the stored object `id`, empty for a whole file; `None` when there is nothing
    /// to compare: no row, or lists not read yet.
    pub async fn recorded_pieces(
        &self,
        repo: &RepoId,
        area: Area,
        id: &ObjectId,
    ) -> Result<Option<Vec<ObjectId>>> {
        let sql = match area {
            Area::Lfs => {
                "SELECT o.chunks FROM lfs_objects o JOIN repo_storage s USING (repo)
                 WHERE o.repo = $1 AND o.object = $2 AND s.pieces_read_at IS NOT NULL LIMIT 1"
            }
            _ => {
                "SELECT o.chunks FROM repo_objects o JOIN repo_storage s USING (repo)
                 WHERE o.repo = $1 AND o.id = $2 AND s.pieces_read_at IS NOT NULL"
            }
        };
        let row: Option<Option<Vec<u8>>> = sqlx::query_scalar(sql)
            .bind(repo.as_str())
            .bind(id.to_hex())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        row.map(|packed| {
            packed
                .unwrap_or_default()
                .as_chunks::<PIECE>()
                .0
                .iter()
                .map(|p| crate::object_id(&hex_of(p), "a piece"))
                .collect()
        })
        .transpose()
    }

    /// What is wrong in the object record itself, one line each, and the repositories left unchecked because their
    /// piece lists are unread. Totals are checked for every repository.
    pub async fn record_faults(&self) -> Result<(Vec<String>, u64)> {
        let empty = pyn_object::hash_object(pyn_core::REPO_ALGORITHM, pyn_object::Kind::Blob, b"")
            .map_err(|e| PynError::Storage(e.to_string()))?
            .to_hex();
        let mut faults = Vec::new();
        for (what, sql) in [
            (
                "a commit names it and it has no named row",
                "SELECT DISTINCT r.repo, r.content FROM revisions r JOIN repo_storage s ON s.repo = r.repo
                 WHERE s.pieces_read_at IS NOT NULL AND NOT r.deleted AND $1::text IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM repo_objects o
                                   WHERE o.repo = r.repo AND o.id = r.content AND o.named_at IS NOT NULL)
                 ORDER BY 1, 2 LIMIT $2",
            ),
            (
                "a list names this piece and it has no row",
                "SELECT DISTINCT o.repo, encode(substr(o.chunks, g * 32 + 1, 32), 'hex') AS piece
                 FROM repo_objects o JOIN repo_storage s ON s.repo = o.repo
                 CROSS JOIN LATERAL generate_series(0, octet_length(o.chunks) / 32 - 1) g
                 WHERE s.pieces_read_at IS NOT NULL AND o.chunks IS NOT NULL AND $1::text IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM repo_objects p WHERE p.repo = o.repo
                                   AND p.id = encode(substr(o.chunks, g * 32 + 1, 32), 'hex'))
                 ORDER BY 1, 2 LIMIT $2",
            ),
            (
                "its size is unknown",
                "SELECT o.repo, o.id FROM repo_objects o JOIN repo_storage s ON s.repo = o.repo
                 WHERE s.pieces_read_at IS NOT NULL AND o.size = 0 AND o.chunks IS NULL
                   AND o.named_at IS NOT NULL AND o.id <> $1
                 ORDER BY 1, 2 LIMIT $2",
            ),
        ] {
            let rows: Vec<(String, String)> = sqlx::query_as(sql)
                .bind(&empty)
                .bind(MAX_FAULTS)
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
            faults.extend(
                rows.into_iter()
                    .map(|(repo, id)| format!("repository {repo} object {id}: {what}")),
            );
        }
        // One statement, so the totals and the rows are read from one snapshot.
        let drifted: Vec<String> = sqlx::query_scalar(
            "WITH sums AS (
                 SELECT repo, SUM(n) AS n, SUM(u) AS u, SUM(l) AS l, SUM(f) AS f FROM (
                     SELECT repo, CASE WHEN chunks IS NULL AND first_path IS NOT NULL THEN size ELSE 0 END AS n,
                            CASE WHEN chunks IS NULL AND first_path IS NULL THEN size ELSE 0 END AS u,
                            0 AS l, 0 AS f FROM repo_objects
                     UNION ALL SELECT repo, 0, 0, CASE WHEN chunks IS NULL THEN size ELSE 0 END, 0 FROM lfs_objects
                     UNION ALL SELECT repo, 0, 0, size, 0 FROM lfs_chunks
                     UNION ALL SELECT repo, 0, 0, 0, bytes FROM failed_uploads
                 ) x GROUP BY repo
             )
             SELECT repo FROM repo_storage t FULL JOIN sums s USING (repo)
             WHERE (COALESCE(t.named_bytes, 0), COALESCE(t.unnamed_bytes, 0), COALESCE(t.lfs_bytes, 0),
                    COALESCE(t.leftover_bytes, 0))
                   IS DISTINCT FROM
                   (COALESCE(s.n, 0), COALESCE(s.u, 0), COALESCE(s.l, 0), COALESCE(s.f, 0))
             ORDER BY repo LIMIT $1",
        )
        .bind(MAX_FAULTS)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        faults.extend(
            drifted
                .into_iter()
                .map(|repo| format!("repository {repo}: its totals differ from a full sum")),
        );
        let unread: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM repo_storage s JOIN repositories r ON r.id = s.repo WHERE s.pieces_read_at IS NULL",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        Ok((faults, stored(unread, "repositories")?))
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
