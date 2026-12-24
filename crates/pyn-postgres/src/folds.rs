//! The derived keys of paths (decision #1827): `locks.fold_key` and `path_keys`, and the checks made on them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use pyn_core::enforce::{PathHistory, PathKeys};
use pyn_core::{ChangesetItem, Claimant, ObjectId, PynError, RepoId, RepoPath, Result, collision};
use pyn_object::{fold_key, path_key};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::{agent_key, db, history, object_id, pointers};

const BATCH: usize = 5_000;

/// Fills the keys of rows written before they existed.
pub(crate) async fn backfill(pool: &PgPool) -> Result<()> {
    let locks: Vec<(String, String)> =
        sqlx::query_as("SELECT repo, path FROM locks WHERE fold_key IS NULL")
            .fetch_all(pool)
            .await
            .map_err(db)?;
    for (repo, path) in locks {
        sqlx::query("UPDATE locks SET fold_key = $3 WHERE repo = $1 AND path = $2")
            .bind(&repo)
            .bind(&path)
            .bind(fold_key(&path))
            .execute(pool)
            .await
            .map_err(db)?;
    }
    let paths: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT r.repo, r.path FROM revisions r
         WHERE EXISTS (SELECT 1 FROM repositories p WHERE p.id = r.repo)
           AND NOT EXISTS (SELECT 1 FROM path_keys k WHERE k.repo = r.repo AND k.path = r.path)",
    )
    .fetch_all(pool)
    .await
    .map_err(db)?;
    let unfolded: Vec<(String, String)> =
        sqlx::query_as("SELECT repo, path FROM path_keys WHERE fold_key IS NULL")
            .fetch_all(pool)
            .await
            .map_err(db)?;
    for batch in unfolded.chunks(BATCH) {
        let (repos, named): (Vec<&str>, Vec<&str>) =
            batch.iter().map(|(r, p)| (r.as_str(), p.as_str())).unzip();
        let folded: Vec<String> = named.iter().map(|p| fold_key(p)).collect();
        sqlx::query(
            "UPDATE path_keys k SET fold_key = t.fold_key
             FROM UNNEST($1::text[], $2::text[], $3::text[]) AS t(repo, path, fold_key)
             WHERE k.repo = t.repo AND k.path = t.path",
        )
        .bind(repos)
        .bind(named)
        .bind(folded)
        .execute(pool)
        .await
        .map_err(db)?;
    }
    for batch in paths.chunks(BATCH) {
        let (repos, named): (Vec<&str>, Vec<&str>) =
            batch.iter().map(|(r, p)| (r.as_str(), p.as_str())).unzip();
        let keys: Vec<String> = named.iter().map(|p| path_key(p)).collect();
        let folded: Vec<String> = named.iter().map(|p| fold_key(p)).collect();
        sqlx::query(
            "INSERT INTO path_keys (repo, path, key, fold_key)
             SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[]) ON CONFLICT DO NOTHING",
        )
        .bind(repos)
        .bind(named)
        .bind(keys)
        .bind(folded)
        .execute(pool)
        .await
        .map_err(db)?;
    }
    Ok(())
}

pub(crate) async fn record_path(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    path: &RepoPath,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO path_keys (repo, path, key, fold_key) VALUES ($1, $2, $3, $4)
         ON CONFLICT DO NOTHING",
    )
    .bind(repo.as_str())
    .bind(path.as_str())
    .bind(path_key(path.as_str()))
    .bind(fold_key(path.as_str()))
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Where a commit's first parent has its files: a stored commit, or revision numbers already read.
#[derive(Clone, Copy)]
pub(crate) enum At<'a> {
    Commit(Option<&'a ObjectId>),
    Pointers(&'a HashMap<String, i64>),
}

/// The live content at `at` of those of `paths` it has.
async fn contents(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    at: At<'_>,
    paths: &[String],
) -> Result<collision::Contents> {
    let found = match at {
        At::Commit(None) => return Ok(collision::Contents::new()),
        At::Commit(Some(commit)) => pointers(&mut **tx, repo, commit, Some(paths)).await?,
        At::Pointers(known) => paths
            .iter()
            .filter_map(|p| Some((p.clone(), *known.get(p)?)))
            .collect(),
    };
    live(tx, repo, found).await
}

/// The contents of the revisions `found` names, without the deletions.
async fn live(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    found: Vec<(String, i64)>,
) -> Result<collision::Contents> {
    let (named, ids): (Vec<String>, Vec<i64>) = found.into_iter().unzip();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT r.path, r.content FROM UNNEST($2::text[], $3::bigint[]) AS t(path, id)
         JOIN revisions r ON r.repo = $1 AND r.path = t.path AND r.id = t.id
         WHERE NOT r.deleted",
    )
    .bind(repo.as_str())
    .bind(named)
    .bind(ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    rows.into_iter()
        .map(|(path, content)| {
            Ok::<_, PynError>((
                RepoPath::from_stored(path)?,
                object_id(&content, "revision content")?,
            ))
        })
        .collect()
}

/// `collision::check` for a commit over `parent`, merging `other`; `tx` must hold the repository's write lock.
pub(crate) async fn check_spellings(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    parent: At<'_>,
    other: Option<&ObjectId>,
    changes: BTreeMap<RepoPath, Option<ObjectId>>,
) -> Result<()> {
    if changes.values().all(Option::is_none) {
        return Ok(());
    }
    let mut named: BTreeSet<String> = changes.keys().map(|p| p.to_string()).collect();
    let listed: Vec<String> = named.iter().cloned().collect();
    let before = contents(tx, repo, parent, &listed).await?;
    let keys: Vec<String> = collision::added(&changes, &before)
        .map(|(p, _)| path_key(p.as_str()))
        .collect();
    if keys.is_empty() {
        return Ok(());
    }
    named.extend(spellings_of(tx, repo, keys).await?);
    let listed: Vec<String> = named.into_iter().collect();
    let before = contents(tx, repo, parent, &listed).await?;
    let merged = match other {
        Some(other) => Some(contents(tx, repo, At::Commit(Some(other)), &listed).await?),
        None => None,
    };
    collision::check(&changes, &before, merged.as_ref())
}

/// Every path written under one of the path keys `keys`.
pub(crate) async fn spellings_of(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    keys: Vec<String>,
) -> Result<Vec<String>> {
    sqlx::query_scalar("SELECT path FROM path_keys WHERE repo = $1 AND key = ANY($2)")
        .bind(repo.as_str())
        .bind(keys)
        .fetch_all(&mut **tx)
        .await
        .map_err(db)
}

/// Paths whose keys are asked for by name.
const KEYS_AT_ONCE: usize = 20_000;

/// The fold keys of those of `paths` that `writer` holds a live lock on under any spelling; locks those rows.
pub(crate) async fn spellings_locked(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    writer: &Claimant,
    paths: impl IntoIterator<Item = &RepoPath>,
    now: Option<DateTime<Utc>>,
) -> Result<HashSet<String>> {
    let paths: Vec<&RepoPath> = paths.into_iter().collect();
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    // Far more paths than one writer has locks, as in an import: all the writer's locks are read instead.
    let every = paths.len() > KEYS_AT_ONCE;
    let wanted: Vec<String> = match every {
        true => Vec::new(),
        false => paths.iter().map(|p| fold_key(p.as_str())).collect(),
    };
    let held: HashSet<String> = sqlx::query_scalar(
        "SELECT fold_key FROM locks
         WHERE repo = $1 AND ($6 OR fold_key = ANY($2)) AND owner = $3 AND ($5 = '*' OR agent IS NOT DISTINCT FROM $5)
           AND expires_at > COALESCE($4, clock_timestamp())
         FOR UPDATE",
    )
    .bind(repo.as_str())
    .bind(wanted)
    .bind(writer.account().as_str())
    .bind(now)
    .bind(agent_key(writer))
    .bind(every)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?
    .into_iter()
    .collect();
    if !every {
        return Ok(held);
    }
    let keys = paths.iter().map(|p| fold_key(p.as_str()));
    Ok(keys.filter(|k| held.contains(k)).collect())
}

/// What may land without a lock on its own spelling.
#[derive(Default)]
pub(crate) struct Unlocked {
    /// New files, and files `covered` by the writer's lock on another spelling.
    pub paths: HashSet<String>,
    pub covered: HashSet<String>,
}

/// The paths of `items` that need their writer's lock and may land without it; a file none of `bases` has or had is new.
/// Asked inside the write; a path left out needs its lock.
pub(crate) async fn may_land_unlocked(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    items: &[ChangesetItem],
    now: Option<DateTime<Utc>>,
    bases: &[Option<&ObjectId>],
) -> Result<Unlocked> {
    let Some(writer) = items.iter().find_map(|i| i.lock_holder.as_ref()) else {
        return Ok(Unlocked::default());
    };
    let locked: Vec<&RepoPath> = items
        .iter()
        .filter(|i| i.lock_holder.is_some())
        .map(|i| &i.revision.path)
        .collect();
    let named: Vec<&str> = locked.iter().map(|p| p.as_str()).collect();
    let held: HashSet<String> = sqlx::query_scalar(
        "SELECT path FROM locks
         WHERE repo = $1 AND path = ANY($2) AND owner = $3 AND ($5 = '*' OR agent IS NOT DISTINCT FROM $5)
           AND expires_at > COALESCE($4, clock_timestamp())",
    )
    .bind(repo.as_str())
    .bind(named)
    .bind(writer.account().as_str())
    .bind(now)
    .bind(agent_key(writer))
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?
    .into_iter()
    .collect();
    let unlocked: Vec<&RepoPath> = locked
        .into_iter()
        .filter(|p| !held.contains(p.as_str()))
        .collect();
    let covered = spellings_locked(tx, repo, writer, unlocked.iter().copied(), now).await?;
    let roots: Vec<ObjectId> = bases.iter().copied().flatten().copied().collect();
    let mut taken = PathKeys::new();
    for keys in taken_keys(tx, repo, &roots, unlocked.iter().copied())
        .await?
        .into_values()
    {
        for (key, live) in keys {
            *taken.entry(key).or_default() |= live;
        }
    }
    let paths = unlocked
        .into_iter()
        .filter(|p| {
            let key = fold_key(p.as_str());
            covered.contains(&key) || !taken.contains_key(&key)
        })
        .map(ToString::to_string)
        .collect();
    Ok(Unlocked { paths, covered })
}

/// Every path repository has under any spelling of one of `paths`, itself included when it was written before.
async fn spellings_known(
    conn: &mut PgConnection,
    repo: &RepoId,
    paths: &[&RepoPath],
) -> Result<BTreeMap<String, Vec<RepoPath>>> {
    let keys: HashSet<String> = paths.iter().map(|p| fold_key(p.as_str())).collect();
    let wanted: Vec<&str> = keys.iter().map(String::as_str).collect();
    // Rows the backfill has not reached have no key and are folded here.
    let found: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM path_keys WHERE repo = $1 AND (fold_key = ANY($2) OR fold_key IS NULL)",
    )
    .bind(repo.as_str())
    .bind(wanted)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    let mut out: BTreeMap<String, Vec<RepoPath>> = BTreeMap::new();
    for path in found {
        let key = fold_key(&path);
        if keys.contains(&key) {
            out.entry(key)
                .or_default()
                .push(RepoPath::from_stored(path)?);
        }
    }
    Ok(out)
}

/// The fold keys of `paths` that each of `commits` has a live file at, under any spelling.
async fn live_keys(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    commit: &ObjectId,
    spellings: &BTreeMap<String, Vec<RepoPath>>,
) -> Result<HashSet<String>> {
    let named: Vec<String> = spellings
        .values()
        .flatten()
        .map(ToString::to_string)
        .collect();
    let found = pointers(&mut **tx, repo, commit, Some(&named)).await?;
    Ok(live(tx, repo, found)
        .await?
        .into_keys()
        .map(|p| fold_key(p.as_str()))
        .collect())
}

/// By fold key, those of `paths` that each of `commits` holds or held in its history: one walk for all of them.
pub(crate) async fn taken_keys(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    commits: &[ObjectId],
    paths: impl IntoIterator<Item = &RepoPath>,
) -> Result<HashMap<ObjectId, PathKeys>> {
    let paths: Vec<&RepoPath> = paths.into_iter().collect();
    let mut out: HashMap<ObjectId, PathKeys> =
        commits.iter().map(|c| (*c, PathKeys::new())).collect();
    if paths.is_empty() || commits.is_empty() {
        return Ok(out);
    }
    let spellings = spellings_known(tx, repo, &paths).await?;
    if spellings.is_empty() {
        return Ok(out);
    }
    let mut gone: BTreeMap<String, Vec<RepoPath>> = BTreeMap::new();
    for commit in commits {
        let live = live_keys(tx, repo, commit, &spellings).await?;
        for (key, at) in &spellings {
            if !live.contains(key) {
                gone.insert(key.clone(), at.clone());
            }
        }
        let held = live.into_iter().map(|key| (key, true));
        out.entry(*commit).or_default().extend(held);
    }
    // Only a path one of them has no live file at needs the history.
    if gone.is_empty() {
        return Ok(out);
    }
    let history = history::read(tx, repo, commits, gone).await?;
    for (commit, keys) in &mut out {
        for key in history.held_by(commit) {
            keys.entry(key).or_insert(false);
        }
    }
    Ok(out)
}

/// `MetadataStore::path_history`.
pub(crate) async fn path_history(
    conn: &mut PgConnection,
    repo: &RepoId,
    roots: &[ObjectId],
    paths: &[RepoPath],
) -> Result<PathHistory> {
    let paths: Vec<&RepoPath> = paths.iter().collect();
    let spellings = spellings_known(conn, repo, &paths).await?;
    if spellings.is_empty() {
        return Ok(PathHistory::default());
    }
    history::read(conn, repo, roots, spellings).await
}
