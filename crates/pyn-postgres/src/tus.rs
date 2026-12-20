//! Resumable LFS upload sessions.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use pyn_core::{
    ObjectId, PynError, RepoId, Result, TusCancel, TusClaim, TusSession, UploadId, UserId,
};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, Postgres, Row, Transaction};

use crate::num::{column, stored};
use crate::{PgMetadataStore, db, object_id, object_record};

const COLUMNS: &str = "repo, oid, owner, size, received, part_ids, part_sizes, created, expires_at, busy_until, upload";

fn session(row: &PgRow) -> Result<TusSession> {
    let ids: Vec<String> = row.get("part_ids");
    let sizes: Vec<i64> = row.get("part_sizes");
    let created: Vec<String> = row.get("created");
    Ok(TusSession {
        repo: RepoId::new(row.get::<String, _>("repo")),
        oid: row.get("oid"),
        owner: UserId::new(row.get::<String, _>("owner")),
        size: stored(row.get::<i64, _>("size"), "size")?,
        offset: stored(row.get::<i64, _>("received"), "received")?,
        parts: ids
            .iter()
            .zip(sizes)
            .map(|(id, n)| Ok((object_id(id, "upload part")?, stored(n, "part size")?)))
            .collect::<Result<_>>()?,
        created: created
            .iter()
            .map(|id| object_id(id, "upload object"))
            .collect::<Result<_>>()?,
        expires: row.get("expires_at"),
        busy_until: row.get("busy_until"),
        upload: row
            .get::<Option<String>, _>("upload")
            .and_then(|u| UploadId::from_hex(&u)),
    })
}

fn hex(ids: &[ObjectId]) -> Vec<String> {
    ids.iter().map(ObjectId::to_hex).collect()
}

impl PgMetadataStore {
    pub(crate) async fn tus_session_row(
        &self,
        repo: &RepoId,
        oid: &str,
    ) -> Result<Option<TusSession>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM tus_sessions WHERE repo = $1 AND oid = $2"
        )))
        .bind(repo.as_str())
        .bind(oid)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(session).transpose()
    }

    pub(crate) async fn tus_open_row(
        &self,
        new: &TusSession,
        max_open: usize,
    ) -> Result<TusSession> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        crate::hold_repo(&mut tx, &new.repo).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(format!("tus:{}", new.owner.as_str()))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if let Some(have) = fetch(&mut tx, &new.repo, &new.oid).await? {
            return Ok(have);
        }
        let open: i64 = sqlx::query_scalar("SELECT count(*) FROM tus_sessions WHERE owner = $1")
            .bind(new.owner.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        if stored::<_, usize>(open, "open uploads")? >= max_open {
            return Err(PynError::UploadsBusy {
                scope: "resumable uploads",
            });
        }
        sqlx::query(
            "INSERT INTO tus_sessions (repo, oid, owner, size, expires_at, upload) VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(new.repo.as_str())
        .bind(&new.oid)
        .bind(new.owner.as_str())
        .bind(column(new.size, "size")?)
        .bind(new.expires)
        .bind(new.upload.map(|u| u.to_hex()))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(new.clone())
    }

    pub(crate) async fn tus_claim_row(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        range: std::ops::Range<u64>,
        now: DateTime<Utc>,
        busy_until: DateTime<Utc>,
    ) -> Result<TusClaim> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some(have) = fetch(&mut tx, repo, oid).await? else {
            return Ok(TusClaim::Missing);
        };
        if &have.owner != owner || have.expires <= now {
            return Ok(TusClaim::Missing);
        }
        if have.busy_until.is_some_and(|b| b > now) {
            return Ok(TusClaim::Busy);
        }
        let (offset, len) = (range.start, range.end.saturating_sub(range.start));
        if offset != have.offset {
            return Ok(TusClaim::Offset {
                expected: have.offset,
            });
        }
        if len > have.size.saturating_sub(have.offset) {
            return Ok(TusClaim::TooLong);
        }
        sqlx::query("UPDATE tus_sessions SET busy_until = $3 WHERE repo = $1 AND oid = $2")
            .bind(repo.as_str())
            .bind(oid)
            .bind(busy_until)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(TusClaim::Claimed(TusSession {
            busy_until: Some(busy_until),
            ..have
        }))
    }

    pub(crate) async fn tus_commit_row(
        &self,
        repo: &RepoId,
        oid: &str,
        busy_until: DateTime<Utc>,
        part: Option<(ObjectId, u64)>,
        created: &[ObjectId],
        expires: DateTime<Utc>,
    ) -> Result<Option<TusSession>> {
        let (part_ids, part_sizes): (Vec<String>, Vec<i64>) = part
            .map(|(id, n)| Ok::<_, PynError>((id.to_hex(), column(n, "part size")?)))
            .transpose()?
            .into_iter()
            .unzip();
        let added: i64 = part_sizes.iter().sum();
        let mut tx = self.pool.begin().await.map_err(db)?;
        let row = sqlx::query(AssertSqlSafe(format!(
            "UPDATE tus_sessions SET received = received + $4, part_ids = part_ids || $5,
                 part_sizes = part_sizes || $6, created = created || $7, expires_at = $8, busy_until = NULL
             WHERE repo = $1 AND oid = $2 AND busy_until = $3 RETURNING {COLUMNS}"
        )))
        .bind(repo.as_str())
        .bind(oid)
        .bind(busy_until)
        .bind(added)
        .bind(part_ids)
        .bind(part_sizes)
        .bind(hex(created))
        .bind(expires)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(s) = row.as_ref().map(session).transpose()? else {
            return Ok(None);
        };
        if s.offset == s.size {
            sqlx::query("DELETE FROM tus_sessions WHERE repo = $1 AND oid = $2")
                .bind(repo.as_str())
                .bind(oid)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            ended(&mut tx, &s, false).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(Some(s))
    }

    pub(crate) async fn tus_cancel_row(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        now: DateTime<Utc>,
    ) -> Result<TusCancel> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some(have) = fetch(&mut tx, repo, oid).await? else {
            return Ok(TusCancel::Missing);
        };
        if &have.owner != owner {
            return Ok(TusCancel::Missing);
        }
        if have.busy_until.is_some_and(|b| b > now) {
            return Ok(TusCancel::Busy);
        }
        sqlx::query("DELETE FROM tus_sessions WHERE repo = $1 AND oid = $2")
            .bind(repo.as_str())
            .bind(oid)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        ended(&mut tx, &have, true).await?;
        tx.commit().await.map_err(db)?;
        Ok(TusCancel::Removed(have))
    }

    pub(crate) async fn tus_take_expired_rows(
        &self,
        repo: Option<&RepoId>,
        now: DateTime<Utc>,
    ) -> Result<Vec<TusSession>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let rows = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM tus_sessions WHERE expires_at <= $1 AND (busy_until IS NULL OR busy_until <= $1)
               AND ($2::text IS NULL OR repo = $2)
             RETURNING {COLUMNS}"
        )))
        .bind(now)
        .bind(repo.map(RepoId::as_str))
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let taken = rows.iter().map(session).collect::<Result<Vec<_>>>()?;
        // `ended` records the failed bytes of these; a repository being deleted records none.
        let failing: BTreeSet<&RepoId> = taken
            .iter()
            .filter(|s| s.upload.is_none() && s.offset > 0)
            .map(|s| &s.repo)
            .collect();
        let mut held = Vec::with_capacity(failing.len());
        for repo in failing {
            if crate::try_hold_repo(&mut tx, repo).await? {
                held.push(repo.as_str());
            }
        }
        object_record::lock_totals_of(&mut tx, &held).await?;
        for s in &taken {
            ended(&mut tx, s, true).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(taken)
    }

    pub(crate) async fn record_failed_row(&self, repo: &RepoId, bytes: u64) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        fail(&mut tx, repo, bytes).await?;
        tx.commit().await.map_err(db)
    }

    pub(crate) async fn reclaim_failed_rows(
        &self,
        repo: Option<&RepoId>,
        older_than: chrono::Duration,
    ) -> Result<u64> {
        let secs = older_than.num_milliseconds() as f64 / 1000.0;
        let mut tx = self.pool.begin().await.map_err(db)?;
        let repos: Vec<String> = sqlx::query_scalar(
            "SELECT repo FROM repo_storage WHERE repo IN (
                 SELECT repo FROM failed_uploads
                 WHERE created_at <= now() - make_interval(secs => $2) AND ($1::text IS NULL OR repo = $1))
             ORDER BY repo FOR UPDATE",
        )
        .bind(repo.map(RepoId::as_str))
        .bind(secs)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let n: i64 = sqlx::query_scalar(
            "WITH gone AS (
                 DELETE FROM failed_uploads
                 WHERE created_at <= now() - make_interval(secs => $2) AND repo = ANY($1)
                 RETURNING bytes)
             SELECT COALESCE(SUM(bytes), 0)::bigint FROM gone",
        )
        .bind(&repos)
        .bind(secs)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        stored(n, "failed upload bytes")
    }

    pub(crate) async fn tus_removals_due_rows(
        &self,
        repo: Option<&RepoId>,
    ) -> Result<Vec<(RepoId, UploadId)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT repo, upload FROM tus_removals
             WHERE not_before <= now() AND ($1::text IS NULL OR repo = $1)
             ORDER BY not_before LIMIT 500",
        )
        .bind(repo.map(RepoId::as_str))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .into_iter()
            .filter_map(|(r, u)| Some((RepoId::new(r), UploadId::from_hex(&u)?)))
            .collect())
    }

    pub(crate) async fn tus_removal_hold_row(
        &self,
        repo: &RepoId,
        upload: &UploadId,
        hold: chrono::Duration,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE tus_removals SET not_before = now() + make_interval(secs => $3)
             WHERE repo = $1 AND upload = $2",
        )
        .bind(repo.as_str())
        .bind(upload.to_hex())
        .bind(hold.num_milliseconds() as f64 / 1000.0)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    pub(crate) async fn tus_removal_pending_row(
        &self,
        repo: &RepoId,
        upload: &UploadId,
    ) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tus_removals WHERE repo = $1 AND upload = $2)",
        )
        .bind(repo.as_str())
        .bind(upload.to_hex())
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    pub(crate) async fn tus_removal_done_row(
        &self,
        repo: &RepoId,
        upload: &UploadId,
    ) -> Result<()> {
        sqlx::query("DELETE FROM tus_removals WHERE repo = $1 AND upload = $2")
            .bind(repo.as_str())
            .bind(upload.to_hex())
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    pub(crate) async fn tus_owned_upload_rows(&self) -> Result<Vec<(RepoId, UploadId)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT repo, upload FROM tus_sessions WHERE upload IS NOT NULL
             UNION SELECT repo, upload FROM tus_removals",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .into_iter()
            .filter_map(|(r, u)| Some((RepoId::new(r), UploadId::from_hex(&u)?)))
            .collect())
    }

    pub(crate) async fn tus_held(&self, repo: &RepoId) -> Result<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT (COALESCE((SELECT SUM(received) FROM tus_sessions WHERE repo = $1), 0)
                  + COALESCE((SELECT SUM(size) FROM tus_removals WHERE repo = $1 AND NOT finished), 0))::bigint",
        )
        .bind(repo.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(n, "held bytes")
    }

    pub(crate) async fn tus_held_by_owner(&self, owner: &UserId) -> Result<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT (COALESCE((SELECT SUM(t.received) FROM tus_sessions t
                                JOIN repositories p ON p.id = t.repo WHERE p.owner = $1), 0)
                  + COALESCE((SELECT SUM(t.size) FROM tus_removals t
                                JOIN repositories p ON p.id = t.repo WHERE p.owner = $1 AND NOT t.finished), 0))::bigint",
        )
        .bind(owner.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(n, "held bytes")
    }
}

/// Records what an ended session leaves: its folder to remove, or for one without a folder (and only when it was
/// abandoned) its bytes as failed. A finished upload's folder is held back while its join reads it.
async fn ended(tx: &mut Transaction<'_, Postgres>, s: &TusSession, abandoned: bool) -> Result<()> {
    match s.upload {
        Some(id) => {
            let hold = if abandoned {
                0
            } else {
                pyn_core::TUS_REMOVAL_HOLD_SECS
            };
            sqlx::query(
                "INSERT INTO tus_removals (repo, upload, size, finished, not_before)
                 VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5))
                 ON CONFLICT DO NOTHING",
            )
            .bind(s.repo.as_str())
            .bind(id.to_hex())
            .bind(column(s.offset, "size")?)
            .bind(!abandoned)
            .bind(hold as f64)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
            Ok(())
        }
        None if abandoned => fail(tx, &s.repo, s.offset).await,
        None => Ok(()),
    }
}

/// Records `bytes` left behind in `repo`, at the database's time; nothing for a repository that is gone.
async fn fail(tx: &mut Transaction<'_, Postgres>, repo: &RepoId, bytes: u64) -> Result<()> {
    if bytes == 0 || !crate::try_hold_repo(tx, repo).await? {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO failed_uploads (repo, bytes) SELECT id, $2 FROM repositories WHERE id = $1",
    )
    .bind(repo.as_str())
    .bind(column(bytes, "failed upload bytes")?)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn fetch(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    oid: &str,
) -> Result<Option<TusSession>> {
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM tus_sessions WHERE repo = $1 AND oid = $2 FOR UPDATE"
    )))
    .bind(repo.as_str())
    .bind(oid)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    row.as_ref().map(session).transpose()
}
