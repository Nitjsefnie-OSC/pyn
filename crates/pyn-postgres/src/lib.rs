//! PostgreSQL `MetadataStore`. Every lock and revision operation is one atomic statement or transaction.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::str::FromStr;

use crate::newer_values::known;
use futures_util::TryStreamExt;
use pyn_core::branch::{DEFAULT_BRANCH, conflicts};
use pyn_core::commit_record::{CommitDraft, LinkGuard, TreeChange, TreeEdit, draft_commit};
use pyn_core::enforce::{PathHistory, changed_by_push, push_bases};
use pyn_core::log_order::{CommitCursor, LogNode, after_cursor, corrected_times, log_order};
use pyn_core::merge::{MergeWrite, MergeWritten};
use pyn_core::review::ReviewRule;
use pyn_core::rules::POLICY_PATH;
use pyn_core::{
    Agent, AuditScope, BREAKDOWN_PATHS, Branch, BranchAction, BranchEvent, BranchMove,
    ChangesetItem, Claimant, Commit, CommitFilter, CommitListing, CommitSubject, EventDraft,
    ExpectedHead, FileMode, FileVersion, FolderUsage, ForkCopy, ForkLimits, HeadCounts,
    HistoryCommit, Holder, LeaseRenewal, LfsObject, Lock, LockAudit, LockAuditChange, LockBase,
    LockChange, LockEventBuilder, LockGrant, MetadataStore, Mode, NewAuditEvent, ObjectFormat,
    ObjectId, PathSeek, PathUsage, Person, PolicyMove, PolicyStamp, PullReviews, PushWritten,
    PushedCommit, PynError, REPO_ALGORITHM, RemovedPolicies, RemovedPolicy, RepoAbout,
    RepoBreakdown, RepoId, RepoLink, RepoPath, RepoRecord, RepoRestriction, RepoSettings,
    RepoUpdate, RepoUsage, RestrictionMode, Result, ReviewStamp, Revision, RevisionHash,
    RevisionId, RevisionKind, StorageCap, Tag, TokenId, TusCancel, TusClaim, TusSession,
    UploadReservation, Usage, UserId, Visibility, WriteGuard, subtree_ids,
};
use pyn_object::fold_key;
use sqlx::migrate::MigrateDatabase;
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{AssertSqlSafe, Connection, PgPool, Postgres, Row};

// Scratch schema names are built from hex digits only, so interpolating them is safe.
static SCHEMA_COUNTER: AtomicU64 = AtomicU64::new(0);

const UNIQUE_VIOLATION: &str = "23505";
/// A statement ran past `statement_timeout`.
const QUERY_CANCELED: &str = "57014";
/// A lock was not free within `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";

// Arbitrary constant: concurrent starts take turns instead of applying the same change of policy twice.
const REMOVED_POLICIES_LOCK: i64 = 0x0070_796e_7270_6f6c;

mod access;
mod agents;
mod audit;
mod branch_migration;
mod counts;
mod file_at;
mod folds;
mod hashing;
mod history;
mod history_migration;
mod import;
mod issues;
mod listing;
mod log_page;
mod merge_bases;
mod migrate;
mod newer_values;
mod num;
mod numbers;
mod object_record;
mod pointers;
mod pools;
mod profile;
mod pulls;
mod pushed;
mod reviews;
mod schemes;
mod self_service;
mod tls;
mod tree_index;
mod tree_lookup;
use pointers::pointers;
use tree_index::{Indexer, Nodes};
mod tus;
mod two_factor;
mod webhook;

use num::{column, column_i32, key, row_limit, stored};
pub use tls::{DatabaseTls, check_url};

/// Which clock judges lease expiry and rate-limit windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeSource {
    /// The database's clock, so skewed server copies agree.
    Database,
    /// The `now` the caller passes; lets tests drive time.
    Caller,
}

pub struct PgMetadataStore {
    pool: pools::Pools,
    scratch_schema: Option<String>,
    scratch_url: Option<String>,
    time: TimeSource,
}

const BACKGROUND_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// A pool of `connections`, each bounded by the statement timeout.
fn pool_options(settings: &PoolSettings, connections: u32) -> PgPoolOptions {
    let statement = settings.statement_timeout.map_or(0, |t| t.as_millis());
    PgPoolOptions::new()
        .max_connections(connections)
        .after_connect(move |conn, _| {
            Box::pin(async move {
                sqlx::query(AssertSqlSafe(format!(
                    "SET statement_timeout = {statement}"
                )))
                .execute(conn)
                .await?;
                Ok(())
            })
        })
}

/// A connection, a lock or the end of a statement waited for past its bound is `ServerBusy`, not an internal error.
fn db(e: sqlx::Error) -> PynError {
    match &e {
        sqlx::Error::PoolTimedOut => PynError::ServerBusy,
        sqlx::Error::Database(d)
            if matches!(
                d.code().as_deref(),
                Some(QUERY_CANCELED | LOCK_NOT_AVAILABLE)
            ) =>
        {
            tracing::warn!(error = %e, "the database gave up on a statement; the request is answered as busy");
            PynError::ServerBusy
        }
        _ => PynError::Storage(e.to_string()),
    }
}

/// How the serving pool is sized and bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSettings {
    pub max_connections: u32,
    /// How long a request waits for a free connection before it is refused as busy.
    pub acquire_timeout: std::time::Duration,
    /// Longest any one statement may run; `None` for no limit.
    pub statement_timeout: Option<std::time::Duration>,
    /// Connections only background work uses, besides `max_connections`; 0 shares the serving pool.
    pub background_connections: u32,
    pub tls: DatabaseTls,
}

/// How full one connection pool is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolUsage {
    pub name: &'static str,
    pub open: u32,
    pub idle: u32,
    pub max: u32,
}

/// Characters of a message a listing reads to form its subject; a first paragraph longer than this counts as cut.
const SUBJECT_PREFIX_CHARS: usize = 8192;

impl Default for PoolSettings {
    fn default() -> Self {
        Self {
            max_connections: 32,
            acquire_timeout: std::time::Duration::from_secs(5),
            statement_timeout: Some(std::time::Duration::from_secs(60)),
            background_connections: 4,
            tls: DatabaseTls::default(),
        }
    }
}

fn holder_from(row: &PgRow) -> Holder {
    let account = UserId::new(row.get::<String, _>("owner"));
    match row.get::<Option<String>, _>("agent") {
        Some(id) => Holder::agent(
            account,
            Agent {
                id: TokenId(id),
                name: row
                    .get::<Option<String>, _>("agent_name")
                    .unwrap_or_default(),
            },
        )
        .ending(row.try_get("agent_until").ok().flatten()),
        None => Holder::person(account),
    }
}

/// The agent id of `who` as `locks.agent` stores it.
fn agent_of(who: &Holder) -> Option<&str> {
    who.agent_id().map(|id| id.0.as_str())
}

/// What the lock queries match `locks.agent` against for `who`: `ANY_AGENT` for an account whose agents are ignored.
fn agent_key(who: &Claimant) -> Option<&str> {
    match who.is_veiled() {
        true => Some(ANY_AGENT),
        false => agent_of(who.holder()),
    }
}

const ANY_AGENT: &str = "*";

fn lock_from(row: &PgRow) -> Result<Lock> {
    Ok(Lock {
        path: RepoPath::from_stored(row.get::<String, _>("path"))?,
        holder: holder_from(row),
        acquired_at: row.get("acquired_at"),
        expires_at: row.get("expires_at"),
    })
}

/// Read from `REVISIONS` or `revisions_with_commit`: a version 4 or later revision takes its time from its commit and
/// has no message or author of its own; an older one keeps its own unless the commit gives the same message back.
const REVISION_COLUMNS: &str = "id, path, content, author, CASE WHEN hash_version < 4 THEN COALESCE(message, CASE WHEN right(commit_message, 1) = E'\\n' THEN left(commit_message, -1) ELSE commit_message END) END AS message, COALESCE(created_at, commit_time) AS created_at, restored_from, mode, changeset, commit_no, hash, previous_hash, content_v1, commit_id, file_mode, author_name, author_email, author_offset, hash_version, base_id, deleted";

/// `revisions` with the commit columns `REVISION_COLUMNS` reads, under the same name.
const REVISIONS: &str =
    "(SELECT v.*, c.message AS commit_message, c.created_at AS commit_time FROM revisions v
     LEFT JOIN commits c ON c.repo = v.repo AND c.id = v.commit_id) AS revisions";

/// The rows of `source` (aliased `v`, holding every revision column) with the commit columns `REVISION_COLUMNS` reads.
fn revisions_with_commit(source: &str) -> String {
    format!(
        "(SELECT v.*, c.message AS commit_message, c.created_at AS commit_time FROM {source}
          LEFT JOIN commits c ON c.repo = v.repo AND c.id = v.commit_id)"
    )
}

/// The first-parent chain from commit `$2` of repository `$1`, nearest first.
const CHAIN: &str = "WITH RECURSIVE chain(id, parent, depth) AS (
        SELECT id, parent, 0 FROM commits WHERE repo = $1 AND id = $2
        UNION ALL
        SELECT c.id, c.parent, chain.depth + 1 FROM chain JOIN commits c ON c.repo = $1 AND c.id = chain.parent
    )";

/// Commits fetched per round trip while a filtered listing fills a page.
const LOG_CHUNK: usize = 500;

/// Commit `$1`'s ancestors through every parent, itself included, as `anc(id)`; empty when `$1` is NULL.
const ANCESTORS: &str = "WITH RECURSIVE anc(id) AS (
        SELECT $1::text WHERE $1::text IS NOT NULL
        UNION
        SELECT p FROM anc JOIN commits c ON c.repo = $2 AND c.id = anc.id CROSS JOIN LATERAL unnest(c.parents) AS p
    )";

/// `ANCESTORS` not walked below the oldest of the commits `$3`: a parent's number is lower than its child's.
const ANCESTORS_DOWN_TO: &str = "WITH RECURSIVE low(seq) AS (
        SELECT COALESCE(min(seq), 0) FROM commits WHERE repo = $2 AND id = ANY($3)
    ),
    anc(id) AS (
        SELECT $1::text
        UNION
        SELECT p FROM anc JOIN commits c ON c.repo = $2 AND c.id = anc.id AND c.seq > (SELECT seq FROM low)
            CROSS JOIN LATERAL unnest(c.parents) AS p
    )";

pub(crate) fn object_id(hex: &str, what: &str) -> Result<ObjectId> {
    ObjectId::from_hex(REPO_ALGORITHM, hex).map_err(|e| PynError::Storage(format!("{what}: {e}")))
}

/// The all-zero id stands in for the commit of a row `migrate_history` has not reached yet.
fn unmigrated_commit() -> ObjectId {
    ObjectId::zero(REPO_ALGORITHM)
}

fn file_mode_from(s: &str) -> Result<FileMode> {
    match s {
        "100644" => Ok(FileMode::Regular),
        "100755" => Ok(FileMode::Executable),
        "120000" => Ok(FileMode::Symlink),
        other => Err(PynError::Storage(format!("unknown file mode {other:?}"))),
    }
}

fn revision_from(row: &PgRow) -> Result<Revision> {
    let person = row
        .get::<Option<String>, _>("author_name")
        .map(|name| Person {
            name: name.into(),
            email: row
                .get::<Option<String>, _>("author_email")
                .unwrap_or_default()
                .into(),
            offset_minutes: row
                .get::<Option<i32>, _>("author_offset")
                .unwrap_or_default(),
        });
    Ok(Revision {
        id: RevisionId(stored(row.get::<i64, _>("id"), "id")?),
        path: RepoPath::from_stored(row.get::<String, _>("path"))?,
        content: ObjectId::from_hex(REPO_ALGORITHM, &row.get::<String, _>("content"))
            .map_err(|e| PynError::Storage(format!("revision content id: {e}")))?,
        legacy_content: row.get("content_v1"),
        author: UserId::new(row.get::<String, _>("author")),
        person,
        hash_version: stored(row.get::<i32, _>("hash_version"), "hash_version")?,
        legacy_message: row.get::<Option<String>, _>("message").map(Arc::from),
        // A row with no time and no commit to give one fails its hash check.
        created_at: row
            .get::<Option<DateTime<Utc>>, _>("created_at")
            .unwrap_or(DateTime::UNIX_EPOCH),
        restored_from: row
            .get::<Option<i64>, _>("restored_from")
            .map(|r| stored(r, "restored_from").map(RevisionId))
            .transpose()?,
        mode: row
            .get::<Option<String>, _>("mode")
            .map(|m| mode_from(&m))
            .transpose()?,
        file_mode: file_mode_from(&row.get::<String, _>("file_mode"))?,
        deleted: row.get("deleted"),
        changeset: row.get("changeset"),
        commit: match row.get::<Option<String>, _>("commit_id") {
            Some(hex) => object_id(&hex, "revision commit id")?,
            None => unmigrated_commit(),
        },
        hash: RevisionHash::new(row.get::<Option<String>, _>("hash").unwrap_or_default()),
        previous: row
            .get::<Option<String>, _>("previous_hash")
            .map(RevisionHash::new),
        base: row
            .get::<Option<i64>, _>("base_id")
            .map(|b| stored(b, "base_id").map(RevisionId))
            .transpose()?,
    })
}

fn mode_str(mode: Mode) -> &'static str {
    match mode {
        Mode::Shared => "shared",
        Mode::Exclusive => "exclusive",
    }
}

fn mode_from(s: &str) -> Result<Mode> {
    match s {
        "shared" => Ok(Mode::Shared),
        "exclusive" => Ok(Mode::Exclusive),
        other => Err(PynError::Storage(format!("unknown mode {other:?}"))),
    }
}

/// The per-repository tables a fork copies, keyed by a `repo` column; locks, upload sessions and pull requests stay behind.
/// `repo_objects` comes after the revisions and LFS objects whose ids it keeps.
const FORKED_TABLES: [&str; 14] = [
    "revisions",
    "repo_commits",
    "commits",
    "commit_pointers",
    "commit_lines",
    "branches",
    "repo_tags",
    "trees",
    "lfs_objects",
    "lfs_chunks",
    "repo_objects",
    "tree_index",
    "commit_index",
    "path_events",
];

/// The contents a default-branch fork keeps: those of its revisions and of the blobs its trees name (`$3`).
const KEPT_CONTENT: &str =
    "SELECT content FROM revisions WHERE repo = $2 UNION SELECT unnest($3::text[])";

/// The blobs the trees `trees` of `repo` name.
async fn tree_blobs(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    trees: &[String],
) -> Result<Vec<String>> {
    let rows: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT id, body FROM trees WHERE repo = $1 AND id = ANY($2)")
            .bind(repo.as_str())
            .bind(trees)
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?;
    let mut blobs = HashSet::new();
    for (id, body) in rows {
        for blob in pyn_core::blob_ids(&object_id(&id, "a tree")?, &body)? {
            blobs.insert(blob.to_hex());
        }
    }
    Ok(blobs.into_iter().collect())
}

/// The piece ids in the lists of the fork's (`$2`) rows of `table` that the source (`$1`) also holds.
fn piece_ids(table: &str) -> String {
    let key = if table == "lfs_objects" { "oid" } else { "id" };
    let kept = if table == "lfs_objects" {
        "SELECT oid FROM lfs_objects WHERE repo = $2".to_string()
    } else {
        KEPT_CONTENT.to_string()
    };
    format!(
        "SELECT encode(substr(o.chunks, g * 32 + 1, 32), 'hex') FROM {table} o
         CROSS JOIN LATERAL generate_series(0, octet_length(o.chunks) / 32 - 1) g
         WHERE o.repo = $1 AND o.chunks IS NOT NULL AND o.{key} IN ({kept})"
    )
}

/// Rows of `revisions` (as `src`) in repository `$1` that a default-branch fork keeps: per path, up to the newest
/// revision that one of the commits `{commits}` (a text array parameter) made or points at.
fn kept_revisions(commits: &str) -> String {
    format!(
        "revisions src JOIN (
             SELECT path, max(id) AS last FROM (
                 SELECT path, id FROM revisions WHERE repo = $1 AND commit_id = ANY({commits})
                 UNION ALL
                 SELECT path, revision FROM commit_pointers WHERE repo = $1 AND commit_id = ANY({commits})
                 UNION ALL
                 SELECT path, revision FROM commit_lines WHERE repo = $1 AND commit_id = ANY({commits})
             ) k GROUP BY path
         ) kept ON kept.path = src.path AND src.id <= kept.last
         WHERE src.repo = $1"
    )
}

/// The commits of `repo` reachable from `head`, `head` included.
async fn reachable_commits(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    head: &ObjectId,
) -> Result<Vec<String>> {
    sqlx::query_scalar(
        "WITH RECURSIVE reach(id) AS (
             SELECT $2::text
             UNION
             SELECT p.id FROM reach r JOIN commits c ON c.repo = $1 AND c.id = r.id
             CROSS JOIN LATERAL unnest(c.parents) AS p(id)
         )
         SELECT r.id FROM reach r JOIN commits c ON c.repo = $1 AND c.id = r.id",
    )
    .bind(repo.as_str())
    .bind(head.to_hex())
    .fetch_all(&mut **tx)
    .await
    .map_err(db)
}

/// `reachable` and the commits the revisions a default-branch fork keeps name, with their ancestors: a fork keeps their
/// records, as git keeps every object a kept one refers to.
async fn kept_commits(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    reachable: &[String],
) -> Result<Vec<String>> {
    let known: HashSet<&String> = reachable.iter().collect();
    let named: Vec<String> = sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
        "SELECT DISTINCT src.commit_id FROM {} AND src.commit_id IS NOT NULL",
        kept_revisions("$2")
    )))
    .bind(repo.as_str())
    .bind(reachable)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?
    .into_iter()
    .filter(|c| !known.contains(c))
    .collect();
    let mut all = reachable.to_vec();
    if named.is_empty() {
        return Ok(all);
    }
    let side: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE reach(id) AS (
             SELECT unnest($2::text[])
             UNION
             SELECT p.id FROM reach r JOIN commits c ON c.repo = $1 AND c.id = r.id
             CROSS JOIN LATERAL unnest(c.parents) AS p(id)
         )
         SELECT r.id FROM reach r JOIN commits c ON c.repo = $1 AND c.id = r.id",
    )
    .bind(repo.as_str())
    .bind(&named)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    all.extend(side.into_iter().filter(|c| !known.contains(c)));
    Ok(all)
}

/// Every tree the root trees of `commits` reach in `repo`.
async fn reachable_trees(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    commits: &[String],
) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut frontier: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT tree FROM commits WHERE repo = $1 AND id = ANY($2)")
            .bind(repo.as_str())
            .bind(commits)
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?;
    loop {
        frontier.retain(|t| seen.insert(t.clone()));
        if frontier.is_empty() {
            return Ok(seen.into_iter().collect());
        }
        let rows = sqlx::query("SELECT id, body FROM trees WHERE repo = $1 AND id = ANY($2)")
            .bind(repo.as_str())
            .bind(&frontier)
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?;
        frontier.clear();
        for row in rows {
            let id = object_id(row.get("id"), "tree")?;
            let body: Vec<u8> = row.get("body");
            frontier.extend(subtree_ids(&id, &body)?.iter().map(ObjectId::to_hex));
        }
    }
}

fn repo_links(row: &PgRow) -> Result<Vec<RepoLink>> {
    let names: Vec<String> = row.get("link_names");
    let urls: Vec<String> = row.get("link_urls");
    if names.len() != urls.len() {
        return Err(PynError::Storage(
            "link names and urls differ in length".into(),
        ));
    }
    Ok(names
        .into_iter()
        .zip(urls)
        .map(|(name, url)| RepoLink { name, url })
        .collect())
}

fn link_names(links: &[RepoLink]) -> Vec<&str> {
    links.iter().map(|l| l.name.as_str()).collect()
}

fn link_urls(links: &[RepoLink]) -> Vec<&str> {
    links.iter().map(|l| l.url.as_str()).collect()
}

fn repo_from(row: &PgRow) -> Result<RepoRecord> {
    Ok(RepoRecord {
        id: RepoId::new(row.get::<String, _>("id")),
        owner: UserId::new(row.get::<String, _>("owner")),
        name: row.get("name"),
        visibility: known("visibility", row.get("visibility"), "private")
            .unwrap_or(Visibility::Private),
        settings: RepoSettings {
            lease_hours: stored(row.get::<i32, _>("lease_hours"), "lease_hours")?,
            max_locks: row
                .get::<Option<i32>, _>("max_locks")
                .map(|n| stored(n, "max_locks"))
                .transpose()?,
            allow_private_forks: row.get("allow_private_forks"),
        },
        storage_cap: row
            .get::<Option<i64>, _>("max_storage_bytes")
            .map(|n| stored(n, "max_storage_bytes"))
            .transpose()?,
        object_format: ObjectFormat::from_str(row.get("object_format"))?,
        initial_policy: row.get("initial_policy"),
        import_policy: row.get("import_policy"),
        created_at: row.get("created_at"),
        about: RepoAbout {
            description: row.get("description"),
            links: repo_links(row)?,
            topics: row.get("topics"),
            icon: profile::image_of(row, "icon")?,
        },
        fork_of: row.get::<Option<String>, _>("fork_of").map(RepoId::new),
        restriction: row
            .get::<Option<String>, _>("restriction")
            .map(|mode| RepoRestriction {
                mode: known("restriction", &mode, "disabled").unwrap_or(RestrictionMode::Disabled),
                reason: row.get("restriction_reason"),
                at: row.get("restricted_at"),
            }),
    })
}

/// Removes the lock on `path` and returns it.
async fn delete_lock(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    path: &str,
) -> Result<Option<Lock>> {
    let row = sqlx::query(
        "DELETE FROM locks WHERE repo = $1 AND path = $2
         RETURNING path, owner, acquired_at, expires_at, agent, agent_name",
    )
    .bind(repo.as_str())
    .bind(path)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    row.as_ref().map(lock_from).transpose()
}

/// Releases the writer's locks on any spelling with one of `keys` and returns them.
async fn release_spellings(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    writer: &Claimant,
    keys: &HashSet<String>,
    now: Option<DateTime<Utc>>,
) -> Result<Vec<Lock>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "WITH gone AS MATERIALIZED (
             SELECT path FROM locks
             WHERE repo = $1 AND fold_key = ANY($2) AND owner = $3 AND ($5 = '*' OR agent IS NOT DISTINCT FROM $5)
               AND expires_at > COALESCE($4, clock_timestamp())
             ORDER BY path COLLATE \"C\" FOR UPDATE)
         DELETE FROM locks l USING gone g WHERE l.repo = $1 AND l.path = g.path
         RETURNING l.path, l.owner, l.acquired_at, l.expires_at, l.agent, l.agent_name",
    )
    .bind(repo.as_str())
    .bind(keys.iter().cloned().collect::<Vec<_>>())
    .bind(writer.account().as_str())
    .bind(now)
    .bind(agent_key(writer))
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    rows.iter().map(lock_from).collect()
}

/// Appends the revision inside `tx` if its head and lock checks pass; the caller commits.
#[allow(clippy::too_many_arguments)]
async fn append_revision(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    item: ChangesetItem,
    lease_now: Option<DateTime<Utc>>,
    commit: (u64, ObjectId),
    floor: i64,
    (branch_head, at_branch, fresh): (Option<&ObjectId>, &HashMap<String, i64>, &HashSet<String>),
    released: &mut Vec<Lock>,
) -> Result<Revision> {
    let ChangesetItem {
        revision,
        expected_head,
        lock_holder,
    } = item;
    let lock_holder = lock_holder.as_ref();
    let mut consumed = false;
    if let Some(user) = lock_holder {
        let row = sqlx::query(
            "SELECT path, owner, acquired_at, expires_at, agent, agent_name,
                    expires_at > COALESCE($3, clock_timestamp()) AS live
             FROM locks WHERE repo = $1 AND path = $2 FOR UPDATE",
        )
        .bind(repo.as_str())
        .bind(revision.path.as_str())
        .bind(lease_now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
        match row {
            Some(r) if r.get::<bool, _>("live") => {
                let lock = lock_from(&r)?;
                if !user.holds(&lock) {
                    return Err(user.refusal(&lock));
                }
                consumed = true;
            }
            _ if !fresh.contains(revision.path.as_str()) => {
                return Err(PynError::LockRequired(revision.path));
            }
            _ => {}
        }
    }

    let line: i64 = sqlx::query_scalar(
        "SELECT COALESCE(max(id), 0) FROM revisions WHERE repo = $1 AND path = $2",
    )
    .bind(repo.as_str())
    .bind(revision.path.as_str())
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    let base = at_branch.get(revision.path.as_str()).copied().unwrap_or(0);
    let pointer = u64::try_from(base).ok().filter(|&b| b > 0).map(RevisionId);
    let file = match (&expected_head, branch_head) {
        (ExpectedHead::Content { .. } | ExpectedHead::Exact { .. }, Some(head)) => {
            tree_lookup::files_in(tx, repo, &mut Indexer::default(), head, [&revision.path])
                .await?
                .remove(&revision.path)
        }
        _ => None,
    };
    if !expected_head.holds(pointer, file) {
        return Err(PynError::StaleBase {
            path: revision.path,
            expected: expected_head.revision(),
            actual: pointer,
        });
    }
    folds::record_path(tx, repo, &revision.path).await?;
    if !revision.numbered() {
        return Ok(revision.unnumbered(commit.1));
    }
    let previous: Option<RevisionHash> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT hash FROM revisions WHERE repo = $1 AND path = $2 AND id = $3",
    )
    .bind(repo.as_str())
    .bind(revision.path.as_str())
    .bind(line)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .flatten()
    .map(RevisionHash::new);
    let (path, size, mode, content) = (
        revision.path.clone(),
        revision.size,
        revision.mode,
        revision.content,
    );
    let next = line
        .max(floor)
        .checked_add(1)
        .ok_or_else(|| PynError::Storage(format!("revision line of {path} is full")))?;
    let created = revision.create(
        RevisionId(stored(next, "revision id")?),
        previous,
        pointer,
        commit.1,
    );
    // A new revision keeps no copy of its commit's author and time: they are read from the commit.
    // The repository's writes are serialized by `next_commit`; the guard still refuses a line that moved.
    let inserted = sqlx::query(
        "INSERT INTO revisions (repo, path, id, content, author, message, created_at, restored_from, mode, size, changeset,
                                commit_no, hash, previous_hash, commit_id, file_mode, author_name, author_email, author_offset, hash_version, base_id, deleted)
         SELECT $1, $2, $3, $4, $5, $6, $7, $9::bigint, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22::bigint, $23
         WHERE COALESCE((SELECT max(id) FROM revisions WHERE repo = $1 AND path = $2), 0) = $8
         RETURNING id",
    )
    .bind(repo.as_str())
    .bind(path.as_str())
    .bind(next)
    .bind(content.to_hex())
    .bind(created.author.as_str())
    .bind(None::<&str>)
    .bind(None::<DateTime<Utc>>)
    .bind(line)
    .bind(
        created
            .restored_from
            .map(|r| column(r.0, "revision id"))
            .transpose()?,
    )
    .bind(mode_str(mode))
    .bind(column(size, "size")?)
    .bind(&created.changeset)
    .bind(column(commit.0, "commit number")?)
    .bind(created.hash.as_str())
    .bind(created.previous.as_ref().map(RevisionHash::as_str))
    .bind(created.commit.to_hex())
    .bind(created.file_mode.as_str())
    .bind(None::<&str>)
    .bind(None::<&str>)
    .bind(None::<i32>)
    .bind(column_i32(created.hash_version, "hash version")?)
    .bind(created.base.map(|b| column(b.0, "revision id")).transpose()?)
    .bind(created.deleted)
    .fetch_optional(&mut **tx)
    .await;

    let stale = |actual| PynError::StaleBase {
        path: path.clone(),
        expected: expected_head.revision(),
        actual,
    };
    match inserted {
        Ok(Some(_)) => {}
        Ok(None) => {
            let head: Option<i64> =
                sqlx::query_scalar("SELECT max(id) FROM revisions WHERE repo = $1 AND path = $2")
                    .bind(repo.as_str())
                    .bind(path.as_str())
                    .fetch_one(&mut **tx)
                    .await
                    .map_err(db)?;
            return Err(stale(
                head.and_then(|h| u64::try_from(h).ok()).map(RevisionId),
            ));
        }
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some(UNIQUE_VIOLATION) => {
            return Err(stale(None));
        }
        Err(e) => return Err(db(e)),
    }

    if consumed {
        released.extend(delete_lock(tx, repo, path.as_str()).await?);
    }
    Ok(created)
}

/// `InvalidRequest` when writing files at `paths` over `tree` would drop a submodule.
async fn keeps_links(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    tree: ObjectId,
    paths: &[RepoPath],
) -> Result<()> {
    let mut guard = LinkGuard::new(tree, paths);
    while let Some(id) = guard.wanted() {
        let body: Vec<u8> =
            sqlx::query_scalar("SELECT body FROM trees WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(id.to_hex())
                .fetch_one(&mut **tx)
                .await
                .map_err(db)?;
        guard.supply(&body)?;
    }
    Ok(())
}

/// The commit that appending `items` after `parent` (a commit id) makes, with the trees it adds.
async fn draft(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    parent: Option<&ObjectId>,
    items: &[ChangesetItem],
) -> Result<CommitDraft> {
    let changes = items.iter().map(|i| i.revision.tree_change()).collect();
    let Some(first) = items.first().map(|i| &i.revision) else {
        return Err(PynError::Storage(
            "a commit needs at least one change".into(),
        ));
    };
    draft_with(
        tx,
        repo,
        parent,
        parent.copied().into_iter().collect(),
        changes,
        (&first.person, &first.message, first.created_at),
        first.changeset.clone(),
    )
    .await
}

/// The commit with `parents` over the tree of commit `parent` with `changes` put in, with the trees it adds.
async fn draft_with(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    parent: Option<&ObjectId>,
    parents: Vec<ObjectId>,
    changes: Vec<TreeChange>,
    (author, message, at): (&Person, &str, DateTime<Utc>),
    changeset: Option<String>,
) -> Result<CommitDraft> {
    let parent_tree = match parent {
        Some(id) => {
            let tree: String =
                sqlx::query_scalar("SELECT tree FROM commits WHERE repo = $1 AND id = $2")
                    .bind(repo.as_str())
                    .bind(id.to_hex())
                    .fetch_one(&mut **tx)
                    .await
                    .map_err(db)?;
            Some(object_id(&tree, "commit tree")?)
        }
        None => None,
    };
    let mut edit = TreeEdit::new(parent_tree, changes)?;
    while let Some(id) = edit.wanted() {
        let body: Vec<u8> =
            sqlx::query_scalar("SELECT body FROM trees WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(id.to_hex())
                .fetch_one(&mut **tx)
                .await
                .map_err(db)?;
        edit.supply(id, &body)?;
    }
    draft_commit(parents, edit.finish()?, author, message, at, changeset)
}

/// Those of `paths` with a revision: a commit writing one without a number records that its numbers end there, which
/// also spares a read the walk for them.
async fn versioned<'a>(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    paths: impl Iterator<Item = &'a RepoPath>,
) -> Result<Vec<RepoPath>> {
    let paths: BTreeSet<&str> = paths.map(RepoPath::as_str).collect();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let held: Vec<String> = sqlx::query_scalar(
        "SELECT w.path FROM unnest($2::text[]) AS w(path)
         WHERE EXISTS (SELECT 1 FROM revisions r WHERE r.repo = $1 AND r.path = w.path)",
    )
    .bind(repo.as_str())
    .bind(paths.into_iter().collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    held.into_iter().map(RepoPath::from_stored).collect()
}

/// Inserts the pointers of `commit`; revision 0 ends the numbers of a path now written without one.
async fn insert_pointers(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    commit: &ObjectId,
    pointed: &[Revision],
    ended: &[RepoPath],
) -> Result<()> {
    let mut paths: Vec<&str> = Vec::new();
    let mut ids = Vec::new();
    for r in pointed.iter().filter(|r| r.numbered()) {
        paths.push(r.path.as_str());
        ids.push(column(r.id.0, "revision id")?);
    }
    for path in ended {
        paths.push(path.as_str());
        ids.push(0);
    }
    for (paths, ids) in paths.chunks(2_000).zip(ids.chunks(2_000)) {
        sqlx::query(
            "INSERT INTO commit_pointers (repo, commit_id, path, revision)
             SELECT $1, $2, * FROM UNNEST($3::text[], $4::bigint[])",
        )
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .bind(paths)
        .bind(ids)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// Inserts the line rows of `commit`.
async fn insert_lines(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    commit: &ObjectId,
    lines: &[Revision],
) -> Result<()> {
    for chunk in lines.chunks(2_000) {
        let paths: Vec<&str> = chunk.iter().map(|r| r.path.as_str()).collect();
        let ids = chunk
            .iter()
            .map(|r| column(r.id.0, "revision id"))
            .collect::<Result<Vec<i64>>>()?;
        sqlx::query(
            "INSERT INTO commit_lines (repo, commit_id, path, revision)
             SELECT $1, $2, * FROM UNNEST($3::text[], $4::bigint[])",
        )
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .bind(paths)
        .bind(ids)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// Writes the draft's trees, its commit row as commit number `seq` and the pointers of the revisions it made, and moves
/// `branch` to it.
async fn store_commit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    (seq, pushed_by): (u64, &UserId),
    branch: Option<&str>,
    draft: &CommitDraft,
    revisions: &[Revision],
    ended: &[RepoPath],
) -> Result<()> {
    for (id, body) in &draft.trees {
        sqlx::query(
            "INSERT INTO trees (repo, id, body) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(repo.as_str())
        .bind(id.to_hex())
        .bind(body)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    insert_pointers(tx, repo, &draft.record.id, revisions, ended).await?;
    let mut index = tree_index::Indexer::default();
    index.seed(&draft.trees);
    index.pointed(&draft.record.id, revisions);
    insert_commit(tx, repo, (seq, pushed_by), &draft.record, None, &mut index).await?;
    index.flush(tx, repo).await?;
    counts::count_commit(tx, repo, &draft.record.id).await?;
    keep_policy(tx, repo, &draft.record.id).await?;
    if let Some(branch) = branch {
        sqlx::query("UPDATE branches SET head = $3 WHERE repo = $1 AND name = $2")
            .bind(repo.as_str())
            .bind(branch)
            .bind(draft.record.id.to_hex())
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    Ok(())
}

async fn insert_commit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    (seq, pushed_by): (u64, &UserId),
    c: &Commit,
    kept: Option<&pushed::Kept>,
    index: &mut tree_index::Indexer,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO commits (repo, seq, id, parent, tree, author_name, author_email, author_offset,
                              committer_name, committer_email, committer_offset, created_at, message, signature, changeset, parents, raw, authored_at,
                              file_count, exclusive_count, newest_at, policy_commit, pushed_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23)",
    )
    .bind(repo.as_str())
    .bind(column(seq, "sequence")?)
    .bind(c.id.to_hex())
    .bind(c.parents.first().map(ObjectId::to_hex))
    .bind(c.tree.to_hex())
    .bind(&c.author.name)
    .bind(&c.author.email)
    .bind(c.author.offset_minutes)
    .bind(&c.committer.name)
    .bind(&c.committer.email)
    .bind(c.committer.offset_minutes)
    .bind(c.created_at)
    .bind(&c.message)
    .bind(&c.signature)
    .bind(&c.changeset)
    .bind(c.parents.iter().map(ObjectId::to_hex).collect::<Vec<_>>())
    .bind(&c.raw)
    .bind(c.authored_at)
    .bind(kept.and_then(|k| k.counts).map(|c| c.0))
    .bind(kept.and_then(|k| k.counts).map(|c| c.1))
    .bind(kept.and_then(|k| k.newest))
    .bind(
        kept.and_then(|k| k.policy)
            .map(|p| p.map(|c| c.to_hex()).unwrap_or_default()),
    )
    .bind(pushed_by.as_str())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    let indexed = tree_index::Indexed {
        seq,
        id: &c.id,
        tree: &c.tree,
        parents: &c.parents,
        time: c.created_at.timestamp(),
    };
    index.index_commit(tx, repo, &indexed).await?;
    Ok(())
}

const COMMIT_COLUMNS: &str = "id, parents, tree, author_name, author_email, author_offset, committer_name, committer_email, committer_offset, created_at, message, signature, changeset, raw, authored_at";

/// A commit record without its revisions.
fn commit_from(row: &PgRow) -> Result<Commit> {
    Ok(Commit {
        id: object_id(&row.get::<String, _>("id"), "commit id")?,
        parents: row
            .get::<Vec<String>, _>("parents")
            .iter()
            .map(|p| object_id(p, "commit parent"))
            .collect::<Result<_>>()?,
        tree: object_id(&row.get::<String, _>("tree"), "commit tree")?,
        author: Person {
            name: row.get("author_name"),
            email: row.get("author_email"),
            offset_minutes: row.get("author_offset"),
        },
        committer: Person {
            name: row.get("committer_name"),
            email: row.get("committer_email"),
            offset_minutes: row.get("committer_offset"),
        },
        authored_at: row.get("authored_at"),
        created_at: row.get("created_at"),
        message: row.get("message"),
        signature: row.get("signature"),
        changeset: row.get("changeset"),
        raw: row.get("raw"),
        revisions: Vec::new(),
    })
}

/// `files` and `revisions` of repository `repo` from `path_versions`, or from the revisions while that count is behind
/// the repository's last commit.
fn version_counts(repo: &str) -> String {
    let current = format!(
        "EXISTS (SELECT 1 FROM derived_filled f WHERE f.repo = {repo} AND f.kind = 'path_versions'
             AND f.at >= COALESCE((SELECT last FROM repo_commits WHERE repo = {repo}), 0))"
    );
    format!(
        "SELECT count(*) AS files, COALESCE(sum(n), 0)::bigint AS revisions FROM (
             SELECT versions AS n FROM path_versions WHERE repo = {repo} AND {current}
             UNION ALL
             SELECT count(*) FROM revisions WHERE repo = {repo} AND NOT {current} GROUP BY path) counted"
    )
}

/// Takes the repository's next commit number; the row lock serializes the repository's writes until the transaction ends.
async fn next_commit(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, repo: &RepoId) -> Result<u64> {
    let n: i64 = sqlx::query_scalar(
        "INSERT INTO repo_commits (repo, last) VALUES ($1, 1)
         ON CONFLICT (repo) DO UPDATE SET last = repo_commits.last + 1
         RETURNING last",
    )
    .bind(repo.as_str())
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    // The commit's versions are counted in this transaction, so the older ones are counted first.
    let current = sqlx::query(
        "UPDATE derived_filled SET at = $2 WHERE repo = $1 AND kind = 'path_versions' AND at >= $2 - 1",
    )
    .bind(repo.as_str())
    .bind(n)
    .execute(&mut **tx)
    .await
    .map_err(db)?
    .rows_affected();
    if current == 0 {
        object_record::count_before_write(tx, repo, n).await?;
    }
    stored(n, "commit number")
}

/// Like `hold_repo` but never waits: false when the repository is being or was deleted. For callers already
/// holding row locks, which a waiting delete would deadlock with.
pub(crate) async fn try_hold_repo(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
) -> Result<bool> {
    let got: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock_shared(hashtextextended($1, 0))
            AND NOT EXISTS (SELECT 1 FROM deleted_repositories WHERE id = $2)",
    )
    .bind(format!("repo-live:{repo}"))
    .bind(repo.as_str())
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    Ok(got)
}

/// The advisory key a rename of an account holds exclusively and a deletion of a repository shared, each before its first
/// row and the deletion before its hold on the repository. A rename changes rows of any table in any repository, which a
/// deletion takes in an order of its own, so the two never hold rows at once. Whoever waits for this key holds nothing
/// yet, so no deadlock passes through it.
const RENAME_LOCK: &str = "pyn:account-rename:";

/// Holds off the deletion of every repository until the transaction ends; see `RENAME_LOCK`.
pub(crate) async fn hold_deletions(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || current_schema()::text, 0))")
        .bind(RENAME_LOCK)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// How long a deletion waits for one lock before it is refused as busy: the repository's later writers wait behind it.
const DELETE_LOCK_TIMEOUT: &str = "2s";

/// Holds off deletion of `repo` until the transaction ends; a repository already deleted is `RepoNotFound`.
/// Lock order of every write: this hold, the `repo_commits` row (`next_commit`), the owner's storage lock
/// (`lock_storage`), the repository's totals row (`lock_totals`), then object, upload and leftover rows.
/// A statement that takes several rows of `locks` takes them by path bytewise.
pub(crate) async fn hold_repo(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(format!("repo-live:{repo}"))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    let deleted: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM deleted_repositories WHERE id = $1)")
            .bind(repo.as_str())
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
    match deleted {
        true => Err(PynError::RepoNotFound(repo.to_string())),
        false => Ok(()),
    }
}

/// The bytes of uploads no commit names yet; blobs an LFS object names are left out.
async fn unreferenced<'e>(
    exec: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    repo: &RepoId,
) -> Result<u64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(o.size), 0)::bigint FROM repo_objects o
         WHERE o.repo = $1 AND o.named_at IS NULL AND o.first_path IS NULL AND o.chunks IS NULL AND NOT o.assembled
           AND NOT EXISTS (SELECT 1 FROM lfs_objects l WHERE l.repo = o.repo AND l.object = o.id)
           AND NOT EXISTS (SELECT 1 FROM revisions r WHERE r.repo = o.repo AND r.content = o.id)",
    )
    .bind(repo.as_str())
    .fetch_one(exec)
    .await
    .map_err(db)?;
    stored(n, "unreferenced bytes")
}

/// The row of an upload, if it has none; its list comes before `check_unreferenced`. Takes the totals row first.
async fn insert_upload(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    id: &ObjectId,
    size: u64,
) -> Result<bool> {
    object_record::lock_totals(tx, repo).await?;
    let inserted = sqlx::query(
        "INSERT INTO repo_objects (repo, id, size) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(repo.as_str())
    .bind(id.to_hex())
    .bind(column(size, "size")?)
    .execute(&mut **tx)
    .await
    .map_err(db)?
    .rows_affected();
    Ok(inserted == 1)
}

/// Refuses a new upload that takes the unreferenced uploads past `cap`.
async fn check_unreferenced(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    size: u64,
    cap: u64,
) -> Result<()> {
    // The total of unnamed rows is never below the exact figure, so most uploads need no sum.
    if object_record::totals(&mut **tx, repo).await?.unnamed <= cap {
        return Ok(());
    }
    let used = unreferenced(&mut **tx, repo).await?;
    if used > cap {
        return Err(PynError::StorageLimitReached {
            owner: repo.to_string(),
            limit: cap,
            used: used.saturating_sub(size),
        });
    }
    Ok(())
}

/// What a storage limit counts across the repositories of `owners`: named content and LFS objects, each piece once.
async fn owners_used(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owners: &[UserId],
) -> Result<u64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(s.named_bytes + s.lfs_bytes), 0)::bigint FROM repo_storage s
         JOIN repositories p ON p.id = s.repo WHERE p.owner = ANY($1)",
    )
    .bind(
        owners
            .iter()
            .map(|o| o.as_str().to_string())
            .collect::<Vec<_>>(),
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    stored(n, "stored bytes")
}

async fn owner_used(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, owner: &UserId) -> Result<u64> {
    owners_used(tx, std::slice::from_ref(owner)).await
}

async fn repo_used(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, repo: &RepoId) -> Result<u64> {
    let totals = object_record::totals(&mut **tx, repo).await?;
    Ok(totals.named.saturating_add(totals.lfs))
}

/// The advisory key membership changes hold exclusively and capped writes of grouped owners hold shared, so an
/// owner's group cannot change while a write that read it is in flight.
pub(crate) const MEMBERSHIP_LOCK: &str = "pyn:storage-membership";

/// For an owner a write saw in a resource owner (`hint`): holds membership still, reads the owner's group and its
/// members in this transaction and takes the group's lock. `None` when the owner is in no group now or the group has
/// no limit. A hint naming a group this database has no row for is used as given, for a caller that keeps its own
/// membership; the server's groups always exist here.
async fn lock_group_storage(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: &UserId,
    hint: Option<&pyn_core::GroupCap>,
) -> Result<Option<pyn_core::GroupCap>> {
    let Some(hint) = hint else {
        return Ok(None);
    };
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(MEMBERSHIP_LOCK)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    let row = sqlx::query(
        "SELECT g.id, g.name, g.max_storage_bytes FROM resource_owner_members m
         JOIN resource_owners g ON g.id = m.resource_owner WHERE m.owner = $1",
    )
    .bind(owner.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some(row) = row else {
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM resource_owners WHERE id = $1)")
                .bind(&hint.id)
                .fetch_one(&mut **tx)
                .await
                .map_err(db)?;
        if known {
            return Ok(None);
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("pyn:storage-group:{}", hint.id))
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        return Ok(Some(hint.clone()));
    };
    let id: String = row.get("id");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("pyn:storage-group:{id}"))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    let Some(max_bytes) = row
        .get::<Option<i64>, _>("max_storage_bytes")
        .map(|n| stored::<_, u64>(n, "max_storage_bytes"))
        .transpose()?
    else {
        return Ok(None);
    };
    let owners: Vec<String> = sqlx::query_scalar(
        "SELECT owner FROM resource_owner_members WHERE resource_owner = $1 ORDER BY owner",
    )
    .bind(&id)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    Ok(Some(pyn_core::GroupCap {
        id,
        name: row.get("name"),
        max_bytes,
        owners: owners.into_iter().map(UserId::new).collect(),
    }))
}

/// Serializes capped writes of the owner, and of its whole resource owner, so the usage reads cannot go
/// stale; returns the group as read under the lock. The group lock comes first, then the owner's, everywhere.
async fn lock_storage(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    cap: &StorageCap,
) -> Result<Option<pyn_core::GroupCap>> {
    let group = lock_group_storage(tx, &cap.owner, cap.group.as_ref()).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("pyn:storage:{}", cap.owner))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(group)
}

/// Takes the storage lock for the end of the transaction and refuses a write that added `added` counted bytes and
/// left a total over a cap. Runs after the totals are written.
async fn check_storage(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    cap: &StorageCap,
    added: u64,
) -> Result<()> {
    if added == 0 {
        return Ok(());
    }
    let group = lock_storage(tx, cap).await?;
    if let Some(max) = cap.max_bytes {
        let total = owner_used(tx, &cap.owner).await?;
        if total > max {
            return Err(PynError::StorageLimitReached {
                owner: cap.owner.to_string(),
                limit: max,
                used: total.saturating_sub(added),
            });
        }
    }
    if let Some(group) = &group {
        let total = owners_used(tx, &group.owners).await?;
        if total > group.max_bytes {
            return Err(group.refusal(total.saturating_sub(added)));
        }
    }
    if let Some(max) = cap.repo_max_bytes {
        let total = repo_used(tx, repo).await?;
        if total > max {
            return Err(PynError::RepoStorageLimitReached {
                repository: cap.repository.clone(),
                limit: max,
                used: total.saturating_sub(added),
            });
        }
    }
    Ok(())
}

fn branch_from(row: &PgRow) -> Result<Branch> {
    Ok(Branch {
        name: row.get("name"),
        head: row
            .get::<Option<String>, _>("head")
            .map(|h| object_id(&h, "branch head"))
            .transpose()?,
        default: row.get("is_default"),
        created_at: row.get("created_at"),
        created_by: UserId::new(row.get::<String, _>("created_by")),
    })
}

fn tag_from(row: &PgRow) -> Result<Tag> {
    Ok(Tag {
        name: row.get("name"),
        commit: object_id(&row.get::<String, _>("commit_id"), "tag commit")?,
        message: row.get("message"),
        created_at: row.get("created_at"),
        created_by: UserId::new(row.get::<String, _>("created_by")),
    })
}

/// The default branch's name; `main` for a repository with none stored.
async fn default_name(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
) -> Result<String> {
    let name: Option<String> =
        sqlx::query_scalar("SELECT name FROM branches WHERE repo = $1 AND is_default")
            .bind(repo.as_str())
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
    Ok(name.unwrap_or_else(|| DEFAULT_BRANCH.to_string()))
}

/// Holds off the repository's commits (`next_commit` takes the same row) until `tx` ends, without numbering one.
async fn hold_commits(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, repo: &RepoId) -> Result<()> {
    sqlx::query(
        "INSERT INTO repo_commits (repo, last) VALUES ($1, 0)
         ON CONFLICT (repo) DO UPDATE SET last = repo_commits.last",
    )
    .bind(repo.as_str())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Moves the default flag to `to`, under `hold_commits`; see `MetadataStore::update_repo`.
async fn set_default_branch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    to: &str,
    checked: &[ObjectId],
) -> Result<()> {
    let rows: Vec<(String, Option<String>, bool)> =
        sqlx::query_as("SELECT name, head, is_default FROM branches WHERE repo = $1 FOR UPDATE")
            .bind(repo.as_str())
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?;
    let (current, head) = rows
        .iter()
        .find(|(_, _, default)| *default)
        .map(|(name, head, _)| (name.as_str(), head.as_deref()))
        .ok_or_else(|| PynError::BranchNotFound(to.to_string()))?;
    if current == to {
        return Ok(());
    }
    let checked: HashSet<String> = checked.iter().map(ObjectId::to_hex).collect();
    if rows
        .iter()
        .filter_map(|(_, head, _)| head.as_ref())
        .any(|head| !checked.contains(head))
    {
        return Err(PynError::PolicyChanged);
    }
    if !rows.iter().any(|(name, _, _)| name == to) {
        if head.is_some() || rows.len() > 1 {
            return Err(PynError::BranchNotFound(to.to_string()));
        }
        sqlx::query("UPDATE branches SET name = $2 WHERE repo = $1 AND is_default")
            .bind(repo.as_str())
            .bind(to)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        return Ok(());
    }
    if policy_pointer(tx, repo, current).await? != policy_pointer(tx, repo, to).await? {
        return Err(PynError::DefaultBranchPolicy {
            target: to.to_string(),
            current: current.to_string(),
            stale: None,
        });
    }
    let drop_or_demote = match head {
        None => "DELETE FROM branches WHERE repo = $1 AND name = $2",
        Some(_) => "UPDATE branches SET is_default = false WHERE repo = $1 AND name = $2",
    };
    for (sql, name) in [
        (drop_or_demote, current),
        (
            "UPDATE branches SET is_default = true WHERE repo = $1 AND name = $2",
            to,
        ),
    ] {
        sqlx::query(sql)
            .bind(repo.as_str())
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    if head.is_none() {
        listing::forget_author_record(tx, repo, current).await?;
    }
    Ok(())
}

/// A repository written to without being registered still has its default branch.
async fn ensure_default_branch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    by: &UserId,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO branches (repo, name, head, is_default, created_at, created_by)
         VALUES ($1, $2, NULL, true, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(repo.as_str())
    .bind(DEFAULT_BRANCH)
    .bind(now)
    .bind(by.as_str())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// The commit that made the policy file at the head of `branch`; `None` without a branch, a head or the file.
async fn policy_pointer(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    branch: &str,
) -> Result<Option<ObjectId>> {
    let head: Option<Option<String>> =
        sqlx::query_scalar("SELECT head FROM branches WHERE repo = $1 AND name = $2")
            .bind(repo.as_str())
            .bind(branch)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
    match head.flatten() {
        Some(head) => policy_at(tx, repo, &object_id(&head, "branch head")?).await,
        None => Ok(None),
    }
}

/// The commit that made the policy file at `commit`: the one the commit's row keeps (migration 0132), or a walk of
/// its first-parent chain for a row not filled in yet.
async fn policy_at(
    conn: &mut sqlx::PgConnection,
    repo: &RepoId,
    commit: &ObjectId,
) -> Result<Option<ObjectId>> {
    let kept: Option<Option<String>> =
        sqlx::query_scalar("SELECT policy_commit FROM commits WHERE repo = $1 AND id = $2")
            .bind(repo.as_str())
            .bind(commit.to_hex())
            .fetch_optional(&mut *conn)
            .await
            .map_err(db)?;
    let made = match kept.flatten() {
        Some(made) => Some(made),
        None => {
            let only = [POLICY_PATH.to_string()];
            let found = pointers(&mut *conn, repo, commit, Some(&only)).await?;
            match found.into_iter().next() {
                Some((_, id)) => sqlx::query_scalar(
                    "SELECT commit_id FROM revisions WHERE repo = $1 AND path = $2 AND id = $3",
                )
                .bind(repo.as_str())
                .bind(POLICY_PATH)
                .bind(id)
                .fetch_optional(&mut *conn)
                .await
                .map_err(db)?,
                None => None,
            }
        }
    };
    made.filter(|m| !m.is_empty())
        .map(|m| object_id(&m, "policy commit"))
        .transpose()
}

/// Records the policy made by `commit` as applied; one stored earlier never replaces it.
async fn mark_applied(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    commit: &ObjectId,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO applied_policies (repo, commit_id) VALUES ($1, $2)
         ON CONFLICT (repo) DO UPDATE SET commit_id = EXCLUDED.commit_id
         WHERE COALESCE(
             (SELECT seq FROM commits WHERE repo = $1 AND id = applied_policies.commit_id)
             < (SELECT seq FROM commits WHERE repo = $1 AND id = $2), true)",
    )
    .bind(repo.as_str())
    .bind(commit.to_hex())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// The review rule and, for pull request `pull`, its review counts, as a write's guard compares them.
async fn review_stamp(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    pull: Option<u64>,
) -> Result<ReviewStamp> {
    let row = sqlx::query(
        "SELECT required_approvals, dismiss_stale_approvals, block_on_requested_changes
         FROM pull_review_rules WHERE repo = $1",
    )
    .bind(repo.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let rule = match row {
        Some(r) => ReviewRule {
            required_approvals: stored(
                r.get::<i32, _>("required_approvals"),
                "required_approvals",
            )?,
            dismiss_stale_approvals: r.get("dismiss_stale_approvals"),
            block_on_requested_changes: r.get("block_on_requested_changes"),
        },
        None => ReviewRule::default(),
    };
    let pull = match pull {
        Some(number) => {
            let r = sqlx::query(
                "SELECT count(*) AS reviews, count(dismissed_at) AS dismissed FROM pull_reviews
                 WHERE repo = $1 AND number = $2",
            )
            .bind(repo.as_str())
            .bind(column(number, "pull request number")?)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
            Some(PullReviews {
                number,
                reviews: stored(r.get::<i64, _>("reviews"), "review count")?,
                dismissed: stored(r.get::<i64, _>("dismissed"), "review count")?,
            })
        }
        None => None,
    };
    Ok(ReviewStamp { rule, pull })
}

/// Keeps the commit that made the policy file on a commit's row: from the commit's own pointer, else its first parent's
/// ('' for a root, for no file); NULL while the parent's is unknown.
const KEEP_POLICY: &str = "
    UPDATE commits c SET policy_commit = COALESCE(
        (SELECT r.commit_id FROM commit_pointers p
         JOIN revisions r ON r.repo = p.repo AND r.path = p.path AND r.id = p.revision
         WHERE p.repo = $1 AND p.commit_id = $2 AND p.path = $3),
        CASE WHEN c.parent IS NULL THEN ''
             ELSE (SELECT f.policy_commit FROM commits f WHERE f.repo = $1 AND f.id = c.parent) END)
    WHERE c.repo = $1 AND c.id = $2";

async fn keep_policy(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    commit: &ObjectId,
) -> Result<()> {
    sqlx::query(KEEP_POLICY)
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .bind(POLICY_PATH)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Fills in the kept policy pointer of every commit still without one, oldest first.
pub(crate) async fn backfill_policy(pool: &PgPool) -> Result<u64> {
    let mut tx = pool.begin().await.map_err(db)?;
    let rows =
        sqlx::query("SELECT repo, id FROM commits WHERE policy_commit IS NULL ORDER BY repo, seq")
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
    for row in &rows {
        sqlx::query(KEEP_POLICY)
            .bind(row.get::<String, _>("repo"))
            .bind(row.get::<String, _>("id"))
            .bind(POLICY_PATH)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    Ok(rows.len() as u64)
}

/// `StaleBase` unless the path's pointer at the head of `base.branch` is `base.head`. Share-locks the row every commit
/// to the repository takes first (`next_commit`), so no commit can move the pointer until `tx` ends.
async fn lock_base_holds(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    path: &RepoPath,
    base: LockBase<'_>,
) -> Result<()> {
    sqlx::query("SELECT last FROM repo_commits WHERE repo = $1 FOR SHARE")
        .bind(repo.as_str())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    let head: Option<Option<String>> =
        sqlx::query_scalar("SELECT head FROM branches WHERE repo = $1 AND name = $2")
            .bind(repo.as_str())
            .bind(base.branch)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
    let head = match head {
        Some(head) => head,
        None if default_name(tx, repo).await? == base.branch => None,
        None => return Err(PynError::BranchNotFound(base.branch.to_string())),
    };
    let actual = match head {
        Some(h) => {
            let only = [path.as_str().to_string()];
            let found = pointers(tx, repo, &object_id(&h, "branch head")?, Some(&only)).await?;
            found
                .into_iter()
                .next()
                .map(|(_, id)| stored(id, "revision id").map(RevisionId))
                .transpose()?
        }
        None => None,
    };
    if actual != base.head {
        return Err(PynError::StaleBase {
            path: path.clone(),
            expected: base.head,
            actual,
        });
    }
    Ok(())
}

async fn commit_known(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    id: &ObjectId,
) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM commits WHERE repo = $1 AND id = $2)")
        .bind(repo.as_str())
        .bind(id.to_hex())
        .fetch_one(&mut **tx)
        .await
        .map_err(db)
}

async fn is_ancestor_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    ancestor: &ObjectId,
    descendant: &ObjectId,
) -> Result<bool> {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "{ANCESTORS_DOWN_TO} SELECT EXISTS (SELECT 1 FROM anc WHERE id = ANY($3))"
    )))
    .bind(descendant.to_hex())
    .bind(repo.as_str())
    .bind(vec![ancestor.to_hex()])
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

/// Tries a deadlocked step makes before it gives up (an old server's writer may be the other party).
pub(crate) const DEADLOCK_RETRIES: u32 = 5;

pub(crate) fn is_deadlock(e: &PynError) -> bool {
    matches!(e, PynError::Storage(m) if m.contains("deadlock detected"))
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.code().as_deref() == Some(UNIQUE_VIOLATION))
}

impl PgMetadataStore {
    /// The revisions of the given commits, ordered by path.
    /// The commits of `rows`, each with the revisions it made.
    async fn with_revisions(&self, repo: &RepoId, rows: &[PgRow]) -> Result<Vec<Commit>> {
        let mut commits = rows.iter().map(commit_from).collect::<Result<Vec<_>>>()?;
        let ids: Vec<String> = commits.iter().map(|c| c.id.to_hex()).collect();
        let mut revisions = self.revisions_of(repo, &ids).await?;
        for c in &mut commits {
            let (mine, rest): (Vec<_>, Vec<_>) =
                revisions.into_iter().partition(|r| r.commit == c.id);
            c.revisions = mine;
            revisions = rest;
        }
        Ok(commits)
    }

    async fn revisions_of(&self, repo: &RepoId, commits: &[String]) -> Result<Vec<Revision>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM {REVISIONS} WHERE repo = $1 AND commit_id = ANY($2)
             ORDER BY commit_no DESC, path COLLATE \"C\""
        )))
        .bind(repo.as_str())
        .bind(commits)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    /// Connects and applies migrations, creating the database first when `create_database` is set.
    pub async fn connect(url: &str, create_database: bool) -> Result<Self> {
        Self::connect_with(url, create_database, PoolSettings::default()).await
    }

    /// As `connect`, with the serving pool sized and bounded by `settings`. Migrations and backfills run first on a
    /// pool of their own that has no statement timeout.
    pub async fn connect_with(
        url: &str,
        create_database: bool,
        settings: PoolSettings,
    ) -> Result<Self> {
        let url = &tls::secured_url(url, settings.tls).await?;
        if create_database && !Postgres::database_exists(url).await.map_err(db)? {
            // Another copy starting at the same time may create it first.
            if let Err(e) = Postgres::create_database(url).await
                && !Postgres::database_exists(url).await.map_err(db)?
            {
                return Err(db(e));
            }
        }
        let setup = PgPoolOptions::new()
            .max_connections(1)
            .connect(url)
            .await
            .map_err(db)?;
        Self::prepare(&setup).await?;
        setup.close().await;
        let pool = pool_options(&settings, settings.max_connections.max(1))
            .acquire_timeout(settings.acquire_timeout)
            .connect(url)
            .await
            .map_err(db)?;
        let mut store = Self::with_pool(pool);
        if settings.background_connections > 0 {
            // No request waits on background work, so it may queue longer for a connection.
            let background = pool_options(&settings, settings.background_connections)
                .acquire_timeout(settings.acquire_timeout.max(BACKGROUND_ACQUIRE_TIMEOUT))
                .connect_lazy(url)
                .map_err(db)?;
            store.pool.background = Some(background);
        }
        Ok(store)
    }

    /// Makes new revisions number above the current time, after a restore the marker cannot show.
    pub async fn raise_revision_floor(&self) -> Result<i64> {
        numbers::raise_floor(self.pool()).await
    }

    /// The pool of the current workload, for host tooling and tests.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The serving pool and, when there is one, the background pool.
    pub fn pool_usage(&self) -> Vec<PoolUsage> {
        let usage = |name, pool: &PgPool| PoolUsage {
            name,
            open: pool.size(),
            idle: u32::try_from(pool.num_idle()).unwrap_or(u32::MAX),
            max: pool.options().get_max_connections(),
        };
        let mut pools = vec![usage("serving", &self.pool.serving)];
        if let Some(background) = &self.pool.background {
            pools.push(usage("background", background));
        }
        pools
    }

    pub fn scratch_schema(&self) -> Option<&str> {
        self.scratch_schema.as_deref()
    }

    pub async fn from_pool(pool: PgPool) -> Result<Self> {
        Self::prepare(&pool).await?;
        Ok(Self::with_pool(pool))
    }

    async fn prepare(pool: &PgPool) -> Result<()> {
        migrate::run(pool).await?;
        hashing::backfill(pool).await?;
        counts::backfill(pool).await?;
        backfill_policy(pool).await?;
        folds::backfill(pool).await?;
        Ok(())
    }

    fn with_pool(pool: PgPool) -> Self {
        Self {
            pool: pools::Pools {
                serving: pool,
                background: None,
            },
            scratch_schema: None,
            scratch_url: None,
            time: TimeSource::Database,
        }
    }

    /// Selects the clock for lease and rate-limit comparisons.
    pub fn with_time_source(mut self, time: TimeSource) -> Self {
        self.time = time;
        self
    }

    async fn queue_checkins(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        events: Option<LockEventBuilder<'_>>,
        released: &[Lock],
    ) -> Result<()> {
        let Some(build) = events else {
            return Ok(());
        };
        let drafts = released
            .iter()
            .map(|l| build(LockChange::CheckedIn(l)))
            .collect::<Result<Vec<_>>>()?;
        self.queue_events(tx, &drafts).await
    }

    /// Releases the live locks `guard` frees; the caller queues their events.
    async fn free_locks(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        repo: &RepoId,
        guard: &WriteGuard,
        now: DateTime<Utc>,
    ) -> Result<Vec<Lock>> {
        let rows = sqlx::query(
            "SELECT path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE repo = $1 AND expires_at > COALESCE($2, clock_timestamp()) ORDER BY path COLLATE \"C\" FOR UPDATE",
        )
        .bind(repo.as_str())
        .bind(self.bound_now(now))
        .fetch_all(&mut **tx)
        .await
        .map_err(db)?;
        let mut freed = Vec::new();
        for row in &rows {
            let lock = lock_from(row)?;
            if !guard.frees(&lock.path) {
                continue;
            }
            delete_lock(tx, repo, lock.path.as_str()).await?;
            freed.push(lock);
        }
        Ok(freed)
    }

    /// Queues the creation, deletion or rename of a branch in `tx`.
    async fn queue_branch(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        events: Option<LockEventBuilder<'_>>,
        kind: BranchAction,
        branch: &str,
        previous_name: Option<&str>,
        head: Option<&ObjectId>,
    ) -> Result<()> {
        let Some(build) = events else {
            return Ok(());
        };
        let change = BranchEvent {
            kind,
            branch,
            previous_name,
            head,
        };
        let draft = build(LockChange::Branch(change))?;
        self.queue_events(tx, &[draft]).await
    }

    /// Queues the branch move in `tx`, like the lock events of the same change.
    #[allow(clippy::too_many_arguments)]
    async fn queue_moved(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        events: Option<LockEventBuilder<'_>>,
        repo: &RepoId,
        branch: &str,
        kind: RevisionKind,
        previous: Option<&ObjectId>,
        head: &ObjectId,
    ) -> Result<()> {
        let Some(build) = events else {
            return Ok(());
        };
        if previous == Some(head) {
            return Ok(());
        }
        let moved = BranchMove {
            branch,
            kind,
            previous,
            head,
        };
        let mut drafts = vec![build(LockChange::BranchMoved(moved))?];
        let default: Option<bool> =
            sqlx::query_scalar("SELECT is_default FROM branches WHERE repo = $1 AND name = $2")
                .bind(repo.as_str())
                .bind(branch)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db)?;
        if default == Some(true) {
            let only = [POLICY_PATH.to_string()];
            let policy_at = async |tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, c: &ObjectId| {
                Ok::<_, PynError>(
                    pointers(tx, repo, c, Some(&only))
                        .await?
                        .into_iter()
                        .next()
                        .map(|(_, r)| r),
                )
            };
            let now = policy_at(tx, head).await?;
            let before = match previous {
                Some(p) => policy_at(tx, p).await?,
                None => None,
            };
            let removed = async |tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, revision: i64| {
                sqlx::query_scalar::<_, bool>(
                    "SELECT deleted FROM revisions WHERE repo = $1 AND path = $2 AND id = $3",
                )
                .bind(repo.as_str())
                .bind(POLICY_PATH)
                .bind(revision)
                .fetch_one(&mut **tx)
                .await
                .map_err(db)
            };
            // An import may bring a history that removed the file again, which changes no policy.
            if let Some(revision) = now
                && before != Some(revision)
                && !removed(tx, revision).await?
            {
                let moved = PolicyMove {
                    revision: stored(revision, "policy revision")?,
                    head,
                };
                drafts.push(build(LockChange::PolicyMoved(moved))?);
            }
        }
        self.queue_events(tx, &drafts).await
    }

    /// The `now` to bind for `COALESCE($n, now())`: `None` defers to the database.
    fn bound_now(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        (self.time == TimeSource::Caller).then_some(now)
    }

    /// `PolicyChanged` or `LockHeld` when the guard no longer holds; run once `tx` serializes the repository's writes and
    /// the write's own preconditions hold.
    async fn guard_holds(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        repo: &RepoId,
        branch: &str,
        guard: &WriteGuard,
        now: DateTime<Utc>,
    ) -> Result<()> {
        agents::agent_works(tx, repo, guard.writer(), self.bound_now(now)).await?;
        if guard.stamp().is_some() {
            let name = default_name(tx, repo).await?;
            let on_default = name == branch;
            let default = policy_pointer(tx, repo, &name).await?;
            let branch = if on_default {
                default
            } else {
                policy_pointer(tx, repo, branch).await?
            };
            guard.check_stamp(PolicyStamp {
                default,
                branch,
                on_default,
            })?;
        }
        if let Some(expected) = guard.review() {
            let actual = review_stamp(tx, repo, expected.pull.map(|p| p.number)).await?;
            guard.check_review(actual)?;
        }
        let mut keys: Vec<&str> = guard.fold_keys().collect();
        if keys.is_empty() {
            return Ok(());
        }
        let mut paths: Vec<&str> = guard.lock_checked().iter().map(RepoPath::as_str).collect();
        // An import writes far more paths than a repository has locks, so it reads them all.
        let every = guard.import();
        if every {
            (keys, paths) = (Vec::new(), Vec::new());
        }
        // `path` also matches a lock an older server wrote without a key.
        let rows = sqlx::query(
            "SELECT path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE repo = $1 AND ($7 OR fold_key = ANY($2) OR path = ANY($3))
               AND (owner <> $4 OR ($6 IS DISTINCT FROM '*' AND agent IS DISTINCT FROM $6)) AND expires_at > COALESCE($5, clock_timestamp())
             ORDER BY path COLLATE \"C\"",
        )
        .bind(repo.as_str())
        .bind(&keys)
        .bind(&paths)
        .bind(guard.writer().account().as_str())
        .bind(self.bound_now(now))
        .bind(agent_key(guard.writer()))
        .bind(every)
        .fetch_all(&mut **tx)
        .await
        .map_err(db)?;
        for r in rows {
            let lock = lock_from(&r)?;
            if guard.blocked_by(&lock.path) {
                return Err(guard.writer().refusal(&lock));
            }
        }
        Ok(())
    }

    /// Lease time inside `tx`: the database's clock, or `now`.
    async fn lease_now(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        now: DateTime<Utc>,
    ) -> Result<DateTime<Utc>> {
        if self.time == TimeSource::Caller {
            return Ok(now);
        }
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut **tx)
            .await
            .map_err(db)
    }

    /// For tests: an isolated schema in the target database, dropped when the store is dropped.
    pub async fn connect_in_scratch_schema(url: &str) -> Result<Self> {
        let n = SCHEMA_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let schema = format!("pyn_test_{:x}_{:x}_{n}", std::process::id(), nanos);

        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(url)
            .await
            .map_err(db)?;
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
            .execute(&admin)
            .await
            .map_err(db)?;
        admin.close().await;

        let search_path = format!("SET search_path TO \"{schema}\"");
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .after_connect(move |conn, _| {
                let stmt = search_path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(stmt)).execute(conn).await?;
                    Ok(())
                })
            })
            .connect(url)
            .await
            .map_err(db)?;
        let mut store = Self::from_pool(pool).await?;
        // The contract tests name owners that have no account; owner_keys.rs puts the keys back.
        for sql in [
            "ALTER TABLE repositories DROP CONSTRAINT repositories_owner_fk",
            "ALTER TABLE locks DROP CONSTRAINT locks_owner_fk",
        ] {
            sqlx::query(sql).execute(store.pool()).await.map_err(db)?;
        }
        // Likewise for rows naming a repository that was never created; repo_keys.rs checks the keys.
        for table in REPO_KEYED {
            sqlx::query(AssertSqlSafe(format!(
                "ALTER TABLE {table} DROP CONSTRAINT {table}_repo_fk"
            )))
            .execute(store.pool())
            .await
            .map_err(db)?;
        }
        store.scratch_schema = Some(schema);
        store.scratch_url = Some(url.to_string());
        store.time = TimeSource::Caller;
        Ok(store)
    }
}

/// Tables whose `repo` column keys to `repositories` (`<table>_repo_fk`).
pub const REPO_KEYED: [&str; 21] = [
    "locks",
    "revisions",
    "path_keys",
    "repo_commits",
    "commits",
    "commit_pointers",
    "commit_lines",
    "branches",
    "trees",
    "repo_objects",
    "lfs_objects",
    "pull_requests",
    "repo_sequences",
    "issues",
    "issue_comments",
    "issue_events",
    "labels",
    "item_labels",
    "item_assignees",
    "issue_settings",
    "milestones",
];

fn seconds(d: chrono::Duration) -> f64 {
    d.num_milliseconds() as f64 / 1000.0
}

impl Drop for PgMetadataStore {
    fn drop(&mut self) {
        let (Some(schema), Some(url)) = (self.scratch_schema.take(), self.scratch_url.take())
        else {
            return;
        };
        // Own thread, runtime and connection: the last store handle can drop on a worker of a runtime that is
        // shutting down, where waiting on that runtime's pool never completes.
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                use sqlx::Connection;
                if let Ok(mut conn) = sqlx::PgConnection::connect(&url).await {
                    let _ = sqlx::query(AssertSqlSafe(format!("DROP SCHEMA \"{schema}\" CASCADE")))
                        .execute(&mut conn)
                        .await;
                }
            });
        })
        .join();
    }
}

impl PgMetadataStore {
    /// Commits reachable from `tip` (every commit when `None`) in `git log` order.
    async fn log_order(&self, repo: &RepoId, tip: Option<&ObjectId>) -> Result<Vec<ObjectId>> {
        Ok(self.log_walk(repo, tip).await?.0)
    }

    /// `log_order` and the committer time and parents of each commit in it.
    async fn log_walk(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
    ) -> Result<(Vec<ObjectId>, Nodes)> {
        let (nodes, kept) = log_page::read_all(&self.pool, repo, tip).await?;
        // A commit not indexed yet has no time kept, so all are worked out here, to the same values.
        let times = match kept {
            Some(times) => times,
            None => corrected_times(&nodes),
        };
        let timed: Vec<LogNode> = nodes
            .iter()
            .map(|(id, t, p)| (*id, times.get(id).copied().unwrap_or(*t), p.clone()))
            .collect();
        let order = log_order(&timed, tip);
        let nodes = nodes.into_iter().map(|(id, t, p)| (id, (t, p))).collect();
        Ok((order, nodes))
    }

    /// A path's log from the last-change index, plus the commits holding an exclusive revision of it; `None` when the
    /// index does not cover the history.
    async fn commits_by_index(
        &self,
        repo: &RepoId,
        (order, nodes): (&[ObjectId], &Nodes),
        (tip, before): (&ObjectId, Option<&ObjectId>),
        (path, out): (&str, &tree_index::Left),
        filter: &CommitFilter,
        limit: usize,
    ) -> Result<Option<Vec<Commit>>> {
        let exclusive: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT commit_id FROM revisions
             WHERE repo = $1 AND mode = 'exclusive' AND (path = $2 OR starts_with(path, $2 || '/'))",
        )
        .bind(repo.as_str())
        .bind(path)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let extra = exclusive
            .iter()
            .map(|c| object_id(c, "commit"))
            .collect::<Result<Vec<_>>>()?;
        let skip = order.len() - after_cursor(order, before).len();
        let Some(mut walk) = tree_index::PathWalk::new(
            &self.pool,
            repo,
            (order, nodes),
            (tip, skip),
            path,
            (&extra, out),
        )
        .await?
        else {
            return Ok(None);
        };
        let narrowed = CommitFilter {
            path: None,
            exclude: None,
            ..filter.clone()
        };
        let mut out: Vec<Commit> = Vec::new();
        loop {
            let want = limit.max(20);
            let Some(found) = walk.next(want).await? else {
                return Ok(None);
            };
            out.extend(self.commits_in_order(repo, &found, Some(&narrowed)).await?);
            if out.len() >= limit || found.len() < want {
                out.truncate(limit);
                return Ok(Some(out));
            }
        }
    }

    /// The first `limit` matches after `before`, ordering the whole history of `tip`.
    async fn commits_in_log(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&ObjectId>,
        filter: &CommitFilter,
        limit: usize,
    ) -> Result<Vec<Commit>> {
        let (order, nodes) = self.log_walk(repo, tip).await?;
        let left = match &filter.exclude {
            Some(x) => tree_index::Left {
                nodes: self.log_walk(repo, Some(x)).await?.1,
                bottom: Some(*x),
            },
            None => tree_index::Left::default(),
        };
        if let (Some(path), Some(tip)) = (&filter.path, tip)
            && let Some(found) = self
                .commits_by_index(
                    repo,
                    (&order, &nodes),
                    (tip, before),
                    (path.as_str(), &left),
                    filter,
                    limit,
                )
                .await?
        {
            return Ok(found);
        }
        let mut out: Vec<Commit> = Vec::new();
        for chunk in after_cursor(&order, before).chunks(LOG_CHUNK) {
            let ids: Vec<String> = chunk
                .iter()
                .filter(|id| !left.nodes.contains_key(id))
                .map(ObjectId::to_hex)
                .collect();
            out.extend(self.commits_in_order(repo, &ids, Some(filter)).await?);
            if out.len() >= limit {
                break;
            }
        }
        out.truncate(limit);
        Ok(out)
    }

    /// The commits among `ids` that pass `filter` but for `exclude`, which the caller applies; in the order of `ids`.
    async fn commits_in_order(
        &self,
        repo: &RepoId,
        ids: &[String],
        filter: Option<&CommitFilter>,
    ) -> Result<Vec<Commit>> {
        let default = CommitFilter::default();
        let f = filter.unwrap_or(&default);
        let mut rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {COMMIT_COLUMNS} FROM commits
             WHERE repo = $1 AND id = ANY($2)
               AND ($3::text IS NULL OR strpos(lower(author_name), $3) > 0 OR strpos(lower(author_email), $3) > 0)
               AND ($4::timestamptz IS NULL OR authored_at >= $4)
               AND ($5::timestamptz IS NULL OR authored_at <= $5)
               AND ($6::text IS NULL OR strpos(lower(message), $6) > 0)
               AND ($7::text IS NULL OR EXISTS (
                   SELECT 1 FROM revisions r WHERE r.repo = $1 AND r.commit_id = commits.id
                       AND (r.path = $7 OR starts_with(r.path, $7 || '/'))))"
        )))
        .bind(repo.as_str())
        .bind(ids)
        .bind(f.author.as_deref().map(str::to_lowercase))
        .bind(f.since)
        .bind(f.until)
        .bind(f.grep.as_deref().map(str::to_lowercase))
        .bind(f.path.as_ref().map(|p| p.as_str().to_string()))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let pos: HashMap<&str, usize> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        rows.sort_by_key(|r| pos.get(r.get::<String, _>("id").as_str()).copied());
        self.with_revisions(repo, &rows).await
    }
}

#[async_trait]
impl MetadataStore for PgMetadataStore {
    async fn acquire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &Claimant,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        max_locks: u32,
        max_hold: Option<chrono::Duration>,
        base: Option<LockBase<'_>>,
        take_over: bool,
        events: Option<LockEventBuilder<'_>>,
        audit: Option<&LockAudit>,
    ) -> Result<LockGrant> {
        // The WHERE clause makes the upsert a no-op when a live lock belongs to another holder, unless $9 lets the
        // account replace one of its agents'.
        const UPSERT: &str = "
            INSERT INTO locks AS l (repo, path, owner, acquired_at, expires_at, fold_key, agent_token, agent_name, agent_since)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, CASE WHEN $7::text IS NOT NULL THEN $4::timestamptz END)
            ON CONFLICT (repo, path) DO UPDATE SET
                fold_key = EXCLUDED.fold_key,
                acquired_at = CASE WHEN l.owner = $3 AND l.agent IS NOT DISTINCT FROM $7 AND l.expires_at > $4
                                   THEN l.acquired_at ELSE EXCLUDED.acquired_at END,
                agent_since = CASE WHEN $7::text IS NULL THEN NULL
                                   WHEN l.owner = $3 AND l.agent IS NOT DISTINCT FROM $7 AND l.expires_at > $4
                                   THEN l.acquired_at ELSE EXCLUDED.acquired_at END,
                expiry_warned_for = CASE WHEN l.owner = $3 AND l.agent IS NOT DISTINCT FROM $7 AND l.expires_at > $4
                                         THEN l.expiry_warned_for END,
                owner = EXCLUDED.owner,
                agent_token = EXCLUDED.agent_token,
                agent_name = EXCLUDED.agent_name,
                expires_at = EXCLUDED.expires_at
            WHERE l.expires_at <= $4
               OR (l.owner = $3 AND (l.agent IS NOT DISTINCT FROM $7 OR ($9 AND $7::text IS NULL)))
            RETURNING path, owner, acquired_at, expires_at, agent, agent_name";

        let owner = who.account().as_str();
        for _ in 0..3 {
            let mut tx = self.pool.begin().await.map_err(db)?;
            hold_repo(&mut tx, repo).await?;
            if let Some(base) = base {
                lock_base_holds(&mut tx, repo, path, base).await?;
            }
            // Serializes the acquisitions of one path's spellings; always taken before the user's.
            let fold = pyn_object::fold_key(path.as_str());
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("pyn:fold:{}/{fold}", repo.as_str()))
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            // Serializes one account's acquisitions in a repository, its agents' included, so the count below cannot go stale.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("{}/{}", repo.as_str(), owner))
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            agents::agent_works(&mut tx, repo, who, self.bound_now(now)).await?;
            let lease = self.lease_now(&mut tx, now).await?;
            let expires_at = lease + (expires_at - now);
            let spelling = sqlx::query(
                "SELECT path, owner, acquired_at, expires_at, agent, agent_name FROM locks
                 WHERE repo = $1 AND fold_key = $2 AND path <> $3
                   AND (owner <> $4 OR ($6 IS DISTINCT FROM '*' AND agent IS DISTINCT FROM $6)) AND expires_at > $5
                 ORDER BY path COLLATE \"C\" LIMIT 1",
            )
            .bind(repo.as_str())
            .bind(&fold)
            .bind(path.as_str())
            .bind(owner)
            .bind(lease)
            .bind(agent_key(who))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
            if let Some(r) = spelling {
                return Err(who.refusal(&lock_from(&r)?));
            }
            // Row-locked so a concurrent takeover cannot change what the events describe.
            let current = sqlx::query(
                "SELECT path, owner, acquired_at, expires_at, agent, agent_name,
                        (SELECT t.expires_at FROM tokens t WHERE t.id = locks.agent) AS agent_until
                 FROM locks WHERE repo = $1 AND path = $2 FOR UPDATE",
            )
            .bind(repo.as_str())
            .bind(path.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
            .as_ref()
            .map(lock_from)
            .transpose()?;
            let live = current.as_ref().is_some_and(|l| l.expires_at > lease);
            // A renewal keeps the holder it finds, which an account with its agents ignored may not know.
            let found = current.as_ref().filter(|l| live && who.holds(l));
            let holder = found.map_or(who.holder(), |l| &l.holder);
            let taken_over = current
                .clone()
                .filter(|l| live && take_over && who.commands(l));
            let expires_at = match current.as_ref().filter(|l| live && who.holds(l)) {
                Some(held) => pyn_core::renewed_expiry(held, expires_at, max_hold),
                None => pyn_core::lease_end(lease, max_hold, who.until())
                    .map_or(expires_at, |end| expires_at.min(end)),
            };
            if !live {
                let held: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM locks WHERE repo = $1 AND owner = $2 AND expires_at > $3",
                )
                .bind(repo.as_str())
                .bind(owner)
                .bind(lease)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
                if held >= i64::from(max_locks) {
                    return Err(PynError::LockLimitReached { limit: max_locks });
                }
            }
            let row = sqlx::query(UPSERT)
                .bind(repo.as_str())
                .bind(path.as_str())
                .bind(owner)
                .bind(lease)
                .bind(expires_at)
                .bind(&fold)
                .bind(agent_of(holder))
                .bind(holder.agent_name())
                .bind(take_over && !who.is_veiled())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
            if let Some(row) = row {
                let lock = lock_from(&row)?;
                if let Some(build) = events {
                    let mut drafts = Vec::new();
                    if let Some(lapsed) = current.as_ref().filter(|l| l.expires_at <= lease) {
                        drafts.push(build(LockChange::Expired(lapsed))?);
                    }
                    if let Some(taken) = &taken_over {
                        drafts.push(build(LockChange::Released(taken))?);
                    }
                    if !live || taken_over.is_some() {
                        drafts.push(build(LockChange::Acquired(&lock))?);
                    }
                    self.queue_events(&mut tx, &drafts).await?;
                }
                if let Some(audit) = audit {
                    let mut entries = Vec::new();
                    if let Some(taken) = &taken_over {
                        entries.push(audit.entry(LockAuditChange::Displaced(taken)));
                    }
                    entries.push(audit.entry(LockAuditChange::Taken(&lock)));
                    audit::append(&mut tx, &audit.scope, entries).await?;
                }
                tx.commit().await.map_err(db)?;
                return Ok(LockGrant { lock, taken_over });
            }
            drop(tx);
            // Lost to a live lock; read it for the error. If it expired meanwhile, retry.
            if let Some(current) = self.get_lock(repo, path, now).await? {
                return Err(who.refusal(&current));
            }
        }
        Err(PynError::Storage("lock acquisition kept racing".into()))
    }

    async fn renew_locks(
        &self,
        repo: &RepoId,
        who: &Claimant,
        paths: Option<&[RepoPath]>,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        max_hold: Option<chrono::Duration>,
        audit: Option<&LockAudit>,
    ) -> Result<LeaseRenewal> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let lease = self.lease_now(&mut tx, now).await?;
        let expires_at = lease + (expires_at - now);
        let rows = match paths {
            Some(paths) => {
                let named: Vec<&str> = paths.iter().map(RepoPath::as_str).collect();
                sqlx::query(
                    "SELECT path, owner, acquired_at, expires_at, agent, agent_name,
                            (SELECT t.expires_at FROM tokens t WHERE t.id = locks.agent) AS agent_until
                     FROM locks WHERE repo = $1 AND path = ANY($2) ORDER BY path COLLATE \"C\" FOR UPDATE",
                )
                .bind(repo.as_str())
                .bind(named)
                .fetch_all(&mut *tx)
                .await
            }
            None => {
                sqlx::query(
                    "SELECT path, owner, acquired_at, expires_at, agent, agent_name,
                            (SELECT t.expires_at FROM tokens t WHERE t.id = locks.agent) AS agent_until
                     FROM locks WHERE repo = $1 AND owner = $2 AND ($4 = '*' OR agent IS NOT DISTINCT FROM $4) AND expires_at > $3
                     ORDER BY path COLLATE \"C\" FOR UPDATE",
                )
                .bind(repo.as_str())
                .bind(who.account().as_str())
                .bind(lease)
                .bind(agent_key(who))
                .fetch_all(&mut *tx)
                .await
            }
        }
        .map_err(db)?;
        let found = rows.iter().map(lock_from).collect::<Result<Vec<_>>>()?;
        let held = |l: &&Lock| who.holds(l) && l.expires_at > lease;
        if let Some(paths) = paths {
            for p in paths {
                let Some(l) = found.iter().find(|l| &l.path == p).filter(held) else {
                    return Err(PynError::NotLockHolder(p.clone()));
                };
                if let Some(until) = pyn_core::hold_reached(l, max_hold) {
                    return Err(PynError::LeaseLimitReached {
                        path: p.clone(),
                        until,
                    });
                }
            }
        }
        let mut renewal = LeaseRenewal::default();
        for mut lock in found.into_iter().filter(|l| held(&l)) {
            if pyn_core::hold_reached(&lock, max_hold).is_some() {
                renewal.at_limit.push(lock);
                continue;
            }
            lock.expires_at = pyn_core::renewed_expiry(&lock, expires_at, max_hold);
            sqlx::query("UPDATE locks SET expires_at = $3 WHERE repo = $1 AND path = $2")
                .bind(repo.as_str())
                .bind(lock.path.as_str())
                .bind(lock.expires_at)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            renewal.renewed.push(lock);
        }
        if let Some(audit) = audit {
            let entries = renewal
                .renewed
                .iter()
                .map(|l| audit.entry(LockAuditChange::Renewed(l)))
                .collect();
            audit::append(&mut tx, &audit.scope, entries).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(renewal)
    }

    async fn expiring_locks(
        &self,
        now: DateTime<Utc>,
        lead: chrono::Duration,
        limit: u32,
        except: &[RepoId],
    ) -> Result<Vec<(RepoId, Lock)>> {
        let rows = sqlx::query(
            "SELECT repo, path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE expires_at > COALESCE($1::timestamptz, now())
               AND expires_at <= COALESCE($1::timestamptz, now()) + make_interval(secs => $2)
               AND expiry_warned_for IS DISTINCT FROM expires_at
               AND repo <> ALL($4)
             ORDER BY expires_at LIMIT $3",
        )
        .bind(self.bound_now(now))
        .bind(seconds(lead))
        .bind(i64::from(limit))
        .bind(except.iter().map(RepoId::as_str).collect::<Vec<_>>())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| Ok((RepoId::new(r.get::<String, _>("repo")), lock_from(r)?)))
            .collect()
    }

    async fn count_expiring_locks_of(
        &self,
        holder: &Holder,
        repos: &[RepoId],
        now: DateTime<Utc>,
        lead: chrono::Duration,
    ) -> Result<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM locks
             WHERE owner = $1 AND ($5::text IS NULL OR agent = $5) AND repo = ANY($2)
               AND expires_at > COALESCE($3::timestamptz, now())
               AND expires_at <= COALESCE($3::timestamptz, now()) + make_interval(secs => $4)",
        )
        .bind(holder.account().as_str())
        .bind(repos.iter().map(RepoId::as_str).collect::<Vec<_>>())
        .bind(self.bound_now(now))
        .bind(seconds(lead))
        .bind(agent_of(holder))
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(n, "expiring locks")
    }

    async fn warn_expiring_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
        lead: chrono::Duration,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Option<Lock>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        // A concurrent claim re-checks the condition after the first commits, so exactly one returns the row.
        let row = sqlx::query(
            "UPDATE locks SET expiry_warned_for = expires_at
             WHERE repo = $1 AND path = $2
               AND expires_at > COALESCE($3::timestamptz, now())
               AND expires_at <= COALESCE($3::timestamptz, now()) + make_interval(secs => $4)
               AND expiry_warned_for IS DISTINCT FROM expires_at
             RETURNING path, owner, acquired_at, expires_at, agent, agent_name",
        )
        .bind(repo.as_str())
        .bind(path.as_str())
        .bind(self.bound_now(now))
        .bind(seconds(lead))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let lock = row.as_ref().map(lock_from).transpose()?;
        if let (Some(build), Some(lock)) = (events, &lock) {
            let draft = build(LockChange::Expiring(lock))?;
            self.queue_events(&mut tx, &[draft]).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(lock)
    }

    async fn release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &Claimant,
        now: DateTime<Utc>,
        events: Option<LockEventBuilder<'_>>,
        audit: Option<&LockAudit>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        // A person's release covers their agents' locks (`Claimant::may_release`); an agent's only its own.
        let row = sqlx::query(
            "DELETE FROM locks WHERE repo = $1 AND path = $2 AND owner = $3 AND ($5::text IS NULL OR agent = $5)
               AND expires_at > COALESCE($4, now())
             RETURNING path, owner, acquired_at, expires_at, agent, agent_name",
        )
        .bind(repo.as_str())
        .bind(path.as_str())
        .bind(who.account().as_str())
        .bind(self.bound_now(now))
        .bind(agent_of(who.holder()))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(row) = row else {
            return Err(PynError::NotLockHolder(path.clone()));
        };
        if let Some(build) = events {
            let draft = build(LockChange::Released(&lock_from(&row)?))?;
            self.queue_events(&mut tx, &[draft]).await?;
        }
        if let Some(audit) = audit {
            let entry = audit.entry(LockAuditChange::GaveUp(path));
            audit::append(&mut tx, &audit.scope, vec![entry]).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    async fn get_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
    ) -> Result<Option<Lock>> {
        let row = sqlx::query(
            "SELECT path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE repo = $1 AND path = $2 AND expires_at > COALESCE($3, now())",
        )
        .bind(repo.as_str())
        .bind(path.as_str())
        .bind(self.bound_now(now))
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(lock_from).transpose()
    }

    async fn lapsed_locks(
        &self,
        now: DateTime<Utc>,
        limit: u32,
        except: &[RepoId],
    ) -> Result<Vec<(RepoId, Lock)>> {
        let rows = sqlx::query(
            "SELECT repo, path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE expires_at <= COALESCE($1, now()) AND repo <> ALL($3) ORDER BY expires_at LIMIT $2",
        )
        .bind(self.bound_now(now))
        .bind(i64::from(limit))
        .bind(except.iter().map(RepoId::as_str).collect::<Vec<_>>())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| Ok((RepoId::new(r.get::<String, _>("repo")), lock_from(r)?)))
            .collect()
    }

    async fn remove_unregistered_lapsed_locks(
        &self,
        repo: &RepoId,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        // Locked by path bytewise, the order in which statements that take several locks of a repository cannot deadlock.
        let done = sqlx::query(
            "WITH gone AS MATERIALIZED (
                 SELECT path FROM locks
                 WHERE repo = $1 AND expires_at <= COALESCE($2, now())
                   AND NOT EXISTS (SELECT 1 FROM repositories WHERE id = $1)
                 ORDER BY path COLLATE \"C\" FOR UPDATE)
             DELETE FROM locks l USING gone g WHERE l.repo = $1 AND l.path = g.path",
        )
        .bind(repo.as_str())
        .bind(self.bound_now(now))
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected())
    }

    async fn expire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Option<Lock>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let row = sqlx::query(
            "DELETE FROM locks WHERE repo = $1 AND path = $2 AND expires_at <= COALESCE($3, now())
             RETURNING path, owner, acquired_at, expires_at, agent, agent_name",
        )
        .bind(repo.as_str())
        .bind(path.as_str())
        .bind(self.bound_now(now))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let lock = row.as_ref().map(lock_from).transpose()?;
        if let (Some(build), Some(lock)) = (events, &lock) {
            let draft = build(LockChange::Expired(lock))?;
            self.queue_events(&mut tx, &[draft]).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(lock)
    }

    async fn force_release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
        acquired: Option<DateTime<Utc>>,
        events: Option<LockEventBuilder<'_>>,
        audit: Option<&LockAudit>,
    ) -> Result<Option<Lock>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let row = sqlx::query(
            "DELETE FROM locks WHERE repo = $1 AND path = $2 AND expires_at > COALESCE($3, now())
                 AND ($4::timestamptz IS NULL OR acquired_at = $4)
             RETURNING path, owner, acquired_at, expires_at, agent, agent_name",
        )
        .bind(repo.as_str())
        .bind(path.as_str())
        .bind(self.bound_now(now))
        .bind(acquired)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let lock = row.as_ref().map(lock_from).transpose()?;
        if let (Some(build), Some(lock)) = (events, &lock) {
            let draft = build(LockChange::Forced(lock))?;
            self.queue_events(&mut tx, &[draft]).await?;
        }
        if let (Some(audit), Some(lock)) = (audit, &lock) {
            let entry = audit.entry(LockAuditChange::Forced(lock));
            audit::append(&mut tx, &audit.scope, vec![entry]).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(lock)
    }

    async fn list_locks(&self, repo: &RepoId, now: DateTime<Utc>) -> Result<Vec<Lock>> {
        let rows = sqlx::query(
            "SELECT path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE repo = $1 AND expires_at > COALESCE($2, now()) ORDER BY path",
        )
        .bind(repo.as_str())
        .bind(self.bound_now(now))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(lock_from).collect()
    }

    async fn list_locks_page(
        &self,
        repo: &RepoId,
        now: DateTime<Utc>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Lock>> {
        let rows = sqlx::query(
            "SELECT path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE repo = $1 AND expires_at > COALESCE($2, now())
               AND ($3::text IS NULL OR path COLLATE \"C\" > $3)
             ORDER BY path COLLATE \"C\" LIMIT $4",
        )
        .bind(repo.as_str())
        .bind(self.bound_now(now))
        .bind(after.map(RepoPath::as_str))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(lock_from).collect()
    }

    async fn count_locks(&self, repo: &RepoId, now: DateTime<Utc>) -> Result<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM locks WHERE repo = $1 AND expires_at > COALESCE($2, now())",
        )
        .bind(repo.as_str())
        .bind(self.bound_now(now))
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(n, "locks")
    }

    async fn list_lapsed_locks(&self, repo: &RepoId, now: DateTime<Utc>) -> Result<Vec<Lock>> {
        let rows = sqlx::query(
            "SELECT path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE repo = $1 AND expires_at <= COALESCE($2, now())
             ORDER BY path COLLATE \"C\"",
        )
        .bind(repo.as_str())
        .bind(self.bound_now(now))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(lock_from).collect()
    }

    async fn list_locks_of(
        &self,
        holder: &Holder,
        now: DateTime<Utc>,
    ) -> Result<Vec<(RepoId, Lock)>> {
        let rows = sqlx::query(
            "SELECT repo, path, owner, acquired_at, expires_at, agent, agent_name FROM locks
             WHERE owner = $1 AND ($3::text IS NULL OR agent = $3) AND expires_at > COALESCE($2, now())
             ORDER BY repo COLLATE \"C\", path COLLATE \"C\"",
        )
        .bind(holder.account().as_str())
        .bind(self.bound_now(now))
        .bind(agent_of(holder))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| Ok((RepoId::new(r.get::<String, _>("repo")), lock_from(r)?)))
            .collect()
    }

    async fn list_locks_in_namespace(
        &self,
        namespace: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<(RepoId, Lock)>> {
        let rows = sqlx::query(
            "SELECT l.repo, l.path, l.owner, l.acquired_at, l.expires_at, l.agent, l.agent_name FROM locks l
             JOIN repositories r ON r.id = l.repo
             WHERE r.owner = $1 AND l.expires_at > COALESCE($2, now())
             ORDER BY l.repo COLLATE \"C\", l.path COLLATE \"C\"",
        )
        .bind(namespace.as_str())
        .bind(self.bound_now(now))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| Ok((RepoId::new(r.get::<String, _>("repo")), lock_from(r)?)))
            .collect()
    }

    async fn head_revision(&self, repo: &RepoId, path: &RepoPath) -> Result<Option<Revision>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM {REVISIONS}
                 WHERE repo = $1 AND path = $2 ORDER BY id DESC LIMIT 1"
        )))
        .bind(repo.as_str())
        .bind(path.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(revision_from).transpose()
    }

    async fn commit_changeset_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<ChangesetItem>,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        events: Option<LockEventBuilder<'_>>,
        guard: &WriteGuard,
    ) -> Result<Vec<Revision>> {
        let Some(first) = items.first() else {
            return Ok(Vec::new());
        };
        let mut tx = self.pool.begin().await.map_err(db)?;
        let floor = numbers::revision_floor(&mut tx).await?;
        hold_repo(&mut tx, repo).await?;
        let seq = next_commit(&mut tx, repo).await?;
        if let Some(cap) = &cap {
            lock_storage(&mut tx, cap).await?;
        }
        if branch == DEFAULT_BRANCH {
            ensure_default_branch(&mut tx, repo, &first.revision.author, now).await?;
        }
        let head: Option<Option<String>> =
            sqlx::query_scalar("SELECT head FROM branches WHERE repo = $1 AND name = $2")
                .bind(repo.as_str())
                .bind(branch)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        let head = head
            .ok_or_else(|| PynError::BranchNotFound(branch.to_string()))?
            .map(|h| object_id(&h, "branch head"))
            .transpose()?;
        self.guard_holds(&mut tx, repo, branch, guard, now).await?;
        let paths: Vec<String> = items
            .iter()
            .map(|i| i.revision.path.as_str().to_string())
            .collect();
        let at_branch: HashMap<String, i64> = match &head {
            Some(h) => pointers(&mut tx, repo, h, Some(&paths))
                .await?
                .into_iter()
                .collect(),
            None => HashMap::new(),
        };
        let changes = items
            .iter()
            .map(|i| {
                let r = &i.revision;
                (r.path.clone(), (!r.deleted).then_some(r.content))
            })
            .collect();
        let mut known = Indexer::default();
        folds::check_spellings(&mut tx, repo, &mut known, head.as_ref(), None, changes).await?;
        let bases = [head.as_ref()];
        let now_at = self.bound_now(now);
        let unlocked = folds::may_land_unlocked(&mut tx, repo, &items, now_at, &bases).await?;
        let writer = items.iter().find_map(|i| i.lock_holder.clone());
        let added = object_record::name_objects(
            &mut tx,
            repo,
            &object_record::Named::of(items.iter().map(|i| &i.revision)),
            seq,
        )
        .await?;
        if let Some(cap) = &cap {
            check_storage(&mut tx, repo, cap, added).await?;
        }
        let draft = draft(&mut tx, repo, head.as_ref(), &items).await?;
        let written: Vec<RepoPath> = items.iter().map(|i| i.revision.path.clone()).collect();
        let mut out = Vec::with_capacity(items.len());
        let mut released = Vec::new();
        for item in items {
            let commit = (seq, draft.record.id);
            out.push(
                append_revision(
                    &mut tx,
                    repo,
                    item,
                    self.bound_now(now),
                    commit,
                    floor,
                    (head.as_ref(), &at_branch, &unlocked.paths),
                    &mut released,
                )
                .await?,
            );
        }
        if let Some(writer) = &writer {
            released
                .extend(release_spellings(&mut tx, repo, writer, &unlocked.covered, now_at).await?);
        }
        // After the stale checks, so a file replaced by a submodule reads as moved.
        if let Some(head) = &head {
            let root = known.tree_of(&mut tx, repo, head).await?;
            keeps_links(&mut tx, repo, root, &written).await?;
        }
        let by = guard.writer().account();
        let unnumbered = || out.iter().filter(|r| !r.numbered());
        let held = match &head {
            Some(head) => {
                let paths = unnumbered().map(|r| &r.path);
                tree_lookup::files_in(&mut tx, repo, &mut known, head, paths).await?
            }
            None => HashMap::new(),
        };
        // A file that is as it was keeps its number.
        let unchanged =
            |r: &Revision| !r.deleted && held.get(&r.path) == Some(&(r.content, r.file_mode));
        let changed = unnumbered().filter(|r| !unchanged(r)).map(|r| &r.path);
        let ended = versioned(&mut tx, repo, changed).await?;
        store_commit(&mut tx, repo, (seq, by), Some(branch), &draft, &out, &ended).await?;
        self.queue_checkins(&mut tx, events, &released).await?;
        self.queue_moved(
            &mut tx,
            events,
            repo,
            branch,
            RevisionKind::Checkin,
            head.as_ref(),
            &draft.record.id,
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(out)
    }

    async fn push_commits_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<PushedCommit>,
        pusher: &Claimant,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        events: Option<LockEventBuilder<'_>>,
        guard: &WriteGuard,
    ) -> Result<PushWritten> {
        if commits.is_empty() {
            return Ok(PushWritten::default());
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        let floor = numbers::revision_floor(&mut tx).await?;
        hold_repo(&mut tx, repo).await?;
        let import = guard.import();
        let mut seq = next_commit(&mut tx, repo).await?;
        let first_seq = seq;
        if let Some(cap) = cap.as_ref().filter(|_| !import) {
            lock_storage(&mut tx, cap).await?;
        }
        if import
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM commits WHERE repo = $1)",
            )
            .bind(repo.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?
        {
            return Err(PynError::NotFastForward(branch.to_string()));
        }
        if branch == DEFAULT_BRANCH {
            ensure_default_branch(&mut tx, repo, pusher.account(), now).await?;
        }
        let head: Option<Option<String>> =
            sqlx::query_scalar("SELECT head FROM branches WHERE repo = $1 AND name = $2")
                .bind(repo.as_str())
                .bind(branch)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        let created = head.is_none();
        if created {
            let inserted = sqlx::query(
                "INSERT INTO branches (repo, name, head, is_default, created_at, created_by)
                 VALUES ($1, $2, NULL, false, $3, $4)",
            )
            .bind(repo.as_str())
            .bind(branch)
            .bind(now)
            .bind(pusher.account().as_str())
            .execute(&mut *tx)
            .await;
            match inserted {
                Ok(_) => {}
                Err(e) if is_unique_violation(&e) => {
                    return Err(PynError::BranchExists(branch.to_string()));
                }
                Err(e) => return Err(db(e)),
            }
        }
        let head = head
            .flatten()
            .map(|h| object_id(&h, "branch head"))
            .transpose()?;
        let mut tip = head;
        if import {
            tip = import::link(&commits, branch, created)?;
        } else {
            let mut pushed = HashSet::new();
            let mut line = 0;
            for c in &commits {
                let first = c.record.parents.first().copied();
                if c.side {
                    let mut reachable = !c.record.parents.is_empty();
                    for p in &c.record.parents {
                        reachable &= pushed.contains(p) || commit_known(&mut tx, repo, p).await?;
                    }
                    if !reachable || commit_known(&mut tx, repo, &c.record.id).await? {
                        return Err(PynError::PushInvalid(format!(
                            "side commit {} does not build on the repository",
                            c.record.id
                        )));
                    }
                    pushed.insert(c.record.id);
                    continue;
                }
                let linked = match (line, head) {
                    (0, Some(h)) => match first {
                        Some(p) => p == h || is_ancestor_in(&mut tx, repo, &p, &h).await?,
                        None => false,
                    },
                    (0, None) if created => match first {
                        Some(p) => commit_known(&mut tx, repo, &p).await?,
                        None => !sqlx::query_scalar::<_, bool>(
                            "SELECT EXISTS (SELECT 1 FROM commits WHERE repo = $1)",
                        )
                        .bind(repo.as_str())
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(db)?,
                    },
                    (0, None) => first.is_none(),
                    _ => first == tip,
                };
                if !linked {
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
                for other in c.record.parents.iter().skip(1) {
                    if !pushed.contains(other) && !commit_known(&mut tx, repo, other).await? {
                        return Err(PynError::PushInvalid(format!(
                            "commit {} merges {other}, which is not in the repository",
                            c.record.id
                        )));
                    }
                }
                if c.known {
                    if let Some(h) = head
                        && is_ancestor_in(&mut tx, repo, &c.record.id, &h).await?
                    {
                        return Err(PynError::NotFastForward(branch.to_string()));
                    }
                } else if commit_known(&mut tx, repo, &c.record.id).await? {
                    return Err(PynError::PushInvalid(format!(
                        "commit {} is already in the repository",
                        c.record.id
                    )));
                }
                tip = Some(c.record.id);
                pushed.insert(c.record.id);
                line += 1;
            }
        }

        // Judged before the writes move the head; its verdict yields to not_fast_forward below, as in the memory store.
        let guarded = match self.guard_holds(&mut tx, repo, branch, guard, now).await {
            Err(e @ (PynError::PolicyChanged | PynError::LockHeld { .. })) => Err(e),
            other => {
                other?;
                Ok(())
            }
        };
        let named =
            object_record::Named::of(commits.iter().filter(|c| !c.known).flat_map(|c| &c.items));
        let mut last_use = BTreeMap::new();
        for (i, c) in commits.iter().enumerate() {
            for item in c
                .items
                .iter()
                .filter(|i| i.mode == Mode::Exclusive && !c.unlocked.contains(&i.path))
            {
                last_use.insert(item.path.clone(), i);
            }
        }
        // An import takes every live lock below.
        if !import {
            let named: Vec<&RepoPath> = last_use.keys().collect();
            folds::hold_locks(&mut tx, repo, pusher, &named).await?;
        }
        let wanted: Vec<&str> = match import {
            true => Vec::new(),
            false => last_use.keys().map(RepoPath::as_str).collect(),
        };
        let found = sqlx::query(
            "SELECT path, owner, acquired_at, expires_at, agent, agent_name
             FROM locks WHERE repo = $1 AND ($4 OR path = ANY($2)) AND expires_at > COALESCE($3, clock_timestamp())
             ORDER BY path COLLATE \"C\" FOR UPDATE",
        )
        .bind(repo.as_str())
        .bind(&wanted)
        .bind(self.bound_now(now))
        .bind(import)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let mut live_locks: HashMap<String, Lock> = HashMap::new();
        for row in &found {
            let lock = lock_from(row)?;
            live_locks.insert(lock.path.as_str().to_string(), lock);
        }
        let mut rows = Vec::with_capacity(last_use.len());
        for path in last_use.keys() {
            rows.push((path.clone(), live_locks.remove(path.as_str())));
        }
        let unlocked: Vec<&RepoPath> = rows
            .iter()
            .filter(|(_, lock)| lock.is_none())
            .map(|(path, _)| path)
            .collect();
        let mut changed = HashSet::new();
        if !unlocked.is_empty() && !import {
            let roots: Vec<ObjectId> = push_bases(&commits, head).into_iter().collect();
            let bases = folds::taken_keys(&mut tx, repo, &roots, unlocked.iter().copied()).await?;
            changed = changed_by_push(&commits, head, &bases);
        }
        let covered = folds::spellings_locked(
            &mut tx,
            repo,
            pusher,
            unlocked.iter().copied(),
            self.bound_now(now),
        )
        .await?;
        let mut held = HashSet::new();
        for (path, lock) in &rows {
            match lock {
                Some(lock) => {
                    if !pusher.holds(lock) {
                        return Err(pusher.refusal(lock));
                    }
                    held.insert(path.as_str().to_string());
                }
                None if !import
                    && changed.contains(path)
                    && !covered.contains(&fold_key(path.as_str())) =>
                {
                    return Err(PynError::LockRequired(path.clone()));
                }
                None => {}
            }
        }

        // An import reads no pointers, as there are none.
        let mut paths: Vec<String> = commits
            .iter()
            .filter(|_| !import)
            .flat_map(|c| {
                let adopted = c.adopted.iter().map(|r| r.path.as_str().to_string());
                c.items
                    .iter()
                    .map(|i| i.path.as_str().to_string())
                    .chain(adopted)
                    .chain(c.taken.iter().map(|t| t.path.as_str().to_string()))
            })
            .collect();
        // Their other spellings too, so that no commit reads history to compare names.
        if !paths.is_empty() {
            let keys = paths.iter().map(|p| pyn_object::path_key(p)).collect();
            paths.extend(folds::spellings_of(&mut tx, repo, keys).await?);
            paths.sort_unstable();
            paths.dedup();
        }
        let on_line = commits.iter().filter(|c| !c.side);
        let first_parent = on_line
            .clone()
            .next()
            .and_then(|c| c.record.parents.first().copied());
        let last_known = on_line.take_while(|c| c.known).last().map(|c| c.record.id);
        let start = last_known.or(first_parent);
        let mut at_branch: HashMap<String, i64> = match &start {
            Some(p) => pointers(&mut tx, repo, p, Some(&paths))
                .await?
                .into_iter()
                .collect(),
            None => HashMap::new(),
        };
        let mut out = Vec::new();
        // The revisions this push has made, by the commit that made them.
        let mut made: HashMap<(ObjectId, RepoPath), Revision> = HashMap::new();
        let mut released = Vec::new();
        let mut stored = false;
        let mut progress = pushed::Pushed::above(floor);
        let mut moved_to = None;
        if let Some(id) = last_known {
            sqlx::query("UPDATE branches SET head = $3 WHERE repo = $1 AND name = $2")
                .bind(repo.as_str())
                .bind(branch)
                .bind(id.to_hex())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        if import {
            let written = import::write(
                &mut tx,
                repo,
                branch,
                commits,
                (seq, pusher.account()),
                (&held, &last_use),
                (tip, floor),
            )
            .await?;
            out = written.revisions;
            released.extend(written.released);
        } else {
            for (i, c) in commits.into_iter().enumerate() {
                if c.known {
                    continue;
                }
                if stored {
                    seq = next_commit(&mut tx, repo).await?;
                }
                stored = true;
                let adopted: Vec<Revision> = c
                    .adopted
                    .into_iter()
                    .map(|r| made.get(&(r.commit, r.path.clone())).cloned().unwrap_or(r))
                    .collect();
                let changes = c
                    .items
                    .iter()
                    .map(|r| (r.path.clone(), (!r.deleted).then_some(r.content)))
                    .chain(
                        adopted
                            .iter()
                            .map(|r| (r.path.clone(), (!r.deleted).then_some(r.content))),
                    )
                    .chain(
                        c.taken
                            .iter()
                            .map(|t| (t.path.clone(), (!t.removed).then_some(t.id))),
                    )
                    .collect();
                let parents = &c.record.parents;
                let mut beside: Option<HashMap<String, i64>> = match (c.side, parents.first()) {
                    (true, Some(p)) => Some(
                        pointers(&mut tx, repo, p, Some(&paths))
                            .await?
                            .into_iter()
                            .collect(),
                    ),
                    (true, None) => Some(HashMap::new()),
                    _ => None,
                };
                let at = beside.as_mut().unwrap_or(&mut at_branch);
                let parent = parents.first();
                let (known, other) = (&mut progress.index, parents.get(1));
                folds::check_spellings(&mut tx, repo, known, parent, other, changes).await?;
                let revs = progress
                    .revisions(&mut tx, repo, c.items, at, (seq, c.record.id))
                    .await?;
                let unnumbered = revs.iter().chain(&adopted).filter(|r| !r.numbered());
                let unnumbered = unnumbered.map(|r| &r.path);
                let unnumbered = unnumbered.chain(c.taken.iter().map(|t| &t.path));
                let ended = versioned(&mut tx, repo, unnumbered).await?;
                let ended: Vec<(RepoPath, Option<i64>)> = ended
                    .into_iter()
                    .map(|p| {
                        let prior = at.remove(p.as_str());
                        (p, prior)
                    })
                    .collect();
                let numbered = adopted.iter().chain(&revs).filter(|r| r.numbered());
                let pointed: Vec<Revision> = numbered.cloned().collect();
                let priors: Vec<Option<i64>> = pointed
                    .iter()
                    .map(|r| at.get(r.path.as_str()).copied())
                    .collect();
                for r in &pointed {
                    at.insert(r.path.as_str().to_string(), column(r.id.0, "revision id")?);
                }
                for r in &revs {
                    made.insert((c.record.id, r.path.clone()), r.clone());
                    if held.contains(r.path.as_str()) && last_use.get(r.path.as_str()) == Some(&i) {
                        released.extend(delete_lock(&mut tx, repo, r.path.as_str()).await?);
                    }
                }
                let draft = CommitDraft {
                    record: c.record,
                    trees: c.trees,
                };
                progress
                    .commit(
                        &mut tx,
                        repo,
                        (seq, pusher.account()),
                        &draft,
                        (&pointed, &priors, &ended),
                    )
                    .await?;
                let lines: Vec<Revision> = c
                    .lines
                    .into_iter()
                    .map(|r| made.get(&(r.commit, r.path.clone())).cloned().unwrap_or(r))
                    .collect();
                insert_lines(&mut tx, repo, &draft.record.id, &lines).await?;
                if !c.side {
                    moved_to = Some(draft.record.id);
                }
                out.extend(revs);
            }
        }
        progress.finish(&mut tx, repo).await?;
        // After the commits, whose order the mark compares.
        if let Some(applied) = guard.applies() {
            mark_applied(&mut tx, repo, &applied).await?;
        }
        if let Some(id) = moved_to {
            sqlx::query("UPDATE branches SET head = $3 WHERE repo = $1 AND name = $2")
                .bind(repo.as_str())
                .bind(branch)
                .bind(id.to_hex())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        released
            .extend(release_spellings(&mut tx, repo, pusher, &covered, self.bound_now(now)).await?);
        if let (Some(h), Some(t)) = (head, tip)
            && !is_ancestor_in(&mut tx, repo, &h, &t).await?
        {
            return Err(PynError::NotFastForward(branch.to_string()));
        }
        guarded?;
        let written = PushWritten {
            revisions: out,
            released: if import {
                self.free_locks(&mut tx, repo, guard, now).await?
            } else {
                Vec::new()
            },
        };
        if let Some(audit) = guard.audit() {
            for events in audit.pages(&written) {
                audit::append(&mut tx, &audit.scope, events).await?;
            }
        }
        // The owner's other repositories wait for this lock, so it is taken once everything else slow is written.
        if let Some(cap) = cap.as_ref().filter(|_| import) {
            lock_storage(&mut tx, cap).await?;
        }
        // Uploads to the repository wait for its totals row, which this takes.
        let added = object_record::name_objects(&mut tx, repo, &named, first_seq).await?;
        if let Some(cap) = &cap {
            check_storage(&mut tx, repo, cap, added).await?;
        }
        self.queue_checkins(&mut tx, events, &released).await?;
        if let Some(build) = events {
            let forced = written.released.iter();
            let drafts = forced.map(|lock| build(LockChange::Forced(lock)));
            let drafts = drafts.collect::<Result<Vec<_>>>()?;
            self.queue_events(&mut tx, &drafts).await?;
        }
        if created {
            self.queue_branch(
                &mut tx,
                events,
                BranchAction::Created,
                branch,
                None,
                tip.as_ref(),
            )
            .await?;
        }
        if let Some(tip) = &tip {
            self.queue_moved(
                &mut tx,
                events,
                repo,
                branch,
                RevisionKind::Push,
                head.as_ref(),
                tip,
            )
            .await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(written)
    }

    async fn commit_merge_on(
        &self,
        repo: &RepoId,
        branch: &str,
        merge: MergeWrite,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        guard: &WriteGuard,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<MergeWritten> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let floor = numbers::revision_floor(&mut tx).await?;
        hold_repo(&mut tx, repo).await?;
        let seq = next_commit(&mut tx, repo).await?;
        if let Some(cap) = &cap {
            lock_storage(&mut tx, cap).await?;
        }
        let head: Option<Option<String>> = sqlx::query_scalar(
            "SELECT head FROM branches WHERE repo = $1 AND name = $2 FOR UPDATE",
        )
        .bind(repo.as_str())
        .bind(branch)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let head = head
            .ok_or_else(|| PynError::BranchNotFound(branch.to_string()))?
            .map(|h| object_id(&h, "branch head"))
            .transpose()?;
        if head != Some(merge.expected_head) {
            return Err(PynError::MergeStale(branch.to_string()));
        }
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM commits WHERE repo = $1 AND id = $2)")
                .bind(repo.as_str())
                .bind(merge.other.to_hex())
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if !known {
            return Err(PynError::CommitNotFound(merge.other.to_string()));
        }
        self.guard_holds(&mut tx, repo, branch, guard, now).await?;
        let paths: Vec<String> = merge
            .items
            .iter()
            .map(|i| &i.revision.path)
            .chain(merge.taken.iter().map(|c| &c.path))
            .map(|p| p.as_str().to_string())
            .collect();
        let at_branch: HashMap<String, i64> =
            pointers(&mut tx, repo, &merge.expected_head, Some(&paths))
                .await?
                .into_iter()
                .collect();
        let spellings = merge
            .adopted
            .iter()
            .map(|r| (r.path.clone(), (!r.deleted).then_some(r.content)))
            .chain(
                merge
                    .taken
                    .iter()
                    .map(|c| (c.path.clone(), (!c.removed).then_some(c.id))),
            )
            .chain(merge.items.iter().map(|i| {
                let r = &i.revision;
                (r.path.clone(), (!r.deleted).then_some(r.content))
            }))
            .collect();
        folds::check_spellings(
            &mut tx,
            repo,
            &mut Indexer::default(),
            Some(&merge.expected_head),
            Some(&merge.other),
            spellings,
        )
        .await?;
        let bases = [Some(&merge.expected_head), Some(&merge.other)];
        let now_at = self.bound_now(now);
        let unlocked =
            folds::may_land_unlocked(&mut tx, repo, &merge.items, now_at, &bases).await?;
        let writer = merge.items.iter().find_map(|i| i.lock_holder.clone());
        let changes = merge
            .adopted
            .iter()
            .map(|r| TreeChange {
                path: r.path.clone(),
                mode: r.file_mode,
                id: r.content,
                removed: r.deleted,
            })
            .chain(merge.taken.iter().cloned())
            .chain(merge.items.iter().map(|i| i.revision.tree_change()))
            .chain(merge.links)
            .collect();
        let added = object_record::name_objects(
            &mut tx,
            repo,
            &object_record::Named::of(merge.items.iter().map(|i| &i.revision)),
            seq,
        )
        .await?;
        if let Some(cap) = &cap {
            check_storage(&mut tx, repo, cap, added).await?;
        }
        let draft = draft_with(
            &mut tx,
            repo,
            Some(&merge.expected_head),
            vec![merge.expected_head, merge.other],
            changes,
            (&merge.author, &merge.message, now),
            None,
        )
        .await?;
        let mut made = Vec::with_capacity(merge.items.len());
        for item in merge.items {
            let commit = (seq, draft.record.id);
            made.push(
                append_revision(
                    &mut tx,
                    repo,
                    item,
                    self.bound_now(now),
                    commit,
                    floor,
                    (Some(&merge.expected_head), &at_branch, &unlocked.paths),
                    &mut Vec::new(),
                )
                .await?,
            );
        }
        if let Some(writer) = &writer {
            release_spellings(&mut tx, repo, writer, &unlocked.covered, now_at).await?;
        }
        let pointed: Vec<Revision> = merge.adopted.iter().chain(&made).cloned().collect();
        let by = guard.writer().account();
        let unnumbered = made.iter().filter(|r| !r.numbered()).map(|r| &r.path);
        let unnumbered = unnumbered.chain(merge.taken.iter().map(|c| &c.path));
        let ended = versioned(&mut tx, repo, unnumbered).await?;
        store_commit(
            &mut tx,
            repo,
            (seq, by),
            Some(branch),
            &draft,
            &pointed,
            &ended,
        )
        .await?;
        insert_lines(&mut tx, repo, &draft.record.id, &merge.lines).await?;
        self.queue_moved(
            &mut tx,
            events,
            repo,
            branch,
            RevisionKind::Merge,
            Some(&merge.expected_head),
            &draft.record.id,
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(MergeWritten {
            commit: draft.record.id,
            revisions: made,
        })
    }

    async fn fast_forward_branch(
        &self,
        repo: &RepoId,
        branch: &str,
        from: Option<&ObjectId>,
        to: &ObjectId,
        now: DateTime<Utc>,
        guard: &WriteGuard,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        // The repository's writes are serialized on this row, as `next_commit` does.
        sqlx::query("SELECT last FROM repo_commits WHERE repo = $1 FOR UPDATE")
            .bind(repo.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM commits WHERE repo = $1 AND id = $2)")
                .bind(repo.as_str())
                .bind(to.to_hex())
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if !known {
            return Err(PynError::CommitNotFound(to.to_string()));
        }
        let head: Option<Option<String>> =
            sqlx::query_scalar("SELECT head FROM branches WHERE repo = $1 AND name = $2")
                .bind(repo.as_str())
                .bind(branch)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        match head {
            None => return Err(PynError::BranchNotFound(branch.to_string())),
            Some(h) if h != from.map(ObjectId::to_hex) => {
                return Err(PynError::MergeStale(branch.to_string()));
            }
            Some(_) => {}
        }
        self.guard_holds(&mut tx, repo, branch, guard, now).await?;
        let moved = sqlx::query(
            "UPDATE branches SET head = $3 WHERE repo = $1 AND name = $2 AND head IS NOT DISTINCT FROM $4",
        )
        .bind(repo.as_str())
        .bind(branch)
        .bind(to.to_hex())
        .bind(from.map(ObjectId::to_hex))
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
        if moved == 0 {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM branches WHERE repo = $1 AND name = $2)",
            )
            .bind(repo.as_str())
            .bind(branch)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            return Err(if exists {
                PynError::MergeStale(branch.to_string())
            } else {
                PynError::BranchNotFound(branch.to_string())
            });
        }
        self.queue_moved(
            &mut tx,
            events,
            repo,
            branch,
            RevisionKind::FastForward,
            from,
            to,
        )
        .await?;
        tx.commit().await.map_err(db)
    }

    async fn merge_bases(
        &self,
        repo: &RepoId,
        a: &ObjectId,
        b: &ObjectId,
    ) -> Result<Vec<ObjectId>> {
        merge_bases::merge_bases(&self.pool, repo, a, b).await
    }

    async fn list_branches(&self, repo: &RepoId) -> Result<Vec<Branch>> {
        let rows = sqlx::query(
            "SELECT name, head, is_default, created_at, created_by FROM branches
             WHERE repo = $1 ORDER BY is_default DESC, name COLLATE \"C\"",
        )
        .bind(repo.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(branch_from).collect()
    }

    async fn list_branches_page(
        &self,
        repo: &RepoId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Branch>> {
        let rows = sqlx::query(
            "SELECT name, head, is_default, created_at, created_by FROM branches
             WHERE repo = $1 AND ($2::text IS NULL OR (NOT is_default AND name COLLATE \"C\" > $2))
             ORDER BY is_default DESC, name COLLATE \"C\" LIMIT $3",
        )
        .bind(repo.as_str())
        .bind(after)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(branch_from).collect()
    }

    async fn default_branch(&self, repo: &RepoId) -> Result<Option<Branch>> {
        let row = sqlx::query(
            "SELECT name, head, is_default, created_at, created_by FROM branches
             WHERE repo = $1 AND is_default",
        )
        .bind(repo.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(branch_from).transpose()
    }

    async fn get_branch(&self, repo: &RepoId, name: &str) -> Result<Option<Branch>> {
        let row = sqlx::query(
            "SELECT name, head, is_default, created_at, created_by FROM branches
             WHERE repo = $1 AND name = $2",
        )
        .bind(repo.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(branch_from).transpose()
    }

    async fn create_branch(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        by: &UserId,
        now: DateTime<Utc>,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Branch> {
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM commits WHERE repo = $1 AND id = $2)")
                .bind(repo.as_str())
                .bind(at.to_hex())
                .fetch_one(&self.pool)
                .await
                .map_err(db)?;
        if !known {
            return Err(PynError::CommitNotFound(at.to_string()));
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        // A default change checks every branch, so none appears while it runs.
        hold_commits(&mut tx, repo).await?;
        let inserted = sqlx::query(
            "INSERT INTO branches (repo, name, head, is_default, created_at, created_by)
             VALUES ($1, $2, $3, false, $4, $5)",
        )
        .bind(repo.as_str())
        .bind(name)
        .bind(at.to_hex())
        .bind(now)
        .bind(by.as_str())
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {
                self.queue_branch(&mut tx, events, BranchAction::Created, name, None, Some(at))
                    .await?;
                tx.commit().await.map_err(db)?;
                Ok(Branch {
                    name: name.to_string(),
                    head: Some(*at),
                    default: false,
                    created_at: now,
                    created_by: by.clone(),
                })
            }
            Err(e) if is_unique_violation(&e) => Err(PynError::BranchExists(name.to_string())),
            Err(e) => Err(db(e)),
        }
    }

    async fn delete_branch(
        &self,
        repo: &RepoId,
        name: &str,
        expected: Option<&ObjectId>,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let row: Option<(Option<String>, bool)> = sqlx::query_as(
            "SELECT head, is_default FROM branches WHERE repo = $1 AND name = $2 FOR UPDATE",
        )
        .bind(repo.as_str())
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let (head, default) = row.ok_or_else(|| PynError::BranchNotFound(name.to_string()))?;
        if default {
            return Err(PynError::InvalidRequest(
                "the default branch cannot be deleted".into(),
            ));
        }
        if expected.is_some_and(|e| head.as_deref() != Some(e.to_hex().as_str())) {
            return Err(PynError::InvalidRequest(format!(
                "{name} moved while it was being deleted"
            )));
        }
        sqlx::query("DELETE FROM branches WHERE repo = $1 AND name = $2")
            .bind(repo.as_str())
            .bind(name)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        listing::forget_author_record(&mut tx, repo, name).await?;
        let gone = head
            .as_deref()
            .map(|h| object_id(h, "branch head"))
            .transpose()?;
        self.queue_branch(
            &mut tx,
            events,
            BranchAction::Deleted,
            name,
            None,
            gone.as_ref(),
        )
        .await?;
        tx.commit().await.map_err(db)
    }

    async fn list_tags(&self, repo: &RepoId) -> Result<Vec<Tag>> {
        let rows = sqlx::query(
            "SELECT name, commit_id, message, created_at, created_by FROM repo_tags
             WHERE repo = $1 ORDER BY name COLLATE \"C\"",
        )
        .bind(repo.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(tag_from).collect()
    }

    async fn get_tag(&self, repo: &RepoId, name: &str) -> Result<Option<Tag>> {
        let row = sqlx::query(
            "SELECT name, commit_id, message, created_at, created_by FROM repo_tags
             WHERE repo = $1 AND name = $2",
        )
        .bind(repo.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(tag_from).transpose()
    }

    async fn create_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Tag> {
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM commits WHERE repo = $1 AND id = $2)")
                .bind(repo.as_str())
                .bind(at.to_hex())
                .fetch_one(&self.pool)
                .await
                .map_err(db)?;
        if !known {
            return Err(PynError::CommitNotFound(at.to_string()));
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let inserted = sqlx::query(
            "INSERT INTO repo_tags (repo, name, commit_id, message, created_at, created_by)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(repo.as_str())
        .bind(name)
        .bind(at.to_hex())
        .bind(message)
        .bind(now)
        .bind(by.as_str())
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {
                tx.commit().await.map_err(db)?;
                Ok(Tag {
                    name: name.to_string(),
                    commit: *at,
                    message: message.map(str::to_string),
                    created_at: now,
                    created_by: by.clone(),
                })
            }
            Err(e) if is_unique_violation(&e) => Err(PynError::TagExists(name.to_string())),
            Err(e) => Err(db(e)),
        }
    }

    async fn move_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Tag> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM commits WHERE repo = $1 AND id = $2)")
                .bind(repo.as_str())
                .bind(at.to_hex())
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if !known {
            return Err(PynError::CommitNotFound(at.to_string()));
        }
        let old = sqlx::query(
            "SELECT name, commit_id, message, created_at, created_by FROM repo_tags
             WHERE repo = $1 AND name = $2 FOR UPDATE",
        )
        .bind(repo.as_str())
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(old) = old.as_ref().map(tag_from).transpose()? else {
            return Err(PynError::TagNotFound(name.to_string()));
        };
        sqlx::query(
            "UPDATE repo_tags SET commit_id = $3, message = $4, created_at = $5, created_by = $6
             WHERE repo = $1 AND name = $2",
        )
        .bind(repo.as_str())
        .bind(name)
        .bind(at.to_hex())
        .bind(message)
        .bind(now)
        .bind(by.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(old)
    }

    async fn delete_tag(&self, repo: &RepoId, name: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let done = sqlx::query("DELETE FROM repo_tags WHERE repo = $1 AND name = $2")
            .bind(repo.as_str())
            .bind(name)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        if done.rows_affected() == 0 {
            return Err(PynError::TagNotFound(name.to_string()));
        }
        Ok(())
    }

    async fn rename_branch(
        &self,
        repo: &RepoId,
        from: &str,
        to: &str,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Branch> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let names: Vec<(String, bool)> =
            sqlx::query_as("SELECT name, is_default FROM branches WHERE repo = $1 FOR UPDATE")
                .bind(repo.as_str())
                .fetch_all(&mut *tx)
                .await
                .map_err(db)?;
        let (_, default) = names
            .iter()
            .find(|(n, _)| n == from)
            .ok_or_else(|| PynError::BranchNotFound(from.to_string()))?;
        if *default {
            return Err(PynError::InvalidRequest(
                "the default branch cannot be renamed".into(),
            ));
        }
        if names.iter().any(|(n, _)| n != from && conflicts(n, to)) {
            return Err(PynError::BranchExists(to.to_string()));
        }
        let row = sqlx::query(
            "UPDATE branches SET name = $3 WHERE repo = $1 AND name = $2
             RETURNING name, head, is_default, created_at, created_by",
        )
        .bind(repo.as_str())
        .bind(from)
        .bind(to)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let renamed = branch_from(&row)?;
        listing::forget_author_record(&mut tx, repo, from).await?;
        self.queue_branch(
            &mut tx,
            events,
            BranchAction::Renamed,
            to,
            Some(from),
            renamed.head.as_ref(),
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(renamed)
    }

    async fn get_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        id: RevisionId,
    ) -> Result<Option<Revision>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM {REVISIONS}
                 WHERE repo = $1 AND path = $2 AND id = $3"
        )))
        .bind(repo.as_str())
        .bind(path.as_str())
        .bind(key(id.0))
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(revision_from).transpose()
    }

    async fn get_commit(&self, repo: &RepoId, id: &ObjectId) -> Result<Option<Commit>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {COMMIT_COLUMNS} FROM commits WHERE repo = $1 AND id = $2"
        )))
        .bind(repo.as_str())
        .bind(id.to_hex())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        let Some(row) = row else { return Ok(None) };
        let mut commit = commit_from(&row)?;
        commit.revisions = self.revisions_of(repo, &[id.to_hex()]).await?;
        Ok(Some(commit))
    }

    async fn commits_by_id(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<Commit>> {
        let ids: Vec<String> = ids.iter().map(ObjectId::to_hex).collect();
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {COMMIT_COLUMNS} FROM commits WHERE repo = $1 AND id = ANY($2)"
        )))
        .bind(repo.as_str())
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(commit_from).collect()
    }

    async fn commit_subjects(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<CommitSubject>> {
        let ids: Vec<String> = ids.iter().map(ObjectId::to_hex).collect();
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT id, author_name, author_email, author_offset, created_at,
                    left(message, {}) AS prefix
             FROM commits WHERE repo = $1 AND id = ANY($2)",
            SUBJECT_PREFIX_CHARS + 1
        )))
        .bind(repo.as_str())
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|row| {
                let prefix = row.get::<&str, _>("prefix");
                let cut = prefix.char_indices().nth(SUBJECT_PREFIX_CHARS);
                let (subject, subject_truncated, has_body) = CommitSubject::split(
                    &prefix[..cut.map_or(prefix.len(), |(i, _)| i)],
                    cut.is_none(),
                );
                Ok(CommitSubject {
                    id: object_id(&row.get::<String, _>("id"), "commit id")?,
                    subject,
                    subject_truncated,
                    has_body,
                    author: Person {
                        name: row.get("author_name"),
                        email: row.get("author_email"),
                        offset_minutes: row.get("author_offset"),
                    },
                    created_at: row.get("created_at"),
                })
            })
            .collect()
    }

    async fn commit_messages(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<Vec<(ObjectId, String)>> {
        let ids: Vec<String> = ids.iter().map(ObjectId::to_hex).collect();
        let rows = sqlx::query("SELECT id, message FROM commits WHERE repo = $1 AND id = ANY($2)")
            .bind(repo.as_str())
            .bind(&ids)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        rows.iter()
            .map(|row| {
                let id = object_id(&row.get::<String, _>("id"), "commit id")?;
                Ok((id, row.get("message")))
            })
            .collect()
    }

    async fn commits_by_prefix(
        &self,
        repo: &RepoId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<ObjectId>> {
        // A whole id is found by its key; a prefix is compared against every id of the repository.
        let matching = match prefix.len() == 2 * REPO_ALGORITHM.digest_len() {
            true => "id = $2",
            false => "left(id, length($2)) = $2",
        };
        let ids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT id FROM commits WHERE repo = $1 AND {matching} ORDER BY seq LIMIT $3"
        )))
        .bind(repo.as_str())
        .bind(prefix)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        ids.iter().map(|i| object_id(i, "commit id")).collect()
    }

    async fn commits(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&ObjectId>,
        limit: usize,
    ) -> Result<Vec<Commit>> {
        if tip.is_some() {
            let all = CommitFilter::default();
            return self.commits_matching(repo, tip, before, &all, limit).await;
        }
        let order = self.log_order(repo, tip).await?;
        let ids: Vec<String> = after_cursor(&order, before)
            .iter()
            .take(limit)
            .map(ObjectId::to_hex)
            .collect();
        self.commits_in_order(repo, &ids, None).await
    }

    async fn commits_page(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&CommitCursor>,
        filter: &CommitFilter,
        limit: usize,
    ) -> Result<CommitListing> {
        if let (Some(tip), None) = (tip, &filter.path) {
            return self.walk_page(repo, tip, before, filter, limit).await;
        }
        let before = match before {
            None => None,
            Some(CommitCursor::After(id)) => Some(id),
            Some(CommitCursor::Waiting(_)) => {
                return Err(PynError::InvalidRequest("invalid commit cursor".into()));
            }
        };
        let mut commits = self
            .commits_in_log(repo, tip, before, filter, limit.saturating_add(1))
            .await?;
        let more = commits.len() > limit;
        commits.truncate(limit);
        let next = commits.last().filter(|_| more);
        let next = next.map(|c| CommitCursor::After(c.id));
        Ok(CommitListing { commits, next })
    }

    async fn missing_commits(
        &self,
        repo: &RepoId,
        tips: &[ObjectId],
        haves: &[ObjectId],
        after: Option<&ObjectId>,
        limit: usize,
        max_examined: usize,
    ) -> Result<Vec<Commit>> {
        let floor: i64 = match after {
            Some(a) => sqlx::query_scalar("SELECT seq FROM commits WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(a.to_hex())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?
                .ok_or_else(|| PynError::CommitNotFound(a.to_string()))?,
            None => -1,
        };
        let hex = |ids: &[ObjectId]| ids.iter().map(ObjectId::to_hex).collect::<Vec<_>>();
        let rows = sqlx::query(AssertSqlSafe(format!(
            "WITH RECURSIVE
             want(id) AS (
                 SELECT id FROM commits WHERE repo = $1 AND id = ANY($2) AND seq > $4
                 UNION
                 SELECT p.id FROM want JOIN commits c ON c.repo = $1 AND c.id = want.id
                     CROSS JOIN LATERAL unnest(c.parents) AS pid
                     JOIN commits p ON p.repo = $1 AND p.id = pid AND p.seq > $4
             ),
             have(id) AS (
                 SELECT id FROM commits WHERE repo = $1 AND id = ANY($3) AND seq > $4
                 UNION
                 SELECT p.id FROM have JOIN commits c ON c.repo = $1 AND c.id = have.id
                     CROSS JOIN LATERAL unnest(c.parents) AS pid
                     JOIN commits p ON p.repo = $1 AND p.id = pid AND p.seq > $4
             ),
             wanted AS MATERIALIZED (SELECT id FROM want LIMIT $5 + 1),
             owned AS MATERIALIZED (SELECT id FROM have LIMIT $5 + 1),
             page AS (
                 SELECT seq, {COMMIT_COLUMNS} FROM commits
                 WHERE repo = $1 AND id IN (SELECT id FROM wanted)
                   AND id NOT IN (SELECT id FROM owned)
                 ORDER BY seq LIMIT $6
             )
             SELECT (SELECT count(*) FROM wanted) > $5 OR (SELECT count(*) FROM owned) > $5 AS over, page.*
             FROM (SELECT 1) one LEFT JOIN page ON true ORDER BY page.seq"
        )))
        .bind(repo.as_str())
        .bind(hex(tips))
        .bind(hex(haves))
        .bind(floor)
        .bind(row_limit(max_examined))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        if rows.iter().any(|r| r.get::<bool, _>("over")) {
            return Err(PynError::InvalidRequest(format!(
                "the request would examine more than {max_examined} commits"
            )));
        }
        rows.iter()
            .filter(|r| r.get::<Option<String>, _>("id").is_some())
            .map(commit_from)
            .collect()
    }

    async fn is_ancestor(
        &self,
        repo: &RepoId,
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> Result<bool> {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "{ANCESTORS_DOWN_TO} SELECT EXISTS (SELECT 1 FROM anc WHERE id = ANY($3))"
        )))
        .bind(descendant.to_hex())
        .bind(repo.as_str())
        .bind(vec![ancestor.to_hex()])
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    async fn ancestors_among(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
        descendant: &ObjectId,
    ) -> Result<HashSet<ObjectId>> {
        let wanted: Vec<String> = commits.iter().map(ObjectId::to_hex).collect();
        let found: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "{ANCESTORS_DOWN_TO} SELECT id FROM anc WHERE id = ANY($3) LIMIT $4"
        )))
        .bind(descendant.to_hex())
        .bind(repo.as_str())
        .bind(&wanted)
        .bind(row_limit(wanted.len()))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let found: HashSet<String> = found.into_iter().collect();
        Ok(commits
            .iter()
            .filter(|c| found.contains(&c.to_hex()))
            .copied()
            .collect())
    }

    async fn commit_seq(&self, repo: &RepoId, commit: &ObjectId) -> Result<Option<u64>> {
        let seq: Option<i64> =
            sqlx::query_scalar("SELECT seq FROM commits WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(commit.to_hex())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        seq.map(|s| stored(s, "sequence")).transpose()
    }

    async fn policy_pointer(&self, repo: &RepoId, commit: &ObjectId) -> Result<Option<ObjectId>> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        policy_at(&mut conn, repo, commit).await
    }

    async fn path_history(
        &self,
        repo: &RepoId,
        roots: &[ObjectId],
        paths: &[RepoPath],
    ) -> Result<PathHistory> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        folds::path_history(&mut conn, repo, roots, paths).await
    }

    async fn revision_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<Revision>> {
        // The commit's own pointer needs no walk of the history before it.
        let own: Option<i64> = sqlx::query_scalar(
            "SELECT revision FROM commit_pointers WHERE repo = $1 AND commit_id = $2 AND path = $3",
        )
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .bind(path.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        let id = match own {
            Some(id) => id,
            None => {
                let only = [path.as_str().to_string()];
                let mut conn = self.pool.acquire().await.map_err(db)?;
                let found = pointers(&mut conn, repo, commit, Some(&only)).await?;
                let Some((_, id)) = found.into_iter().next() else {
                    return Ok(None);
                };
                id
            }
        };
        self.get_revision(repo, path, RevisionId(stored(id, "revision id")?))
            .await
    }

    async fn file_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileVersion>> {
        file_at::read(&self.pool, repo, commit, path).await
    }

    async fn last_changes(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        dir: Option<&RepoPath>,
    ) -> Result<std::collections::HashMap<(String, bool), ObjectId>> {
        file_at::last_changes(&self.pool, repo, commit, dir).await
    }

    async fn removal_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<pyn_core::FileVersion>> {
        file_at::removal_of(&self.pool, repo, commit, path).await
    }

    async fn revisions_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<Vec<Revision>> {
        let only: Vec<String> = paths.iter().map(|p| p.as_str().to_string()).collect();
        let mut conn = self.pool.acquire().await.map_err(db)?;
        let (paths, ids): (Vec<String>, Vec<i64>) = pointers(&mut conn, repo, commit, Some(&only))
            .await?
            .into_iter()
            .unzip();
        drop(conn);
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM {REVISIONS}
             WHERE repo = $1 AND (path, id) IN (SELECT * FROM unnest($2::text[], $3::bigint[]))"
        )))
        .bind(repo.as_str())
        .bind(paths)
        .bind(ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    async fn line_overrides(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<Vec<Revision>> {
        let only: Vec<&str> = paths.iter().map(RepoPath::as_str).collect();
        // Paths no merge ever recorded a line for need no walk of the history.
        let recorded: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT path FROM commit_lines WHERE repo = $1 AND path = ANY($2)",
        )
        .bind(repo.as_str())
        .bind(only)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        if recorded.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(AssertSqlSafe(format!(
            "{CHAIN},
             nearest AS (
                 SELECT DISTINCT ON (n.path) n.path, n.revision, n.line FROM chain JOIN (
                     SELECT commit_id, path, revision, true AS line FROM commit_lines
                      WHERE repo = $1 AND path = ANY($3)
                     UNION ALL
                     SELECT commit_id, path, revision, false FROM commit_pointers
                      WHERE repo = $1 AND path = ANY($3)
                 ) n ON n.commit_id = chain.id
                 ORDER BY n.path, chain.depth, n.line DESC
             )
             SELECT {REVISION_COLUMNS} FROM {REVISIONS}
             WHERE repo = $1 AND (path, id) IN (SELECT path, revision FROM nearest WHERE line)"
        )))
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .bind(recorded)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    async fn line_revisions(
        &self,
        repo: &RepoId,
        paths: &[RepoPath],
    ) -> Result<Vec<(RepoPath, RevisionId)>> {
        let only: Vec<&str> = paths.iter().map(RepoPath::as_str).collect();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT DISTINCT path, revision FROM commit_lines WHERE repo = $1 AND path = ANY($2)",
        )
        .bind(repo.as_str())
        .bind(only)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|(path, id)| {
                Ok((
                    RepoPath::from_stored(path)?,
                    RevisionId(stored(id, "revision id")?),
                ))
            })
            .collect()
    }

    async fn pointed_among(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        commits: &[ObjectId],
    ) -> Result<Vec<RevisionId>> {
        let only: Vec<String> = commits.iter().map(ObjectId::to_hex).collect();
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT revision FROM commit_pointers
             WHERE repo = $1 AND commit_id = ANY($2) AND path = $3",
        )
        .bind(repo.as_str())
        .bind(only)
        .bind(path.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        ids.into_iter()
            .map(|id| Ok(RevisionId(stored(id, "revision id")?)))
            .collect()
    }

    async fn commit_lines(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> Result<Vec<(RepoPath, RevisionId)>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT path, revision FROM commit_lines WHERE repo = $1 AND commit_id = $2
             ORDER BY path COLLATE \"C\"",
        )
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|(path, id)| {
                Ok((
                    RepoPath::from_stored(path)?,
                    RevisionId(stored(id, "revision id")?),
                ))
            })
            .collect()
    }

    async fn commit_pointers(&self, repo: &RepoId, commit: &ObjectId) -> Result<Vec<Revision>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM {REVISIONS}
             WHERE repo = $1 AND (path, id) IN
                 (SELECT path, revision FROM commit_pointers WHERE repo = $1 AND commit_id = $2)
             ORDER BY path COLLATE \"C\""
        )))
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    async fn removed_policies(&self) -> Result<RemovedPolicies> {
        let listed = async || -> Result<Vec<RemovedPolicy>> {
            let rows: Vec<(String, String)> =
                sqlx::query_as("SELECT repo, commit_id FROM removed_policies ORDER BY repo")
                    .fetch_all(&self.pool)
                    .await
                    .map_err(db)?;
            rows.into_iter()
                .map(|(repo, commit)| {
                    Ok(RemovedPolicy {
                        repo: RepoId::new(repo),
                        commit: object_id(&commit, "policy commit")?,
                    })
                })
                .collect()
        };
        if listed().await?.is_empty() {
            return Ok(RemovedPolicies {
                repos: Vec::new(),
                held: Box::new(()),
            });
        }
        // A connection of its own: the pool may hold a single one, which the work under the lock needs.
        let mut held = sqlx::PgConnection::connect_with(&self.pool.connect_options())
            .await
            .map_err(db)?;
        for statement in [
            "BEGIN".to_string(),
            format!("SELECT pg_advisory_xact_lock({REMOVED_POLICIES_LOCK})"),
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .execute(&mut held)
                .await
                .map_err(db)?;
        }
        Ok(RemovedPolicies {
            repos: listed().await?,
            held: Box::new(held),
        })
    }

    async fn removed_policy_settled(&self, repo: &RepoId) -> Result<()> {
        sqlx::query("DELETE FROM removed_policies WHERE repo = $1")
            .bind(repo.as_str())
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn policy_claim(&self, repo: &RepoId) -> Result<Box<dyn std::any::Any + Send>> {
        // A connection of its own: the pool may hold a single one, which the apply needs.
        let mut held = sqlx::PgConnection::connect_with(&self.pool.connect_options())
            .await
            .map_err(db)?;
        sqlx::query("BEGIN").execute(&mut held).await.map_err(db)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("policy-apply:{repo}"))
            .execute(&mut held)
            .await
            .map_err(db)?;
        Ok(Box::new(held))
    }

    async fn applied_policy(&self, repo: &RepoId) -> Result<Option<ObjectId>> {
        let row: Option<String> =
            sqlx::query_scalar("SELECT commit_id FROM applied_policies WHERE repo = $1")
                .bind(repo.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        row.map(|c| object_id(&c, "policy commit")).transpose()
    }

    async fn set_applied_policy(&self, repo: &RepoId, commit: &ObjectId) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        mark_applied(&mut tx, repo, commit).await?;
        tx.commit().await.map_err(db)
    }

    async fn pending_policies(&self, limit: usize, except: &[RepoId]) -> Result<Vec<RepoId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT b.repo FROM branches b
             JOIN commits c ON c.repo = b.repo AND c.id = b.head
             JOIN commits p ON p.repo = b.repo AND p.id = c.policy_commit
             JOIN revisions r ON r.repo = p.repo AND r.commit_id = p.id AND r.path = '.pyn/pyn.toml'
             LEFT JOIN applied_policies a ON a.repo = b.repo
             LEFT JOIN commits q ON q.repo = a.repo AND q.id = a.commit_id
             WHERE b.is_default AND NOT r.deleted AND (q.seq IS NULL OR q.seq < p.seq) AND b.repo <> ALL($2)
             ORDER BY b.repo LIMIT $1",
        )
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(except.iter().map(RepoId::as_str).collect::<Vec<_>>())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.into_iter().map(RepoId::new).collect())
    }

    async fn revision_floor(&self) -> Result<u64> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let floor = numbers::revision_floor(&mut tx).await?;
        tx.commit().await.map_err(db)?;
        stored(floor, "revision floor")
    }

    async fn uploaded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<std::collections::HashMap<ObjectId, u64>> {
        let hex: Vec<String> = ids.iter().map(ObjectId::to_hex).collect();
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT id, size FROM repo_objects WHERE repo = $1 AND id = ANY($2)")
                .bind(repo.as_str())
                .bind(&hex)
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        rows.iter()
            .map(|(id, size)| Ok((object_id(id, "upload id")?, stored(*size, "size")?)))
            .collect()
    }

    async fn content_sizes(
        &self,
        repo: &RepoId,
        contents: &[ObjectId],
    ) -> Result<std::collections::HashMap<ObjectId, u64>> {
        let hex: Vec<String> = contents.iter().map(ObjectId::to_hex).collect();
        // `revisions` answers for what the backfill has not named yet, here and in the two checks below.
        let rows = sqlx::query(
            "SELECT id AS content, size FROM repo_objects
             WHERE repo = $1 AND id = ANY($2::text[]) AND named_at IS NOT NULL
             UNION ALL
             SELECT r.content, max(r.size) FROM revisions r
             WHERE r.repo = $1 AND r.content = ANY($2::text[]) AND NOT r.deleted
               AND NOT EXISTS (SELECT 1 FROM repo_objects o
                               WHERE o.repo = r.repo AND o.id = r.content AND o.named_at IS NOT NULL)
             GROUP BY r.content HAVING max(r.size) > 0",
        )
        .bind(repo.as_str())
        .bind(&hex)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| {
                let id = object_id(&r.get::<String, _>("content"), "revision content")?;
                Ok((id, stored(r.get::<i64, _>("size"), "size")?))
            })
            .collect()
    }

    async fn has_content(&self, repo: &RepoId, content: &ObjectId) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM repo_objects WHERE repo = $1 AND id = $2 AND named_at IS NOT NULL)
                 OR EXISTS (SELECT 1 FROM revisions WHERE repo = $1 AND content = $2)",
        )
        .bind(repo.as_str())
        .bind(content.to_hex())
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    async fn record_upload_pieces(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        pieces: &[(ObjectId, u64)],
        cap: u64,
        reservation: UploadReservation,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        // Keep the transfer between budget terms outside a reservation check's two reads.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("upload-budget:{repo}"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let new = insert_upload(&mut tx, repo, id, size).await?;
        object_record::record_pieces(&mut tx, repo, id, pieces).await?;
        if new {
            check_unreferenced(&mut tx, repo, size, cap).await?;
        }
        sqlx::query("DELETE FROM upload_reservations WHERE id = $1 AND repo = $2")
            .bind(reservation.0)
            .bind(repo.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn record_lfs_object_pieces(
        &self,
        repo: &RepoId,
        object: &LfsObject,
        pieces: &[(ObjectId, u64)],
        cap: Option<StorageCap>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        if let Some(cap) = &cap {
            lock_storage(&mut tx, cap).await?;
        }
        object_record::lock_totals(&mut tx, repo).await?;
        let before = object_record::totals(&mut *tx, repo).await?.lfs;
        let inserted = sqlx::query(
            "INSERT INTO lfs_objects (repo, oid, size, object, created_at, created_by)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
        )
        .bind(repo.as_str())
        .bind(&object.oid)
        .bind(column(object.size, "size")?)
        .bind(object.object.to_hex())
        .bind(object.created_at)
        .bind(object.created_by.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if inserted.rows_affected() != 1 {
            return Ok(false);
        }
        object_record::record_lfs_pieces(&mut tx, repo, &object.oid, pieces).await?;
        if let Some(cap) = &cap {
            let added = object_record::totals(&mut *tx, repo)
                .await?
                .lfs
                .saturating_sub(before);
            check_storage(&mut tx, repo, cap, added).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn repo_storage(&self, repo: &RepoId) -> Result<pyn_core::RepoStorage> {
        object_record::totals(&self.pool, repo).await
    }

    async fn lfs_object(&self, repo: &RepoId, oid: &str) -> Result<Option<LfsObject>> {
        let row = sqlx::query(
            "SELECT oid, size, object, created_at, created_by FROM lfs_objects WHERE repo = $1 AND oid = $2",
        )
        .bind(repo.as_str())
        .bind(oid)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.map(|row| {
            Ok(LfsObject {
                oid: row.get("oid"),
                size: stored(row.get::<i64, _>("size"), "size")?,
                object: object_id(&row.get::<String, _>("object"), "lfs object")?,
                created_at: row.get("created_at"),
                created_by: UserId::new(row.get::<String, _>("created_by")),
            })
        })
        .transpose()
    }

    async fn lfs_bytes(&self, repo: &RepoId) -> Result<u64> {
        Ok(object_record::totals(&self.pool, repo).await?.lfs)
    }

    async fn tus_session(&self, repo: &RepoId, oid: &str) -> Result<Option<TusSession>> {
        self.tus_session_row(repo, oid).await
    }

    async fn tus_open(&self, session: &TusSession, max_open: usize) -> Result<TusSession> {
        self.tus_open_row(session, max_open).await
    }

    async fn tus_claim(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        range: std::ops::Range<u64>,
        now: DateTime<Utc>,
        busy_until: DateTime<Utc>,
    ) -> Result<TusClaim> {
        self.tus_claim_row(repo, oid, owner, range, now, busy_until)
            .await
    }

    async fn tus_commit(
        &self,
        repo: &RepoId,
        oid: &str,
        busy_until: DateTime<Utc>,
        part: Option<(ObjectId, u64)>,
        created: &[ObjectId],
        expires: DateTime<Utc>,
    ) -> Result<Option<TusSession>> {
        self.tus_commit_row(repo, oid, busy_until, part, created, expires)
            .await
    }

    async fn tus_cancel(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        now: DateTime<Utc>,
    ) -> Result<TusCancel> {
        self.tus_cancel_row(repo, oid, owner, now).await
    }

    async fn tus_take_expired(
        &self,
        repo: Option<&RepoId>,
        now: DateTime<Utc>,
    ) -> Result<Vec<TusSession>> {
        self.tus_take_expired_rows(repo, now).await
    }

    async fn record_failed_upload(&self, repo: &RepoId, bytes: u64) -> Result<()> {
        self.record_failed_row(repo, bytes).await
    }

    async fn reclaim_failed_uploads(
        &self,
        repo: Option<&RepoId>,
        older_than: chrono::Duration,
    ) -> Result<u64> {
        self.reclaim_failed_rows(repo, older_than).await
    }

    async fn tus_removals_due(
        &self,
        repo: Option<&RepoId>,
    ) -> Result<Vec<(RepoId, pyn_core::UploadId)>> {
        self.tus_removals_due_rows(repo).await
    }

    async fn tus_removal_hold(
        &self,
        repo: &RepoId,
        upload: &pyn_core::UploadId,
        hold: chrono::Duration,
    ) -> Result<()> {
        self.tus_removal_hold_row(repo, upload, hold).await
    }

    async fn tus_removal_pending(
        &self,
        repo: &RepoId,
        upload: &pyn_core::UploadId,
    ) -> Result<bool> {
        self.tus_removal_pending_row(repo, upload).await
    }

    async fn tus_removal_done(&self, repo: &RepoId, upload: &pyn_core::UploadId) -> Result<()> {
        self.tus_removal_done_row(repo, upload).await
    }

    async fn tus_owned_uploads(&self) -> Result<Vec<(RepoId, pyn_core::UploadId)>> {
        self.tus_owned_upload_rows().await
    }

    async fn tus_held_bytes(&self, repo: &RepoId) -> Result<u64> {
        self.tus_held(repo).await
    }

    async fn tus_held_bytes_by_owner(&self, owner: &UserId) -> Result<u64> {
        self.tus_held_by_owner(owner).await
    }

    async fn object_is_recorded(
        &self,
        repo: &RepoId,
        area: pyn_core::Area,
        id: &ObjectId,
    ) -> Result<bool> {
        let sql = match area {
            pyn_core::Area::Upload(_) => return Ok(false),
            pyn_core::Area::Content => {
                "SELECT EXISTS (SELECT 1 FROM repo_objects WHERE repo = $1 AND id = $2)"
            }
            pyn_core::Area::Lfs => {
                "SELECT EXISTS (SELECT 1 FROM lfs_objects WHERE repo = $1 AND object = $2)"
            }
        };
        sqlx::query_scalar(sql)
            .bind(repo.as_str())
            .bind(id.to_hex())
            .fetch_one(&self.pool)
            .await
            .map_err(db)
    }

    fn referenced_objects(
        &self,
        repo: Option<&RepoId>,
    ) -> futures_util::stream::BoxStream<'_, Result<pyn_core::Referenced>> {
        let repo = repo.map(|r| r.as_str().to_owned());
        Box::pin(
            sqlx::query_as::<_, (String, String, String, String)>(
                "SELECT r.id, r.owner, x.area, x.id FROM (
                     SELECT repo, 'content' AS area, content AS id FROM revisions
                      WHERE $1::text IS NULL OR repo = $1
                     UNION SELECT repo, 'content', id FROM repo_objects
                      WHERE $1::text IS NULL OR repo = $1
                     UNION SELECT repo, 'lfs', object FROM lfs_objects
                      WHERE $1::text IS NULL OR repo = $1
                     UNION SELECT id, 'content', icon_content FROM repositories
                      WHERE icon_content IS NOT NULL AND ($1::text IS NULL OR id = $1)
                 ) x JOIN repositories r ON r.id = x.repo",
            )
            .bind(repo)
            .fetch(&self.pool)
            .map_err(db)
            .and_then(|(repo, owner, area, id)| {
                futures_util::future::ready(object_id(&id, "a referenced object").map(|id| {
                    pyn_core::Referenced {
                        repo: RepoId::new(repo),
                        owner: UserId::new(owner),
                        area: if area == "lfs" {
                            pyn_core::Area::Lfs
                        } else {
                            pyn_core::Area::Content
                        },
                        id,
                    }
                }))
            }),
        )
    }

    async fn record_assembled(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        chunks: &[ObjectId],
        cap: u64,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let hex: Vec<String> = chunks.iter().map(|c| c.to_hex()).collect();
        let known: Vec<String> = sqlx::query_scalar(
            "SELECT c FROM unnest($2::text[]) AS c WHERE EXISTS
                 (SELECT 1 FROM repo_objects WHERE repo = $1 AND id = c)
              OR EXISTS (SELECT 1 FROM revisions WHERE repo = $1 AND content = c)",
        )
        .bind(repo.as_str())
        .bind(&hex)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let known: HashSet<&String> = known.iter().collect();
        if let Some(c) = hex.iter().find(|c| !known.contains(c)) {
            return Err(PynError::ObjectMissing(c.clone()));
        }
        let new = insert_upload(&mut tx, repo, id, size).await?;
        object_record::record_assembled_list(&mut tx, repo, id, chunks).await?;
        if new {
            check_unreferenced(&mut tx, repo, size, cap).await?;
        }
        tx.commit().await.map_err(db)
    }

    async fn reserve_upload(
        &self,
        repo: &RepoId,
        bytes: u64,
        cap: u64,
        now: DateTime<Utc>,
        ttl_secs: i64,
    ) -> Result<UploadReservation> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("upload-budget:{repo}"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM upload_reservations WHERE repo = $1 AND expires_at <= $2")
            .bind(repo.as_str())
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let held: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(bytes), 0)::bigint FROM upload_reservations WHERE repo = $1",
        )
        .bind(repo.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let held = stored(held, "reserved bytes")?;
        // The running total is never below the exact figure, so the sum is made only near the cap.
        let mut used = object_record::totals(&mut *tx, repo).await?.unnamed;
        if used.saturating_add(held).saturating_add(bytes) > cap {
            used = unreferenced(&mut *tx, repo).await?;
        }
        let used = used.saturating_add(held);
        if used.saturating_add(bytes) > cap {
            return Err(PynError::StorageLimitReached {
                owner: repo.to_string(),
                limit: cap,
                used,
            });
        }
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO upload_reservations (repo, bytes, expires_at) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(repo.as_str())
        .bind(i64::try_from(bytes).unwrap_or(i64::MAX))
        .bind(pyn_core::clock::saturating_add(
            now,
            chrono::Duration::try_seconds(ttl_secs).unwrap_or(chrono::Duration::MAX),
        ))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(UploadReservation(id))
    }

    async fn release_upload(&self, repo: &RepoId, reservation: UploadReservation) -> Result<()> {
        sqlx::query("DELETE FROM upload_reservations WHERE id = $1 AND repo = $2")
            .bind(reservation.0)
            .bind(repo.as_str())
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn recorded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, u64>> {
        let hex: Vec<String> = ids.iter().map(|c| c.to_hex()).collect();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id, size FROM repo_objects WHERE repo = $1 AND id = ANY($2) AND size > 0",
        )
        .bind(repo.as_str())
        .bind(&hex)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|(id, size)| Ok((object_id(&id, "an object")?, stored(size, "size")?)))
            .collect()
    }

    async fn unknown_objects(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<ObjectId>> {
        let hex: Vec<String> = ids.iter().map(|c| c.to_hex()).collect();
        let known: Vec<String> = sqlx::query_scalar(
            "SELECT c FROM unnest($2::text[]) AS c WHERE EXISTS
                 (SELECT 1 FROM repo_objects WHERE repo = $1 AND id = c)
              OR EXISTS (SELECT 1 FROM revisions WHERE repo = $1 AND content = c)",
        )
        .bind(repo.as_str())
        .bind(&hex)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let known: HashSet<&String> = known.iter().collect();
        Ok(ids
            .iter()
            .zip(&hex)
            .filter(|(_, h)| !known.contains(h))
            .map(|(id, _)| *id)
            .collect())
    }

    async fn unreferenced_bytes(&self, repo: &RepoId) -> Result<u64> {
        unreferenced(&self.pool, repo).await
    }

    async fn get_tree(&self, repo: &RepoId, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        sqlx::query_scalar("SELECT body FROM trees WHERE repo = $1 AND id = $2")
            .bind(repo.as_str())
            .bind(id.to_hex())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)
    }

    async fn get_trees(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        max_bytes: usize,
    ) -> Result<Vec<(ObjectId, Vec<u8>)>> {
        let ids: Vec<String> = ids.iter().map(ObjectId::to_hex).collect();
        // `octet_length` of a stored value does not read it, so the bodies over the cap are never loaded.
        let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT id, body FROM (
                 SELECT t.id, t.body, w.n, sum(octet_length(t.body)) OVER (ORDER BY w.n) AS total
                 FROM unnest($2::text[]) WITH ORDINALITY AS w(id, n)
                 JOIN trees t ON t.repo = $1 AND t.id = w.id
             ) sized WHERE total <= $3 OR total = octet_length(body) ORDER BY n",
        )
        .bind(repo.as_str())
        .bind(ids)
        .bind(i64::try_from(max_bytes).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|(id, body)| Ok((object_id(&id, "tree id")?, body)))
            .collect()
    }

    async fn path_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> Result<Vec<pyn_core::tree_index::PathEvent>> {
        self.path_events_of(repo, path.as_str()).await
    }

    async fn snapshot(&self, repo: &RepoId, commit: &ObjectId) -> Result<Vec<Revision>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "{CHAIN}, latest AS (
                 SELECT DISTINCT ON (p.path COLLATE \"C\") p.path AS lpath, p.revision AS lrev
                 FROM chain JOIN commit_pointers p ON p.repo = $1 AND p.commit_id = chain.id
                 ORDER BY p.path COLLATE \"C\", chain.depth
             )
             SELECT {REVISION_COLUMNS} FROM {REVISIONS} JOIN latest ON path = lpath AND id = lrev
             WHERE repo = $1 AND NOT deleted ORDER BY path COLLATE \"C\""
        )))
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    async fn snapshot_page(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "{CHAIN}, latest AS (
                 SELECT DISTINCT ON (p.path COLLATE \"C\") p.path AS lpath, p.revision AS lrev
                 FROM chain JOIN commit_pointers p ON p.repo = $1 AND p.commit_id = chain.id
                 WHERE ($3::text IS NULL OR starts_with(p.path, $3))
                   AND ($4::text IS NULL OR p.path COLLATE \"C\" > $4::text COLLATE \"C\")
                 ORDER BY p.path COLLATE \"C\", chain.depth
             )
             SELECT {REVISION_COLUMNS} FROM {REVISIONS} JOIN latest ON path = lpath AND id = lrev
             WHERE repo = $1 AND NOT deleted ORDER BY path COLLATE \"C\" LIMIT $5"
        )))
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .bind(prefix)
        .bind(after.map(RepoPath::as_str))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    async fn head_counts(&self, repo: &RepoId, commit: &ObjectId) -> Result<HeadCounts> {
        counts::head_counts(&self.pool, repo, commit).await
    }

    async fn list_head_revisions(
        &self,
        repo: &RepoId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM {} heads ORDER BY path COLLATE \"C\"",
            revisions_with_commit(
                "(SELECT DISTINCT ON (path COLLATE \"C\") * FROM revisions
                  WHERE repo = $1 AND ($2::text IS NULL OR path COLLATE \"C\" > $2::text COLLATE \"C\")
                  ORDER BY path COLLATE \"C\", id DESC LIMIT $3) v"
            )
        )))
        .bind(repo.as_str())
        .bind(after.map(RepoPath::as_str))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    async fn history(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
    ) -> Result<Vec<Revision>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "{ANCESTORS}
             SELECT {REVISION_COLUMNS} FROM {REVISIONS}
             WHERE repo = $2 AND path = $3 AND ($1::text IS NULL OR commit_id IN (SELECT id FROM anc))
             ORDER BY id"
        )))
        .bind(within.map(ObjectId::to_hex))
        .bind(repo.as_str())
        .bind(path.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    async fn history_page(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
        seek: PathSeek,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let (past, order, from) = match seek {
            PathSeek::After(a) => ("id > $4", "id", a.map_or(0, |a| key(a.0))),
            PathSeek::Before(b) => ("id < $4", "id DESC", b.map_or(i64::MAX, |b| key(b.0))),
        };
        // Ancestry is walked down only to the oldest candidate: first the next ones a page needs, then, when some of
        // those are on other branches and more exist, all of them.
        let sql = format!(
            "WITH RECURSIVE cand AS MATERIALIZED (
                 SELECT v.id AS version, c.seq FROM revisions v JOIN commits c ON c.repo = v.repo AND c.id = v.commit_id
                 WHERE v.repo = $2 AND v.path = $3 AND v.{past} AND $1::text IS NOT NULL
                 ORDER BY v.{order} LIMIT $6
             ), anc(id) AS (
                 SELECT $1::text WHERE EXISTS (SELECT 1 FROM cand)
                 UNION
                 SELECT p FROM anc JOIN commits c ON c.repo = $2 AND c.id = anc.id
                     AND c.seq > (SELECT min(seq) FROM cand)
                 CROSS JOIN LATERAL unnest(c.parents) AS p
             )
             SELECT {REVISION_COLUMNS} FROM {REVISIONS}
             WHERE repo = $2 AND path = $3 AND {past}
               AND ($1::text IS NULL OR (id IN (SELECT version FROM cand) AND commit_id IN (SELECT id FROM anc)))
             ORDER BY {order} LIMIT $5"
        );
        let read = |candidates: Option<i64>| {
            sqlx::query(AssertSqlSafe(sql.as_str()))
                .bind(within.map(ObjectId::to_hex))
                .bind(repo.as_str())
                .bind(path.as_str())
                .bind(from)
                .bind(row_limit(limit))
                .bind(candidates)
                .fetch_all(&self.pool)
        };
        let mut rows = read(Some(row_limit(limit))).await.map_err(db)?;
        if rows.len() < limit && within.is_some() {
            let more: bool = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT EXISTS (SELECT 1 FROM revisions WHERE repo = $1 AND path = $2 AND {} OFFSET $4)",
                past.replace("$4", "$3")
            )))
            .bind(repo.as_str())
            .bind(path.as_str())
            .bind(from)
            .bind(row_limit(limit))
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
            if more {
                rows = read(None).await.map_err(db)?;
            }
        }
        rows.iter().map(revision_from).collect()
    }

    async fn history_commits(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        numbers: &[u64],
        window: usize,
    ) -> Result<Vec<HistoryCommit>> {
        listing::commits(&self.pool, repo, ids, numbers, window).await
    }

    async fn history_rows(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        below: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM {REVISIONS}
             WHERE repo = $1 AND commit_id = $2 AND mode IS DISTINCT FROM 'shared'
               AND ($3::text IS NULL OR path COLLATE \"C\" < $3::text COLLATE \"C\")
             ORDER BY path COLLATE \"C\" DESC LIMIT $4"
        )))
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .bind(below.map(RepoPath::as_str))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(revision_from).collect()
    }

    async fn history_path_rows(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: &ObjectId,
        below: Option<u64>,
        limit: usize,
    ) -> Result<Vec<(u64, Revision)>> {
        // Ancestry is walked down only to the oldest candidate: first the newest ones a page needs, then, when some of
        // those are on other branches and more exist, all of them.
        let sql = format!(
            "WITH RECURSIVE cand AS MATERIALIZED (
                 SELECT commit_no FROM revisions
                 WHERE repo = $2 AND path = $3 AND mode IS DISTINCT FROM 'shared'
                   AND ($4::bigint IS NULL OR commit_no < $4)
                 ORDER BY commit_no DESC LIMIT $6
             ), anc(id) AS (
                 SELECT $1::text WHERE EXISTS (SELECT 1 FROM cand)
                 UNION
                 SELECT p FROM anc JOIN commits c ON c.repo = $2 AND c.id = anc.id
                     AND c.seq > (SELECT min(commit_no) FROM cand)
                 CROSS JOIN LATERAL unnest(c.parents) AS p
             )
             SELECT {REVISION_COLUMNS} FROM {REVISIONS}
             WHERE repo = $2 AND path = $3 AND mode IS DISTINCT FROM 'shared'
               AND ($4::bigint IS NULL OR commit_no < $4)
               AND commit_id IN (SELECT id FROM anc)
             ORDER BY commit_no DESC, id DESC LIMIT $5"
        );
        let read = |candidates: Option<i64>| {
            sqlx::query(AssertSqlSafe(sql.as_str()))
                .bind(within.to_hex())
                .bind(repo.as_str())
                .bind(path.as_str())
                .bind(below.map(key))
                .bind(row_limit(limit))
                .bind(candidates)
                .fetch_all(&self.pool)
        };
        let mut rows = read(Some(row_limit(limit))).await.map_err(db)?;
        if rows.len() < limit {
            let more: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM revisions
                     WHERE repo = $1 AND path = $2 AND mode IS DISTINCT FROM 'shared'
                       AND ($3::bigint IS NULL OR commit_no < $3)
                     OFFSET $4)",
            )
            .bind(repo.as_str())
            .bind(path.as_str())
            .bind(below.map(key))
            .bind(row_limit(limit))
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
            if more {
                rows = read(None).await.map_err(db)?;
            }
        }
        rows.iter()
            .map(|r| {
                let number = stored(r.get::<i64, _>("commit_no"), "commit number")?;
                Ok((number, revision_from(r)?))
            })
            .collect()
    }

    async fn path_last_change(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<ObjectId>> {
        file_at::indexed_last_change(&self.pool, repo, commit, path).await
    }

    async fn history_first_parent(
        &self,
        repo: &RepoId,
        from: &ObjectId,
        numbers: &[u64],
    ) -> Result<Option<ObjectId>> {
        listing::first_parent(&self.pool, repo, from, numbers).await
    }

    async fn author_records(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
    ) -> Result<HashMap<ObjectId, Vec<String>>> {
        listing::author_records(&self.pool, repo, commits).await
    }

    async fn put_author_record(
        &self,
        repo: &RepoId,
        branch: &str,
        commit: &ObjectId,
        authors: &[String],
    ) -> Result<()> {
        listing::put_author_record(&self.pool, repo, branch, commit, authors).await
    }

    async fn create_repo_capped_with_events(
        &self,
        repo: RepoRecord,
        default_branch: &str,
        max_repos: Option<u64>,
        events: &[EventDraft],
    ) -> Result<RepoRecord> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if let Some(limit) = max_repos {
            // Serializes this owner's capped creations so the count below cannot go stale.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("pyn:repos:{}", repo.owner))
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            let held: i64 =
                sqlx::query_scalar("SELECT count(*) FROM repositories WHERE owner = $1")
                    .bind(repo.owner.as_str())
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db)?;
            let taken: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM repositories WHERE owner = $1 AND lower(name) = lower($2))",
            )
            .bind(repo.owner.as_str())
            .bind(&repo.name)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if !taken && stored::<_, u64>(held, "owned repositories")? >= limit {
                return Err(PynError::RepoLimitReached {
                    owner: repo.owner.to_string(),
                    limit,
                });
            }
        }
        let inserted = sqlx::query(
            "INSERT INTO repositories (id, owner, name, visibility, lease_hours, max_locks, max_storage_bytes, initial_policy,
                 created_at, description, link_names, link_urls, topics, allow_private_forks, fork_of, icon_content, icon_type,
                 icon_size, object_format, import_policy)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20)",
        )
        .bind(repo.id.as_str())
        .bind(repo.owner.as_str())
        .bind(&repo.name)
        .bind(repo.visibility.as_str())
        .bind(column_i32(repo.settings.lease_hours, "lease hours")?)
        .bind(repo.settings.max_locks.map(|n| column_i32(n, "max locks")).transpose()?)
        .bind(repo.storage_cap.map(|n| column(n, "storage cap")).transpose()?)
        .bind(&repo.initial_policy)
        .bind(repo.created_at)
        .bind(&repo.about.description)
        .bind(link_names(&repo.about.links))
        .bind(link_urls(&repo.about.links))
        .bind(&repo.about.topics)
        .bind(repo.settings.allow_private_forks)
        .bind(repo.fork_of.as_ref().map(RepoId::as_str))
        .bind(repo.about.icon.as_ref().map(|i| i.content.to_hex()))
        .bind(repo.about.icon.as_ref().map(|i| i.kind.media_type()))
        .bind(repo.about.icon.as_ref().map(|i| column(i.size, "icon size")).transpose()?)
        .bind(repo.object_format.as_str())
        .bind(&repo.import_policy)
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {
                sqlx::query(
                    "DELETE FROM repo_redirects WHERE owner = $1 AND name_lower = lower($2)",
                )
                .bind(repo.owner.as_str())
                .bind(&repo.name)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
                ensure_default_branch(&mut tx, &repo.id, &repo.owner, repo.created_at).await?;
                set_default_branch(&mut tx, &repo.id, default_branch, &[]).await?;
                object_record::mark_counted(&mut tx, &repo.id).await?;
                self.queue_events(&mut tx, events).await?;
                tx.commit().await.map_err(db)?;
                Ok(repo)
            }
            Err(e) if is_unique_violation(&e) => Err(PynError::RepoExists(repo.address())),
            Err(e) => Err(db(e)),
        }
    }

    async fn fork_repo_with_events(
        &self,
        fork: RepoRecord,
        copy: &ForkCopy,
        limits: ForkLimits,
        events: &[EventDraft],
    ) -> Result<RepoRecord> {
        let source = fork
            .fork_of
            .clone()
            .ok_or_else(|| PynError::RepoNotFound(fork.address()))?;
        let owner = fork.owner.as_str();
        let mut tx = self.pool.begin().await.map_err(db)?;
        // Serializes the counts and usage read below against other creations, forks and capped writes.
        for key in [format!("pyn:repos:{owner}"), format!("pyn:forks:{source}")] {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(key)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        // No push lands between the copies below; taken before the storage locks, as a push does.
        hold_repo(&mut tx, &source).await.map_err(|e| match e {
            PynError::RepoNotFound(_) => PynError::RepoNotFound(fork.address()),
            e => e,
        })?;
        hold_commits(&mut tx, &source).await?;
        let fork_group = lock_group_storage(&mut tx, &fork.owner, limits.group.as_ref()).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("pyn:storage:{owner}"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let row = sqlx::query(
            "SELECT s.owner || '/' || s.name AS address,
                    EXISTS (SELECT 1 FROM repositories WHERE owner = $2 AND lower(name) = lower($3)) AS taken,
                    (SELECT count(*) FROM repositories WHERE owner = $2) AS owned,
                    (SELECT count(*) FROM repositories WHERE owner = $2 AND fork_of IS NOT NULL) AS owned_forks,
                    (SELECT count(*) FROM repositories WHERE fork_of = $1) AS forks
             FROM repositories s WHERE s.id = $1 FOR SHARE",
        )
        .bind(source.as_str())
        .bind(owner)
        .bind(&fork.name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or_else(|| PynError::RepoNotFound(fork.address()))?;
        if row.get::<bool, _>("taken") {
            return Err(PynError::RepoExists(fork.address()));
        }
        if let Some(limit) = limits.repositories
            && stored::<_, u64>(row.get::<i64, _>("owned"), "owned")? >= limit
        {
            return Err(PynError::RepoLimitReached {
                owner: owner.to_string(),
                limit,
            });
        }
        if let Some(limit) = limits.per_repository
            && stored::<_, u64>(row.get::<i64, _>("forks"), "forks")? >= limit
        {
            let what = row.get("address");
            return Err(PynError::ForkLimitReached { what, limit });
        }
        if let Some(limit) = limits.per_owner
            && stored::<_, u64>(row.get::<i64, _>("owned_forks"), "owned_forks")? >= limit
        {
            let what = owner.to_string();
            return Err(PynError::ForkLimitReached { what, limit });
        }
        let used = match limits.storage_bytes {
            Some(_) => Some(owner_used(&mut tx, &fork.owner).await?),
            None => None,
        };
        let group_used = match &fork_group {
            Some(group) => Some(owners_used(&mut tx, &group.owners).await?),
            None => None,
        };
        // Read before the rows are copied: lists recorded in between must not leave the fork marked as read.
        let source_read: Option<Option<DateTime<Utc>>> =
            sqlx::query_scalar("SELECT pieces_read_at FROM repo_storage WHERE repo = $1")
                .bind(source.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        let picked = match copy {
            ForkCopy::All => None,
            ForkCopy::DefaultBranch { name, head, lfs } => {
                let commits = match head {
                    Some(h) => reachable_commits(&mut tx, &source, h).await?,
                    None => Vec::new(),
                };
                let trees = reachable_trees(&mut tx, &source, &commits).await?;
                let records = kept_commits(&mut tx, &source, &commits).await?;
                let blobs = tree_blobs(&mut tx, &source, &trees).await?;
                Some((commits, trees, lfs, (name, head), records, blobs))
            }
        };
        sqlx::query(
            "INSERT INTO repositories (id, owner, name, visibility, lease_hours, max_locks, max_storage_bytes, initial_policy,
                 created_at, description, link_names, link_urls, topics, allow_private_forks, fork_of, object_format,
                 import_policy)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
        )
        .bind(fork.id.as_str())
        .bind(owner)
        .bind(&fork.name)
        .bind(fork.visibility.as_str())
        .bind(column_i32(fork.settings.lease_hours, "lease hours")?)
        .bind(fork.settings.max_locks.map(|n| column_i32(n, "max locks")).transpose()?)
        .bind(fork.storage_cap.map(|n| column(n, "storage cap")).transpose()?)
        .bind(&fork.initial_policy)
        .bind(fork.created_at)
        .bind(&fork.about.description)
        .bind(link_names(&fork.about.links))
        .bind(link_urls(&fork.about.links))
        .bind(&fork.about.topics)
        .bind(fork.settings.allow_private_forks)
        .bind(source.as_str())
        .bind(fork.object_format.as_str())
        .bind(&fork.import_policy)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                PynError::RepoExists(fork.address())
            } else {
                db(e)
            }
        })?;
        let branch: Vec<String> = picked
            .iter()
            .map(|(_, _, _, (name, _), _, _)| (*name).clone())
            .collect();
        for table in FORKED_TABLES {
            let columns: Vec<String> = sqlx::query_scalar(
                "SELECT column_name::text FROM information_schema.columns
                 WHERE table_schema = current_schema() AND table_name = $1 ORDER BY ordinal_position",
            )
            .bind(table)
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
            let list = columns
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let values = columns
                .iter()
                .map(|c| {
                    if c == "repo" {
                        "$2::text".to_string()
                    } else {
                        format!("src.\"{c}\"")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let all = format!("{table} src WHERE src.repo = $1");
            let (from, array): (String, Option<&[String]>) = match &picked {
                None => (all, None),
                Some((commits, trees, lfs, _, records, blobs)) => match table {
                    "revisions" => (kept_revisions("$3"), Some(commits)),
                    "commits" => (format!("{all} AND src.id = ANY($3)"), Some(records)),
                    "commit_index" => (format!("{all} AND src.commit_id = ANY($3)"), Some(records)),
                    "commit_pointers" => (
                        format!(
                            "{all} AND src.commit_id = ANY($3) AND (src.revision = 0 OR EXISTS (SELECT 1 FROM revisions k
                                 WHERE k.repo = $2 AND k.path = src.path AND k.id = src.revision))"
                        ),
                        Some(records),
                    ),
                    "commit_lines" => (
                        format!(
                            "{all} AND src.commit_id = ANY($3) AND EXISTS (SELECT 1 FROM revisions k
                                 WHERE k.repo = $2 AND k.path = src.path AND k.id = src.revision)"
                        ),
                        Some(records),
                    ),
                    "repo_tags" => (format!("{all} AND src.commit_id = ANY($3)"), Some(commits)),
                    "branches" => (format!("{all} AND src.name = ANY($3)"), Some(&branch)),
                    "trees" => (format!("{all} AND src.id = ANY($3)"), Some(trees)),
                    "lfs_objects" => (format!("{all} AND src.oid = ANY($3)"), Some(lfs)),
                    "lfs_chunks" => (
                        format!("{all} AND src.id IN ({})", piece_ids("lfs_objects")),
                        None,
                    ),
                    "repo_objects" => (
                        format!(
                            "{all} AND (src.id IN ({KEPT_CONTENT})
                                 OR src.id IN (SELECT object FROM lfs_objects WHERE repo = $2)
                                 OR src.id IN ({}))",
                            piece_ids("repo_objects")
                        ),
                        Some(blobs),
                    ),
                    _ => (all, None),
                },
            };
            let sql = format!("INSERT INTO {table} ({list}) SELECT {values} FROM {from}");
            let mut q = sqlx::query(AssertSqlSafe(sql))
                .bind(source.as_str())
                .bind(fork.id.as_str());
            if let Some(array) = array {
                q = q.bind(array);
            }
            q.execute(&mut *tx).await.map_err(db)?;
        }
        let branch = picked.as_ref().map(|(commits, ..)| commits.as_slice());
        object_record::count_fork(&mut tx, &source, &fork.id, branch).await?;
        sqlx::query(
            "INSERT INTO path_keys (repo, path, key, fold_key)
             SELECT $2, path, key, fold_key FROM path_keys WHERE repo = $1",
        )
        .bind(source.as_str())
        .bind(fork.id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if let Some((_, _, _, (_, head), _, _)) = &picked {
            let kept =
                sqlx::query("UPDATE branches SET head = $2, is_default = true WHERE repo = $1")
                    .bind(fork.id.as_str())
                    .bind(head.as_ref().map(ObjectId::to_hex))
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
            // The source's branch was renamed or deleted since `head` was read.
            if kept.rows_affected() != 1 {
                return Err(PynError::PolicyChanged);
            }
        }
        // The policy at the head copied is applied; the source's mark may name a commit the fork lacks.
        let head: Option<Option<String>> =
            sqlx::query_scalar("SELECT head FROM branches WHERE repo = $1 AND is_default")
                .bind(fork.id.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if let Some(head) = head.flatten()
            && let Some(made) =
                policy_at(&mut tx, &fork.id, &object_id(&head, "branch head")?).await?
        {
            sqlx::query(
                "INSERT INTO applied_policies (repo, commit_id)
                 SELECT repo, commit_id FROM revisions
                 WHERE repo = $1 AND commit_id = $2 AND path = $3 AND NOT deleted",
            )
            .bind(fork.id.as_str())
            .bind(made.to_hex())
            .bind(POLICY_PATH)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        // A fork counts as its source did, and says whether its lists are still to be read.
        if let Some(read_at) = source_read {
            sqlx::query("UPDATE repo_storage SET pieces_read_at = $2 WHERE repo = $1")
                .bind(fork.id.as_str())
                .bind(read_at)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        if used.is_some() || group_used.is_some() {
            let needed = repo_used(&mut tx, &fork.id).await?;
            if let (Some(limit), Some(used)) = (limits.storage_bytes, used)
                && used.saturating_add(needed) > limit
            {
                return Err(PynError::ForkStorageLimitReached {
                    owner: owner.to_string(),
                    limit,
                    used,
                    needed,
                });
            }
            if let (Some(group), Some(used)) = (&fork_group, group_used)
                && used.saturating_add(needed) > group.max_bytes
            {
                return Err(PynError::ForkStorageLimitReached {
                    owner: format!("resource owner {}", group.name),
                    limit: group.max_bytes,
                    used,
                    needed,
                });
            }
        }
        sqlx::query("DELETE FROM repo_redirects WHERE owner = $1 AND name_lower = lower($2)")
            .bind(owner)
            .bind(&fork.name)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(fork)
    }

    async fn fork_contents(&self, repo: &RepoId, head: &ObjectId) -> Result<Vec<(ObjectId, u64)>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let commits = reachable_commits(&mut tx, repo, head).await?;
        let trees = reachable_trees(&mut tx, repo, &commits).await?;
        let mut kept = tree_blobs(&mut tx, repo, &trees).await?;
        let revised: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT DISTINCT src.content FROM {}",
            kept_revisions("$2")
        )))
        .bind(repo.as_str())
        .bind(&commits)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        kept.extend(revised);
        let rows =
            sqlx::query("SELECT id, size FROM repo_objects WHERE repo = $1 AND id = ANY($2)")
                .bind(repo.as_str())
                .bind(&kept)
                .fetch_all(&mut *tx)
                .await
                .map_err(db)?;
        tx.commit().await.map_err(db)?;
        rows.iter()
            .map(|r| {
                Ok((
                    object_id(r.get("id"), "content")?,
                    stored(r.get::<i64, _>("size"), "size")?,
                ))
            })
            .collect()
    }

    async fn list_forks(&self, source: &RepoId) -> Result<Vec<RepoRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM repositories WHERE fork_of = $1 ORDER BY owner COLLATE \"C\", name COLLATE \"C\"",
        )
        .bind(source.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(repo_from).collect()
    }

    async fn list_forks_page(
        &self,
        source: &RepoId,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> Result<Vec<RepoRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM repositories
             WHERE fork_of = $1 AND ($2::text IS NULL OR (owner COLLATE \"C\", name COLLATE \"C\") > ($2, $3))
             ORDER BY owner COLLATE \"C\", name COLLATE \"C\" LIMIT $4",
        )
        .bind(source.as_str())
        .bind(after.map(|(o, _)| o.as_str()))
        .bind(after.map(|(_, n)| n))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(repo_from).collect()
    }

    async fn fork_counts(&self, sources: &[RepoId]) -> Result<HashMap<RepoId, u64>> {
        let ids: Vec<&str> = sources.iter().map(RepoId::as_str).collect();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT fork_of, count(*) FROM repositories WHERE fork_of = ANY($1) GROUP BY fork_of",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|(id, n)| Ok((RepoId::new(id), stored(n, "forks")?)))
            .collect()
    }

    async fn count_forks(&self, source: &RepoId) -> Result<u64> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM repositories WHERE fork_of = $1")
            .bind(source.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
        stored(n, "forks")
    }

    async fn find_repo(&self, owner: &UserId, name: &str) -> Result<Option<RepoRecord>> {
        let row = sqlx::query(
            "SELECT * FROM repositories
             WHERE owner = $1 AND lower(name) = lower($2)",
        )
        .bind(owner.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(repo_from).transpose()
    }

    async fn find_repo_redirect(&self, owner: &UserId, name: &str) -> Result<Option<RepoRecord>> {
        let row = sqlx::query(
            "SELECT r.*
               FROM repo_redirects d JOIN repositories r ON r.id = d.repo_id
              WHERE d.owner = $1 AND d.name_lower = lower($2)",
        )
        .bind(owner.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(repo_from).transpose()
    }

    async fn rename_owner(
        &self,
        old: &UserId,
        new: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<RepoRecord>> {
        let ids = self.rename_owner_rows(old, new, now).await?;
        let mut moved = Vec::new();
        for id in ids {
            if let Some(r) = self.get_repo(&RepoId::new(id)).await? {
                moved.push(r);
            }
        }
        moved.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(moved)
    }

    async fn get_repo(&self, id: &RepoId) -> Result<Option<RepoRecord>> {
        let row = sqlx::query(
            "SELECT * FROM repositories
             WHERE id = $1",
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(repo_from).transpose()
    }

    async fn repos_by_id(&self, ids: &[RepoId]) -> Result<Vec<RepoRecord>> {
        let ids: Vec<&str> = ids.iter().map(RepoId::as_str).collect();
        let rows = sqlx::query("SELECT * FROM repositories WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        rows.iter().map(repo_from).collect()
    }

    async fn list_repos(&self, owner: Option<&UserId>) -> Result<Vec<RepoRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM repositories
             WHERE ($1::text IS NULL OR owner = $1) ORDER BY owner, name",
        )
        .bind(owner.map(UserId::as_str))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(repo_from).collect()
    }

    async fn list_public_repos(
        &self,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> Result<Vec<RepoRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM repositories
             WHERE visibility = 'public' AND ($1::text IS NULL OR (owner COLLATE \"C\", name COLLATE \"C\") > ($1, $2))
             ORDER BY owner COLLATE \"C\", name COLLATE \"C\" LIMIT $3",
        )
        .bind(after.map(|(o, _)| o.as_str()))
        .bind(after.map(|(_, n)| n))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(repo_from).collect()
    }

    async fn list_repos_page(
        &self,
        query: Option<&str>,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> Result<Vec<RepoRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM repositories
             WHERE ($1::text IS NULL OR (owner COLLATE \"C\", name COLLATE \"C\") > ($1, $2))
               AND ($3::text IS NULL OR strpos(lower(owner || '/' || name), $3) > 0)
             ORDER BY owner COLLATE \"C\", name COLLATE \"C\" LIMIT $4",
        )
        .bind(after.map(|(o, _)| o.as_str()))
        .bind(after.map(|(_, n)| n))
        .bind(query)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(repo_from).collect()
    }

    async fn update_repo_with_events(
        &self,
        id: &RepoId,
        update: RepoUpdate,
        events: &[EventDraft],
    ) -> Result<RepoRecord> {
        let current = self
            .get_repo(id)
            .await?
            .ok_or_else(|| PynError::RepoNotFound(id.to_string()))?;
        let icon = update.icon.as_ref().and_then(Option::as_ref);
        let restriction = update.restriction.as_ref().and_then(Option::as_ref);
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, id).await?;
        // Taken before the repository row, in the order a commit takes them.
        if update.default_branch.is_some() {
            hold_commits(&mut tx, id).await?;
        }
        let updated = sqlx::query(
            "UPDATE repositories SET name = COALESCE($2, name), visibility = COALESCE($3, visibility),
                 lease_hours = COALESCE($4, lease_hours),
                 max_locks = CASE WHEN $5 THEN $6 ELSE max_locks END,
                 allow_private_forks = CASE WHEN $5 THEN $15 ELSE allow_private_forks END,
                 max_storage_bytes = CASE WHEN $7 THEN $8 ELSE max_storage_bytes END,
                 description = CASE WHEN $9 THEN $10 ELSE description END,
                 link_names = CASE WHEN $11 THEN $12::text[] ELSE link_names END,
                 link_urls = CASE WHEN $11 THEN $20::text[] ELSE link_urls END,
                 topics = CASE WHEN $13 THEN $14::text[] ELSE topics END,
                 icon_content = CASE WHEN $16 THEN $17 ELSE icon_content END,
                 icon_type = CASE WHEN $16 THEN $18 ELSE icon_type END,
                 icon_size = CASE WHEN $16 THEN $19 ELSE icon_size END,
                 restriction = CASE WHEN $21 THEN $22 ELSE restriction END,
                 restriction_reason = CASE WHEN $21 THEN $23 ELSE restriction_reason END,
                 restricted_at = CASE WHEN $21 THEN $24 ELSE restricted_at END
             WHERE id = $1
             RETURNING *",
        )
        .bind(id.as_str())
        .bind(update.name.as_deref())
        .bind(update.visibility.map(Visibility::as_str))
        .bind(update.settings.map(|s| column_i32(s.lease_hours, "lease hours")).transpose()?)
        .bind(update.settings.is_some())
        .bind(update.settings.and_then(|s| s.max_locks).map(|n| column_i32(n, "max locks")).transpose()?)
        .bind(update.storage_cap.is_some())
        .bind(update.storage_cap.flatten().map(|n| column(n, "storage cap")).transpose()?)
        .bind(update.description.is_some())
        .bind(update.description.clone().flatten())
        .bind(update.links.is_some())
        .bind(link_names(update.links.as_deref().unwrap_or_default()))
        .bind(update.topics.is_some())
        .bind(update.topics.clone().unwrap_or_default())
        .bind(update.settings.is_some_and(|s| s.allow_private_forks))
        .bind(update.icon.is_some())
        .bind(icon.map(|i| i.content.to_hex()))
        .bind(icon.map(|i| i.kind.media_type()))
        .bind(icon.map(|i| column(i.size, "icon size")).transpose()?)
        .bind(link_urls(update.links.as_deref().unwrap_or_default()))
        .bind(update.restriction.is_some())
        .bind(restriction.map(|r| r.mode.as_str()))
        .bind(restriction.map(|r| r.reason.as_str()))
        .bind(restriction.map(|r| r.at))
        .fetch_optional(&mut *tx)
        .await;
        match updated {
            Ok(Some(row)) => {
                let moved = repo_from(&row)?;
                sqlx::query(
                    "DELETE FROM repo_redirects WHERE owner = $1 AND name_lower = lower($2)",
                )
                .bind(moved.owner.as_str())
                .bind(&moved.name)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
                if let Some(to) = &update.default_branch {
                    set_default_branch(&mut tx, id, to, &update.default_heads).await?;
                }
                self.queue_events(&mut tx, events).await?;
                tx.commit().await.map_err(db)?;
                Ok(moved)
            }
            Ok(None) => Err(PynError::RepoNotFound(id.to_string())),
            Err(e) if is_unique_violation(&e) => Err(PynError::RepoExists(format!(
                "{}/{}",
                current.owner,
                update.name.unwrap_or_default()
            ))),
            Err(e) => Err(db(e)),
        }
    }

    async fn author_appears(&self, author: &UserId) -> Result<bool> {
        // A write to a shared path is on its commit only.
        // An issue row of a live account keeps a name that account may have left.
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM revisions WHERE lower(author) = $1)
                 OR EXISTS (SELECT 1 FROM commits WHERE lower(pushed_by) = $1)
                 OR EXISTS (SELECT 1 FROM issues
                     WHERE (author_account_id IS NULL AND lower(author) = $1)
                        OR (acting_admin_account_id IS NULL AND lower(acting_admin) = $1)
                        OR (closed_by_account_id IS NULL AND lower(closed_by) = $1))
                 OR EXISTS (SELECT 1 FROM issue_comments
                     WHERE (author_account_id IS NULL AND lower(author) = $1)
                        OR (acting_admin_account_id IS NULL AND lower(acting_admin) = $1))
                 OR EXISTS (SELECT 1 FROM issue_events
                     WHERE (actor_account_id IS NULL AND lower(actor) = $1)
                        OR (acting_admin_account_id IS NULL AND lower(acting_admin) = $1)
                        OR (subject_account_id IS NULL AND lower(subject) = $1))
                 OR EXISTS (SELECT 1 FROM item_assignees WHERE account_id IS NULL AND lower(name) = $1)",
        )
        .bind(author.as_str().to_lowercase())
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    async fn owner_usage(&self, owner: &UserId) -> Result<Usage> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let repositories: i64 =
            sqlx::query_scalar("SELECT count(*) FROM repositories WHERE owner = $1")
                .bind(owner.as_str())
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        let row = sqlx::query(
            "SELECT COALESCE(SUM(s.named_bytes), 0)::bigint AS named, COALESCE(SUM(s.lfs_bytes), 0)::bigint AS lfs,
                    COALESCE(SUM(s.leftover_bytes), 0)::bigint AS failed,
                    COALESCE(SUM(s.unnamed_bytes), 0)::bigint AS unnamed,
                    COALESCE(bool_or(s.pieces_read_at IS NULL), false) AS counting
             FROM repo_storage s JOIN repositories p ON p.id = s.repo WHERE p.owner = $1",
        )
        .bind(owner.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        drop(tx);
        let bytes = |name| stored::<_, u64>(row.get::<i64, _>(name), name);
        Ok(Usage {
            repositories: stored(repositories, "repositories")?,
            members: None,
            owned_orgs: None,
            stored_bytes: bytes("named")?,
            lfs_bytes: bytes("lfs")?,
            failed_bytes: bytes("failed")?,
            unnamed_bytes: bytes("unnamed")?,
            open_upload_bytes: self.tus_held_by_owner(owner).await?,
            still_counting: row.get("counting"),
        })
    }

    async fn repo_usage(&self, repo: &RepoId) -> Result<RepoUsage> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT c.files, c.revisions,
                    COALESCE((SELECT pieces_read_at IS NULL FROM repo_storage WHERE repo = $1), false) AS counting
             FROM ({}) c",
            version_counts("$1")
        )))
        .bind(repo.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        let totals = object_record::totals(&self.pool, repo).await?;
        Ok(RepoUsage {
            stored_bytes: totals.named,
            lfs_bytes: totals.lfs,
            failed_bytes: totals.leftover,
            unnamed_bytes: totals.unnamed,
            open_upload_bytes: self.tus_held(repo).await?,
            still_counting: row.get("counting"),
            files: stored(row.get::<i64, _>("files"), "files")?,
            revisions: stored(row.get::<i64, _>("revisions"), "revisions")?,
        })
    }

    async fn repo_usages(&self, repos: &[RepoId]) -> Result<HashMap<RepoId, RepoUsage>> {
        let ids: Vec<&str> = repos.iter().map(RepoId::as_str).collect();
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT t.repo, COALESCE(s.named_bytes, 0) AS named, COALESCE(s.lfs_bytes, 0) AS lfs,
                    COALESCE(s.leftover_bytes, 0) AS failed, COALESCE(s.unnamed_bytes, 0) AS unnamed,
                    (COALESCE((SELECT SUM(received) FROM tus_sessions WHERE repo = t.repo), 0)
                   + COALESCE((SELECT SUM(size) FROM tus_removals WHERE repo = t.repo AND NOT finished), 0))::bigint AS open,
                    c.files, c.revisions, s.repo IS NOT NULL AND s.pieces_read_at IS NULL AS counting
             FROM unnest($1::text[]) AS t(repo)
             LEFT JOIN repo_storage s ON s.repo = t.repo
             CROSS JOIN LATERAL ({}) c",
            version_counts("t.repo")
        )))
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|row| {
                let bytes = |name| stored::<_, u64>(row.get::<i64, _>(name), name);
                let used = RepoUsage {
                    stored_bytes: bytes("named")?,
                    lfs_bytes: bytes("lfs")?,
                    failed_bytes: bytes("failed")?,
                    unnamed_bytes: bytes("unnamed")?,
                    open_upload_bytes: bytes("open")?,
                    still_counting: row.get("counting"),
                    files: bytes("files")?,
                    revisions: bytes("revisions")?,
                };
                Ok((RepoId::new(row.get::<String, _>("repo")), used))
            })
            .collect()
    }

    async fn repo_breakdown(&self, repo: &RepoId) -> Result<RepoBreakdown> {
        // Rows with a list of pieces count 0: their pieces, which carry a path of their own, count.
        let folders = sqlx::query(
            "SELECT CASE WHEN position('/' in first_path) > 0 THEN split_part(first_path, '/', 1) ELSE '' END AS folder,
                    count(DISTINCT first_path) FILTER (WHERE named_at IS NOT NULL) AS files,
                    COALESCE(SUM(size) FILTER (WHERE chunks IS NULL), 0)::bigint AS bytes
             FROM repo_objects WHERE repo = $1 AND first_path IS NOT NULL GROUP BY 1",
        )
        .bind(repo.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let paths = sqlx::query(
            "SELECT first_path AS path, count(*) FILTER (WHERE named_at IS NOT NULL) AS revs,
                    COALESCE(SUM(size) FILTER (WHERE chunks IS NULL), 0)::bigint AS bytes
             FROM repo_objects WHERE repo = $1 AND first_path IS NOT NULL GROUP BY first_path
             ORDER BY bytes DESC, first_path COLLATE \"C\" LIMIT $2",
        )
        .bind(repo.as_str())
        .bind(row_limit(BREAKDOWN_PATHS))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(RepoBreakdown::new(
            folders
                .iter()
                .map(|r| {
                    Ok(FolderUsage {
                        folder: r.get("folder"),
                        stored_bytes: stored(r.get::<i64, _>("bytes"), "bytes")?,
                        files: stored(r.get::<i64, _>("files"), "files")?,
                    })
                })
                .collect::<Result<_>>()?,
            paths
                .iter()
                .map(|r| {
                    Ok(PathUsage {
                        path: r.get("path"),
                        stored_bytes: stored(r.get::<i64, _>("bytes"), "bytes")?,
                        revisions: stored(r.get::<i64, _>("revs"), "revs")?,
                    })
                })
                .collect::<Result<_>>()?,
        ))
    }

    fn pulls(&self) -> &dyn pyn_core::pull::PullStore {
        self
    }

    fn issues(&self) -> &dyn pyn_core::issue::IssueStore {
        self
    }

    async fn queue_detached(&self, events: &[EventDraft]) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)
    }

    async fn delete_repo_with_events(
        &self,
        id: &RepoId,
        events: &[EventDraft],
        audit: Option<&NewAuditEvent>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .bind(DELETE_LOCK_TIMEOUT)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($1 || current_schema()::text, 0))",
        )
        .bind(RENAME_LOCK)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // Waits out recorders holding the repository, so none records after the rows below are gone.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("repo-live:{id}"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        object_record::lock_totals(&mut tx, id).await?;
        for stmt in [
            "SELECT 1 FROM locks WHERE repo = $1 ORDER BY path COLLATE \"C\" FOR UPDATE",
            "DELETE FROM locks WHERE repo = $1",
            "DELETE FROM revisions WHERE repo = $1",
            "DELETE FROM path_keys WHERE repo = $1",
            "DELETE FROM repo_commits WHERE repo = $1",
            "DELETE FROM commits WHERE repo = $1",
            "DELETE FROM commit_pointers WHERE repo = $1",
            "DELETE FROM commit_lines WHERE repo = $1",
            "DELETE FROM branches WHERE repo = $1",
            "DELETE FROM removed_policies WHERE repo = $1",
            "DELETE FROM applied_policies WHERE repo = $1",
            "DELETE FROM repo_tags WHERE repo = $1",
            "DELETE FROM trees WHERE repo = $1",
            "DELETE FROM tree_index WHERE repo = $1",
            "DELETE FROM history_authors WHERE repo = $1",
            "DELETE FROM commit_index WHERE repo = $1",
            "DELETE FROM path_events WHERE repo = $1",
            "DELETE FROM path_versions WHERE repo = $1",
            "DELETE FROM derived_filled WHERE repo = $1",
            "DELETE FROM repo_objects WHERE repo = $1",
            "DELETE FROM lfs_objects WHERE repo = $1",
            "DELETE FROM lfs_chunks WHERE repo = $1",
            "DELETE FROM tus_sessions WHERE repo = $1",
            "DELETE FROM failed_uploads WHERE repo = $1",
            "DELETE FROM repo_storage WHERE repo = $1",
            "DELETE FROM upload_reservations WHERE repo = $1",
            "DELETE FROM pull_requests WHERE repo = $1",
            "DELETE FROM repo_sequences WHERE repo = $1",
            "DELETE FROM item_labels WHERE repo = $1",
            "DELETE FROM item_assignees WHERE repo = $1",
            "DELETE FROM labels WHERE repo = $1",
            "DELETE FROM item_milestones WHERE repo = $1",
            "DELETE FROM milestones WHERE repo = $1",
            "DELETE FROM issue_comments WHERE repo = $1",
            "DELETE FROM issue_events WHERE repo = $1",
            "DELETE FROM issues WHERE repo = $1",
            "DELETE FROM pull_events WHERE repo = $1",
            "DELETE FROM pull_reviews WHERE repo = $1",
            "DELETE FROM pull_thread_comments WHERE repo = $1",
            "DELETE FROM pull_threads WHERE repo = $1",
            "DELETE FROM pull_review_requests WHERE repo = $1",
            "DELETE FROM pull_review_rules WHERE repo = $1",
        ] {
            sqlx::query(stmt)
                .bind(id.as_str())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        let removed = sqlx::query("DELETE FROM repositories WHERE id = $1")
            .bind(id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let removed = removed.rows_affected() > 0;
        if removed {
            sqlx::query("INSERT INTO deleted_repositories (id) VALUES ($1) ON CONFLICT DO NOTHING")
                .bind(id.as_str())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            self.queue_events(&mut tx, events).await?;
            if let Some(entry) = audit {
                let log = AuditScope::Repo(id.clone());
                audit::append(&mut tx, &log, vec![entry.clone()]).await?;
            }
        }
        tx.commit().await.map_err(db)?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pool_that_times_out_is_busy_not_an_internal_error() {
        assert!(matches!(
            db(sqlx::Error::PoolTimedOut),
            PynError::ServerBusy
        ));
        assert!(matches!(db(sqlx::Error::RowNotFound), PynError::Storage(_)));
    }
    use pyn_core::NewRevision;

    async fn rewound_store() -> PgMetadataStore {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        sqlx::query("DROP TABLE repositories CASCADE")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query(
            "DELETE FROM _sqlx_migrations WHERE version IN (8, 11, 42, 46, 72, 73, 74, 75, 82, 85, 100, 103)",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        store
    }

    async fn migrate(store: &PgMetadataStore) {
        sqlx::migrate!("./migrations")
            .run(store.pool())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn rows_without_path_keys_are_given_them() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "INSERT INTO repositories (id, owner, name, visibility, lease_hours, created_at) VALUES
               ('r', 'o', 'r', 'private', 8, now())",
            "INSERT INTO locks (repo, path, owner, acquired_at, expires_at) VALUES ('r', 'A/Map.UMAP', 'amy', now(), now() + interval '1 hour')",
            "INSERT INTO revisions (repo, path, id, content, author, message, created_at, size, hash_version, commit_no) VALUES ('r', 'A/Hero.PNG', 1, 'c', 'amy', 'm', now(), 0, 1, 1)",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        folds::backfill(&store.pool).await.unwrap();
        folds::backfill(&store.pool).await.unwrap();
        let fold: String = sqlx::query_scalar("SELECT fold_key FROM locks WHERE repo = 'r'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(fold, "a/map.umap");
        let key: String = sqlx::query_scalar("SELECT key FROM path_keys WHERE repo = 'r'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(key, "A/Hero.png");
        let fold: String = sqlx::query_scalar("SELECT fold_key FROM path_keys WHERE repo = 'r'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(fold, "a/hero.png");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_upgrade_ties_invitations_only_to_the_organization_they_were_made_for() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "INSERT INTO users (id, account_id, kind, created_at) VALUES
               ('kept', 'o1', 'org', now() - interval '2 days'), ('reused', 'o2', 'org', now())",
            "ALTER TABLE server_invitations DROP COLUMN org_account_id",
            "INSERT INTO server_invitations (id, secret_hash, org, org_role, created_by, created_at, expires_at)
             SELECT org, 'h', org, 'owner', 'root', now() - interval '1 day', now() + interval '1 day'
             FROM unnest(ARRAY['kept', 'reused', 'gone']) AS org",
            "DELETE FROM _sqlx_migrations WHERE version = 135",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        let tied: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT org, org_account_id FROM server_invitations ORDER BY org")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        let tied: Vec<_> = tied
            .iter()
            .map(|(o, a)| (o.as_str(), a.as_deref()))
            .collect();
        assert_eq!(
            tied,
            [("gone", None), ("kept", Some("o1")), ("reused", None)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_upgrade_ties_tokens_only_to_the_owner_they_were_made_for() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "INSERT INTO users (id, account_id, kind, created_at) VALUES
               ('alice', 'u1', 'user', now() - interval '2 days'), ('renamed', 'u2', 'user', now() - interval '2 days'),
               ('kept', 'o1', 'org', now() - interval '2 days'), ('reused', 'o2', 'org', now())",
            "ALTER TABLE tokens DROP COLUMN owner_account_id",
            "INSERT INTO tokens (id, user_id, name, secret_hash, owner, repo_access, grants, repos, created_at)
             SELECT owner, 'alice', owner, 'h', owner, 'all', '{}', '{}', now() - interval '1 day'
             FROM unnest(ARRAY['alice', 'kept', 'reused', 'renamed', 'gone']) AS owner",
            "INSERT INTO account_renames (account_id, old_name, new_name, held_from, at)
             VALUES ('u1', 'zold', 'alice', now() - interval '3 days', now() - interval '1 hour')",
            "INSERT INTO tokens (id, user_id, name, secret_hash, owner, repo_access, grants, repos, created_at, sign_in)
             VALUES ('signin', 'alice', 'signin', 'h', 'older', 'all', '{}', '{}', now() - interval '1 day', true),
                    ('before', 'alice', 'before', 'h', 'zold', 'all', '{}', '{}', now() - interval '1 day', false),
                    ('after', 'alice', 'after', 'h', 'zold', 'all', '{}', '{}', now(), false)",
            "DELETE FROM _sqlx_migrations WHERE version = 136",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        let tied: Vec<(String, Option<String>, bool)> = sqlx::query_as(
            "SELECT owner, owner_account_id, revoked_at IS NOT NULL FROM tokens WHERE id NOT IN ('signin', 'before', 'after') ORDER BY owner",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        let tied: Vec<_> = tied
            .iter()
            .map(|(o, a, r)| (o.as_str(), a.as_deref(), *r))
            .collect();
        assert_eq!(
            tied,
            [
                ("alice", Some("u1"), false),
                ("gone", None, true),
                ("kept", Some("o1"), false),
                ("renamed", None, true),
                ("reused", None, true)
            ]
        );
        let own: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT id, owner, revoked_at IS NOT NULL FROM tokens
             WHERE id IN ('signin', 'before', 'after') ORDER BY id",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        let own: Vec<_> = own
            .iter()
            .map(|(i, o, r)| (i.as_str(), o.as_str(), *r))
            .collect();
        assert_eq!(
            own,
            [
                ("after", "zold", true),
                ("before", "alice", false),
                ("signin", "alice", false)
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_upgrade_disables_webhooks_of_accounts_that_are_gone() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "INSERT INTO users (id, created_at, disabled_at) VALUES ('amy', now() - interval '2 days', NULL), ('ben', now() - interval '2 days', now()), ('cat', now() - interval '2 days', NULL), ('eve', now(), NULL)",
            "INSERT INTO account_deletions (user_id, requested_by, by_owner, scheduled_at, purge_at) VALUES ('cat', 'amy', false, now(), now() + interval '30 days')",
            "INSERT INTO webhook_subscriptions (name, url, created_at, updated_at, created_by)
             SELECT who, 'https://example.test/hook', now() - interval '1 day', now() - interval '1 day', who
             FROM unnest(ARRAY['amy', 'ben', 'cat', 'dan', 'eve', '@service:ci']) AS who",
            "DELETE FROM _sqlx_migrations WHERE version = 96",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        let enabled: Vec<String> = sqlx::query_scalar(
            "SELECT created_by FROM webhook_subscriptions WHERE enabled ORDER BY id",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(enabled, ["amy", "@service:ci"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_previous_release_queues_nothing_for_an_organization_webhook() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        // The inserts of the previous release, which knows neither `org_id` nor `owner_id`.
        for stmt in [
            "INSERT INTO users (id, created_at, kind, account_id) VALUES ('acme', now(), 'org', 'oacme')",
            "INSERT INTO webhook_subscriptions (name, url, created_at, updated_at, created_by, org_id)
             VALUES ('org', 'https://example.test/a', now(), now(), 'amy', 'oacme')",
            "INSERT INTO webhook_subscriptions (name, url, created_at, updated_at, created_by)
             VALUES ('server', 'https://example.test/b', now(), now(), 'amy')",
            "INSERT INTO webhook_events (event_type, payload, created_at) VALUES ('account.created', '{}', now())",
            "INSERT INTO webhook_deliveries (subscription_id, event_id, next_attempt_at, created_at)
             SELECT s.id, e.id, now(), now() FROM webhook_subscriptions s, webhook_events e",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        let queued: Vec<String> = sqlx::query_scalar(
            "SELECT s.name FROM webhook_deliveries d JOIN webhook_subscriptions s ON s.id = d.subscription_id",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(queued, ["server"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_upgrade_takes_lock_events_off_server_subscriptions() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "ALTER TABLE webhook_subscriptions DROP COLUMN repo_id CASCADE",
            "INSERT INTO webhook_subscriptions (name, url, event_types, created_at, updated_at, created_by) VALUES
             ('all', 'https://example.test/a', '{}', now(), now(), 'amy'),
             ('mixed', 'https://example.test/b', '{lock.acquired,account.created,lock.forced}', now(), now(), 'amy'),
             ('locks', 'https://example.test/c', '{lock.acquired,lock.released}', now(), now(), 'amy')",
            "INSERT INTO webhook_events (event_type, payload, created_at) VALUES ('lock.acquired', '{}', now()), ('account.created', '{}', now())",
            "INSERT INTO webhook_deliveries (subscription_id, event_id, next_attempt_at, created_at)
             SELECT s.id, e.id, now(), now() FROM webhook_subscriptions s, webhook_events e",
            "DELETE FROM _sqlx_migrations WHERE version = 104",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        let subs: Vec<(String, Vec<String>, bool)> = sqlx::query_as(
            "SELECT name, event_types, enabled FROM webhook_subscriptions ORDER BY id",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            subs,
            [
                ("all".to_string(), vec![], true),
                (
                    "mixed".to_string(),
                    vec!["account.created".to_string()],
                    true
                ),
                ("locks".to_string(), vec![], false),
            ]
        );
        let queued: Vec<String> = sqlx::query_scalar(
            "SELECT e.event_type FROM webhook_deliveries d JOIN webhook_events e ON e.id = d.event_id",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(queued, ["account.created"; 3]);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_single_repository_data_is_registered_under_its_oldest_admin() {
        let store = rewound_store().await;
        for stmt in [
            "INSERT INTO users (id, created_at) VALUES ('zed', now() - interval '3 days'), ('amy', now() - interval '2 days'), ('bob', now() - interval '1 day')",
            "INSERT INTO memberships (repo, user_id, role) VALUES ('default', 'zed', 'reader'), ('default', 'bob', 'admin'), ('default', 'amy', 'admin')",
            "INSERT INTO locks (repo, path, owner, acquired_at, expires_at) VALUES ('default', 'a', 'amy', now(), now() + interval '1 hour')",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;

        let repo = store
            .find_repo(&UserId::new("amy"), "default")
            .await
            .unwrap();
        let repo = repo.expect("registered under the oldest admin");
        assert_eq!(repo.id, RepoId::new("default"));
        assert_eq!(repo.visibility, Visibility::Private);
        assert_eq!(repo.settings, RepoSettings::default());
        assert_eq!(store.list_repos(None).await.unwrap().len(), 1);
        let locks = store.list_locks(&repo.id, Utc::now()).await.unwrap();
        assert_eq!(locks.len(), 1, "existing data stays under the same id");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_object_format_defaults_and_an_unknown_one_is_refused() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        // An insert naming no format, as an earlier release makes it.
        for stmt in [
            "INSERT INTO users (id, created_at) VALUES ('alice', now())",
            "INSERT INTO repositories (id, owner, name, visibility, lease_hours, created_at) VALUES
               ('r1', 'alice', 'game', 'private', 8, now())",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        let id = RepoId::new("r1");
        let found = store.get_repo(&id).await.unwrap().unwrap();
        assert_eq!(found.object_format, ObjectFormat::Sha256);
        sqlx::query("UPDATE repositories SET object_format = 'sha1'")
            .execute(&store.pool)
            .await
            .unwrap();
        let error = store.get_repo(&id).await.unwrap_err().to_string();
        assert!(error.contains("unknown object format"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_website_becomes_a_link_named_website() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "ALTER TABLE repositories DROP COLUMN link_names, DROP COLUMN link_urls, ADD COLUMN website text",
            "DELETE FROM _sqlx_migrations WHERE version = 82",
            "INSERT INTO users (id, created_at) VALUES ('alice', now())",
            "INSERT INTO repositories (id, owner, name, visibility, lease_hours, created_at, website) VALUES
               ('r1', 'alice', 'game', 'private', 8, now(), 'https://example.com'),
               ('r2', 'alice', 'tools', 'private', 8, now(), NULL)",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        let linked = store.get_repo(&RepoId::new("r1")).await.unwrap().unwrap();
        assert_eq!(
            linked.about.links,
            [RepoLink {
                name: "Website".into(),
                url: "https://example.com".into(),
            }]
        );
        let bare = store.get_repo(&RepoId::new("r2")).await.unwrap().unwrap();
        assert!(bare.about.links.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn existing_tokens_map_onto_owners_repository_access_and_grants() {
        use pyn_core::{AccessStore, GrantLevel, RepoAccess, TokenId, TokenResource};
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "ALTER TABLE tokens ADD COLUMN permissions text[]",
            "ALTER TABLE tokens DROP COLUMN description, DROP COLUMN owner, DROP COLUMN repo_access, DROP COLUMN grants",
            "DELETE FROM _sqlx_migrations WHERE version IN (56, 57)",
            "INSERT INTO users (id, created_at) VALUES ('alice', now())",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        let legacy = [
            ("aaaaaaaaaaaa", "{read,checkin}", "{alice/game}", false),
            (
                "bbbbbbbbbbbb",
                "{read,lock,force_unlock,view_audit}",
                "{}",
                false,
            ),
            (
                "cccccccccccc",
                "{edit_policy,manage_users,manage_roles,restore}",
                "{alice/game,alice/lobby}",
                false,
            ),
            (
                "dddddddddddd",
                "{read,lock,checkin,restore,force_unlock,edit_policy,manage_users,manage_roles,view_audit}",
                "{}",
                true,
            ),
        ];
        for (id, permissions, repos, sign_in) in legacy {
            sqlx::query(
                "INSERT INTO tokens (id, user_id, name, secret_hash, permissions, repos, created_at, sign_in)
                 VALUES ($1, 'alice', 't', 'h', $2::text[], $3::text[], now(), $4)",
            )
            .bind(id)
            .bind(permissions)
            .bind(repos)
            .bind(sign_in)
            .execute(&store.pool)
            .await
            .unwrap();
        }
        migrate(&store).await;

        let get = |id: &'static str| {
            let store = &store;
            async move {
                AccessStore::get_token(store, &TokenId(id.into()))
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        use GrantLevel::*;
        use TokenResource::*;
        let t = get("aaaaaaaaaaaa").await;
        assert_eq!(
            (t.owner.as_str(), t.repo_access),
            ("alice", RepoAccess::Selected)
        );
        assert_eq!(t.repos, [RepoId::new("alice/game")]);
        assert_eq!(
            t.grants,
            [(Metadata, Read), (Contents, Write), (Locks, Read)].into()
        );
        let t = get("bbbbbbbbbbbb").await;
        assert_eq!(t.repo_access, RepoAccess::All);
        assert_eq!(
            t.grants,
            [
                (Metadata, Read),
                (Contents, Read),
                (Locks, Admin),
                (Audit, Read)
            ]
            .into()
        );
        let t = get("cccccccccccc").await;
        assert_eq!(t.repo_access, RepoAccess::Selected);
        assert_eq!(
            t.grants,
            [
                (Metadata, Read),
                (Contents, Write),
                (Locks, Read),
                (Policy, Write),
                (Members, Write),
                (Administration, Write)
            ]
            .into()
        );
        let t = get("dddddddddddd").await;
        assert!(t.sign_in && t.repo_access == RepoAccess::All);
        assert_eq!(t.grants, pyn_core::TokenRecord::full_grants());
        assert_eq!(t.permissions(), pyn_core::Permission::ALL.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_token_holding_contents_and_no_locks_gains_locks_read() {
        use pyn_core::{AccessStore, GrantLevel::*, TokenId, TokenResource::*};
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 57")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO users (id, created_at) VALUES ('alice', now())")
            .execute(&store.pool)
            .await
            .unwrap();
        let rows = [
            ("aaaaaaaaaaaa", "{metadata:read,contents:read}", false),
            ("bbbbbbbbbbbb", "{metadata:read,contents:write}", false),
            (
                "cccccccccccc",
                "{metadata:read,contents:read,locks:write}",
                false,
            ),
            ("dddddddddddd", "{metadata:read,audit:read}", false),
            (
                "eeeeeeeeeeee",
                "{metadata:read,contents:write,locks:admin}",
                true,
            ),
        ];
        for (id, grants, sign_in) in rows {
            sqlx::query(
                "INSERT INTO tokens (id, user_id, name, secret_hash, owner, repo_access, repos, grants, created_at, sign_in)
                 VALUES ($1, 'alice', 't', 'h', 'alice', 'all', '{}', $2::text[], now(), $3)",
            )
            .bind(id)
            .bind(grants)
            .bind(sign_in)
            .execute(&store.pool)
            .await
            .unwrap();
        }
        migrate(&store).await;
        let grants = |id: &'static str| {
            let store = &store;
            async move {
                AccessStore::get_token(store, &TokenId(id.into()))
                    .await
                    .unwrap()
                    .unwrap()
                    .grants
            }
        };
        assert_eq!(
            grants("aaaaaaaaaaaa").await,
            [(Metadata, Read), (Contents, Read), (Locks, Read)].into()
        );
        assert_eq!(
            grants("bbbbbbbbbbbb").await,
            [(Metadata, Read), (Contents, Write), (Locks, Read)].into()
        );
        assert_eq!(
            grants("cccccccccccc").await,
            [(Metadata, Read), (Contents, Read), (Locks, Write)].into()
        );
        assert_eq!(
            grants("dddddddddddd").await,
            [(Metadata, Read), (Audit, Read)].into()
        );
        assert_eq!(
            grants("eeeeeeeeeeee").await,
            [(Metadata, Read), (Contents, Write), (Locks, Admin)].into()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn an_empty_database_gets_no_default_repository() {
        let store = rewound_store().await;
        migrate(&store).await;
        assert!(store.list_repos(None).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_path_history_page_agrees_with_the_whole_history_on_every_branch() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        use pyn_object::Algorithm;
        let hex = |n: usize| ObjectId::from_hex(Algorithm::Sha256, &format!("{n:064x}")).unwrap();
        // Two lines that cross by merges, a long side one, and one second for all but a skewed commit.
        let crossed: &[&[usize]] = &[
            &[],
            &[1],
            &[1],
            &[2, 3],
            &[3],
            &[4],
            &[5, 4],
            &[5],
            &[6, 7],
            &[8],
            &[9, 10],
            &[2],
        ];
        // A merge whose first parent is older than the line beside it, and a version on neither.
        let forked: &[&[usize]] = &[&[], &[1], &[2], &[3], &[1], &[2, 4]];
        for (repo, parents) in [("r", crossed), ("s", forked)] {
            for (i, parents) in parents.iter().enumerate() {
                let seq = i + 1;
                let ids: Vec<String> = parents.iter().map(|p| hex(*p).to_hex()).collect();
                sqlx::query(
                    "INSERT INTO commits (repo, seq, id, parent, tree, author_name, author_email, author_offset,
                         committer_name, committer_email, committer_offset, created_at, authored_at, message, parents, raw)
                     VALUES ($6, $1, $2, $3, $2, 'a', 'a@pyn.invalid', 0, 'a', 'a@pyn.invalid', 0,
                         to_timestamp($5), to_timestamp($5), 'm', $4, ''::bytea)",
                )
                .bind(column(seq as u64, "sequence").unwrap())
                .bind(hex(seq).to_hex())
                .bind(ids.first())
                .bind(&ids)
                .bind(if seq == 6 { 10.0 } else { 1_700_000_000.0 })
                .bind(repo)
                .execute(&store.pool)
                .await
                .unwrap();
                // Every commit but the root makes a version.
                if i > 0 {
                    sqlx::query(
                        "INSERT INTO revisions (repo, path, id, content, author, message, created_at, size, hash_version, commit_no, commit_id)
                         VALUES ($4, 'a', $1, repeat('1', 64), 'u', 'm', now(), 1, 1, $2, $3)",
                    )
                    .bind(i64::try_from(i).unwrap())
                    .bind(column(seq as u64, "sequence").unwrap())
                    .bind(hex(seq).to_hex())
                    .bind(repo)
                    .execute(&store.pool)
                    .await
                    .unwrap();
                }
            }
            let (repo, path) = (RepoId::new(repo), RepoPath::new("a").unwrap());
            let ids = |rows: Vec<Revision>| rows.iter().map(|r| r.id.0).collect::<Vec<_>>();
            for tip in (1..=parents.len()).map(Some).chain([None]) {
                let tip = tip.map(hex);
                let whole = ids(store.history(&repo, &path, tip.as_ref()).await.unwrap());
                for limit in 1..=parents.len() {
                    for newest_first in [false, true] {
                        let (mut seen, mut from) = (Vec::new(), None);
                        loop {
                            let seek = match newest_first {
                                true => PathSeek::Before(from),
                                false => PathSeek::After(from),
                            };
                            let page = store
                                .history_page(&repo, &path, tip.as_ref(), seek, limit)
                                .await
                                .unwrap();
                            from = page.last().map(|r| r.id);
                            let full = page.len() == limit;
                            seen.extend(ids(page));
                            if !full {
                                break;
                            }
                        }
                        if newest_first {
                            seen.reverse();
                        }
                        assert_eq!(
                            seen, whole,
                            "{repo:?}, tip {tip:?}, limit {limit}, {newest_first}"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn existing_commits_get_the_bytes_their_ids_were_derived_from() {
        use pyn_object::{Algorithm, Commit as GitCommit, Signature};
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "ALTER TABLE commits DROP COLUMN raw",
            "DELETE FROM _sqlx_migrations WHERE version = 29",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        let hex =
            |c: char| ObjectId::from_hex(Algorithm::Sha256, &c.to_string().repeat(64)).unwrap();
        let sig = |name: &str, offset| Signature {
            name: name.as_bytes().to_vec(),
            email: format!("{name}@pyn.invalid").into_bytes(),
            time: 1_700_000_000,
            offset_minutes: offset,
        };
        let cases = [
            (vec![], 0, "root", None),
            (vec![hex('1'), hex('2')], -330, "merge\n", None),
            (
                vec![hex('1')],
                90,
                "signed",
                Some("-----BEGIN-----\n\nabc\n-----END-----"),
            ),
        ];
        let mut ids = Vec::new();
        for (seq, (parents, offset, message, signature)) in cases.iter().enumerate() {
            let git = GitCommit {
                tree: hex('a'),
                parents: parents.clone(),
                author: sig("alice", *offset),
                committer: sig("alice", *offset),
                extra_headers: signature
                    .iter()
                    .map(|s| (b"gpgsig".to_vec(), s.as_bytes().to_vec()))
                    .collect(),
                message: format!("{}\n", message.trim_end_matches('\n')).into_bytes(),
            };
            let id = git.id(Algorithm::Sha256).unwrap();
            ids.push(id);
            sqlx::query(
                "INSERT INTO commits (repo, seq, id, parent, tree, author_name, author_email, author_offset,
                                      committer_name, committer_email, committer_offset, created_at, authored_at, message, signature, parents)
                 VALUES ('r', $1, $2, $3, $4, 'alice', 'alice@pyn.invalid', $5, 'alice', 'alice@pyn.invalid', $5, to_timestamp(1700000000), to_timestamp(1700000000), $6, $7, $8)",
            )
            .bind(i64::try_from(seq).unwrap() + 1)
            .bind(id.to_hex())
            .bind(parents.first().map(ObjectId::to_hex))
            .bind(hex('a').to_hex())
            .bind(offset)
            .bind(message)
            .bind(signature)
            .bind(parents.iter().map(ObjectId::to_hex).collect::<Vec<_>>())
            .execute(&store.pool)
            .await
            .unwrap();
        }
        migrate(&store).await;
        let repo = RepoId::new("r");
        for id in ids {
            let c = store.get_commit(&repo, &id).await.unwrap().unwrap();
            c.verify().unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn existing_revisions_seed_the_per_repository_object_record() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "DROP TABLE repo_objects",
            "DELETE FROM _sqlx_migrations WHERE version = 34",
            "INSERT INTO revisions (repo, path, id, content, author, message, created_at, size, hash_version, commit_no) VALUES
               ('r', 'a', 1, repeat('1', 64), 'u', 'm', now(), 5, 1, 1),
               ('r', 'b', 1, repeat('1', 64), 'u', 'm', now(), 5, 1, 2),
               ('r', 'c', 1, repeat('2', 64), 'u', 'm', now(), 7, 1, 3)",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT id, size FROM repo_objects WHERE repo = 'r' ORDER BY id")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert_eq!(rows, [("1".repeat(64), 5), ("2".repeat(64), 7)]);
        // Migration 0117 does not run again here, so its columns are put back before its backfill.
        sqlx::query(
            "ALTER TABLE repo_objects ADD COLUMN recorded_at timestamptz NOT NULL DEFAULT now(),
                 ADD COLUMN named_at timestamptz, ADD COLUMN first_path text, ADD COLUMN chunks bytea",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        store.backfill_object_record().await.unwrap();
        let repo = RepoId::new("r");
        assert_eq!(store.unreferenced_bytes(&repo).await.unwrap(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn existing_revisions_get_commit_numbers_in_time_order_with_changesets_grouped() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "DROP TABLE repo_commits",
            "ALTER TABLE revisions DROP COLUMN commit_no",
            "DELETE FROM _sqlx_migrations WHERE version = 22",
            "INSERT INTO repositories (id, owner, name, visibility, lease_hours, created_at) VALUES
               ('r', 'o', 'r', 'private', 8, now()), ('other', 'o', 'other', 'private', 8, now())",
            "INSERT INTO revisions (repo, path, id, content, author, message, created_at, changeset, hash_version) VALUES
               ('r', 'a', 1, repeat('1', 64), 'u', 'm', now() - interval '3 hours', NULL, 1),
               ('r', 'b', 1, repeat('2', 64), 'u', 'm', now() - interval '2 hours', 'cs', 1),
               ('r', 'c', 1, repeat('2', 64), 'u', 'm', now() - interval '2 hours', 'cs', 1),
               ('r', 'a', 2, repeat('3', 64), 'u', 'm', now() - interval '1 hours', NULL, 1),
               ('other', 'a', 1, repeat('1', 64), 'u', 'm', now(), NULL, 1)",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        let done = store.migrate_history().await.unwrap();
        assert_eq!((done.repositories, done.commits), (2, 4));
        assert_eq!(store.migrate_history().await.unwrap(), Default::default());

        let repo = RepoId::new("r");
        let commits = store.commits(&repo, None, None, 10).await.unwrap();
        let shape: Vec<usize> = commits.iter().map(|c| c.revisions.len()).collect();
        assert_eq!(shape, vec![1, 2, 1]);
        assert_eq!(commits[0].parents, vec![commits[1].id]);
        assert_eq!(commits[1].parents, vec![commits[2].id]);
        assert!(commits[2].parents.is_empty());
        for c in &commits {
            c.verify().unwrap();
            assert!(
                c.revisions
                    .iter()
                    .all(|r| r.commit == c.id && r.person.is_none() && r.hash_version == 1)
            );
        }
        let snap = store.snapshot(&repo, &commits[1].id).await.unwrap();
        let ids: Vec<u64> = snap.iter().map(|r| r.id.0).collect();
        assert_eq!(ids, vec![1, 1, 1]);
        let head = store.snapshot(&repo, &commits[0].id).await.unwrap();
        assert_eq!(head.len(), 3);

        assert_eq!(store.migrate_branches().await.unwrap().pointers, 0);
        sqlx::query("DELETE FROM commit_pointers")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM branches")
            .execute(&store.pool)
            .await
            .unwrap();
        let done = store.migrate_branches().await.unwrap();
        assert_eq!((done.branches, done.pointers), (2, 5));
        assert_eq!(store.migrate_branches().await.unwrap(), Default::default());
        let main = store.get_branch(&repo, "main").await.unwrap().unwrap();
        assert_eq!((main.default, main.head), (true, Some(commits[0].id)));
        let other = store
            .get_branch(&RepoId::new("other"), "main")
            .await
            .unwrap()
            .unwrap();
        assert!(other.head.is_some());
        let migrated = store.snapshot(&repo, &commits[0].id).await.unwrap();
        let ids: Vec<u64> = migrated.iter().map(|r| r.id.0).collect();
        assert_eq!(ids, vec![2, 1, 1]);
        let at = store
            .revision_at(&repo, &commits[1].id, &RepoPath::new("a").unwrap())
            .await
            .unwrap();
        assert_eq!(at.map(|r| r.id.0), Some(1));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_start_leaves_an_empty_default_branch_beside_other_branches_empty() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        let repo = RepoId::new("r");
        let rev = NewRevision {
            path: RepoPath::new("a").unwrap(),
            content: ObjectId::from_hex(REPO_ALGORITHM, &"1".repeat(64)).unwrap(),
            file_mode: FileMode::Regular,
            author: UserId::new("u"),
            person: Person::for_user(&UserId::new("u"), None),
            message: "m".into(),
            created_at: Utc::now(),
            restored_from: None,
            mode: Mode::Shared,
            deleted: false,
            size: 1,
            changeset: None,
            from_client: false,
            pieces: Vec::new(),
        };
        store
            .commit_revision(&repo, rev, None, None, Utc::now())
            .await
            .unwrap();
        // As a repository with an empty default `trunk` looks after a push to another branch.
        for stmt in [
            "UPDATE branches SET name = 'side', is_default = false",
            "INSERT INTO branches (repo, name, head, is_default, created_at, created_by)
             VALUES ('r', 'trunk', NULL, true, now(), 'u')",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        assert_eq!(store.migrate_branches().await.unwrap().branches, 0);
        let default = store.default_branch(&repo).await.unwrap().unwrap();
        assert_eq!((default.name.as_str(), default.head), ("trunk", None));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn existing_audit_events_get_their_version_and_unversioned_ones_still_verify() {
        use pyn_core::integrity::{BreakKind, verify_audit};
        use pyn_core::{AuditAction, AuditScope, AuditStore, NewAuditEvent};

        async fn log(store: &PgMetadataStore, scope: &AuditScope) -> Vec<pyn_core::AuditEvent> {
            let q = pyn_core::AuditQuery {
                limit: 10,
                ..Default::default()
            };
            let mut events = AuditStore::list(store, scope, &q).await.unwrap();
            events.reverse();
            events
        }

        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        let scope = AuditScope::Server;
        let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let plain = NewAuditEvent {
            at,
            actor: pyn_core::UserId::new("amy"),
            acting_admin: None,
            action: AuditAction::Checkout,
            path: None,
            detail: String::new(),
            times: Default::default(),
        };
        let acted = NewAuditEvent {
            acting_admin: Some(pyn_core::UserId::new("root")),
            ..plain.clone()
        };
        let timed = NewAuditEvent {
            times: [("expires_at".to_string(), at)].into(),
            ..plain.clone()
        };
        for event in [plain, acted, timed] {
            AuditStore::record(&store, &scope, event).await.unwrap();
        }
        let before = log(&store, &scope).await;

        for stmt in [
            "ALTER TABLE audit_events DROP COLUMN hash_version",
            "DELETE FROM _sqlx_migrations WHERE version = 101",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        let mut events = log(&store, &scope).await;
        assert_eq!(events, before, "versions filled in, hashes unchanged");

        // What a release without the column leaves behind.
        sqlx::query("UPDATE audit_events SET hash_version = NULL")
            .execute(&store.pool)
            .await
            .unwrap();
        events = log(&store, &scope).await;
        assert!(events.iter().all(|e| e.hash_version.is_none()));
        assert!(verify_audit(&scope, &events).is_empty());

        sqlx::query("UPDATE audit_events SET hash_version = 99 WHERE id = $1")
            .bind(events[1].id)
            .execute(&store.pool)
            .await
            .unwrap();
        events = log(&store, &scope).await;
        assert_eq!(
            verify_audit(&scope, &events),
            vec![(events[1].id, BreakKind::Version)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn scheme_tags_fill_in_for_old_rows_and_earlier_release_inserts_still_read() {
        use pyn_core::{AccessStore, SealScheme, TotpAlgorithm, WebhookStore};

        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "ALTER TABLE webhook_secrets DROP COLUMN seal_scheme",
            "ALTER TABLE account_factors DROP COLUMN seal_scheme, DROP COLUMN algorithm",
            "ALTER TABLE sessions DROP COLUMN hash_scheme",
            "ALTER TABLE recovery_codes DROP COLUMN hash_scheme",
            "ALTER TABLE email_verifications DROP COLUMN hash_scheme",
            "ALTER TABLE tokens DROP COLUMN hash_scheme",
            "ALTER TABLE service_credentials DROP COLUMN hash_scheme",
            "DELETE FROM _sqlx_migrations WHERE version = 102",
            "INSERT INTO users (id, created_at) VALUES ('amy', now())",
            "INSERT INTO webhook_subscriptions (id, name, url, created_at, updated_at, created_by)
             VALUES (1, 'hook', 'https://example.test/h', now(), now(), 'amy')",
            "INSERT INTO webhook_secrets (subscription_id, secret, encrypted, key_id, created_at)
             VALUES (1, '\\x0102', true, 'k', now()), (1, '\\x0304', false, NULL, now())",
            "INSERT INTO account_factors (id, user_id, kind, label, secret, encrypted, key_id, created_at, confirmed_at)
             VALUES ('f1', 'amy', 'totp', 'a', '\\x0102', true, 'k', now(), now()),
                    ('f2', 'amy', 'totp', 'b', '\\x0304', false, NULL, now(), now())",
            "INSERT INTO sessions (id_hash, user_id, csrf_token, created_at, expires_at)
             VALUES ('aa11', 'amy', 'c', now(), now() + interval '1 day')",
            "INSERT INTO recovery_codes (user_id, code_hash, created_at) VALUES ('amy', 'bb22', now())",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;

        async fn texts(store: &PgMetadataStore, sql: &str) -> Vec<Option<String>> {
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
                .fetch_all(&store.pool)
                .await
                .unwrap()
        }
        let tags = |tag: &str| vec![Some(tag.to_string())];
        assert_eq!(
            texts(
                &store,
                "SELECT seal_scheme FROM webhook_secrets ORDER BY id"
            )
            .await,
            [Some("aes-256-gcm-v1".to_string()), None]
        );
        assert_eq!(
            texts(
                &store,
                "SELECT seal_scheme FROM account_factors ORDER BY id"
            )
            .await,
            [Some("aes-256-gcm-v1".to_string()), None]
        );
        assert_eq!(
            texts(&store, "SELECT DISTINCT algorithm FROM account_factors").await,
            tags("SHA1")
        );
        assert_eq!(
            texts(&store, "SELECT hash_scheme FROM sessions").await,
            tags("sha256")
        );
        assert_eq!(
            texts(&store, "SELECT hash_scheme FROM recovery_codes").await,
            tags("recovery-sha256-v1")
        );
        assert_eq!(
            texts(&store, "SELECT id_hash FROM sessions").await,
            tags("aa11"),
            "digests are untouched"
        );

        // What an earlier release inserts: no scheme columns.
        for stmt in [
            "INSERT INTO sessions (id_hash, user_id, csrf_token, created_at, expires_at)
             VALUES ('cc33', 'amy', 'c', now(), now() + interval '1 day')",
            "INSERT INTO webhook_secrets (subscription_id, secret, encrypted, key_id, created_at)
             VALUES (1, '\\x0506', true, 'k', now())",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        assert!(store.get_session("cc33").await.unwrap().is_some());
        let secrets = store.list_active_secrets(1).await.unwrap();
        assert_eq!(
            secrets.iter().map(|s| s.seal_scheme).collect::<Vec<_>>(),
            [Some(SealScheme::CURRENT), None, Some(SealScheme::CURRENT)]
        );
        let factors = store
            .factors_of(&pyn_core::UserId::new("amy"))
            .await
            .unwrap();
        assert_eq!(factors[0].algorithm, TotpAlgorithm::Sha1);
        assert_eq!(factors[0].seal_scheme, Some(SealScheme::CURRENT));
        assert_eq!(factors[1].seal_scheme, None);

        for stmt in [
            "UPDATE sessions SET hash_scheme = 'sha3' WHERE id_hash = 'cc33'",
            "UPDATE webhook_secrets SET seal_scheme = 'rot13' WHERE id = 1",
            "UPDATE account_factors SET algorithm = 'MD5' WHERE id = 'f2'",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        assert!(store.get_session("cc33").await.is_err());
        assert!(store.list_active_secrets(1).await.is_err());
        assert!(
            store
                .factors_of(&pyn_core::UserId::new("amy"))
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn existing_revisions_and_events_are_hashed_once_in_chain_order() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "INSERT INTO revisions (repo, path, id, content, author, message, created_at, commit_no, hash_version) VALUES
               ('r', 'a', 1, repeat('1', 64), 'u', 'm1', '2026-01-01T00:00:00.123456Z', 1, 1),
               ('r', 'a', 2, repeat('2', 64), 'u', 'm2', '2026-01-02T00:00:00Z', 2, 1),
               ('r', 'b', 1, repeat('3', 64), 'u', 'm3', '2026-01-03T00:00:00Z', 3, 1)",
            "INSERT INTO audit_events (repo, at, actor, action, path, detail) VALUES
               ('r', '2026-01-01T00:00:00Z', 'u', 'checkin', 'a', 'd1'),
               ('@server', '2026-01-02T00:00:00Z', 'u', 'admin_granted', NULL, 'd2'),
               ('r', '2026-01-03T00:00:00Z', 'u', 'checkin', 'a', 'd3'),
               ('@org:acme', '2026-01-04T00:00:00Z', 'u', 'org_created', NULL, 'd4'),
               ('@server', '2026-01-05T00:00:00Z', 'u', 'admin_revoked', NULL, 'd5'),
               ('@org:acme', '2026-01-06T00:00:00Z', 'u', 'org_member_added', NULL, 'd6')",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        hashing::backfill(&store.pool).await.unwrap();

        let repo = RepoId::new("r");
        let a = store
            .history(&repo, &RepoPath::new("a").unwrap(), None)
            .await
            .unwrap();
        assert!(pyn_core::integrity::verify_revisions(&a).is_empty());
        assert_eq!(a[1].previous.as_ref(), Some(&a[0].hash));
        let b = store
            .history(&repo, &RepoPath::new("b").unwrap(), None)
            .await
            .unwrap();
        assert_eq!(b[0].previous, None);

        let scope = pyn_core::AuditScope::Repo(repo);
        let q = pyn_core::AuditQuery {
            limit: 10,
            ..Default::default()
        };
        let mut events = pyn_core::AuditStore::list(&store, &scope, &q)
            .await
            .unwrap();
        events.reverse();
        assert!(pyn_core::integrity::verify_audit(&scope, &events).is_empty());
        assert_eq!(events.len(), 2);

        for scope in [
            pyn_core::AuditScope::Server,
            pyn_core::AuditScope::Org(pyn_core::UserId::new("acme")),
        ] {
            let mut events = pyn_core::AuditStore::list(&store, &scope, &q)
                .await
                .unwrap();
            events.reverse();
            assert_eq!(events.len(), 2, "{scope:?}");
            assert!(pyn_core::integrity::verify_audit(&scope, &events).is_empty());
        }

        let before: Vec<String> =
            sqlx::query_scalar("SELECT hash FROM revisions ORDER BY repo, path, id")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        hashing::backfill(&store.pool).await.unwrap();
        let after: Vec<String> =
            sqlx::query_scalar("SELECT hash FROM revisions ORDER BY repo, path, id")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert_eq!(before, after, "a second run changes nothing");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_row_edited_in_sql_fails_verification() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        let repo = RepoId::new("r");
        let path = RepoPath::new("a").unwrap();
        for i in 0..2u64 {
            let rev = NewRevision {
                path: path.clone(),
                content: ObjectId::from_hex(REPO_ALGORITHM, &format!("{:064x}", i + 1)).unwrap(),
                file_mode: FileMode::Regular,
                author: UserId::new("u"),
                person: Person::for_user(&UserId::new("u"), None),
                message: "m".into(),
                created_at: "2026-01-01T00:00:00.123456789Z".parse().unwrap(),
                restored_from: None,
                mode: Mode::Exclusive,
                deleted: false,
                size: 1,
                changeset: None,
                from_client: false,
                pieces: Vec::new(),
            };
            let base = (i > 0).then_some(RevisionId(i));
            store
                .commit_revision(&repo, rev, base, None, Utc::now())
                .await
                .unwrap();
        }
        let revs = store.history(&repo, &path, None).await.unwrap();
        assert!(pyn_core::integrity::verify_revisions(&revs).is_empty());

        sqlx::query("UPDATE revisions SET author = 'mallory' WHERE id = 1")
            .execute(&store.pool)
            .await
            .unwrap();
        let revs = store.history(&repo, &path, None).await.unwrap();
        assert_eq!(pyn_core::integrity::verify_revisions(&revs).len(), 1);

        sqlx::query("UPDATE revisions SET author = 'u' WHERE id = 1")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE revisions SET hash_version = 2 WHERE id = 2")
            .execute(&store.pool)
            .await
            .unwrap();
        let revs = store.history(&repo, &path, None).await.unwrap();
        let found = pyn_core::integrity::verify_revisions(&revs);
        assert_eq!(found, vec![(RevisionId(2), pyn_core::BreakKind::Version)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_version_2_revision_keeps_verifying_with_its_own_message() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        let repo = RepoId::new("r");
        let (same, other) = (
            RepoPath::new("same").unwrap(),
            RepoPath::new("other").unwrap(),
        );
        for (n, path) in [&same, &other].into_iter().enumerate() {
            let rev = NewRevision {
                path: path.clone(),
                content: ObjectId::from_hex(REPO_ALGORITHM, &format!("{:064x}", n + 1)).unwrap(),
                file_mode: FileMode::Regular,
                author: UserId::new("u"),
                person: Person::for_user(&UserId::new("u"), None),
                message: "from the commit".into(),
                created_at: "2026-01-01T00:00:00Z".parse().unwrap(),
                restored_from: None,
                mode: Mode::Exclusive,
                deleted: false,
                size: 1,
                changeset: None,
                from_client: false,
                pieces: Vec::new(),
            };
            store
                .commit_revision(&repo, rev, None, None, Utc::now())
                .await
                .unwrap();
        }
        let rows = sqlx::query_scalar::<_, Option<String>>("SELECT message FROM revisions")
            .fetch_all(&store.pool)
            .await
            .unwrap();
        assert_eq!(rows, [None, None], "a new revision keeps no copy");
        let copies: Vec<(Option<String>, Option<DateTime<Utc>>)> =
            sqlx::query_as("SELECT author_name, created_at FROM revisions")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert!(copies.iter().all(|c| c.0.is_none() && c.1.is_none()));

        // Rewrite both as version 2 rows that carry their own message, as before this change.
        for (path, message) in [(&same, "from the commit"), (&other, "its own text")] {
            let mut rev = store.history(&repo, path, None).await.unwrap().remove(0);
            let person = Person::for_user(&UserId::new("u"), None);
            rev.hash_version = 2;
            rev.legacy_message = Some(message.into());
            rev.person = Some(person.clone());
            let hash = rev.expected_hash();
            sqlx::query(
                "UPDATE revisions SET hash_version = 2, message = $2, hash = $3, created_at = $4,
                        author_name = $5, author_email = $6, author_offset = $7 WHERE path = $1",
            )
            .bind(path.as_str())
            .bind(message)
            .bind(hash.as_str())
            .bind(rev.created_at)
            .bind(&*person.name)
            .bind(&*person.email)
            .bind(person.offset_minutes)
            .execute(&store.pool)
            .await
            .unwrap();
        }
        for (path, message) in [(&same, "from the commit"), (&other, "its own text")] {
            let revs = store.history(&repo, path, None).await.unwrap();
            assert_eq!(revs[0].legacy_message.as_deref(), Some(message));
            assert!(pyn_core::integrity::verify_revisions(&revs).is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn verify_finds_a_tampered_base_on_a_branch() {
        use pyn_core::memory::{MemoryAuditStore, MemoryObjectStore};
        use pyn_core::{
            BreakKind, FileMode, ManualClock, Principal, RepoService, Rules, ServiceConfig, UserId,
        };

        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(&url)
                .await
                .unwrap(),
        );
        let objects = Arc::new(MemoryObjectStore::new());
        let svc = RepoService::new(
            RepoId::new("r"),
            Rules::from_toml("[meta]\ndefault = \"exclusive\"\n").unwrap(),
            store.clone(),
            objects.clone(),
            Arc::new(MemoryAuditStore::new()),
            pyn_core::RepoServiceContext {
                owner: pyn_core::UserId::new("owner"),
                owner_id: pyn_core::AccountId::new("uowner"),
                clock: Arc::new(ManualClock::new(Utc::now())),
                limit_events: Arc::new(pyn_core::MemoryLimitEvents::new()),
            },
            ServiceConfig::default(),
        );
        let who = Principal::unrestricted(UserId::new("alice"));
        let path = RepoPath::new("Content/a.umap").unwrap();
        let put = |branch: &'static str, text: &'static str, base: Option<u64>| {
            let (svc, who, path) = (&svc, &who, &path);
            async move {
                let base = base.map(RevisionId);
                svc.checkout_on(branch, path, &who.user, base)
                    .await
                    .unwrap();
                let c = svc.upload_blob(text.as_bytes().to_vec()).await.unwrap();
                svc.checkin_on(branch, who, path, c, FileMode::Regular, base, text.into())
                    .await
                    .unwrap();
            }
        };
        put("main", "one", None).await;
        svc.create_branch(&who, "feature", None).await.unwrap();
        put("feature", "two", Some(1)).await;
        put("main", "three", Some(1)).await;
        assert!(svc.verify(None, false).await.unwrap().problems.is_empty());

        sqlx::query("UPDATE revisions SET base_id = 2 WHERE id = 3")
            .execute(&store.pool)
            .await
            .unwrap();
        let report = svc.verify(None, false).await.unwrap();
        let found: Vec<_> = report
            .problems
            .iter()
            .map(|p| (p.kind, p.revision))
            .collect();
        assert_eq!(found, vec![(BreakKind::Base, Some(RevisionId(3)))]);
    }
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn commit_counts_survive_a_rewound_migration_a_backfill_and_a_missing_count() {
        use pyn_core::memory::{MemoryAuditStore, MemoryObjectStore};
        use pyn_core::{
            Base, Deletion, FileMode, ManualClock, Principal, RepoService, Rules, ServiceConfig,
            UserId,
        };

        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(&url)
                .await
                .unwrap(),
        );
        let svc = RepoService::new(
            RepoId::new("r"),
            Rules::from_toml("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n")
                .unwrap(),
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            Arc::new(MemoryAuditStore::new()),
            pyn_core::RepoServiceContext {
                owner: pyn_core::UserId::new("owner"),
                owner_id: pyn_core::AccountId::new("uowner"),
                clock: Arc::new(ManualClock::new(Utc::now())),
                limit_events: Arc::new(pyn_core::MemoryLimitEvents::new()),
            },
            ServiceConfig::default(),
        );
        let who = Principal::unrestricted(UserId::new("alice"));
        let (a, b, map) = (
            RepoPath::new("Source/a.cpp").unwrap(),
            RepoPath::new("Source/b.cpp").unwrap(),
            RepoPath::new("Content/m.umap").unwrap(),
        );
        // A shared path has no number: an edit of one names the commit its copy is at.
        let head = async || Base::Commit(svc.head_of("main").await.unwrap().unwrap().to_hex());
        for (p, text) in [(&a, "a1"), (&b, "b1"), (&a, "a2")] {
            let base = match text {
                "a2" => head().await,
                _ => Base::Revision(None),
            };
            let c = svc.upload_blob(text.as_bytes().to_vec()).await.unwrap();
            svc.checkin_based("main", &who, p, c, FileMode::Regular, &base, text.into())
                .await
                .unwrap();
        }
        svc.checkout(&map, &who.user, None).await.unwrap();
        let c = svc.upload_blob(b"m".to_vec()).await.unwrap();
        svc.checkin(&who, &map, c, None, "m".into()).await.unwrap();
        svc.create_branch(&who, "feature", None).await.unwrap();
        let c = svc.upload_blob(b"f".to_vec()).await.unwrap();
        svc.checkin_based(
            "feature",
            &who,
            &a,
            c,
            FileMode::Regular,
            &head().await,
            "f".into(),
        )
        .await
        .unwrap();
        let at = BTreeMap::from([(
            b.clone(),
            svc.head_of("main").await.unwrap().unwrap().to_hex(),
        )]);
        svc.checkin_changes_from(
            "main",
            &who,
            Vec::new(),
            vec![Deletion {
                path: b.clone(),
                base: None,
            }],
            &at,
            "rm".into(),
        )
        .await
        .unwrap();

        let repo = RepoId::new("r");
        let commits = svc.commits(None, None).await.unwrap().commits;
        assert!(commits.len() >= 5);
        let read = || async {
            let mut out = Vec::new();
            for c in &commits {
                out.push(store.head_counts(&repo, &c.id).await.unwrap());
            }
            out
        };
        let stored = read().await;
        let main = svc.head_of("main").await.unwrap().unwrap();
        let on_main = store.head_counts(&repo, &main).await.unwrap();
        assert_eq!((on_main.files, on_main.exclusive_files), (2, 1));
        let uncounted = || async {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM commits WHERE file_count IS NULL")
                .fetch_one(&store.pool)
                .await
                .unwrap()
        };
        assert_eq!(uncounted().await, 0);

        sqlx::query(
            "UPDATE commits SET file_count = NULL, exclusive_count = NULL, newest_at = NULL",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        assert_eq!(read().await, stored, "counted on the fly");

        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM commits")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            counts::backfill(&store.pool).await.unwrap(),
            u64::try_from(total).unwrap()
        );
        assert_eq!((uncounted().await, read().await), (0, stored.clone()));
        assert_eq!(
            counts::backfill(&store.pool).await.unwrap(),
            0,
            "nothing left to count"
        );

        // Migration 36 only meets a database in which every version has a revision: a repository of exclusive files.
        let old = RepoService::new(
            RepoId::new("old"),
            Rules::from_toml("[meta]\ndefault = \"exclusive\"\n").unwrap(),
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            Arc::new(MemoryAuditStore::new()),
            pyn_core::RepoServiceContext {
                owner: pyn_core::UserId::new("owner"),
                owner_id: pyn_core::AccountId::new("uowner"),
                clock: Arc::new(ManualClock::new(Utc::now())),
                limit_events: Arc::new(pyn_core::MemoryLimitEvents::new()),
            },
            ServiceConfig::default(),
        );
        for p in [&a, &b] {
            old.checkout(p, &who.user, None).await.unwrap();
            let c = old.upload_blob(b"x".to_vec()).await.unwrap();
            old.checkin(&who, p, c, None, "x".into()).await.unwrap();
        }
        old.checkout(&b, &who.user, Some(RevisionId(1)))
            .await
            .unwrap();
        old.checkin_changes_on(
            "main",
            &who,
            Vec::new(),
            vec![Deletion {
                path: b.clone(),
                base: Some(RevisionId(1)),
            }],
            "rm".into(),
        )
        .await
        .unwrap();
        let old_repo = RepoId::new("old");
        let old_commits = old.commits(None, None).await.unwrap().commits;
        let read_old = || async {
            let mut out = Vec::new();
            for c in &old_commits {
                out.push(store.head_counts(&old_repo, &c.id).await.unwrap());
            }
            out
        };
        let stored = read_old().await;

        for stmt in [
            "DROP INDEX commits_uncounted",
            "ALTER TABLE commits DROP COLUMN file_count, DROP COLUMN exclusive_count, DROP COLUMN newest_at",
            "DELETE FROM _sqlx_migrations WHERE version = 36",
        ] {
            sqlx::query(stmt).execute(&store.pool).await.unwrap();
        }
        migrate(&store).await;
        // The old backfill reads the time a revision no longer copies, so only the counts are compared.
        let counts = |all: Vec<HeadCounts>| {
            all.into_iter()
                .map(|c| (c.files, c.exclusive_files))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            (uncounted().await, counts(read_old().await)),
            (0, counts(stored)),
            "the migration counted every commit"
        );
    }
}
