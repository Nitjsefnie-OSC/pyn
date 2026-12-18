//! Pull request reviews, threads, review requests and review rules in PostgreSQL.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pyn_core::pull::{PullEventKind, PullState};
use pyn_core::review::{
    Dismissal, NewReview, NewThread, Review, ReviewRequest, ReviewRule, ReviewState, ReviewStore,
    ReviewThread, Side, ThreadComment,
};
use pyn_core::{PynError, RepoId, RepoPath, Result, UserId};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, Postgres, Row, Transaction};

use super::{PgMetadataStore, db, hold_repo, object_id};
use crate::num::{column, column_i32, key, stored};

const REVIEW_COLUMNS: &str = "id, number, reviewer, state, body, commit_id, submitted_at, dismissed_by, dismissed_at, dismissed_message";
const THREAD_COLUMNS: &str = "id, number, path, side, line, commit_id, content, author, created_at, resolved_by, resolved_at";
const COMMENT_COLUMNS: &str = "id, thread, author, body, created_at, review";

fn review_from(row: &PgRow) -> Result<Review> {
    let dismissed = match (
        row.get::<Option<String>, _>("dismissed_by"),
        row.get::<Option<DateTime<Utc>>, _>("dismissed_at"),
    ) {
        (Some(by), Some(at)) => Some(Dismissal {
            by: UserId::new(by),
            at,
            message: row
                .get::<Option<String>, _>("dismissed_message")
                .unwrap_or_default(),
        }),
        _ => None,
    };
    Ok(Review {
        id: stored(row.get::<i64, _>("id"), "id")?,
        number: stored(row.get::<i64, _>("number"), "number")?,
        reviewer: UserId::new(row.get::<String, _>("reviewer")),
        state: ReviewState::parse(&row.get::<String, _>("state"))?,
        body: row.get("body"),
        commit: object_id(&row.get::<String, _>("commit_id"), "commit_id")?,
        submitted_at: row.get("submitted_at"),
        dismissed,
    })
}

fn thread_from(row: &PgRow) -> Result<ReviewThread> {
    let resolved = match (
        row.get::<Option<String>, _>("resolved_by"),
        row.get::<Option<DateTime<Utc>>, _>("resolved_at"),
    ) {
        (Some(by), Some(at)) => Some((UserId::new(by), at)),
        _ => None,
    };
    Ok(ReviewThread {
        id: stored(row.get::<i64, _>("id"), "id")?,
        number: stored(row.get::<i64, _>("number"), "number")?,
        path: RepoPath::from_stored(row.get::<String, _>("path"))?,
        side: Side::parse(&row.get::<String, _>("side"))?,
        line: stored(row.get::<i32, _>("line"), "line")?,
        commit: object_id(&row.get::<String, _>("commit_id"), "commit_id")?,
        content: object_id(&row.get::<String, _>("content"), "content")?,
        author: UserId::new(row.get::<String, _>("author")),
        created_at: row.get("created_at"),
        resolved,
        comments: Vec::new(),
    })
}

fn comment_from(row: &PgRow) -> Result<ThreadComment> {
    Ok(ThreadComment {
        id: stored(row.get::<i64, _>("id"), "id")?,
        thread: stored(row.get::<i64, _>("thread"), "thread")?,
        author: UserId::new(row.get::<String, _>("author")),
        body: row.get("body"),
        created_at: row.get("created_at"),
        review: row
            .get::<Option<i64>, _>("review")
            .map(|r| stored(r, "review"))
            .transpose()?,
    })
}

fn request_from(row: &PgRow) -> ReviewRequest {
    ReviewRequest {
        reviewer: UserId::new(row.get::<String, _>("reviewer")),
        requested_by: UserId::new(row.get::<String, _>("requested_by")),
        requested_at: row.get("requested_at"),
    }
}

/// A pull event row's optional parts.
#[derive(Default)]
struct EventParts<'a> {
    body: Option<&'a str>,
    commit: Option<String>,
    review: Option<u64>,
    review_state: Option<ReviewState>,
    subject: Option<&'a UserId>,
    acting_admin: Option<&'a UserId>,
}

async fn insert_event(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    number: u64,
    kind: PullEventKind,
    actor: &UserId,
    at: DateTime<Utc>,
    parts: EventParts<'_>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO pull_events (repo, number, kind, actor, at, body, commit_id, review, review_state, subject, acting_admin)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(repo.as_str())
    .bind(column(number, "pull number")?)
    .bind(kind.as_str())
    .bind(actor.as_str())
    .bind(at)
    .bind(parts.body)
    .bind(parts.commit)
    .bind(parts.review.map(|r| column(r, "review id")).transpose()?)
    .bind(parts.review_state.map(ReviewState::as_str))
    .bind(parts.subject.map(UserId::as_str))
    .bind(parts.acting_admin.map(UserId::as_str))
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn touch(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    number: u64,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query("UPDATE pull_requests SET updated_at = $3 WHERE repo = $1 AND number = $2")
        .bind(repo.as_str())
        .bind(key(number))
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

async fn locked_open(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    number: u64,
) -> Result<pyn_core::pull::PullRequest> {
    let p = PgMetadataStore::locked_pull(tx, repo, number).await?;
    if p.state != PullState::Open {
        return Err(PynError::PullRequestNotOpen {
            number,
            state: p.state.as_str().into(),
        });
    }
    Ok(p)
}

async fn insert_thread(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    number: u64,
    author: &UserId,
    t: NewThread,
    review: Option<u64>,
    now: DateTime<Utc>,
) -> Result<ReviewThread> {
    let row = sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO pull_threads (repo, number, path, side, line, commit_id, content, author, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING {THREAD_COLUMNS}"
    )))
    .bind(repo.as_str())
    .bind(column(number, "pull number")?)
    .bind(t.path.as_str())
    .bind(t.side.as_str())
    .bind(column_i32(t.line, "line")?)
    .bind(t.commit.to_hex())
    .bind(t.content.to_hex())
    .bind(author.as_str())
    .bind(now)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    let mut thread = thread_from(&row)?;
    let row = sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO pull_thread_comments (repo, thread, author, body, created_at, review)
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING {COMMENT_COLUMNS}"
    )))
    .bind(repo.as_str())
    .bind(column(thread.id, "thread id")?)
    .bind(author.as_str())
    .bind(&t.body)
    .bind(now)
    .bind(review.map(|r| column(r, "review id")).transpose()?)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    thread.comments.push(comment_from(&row)?);
    Ok(thread)
}

impl PgMetadataStore {
    async fn thread_rows(
        &self,
        repo: &RepoId,
        number: u64,
        only: Option<u64>,
    ) -> Result<Vec<ReviewThread>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {THREAD_COLUMNS} FROM pull_threads
             WHERE repo = $1 AND number = $2 AND ($3::bigint IS NULL OR id = $3) ORDER BY id"
        )))
        .bind(repo.as_str())
        .bind(key(number))
        .bind(only.map(key))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut threads = rows.iter().map(thread_from).collect::<Result<Vec<_>>>()?;
        if threads.is_empty() {
            return Ok(threads);
        }
        let ids: Vec<i64> = threads.iter().map(|t| key(t.id)).collect();
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {COMMENT_COLUMNS} FROM pull_thread_comments WHERE thread = ANY($1) ORDER BY id"
        )))
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        for row in &rows {
            let c = comment_from(row)?;
            if let Some(t) = threads.iter_mut().find(|t| t.id == c.thread) {
                t.comments.push(c);
            }
        }
        Ok(threads)
    }

    async fn request_rows(&self, repo: &RepoId, number: u64) -> Result<Vec<ReviewRequest>> {
        let rows = sqlx::query(
            "SELECT reviewer, requested_by, requested_at FROM pull_review_requests
             WHERE repo = $1 AND number = $2 ORDER BY seq",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().map(request_from).collect())
    }
}

#[async_trait]
impl ReviewStore for PgMetadataStore {
    async fn submit_review(
        &self,
        repo: &RepoId,
        number: u64,
        new: NewReview,
        events: Option<pyn_core::pull::PullEventBuilder<'_>>,
    ) -> Result<(Review, Vec<ReviewThread>)> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let pull = locked_open(&mut tx, repo, number).await?;
        let row = sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO pull_reviews (repo, number, reviewer, state, body, commit_id, submitted_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {REVIEW_COLUMNS}"
        )))
        .bind(repo.as_str())
        .bind(column(number, "pull number")?)
        .bind(new.reviewer.as_str())
        .bind(new.state.as_str())
        .bind(&new.body)
        .bind(new.commit.to_hex())
        .bind(new.now)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let review = review_from(&row)?;
        let mut threads = Vec::with_capacity(new.threads.len());
        for t in new.threads {
            threads.push(
                insert_thread(
                    &mut tx,
                    repo,
                    number,
                    &new.reviewer,
                    t,
                    Some(review.id),
                    new.now,
                )
                .await?,
            );
        }
        sqlx::query(
            "DELETE FROM pull_review_requests WHERE repo = $1 AND number = $2 AND reviewer = $3",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(new.reviewer.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        insert_event(
            &mut tx,
            repo,
            number,
            PullEventKind::Reviewed,
            &new.reviewer,
            new.now,
            EventParts {
                body: (!new.body.is_empty()).then_some(new.body.as_str()),
                commit: Some(new.commit.to_hex()),
                review: Some(review.id),
                review_state: Some(new.state),
                subject: None,
                acting_admin: new.acting_admin.as_ref(),
            },
        )
        .await?;
        touch(&mut tx, repo, number, new.now).await?;
        self.queue_pull(
            &mut tx,
            events,
            pyn_core::pull::PullChange::Reviewed(&pull, &review),
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok((review, threads))
    }

    async fn reviews(&self, repo: &RepoId, number: u64) -> Result<Vec<Review>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVIEW_COLUMNS} FROM pull_reviews WHERE repo = $1 AND number = $2 ORDER BY id"
        )))
        .bind(repo.as_str())
        .bind(key(number))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(review_from).collect()
    }

    async fn dismiss_review(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        dismissal: Dismissal,
    ) -> Result<Review> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        Self::locked_pull(&mut tx, repo, number).await?;
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {REVIEW_COLUMNS} FROM pull_reviews WHERE repo = $1 AND number = $2 AND id = $3 FOR UPDATE"
        )))
        .bind(repo.as_str())
        .bind(key(number))
        .bind(key(id))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(PynError::ReviewNotFound(id))?;
        let review = review_from(&row)?;
        if review.state == ReviewState::Comment || review.dismissed.is_some() {
            return Err(PynError::InvalidRequest(
                "only an approval or a request for changes that stands can be dismissed".into(),
            ));
        }
        let row = sqlx::query(AssertSqlSafe(format!(
            "UPDATE pull_reviews SET dismissed_by = $2, dismissed_at = $3, dismissed_message = $4
             WHERE id = $1 RETURNING {REVIEW_COLUMNS}"
        )))
        .bind(key(id))
        .bind(dismissal.by.as_str())
        .bind(dismissal.at)
        .bind(&dismissal.message)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let review = review_from(&row)?;
        insert_event(
            &mut tx,
            repo,
            number,
            PullEventKind::ReviewDismissed,
            &dismissal.by,
            dismissal.at,
            EventParts {
                body: Some(&dismissal.message),
                review: Some(id),
                review_state: Some(review.state),
                subject: Some(&review.reviewer),
                ..EventParts::default()
            },
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(review)
    }

    async fn create_thread(
        &self,
        repo: &RepoId,
        number: u64,
        author: &UserId,
        thread: NewThread,
        now: DateTime<Utc>,
    ) -> Result<ReviewThread> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        locked_open(&mut tx, repo, number).await?;
        let thread = insert_thread(&mut tx, repo, number, author, thread, None, now).await?;
        touch(&mut tx, repo, number, now).await?;
        tx.commit().await.map_err(db)?;
        Ok(thread)
    }

    async fn reply_thread(
        &self,
        repo: &RepoId,
        number: u64,
        thread: u64,
        author: &UserId,
        body: &str,
        now: DateTime<Utc>,
    ) -> Result<ThreadComment> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        Self::locked_pull(&mut tx, repo, number).await?;
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM pull_threads WHERE repo = $1 AND number = $2 AND id = $3",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(key(thread))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if found.is_none() {
            return Err(PynError::ReviewThreadNotFound(thread));
        }
        let row = sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO pull_thread_comments (repo, thread, author, body, created_at)
             VALUES ($1, $2, $3, $4, $5) RETURNING {COMMENT_COLUMNS}"
        )))
        .bind(repo.as_str())
        .bind(column(thread, "thread id")?)
        .bind(author.as_str())
        .bind(body)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        touch(&mut tx, repo, number, now).await?;
        tx.commit().await.map_err(db)?;
        comment_from(&row)
    }

    async fn resolve_thread(
        &self,
        repo: &RepoId,
        number: u64,
        thread: u64,
        by: Option<&UserId>,
        now: DateTime<Utc>,
    ) -> Result<ReviewThread> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let updated = sqlx::query(
            "UPDATE pull_threads SET resolved_by = $4, resolved_at = $5
             WHERE repo = $1 AND number = $2 AND id = $3",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(key(thread))
        .bind(by.map(UserId::as_str))
        .bind(by.map(|_| now))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        if updated.rows_affected() == 0 {
            return Err(PynError::ReviewThreadNotFound(thread));
        }
        self.thread_rows(repo, number, Some(thread))
            .await?
            .pop()
            .ok_or(PynError::ReviewThreadNotFound(thread))
    }

    async fn threads(&self, repo: &RepoId, number: u64) -> Result<Vec<ReviewThread>> {
        self.thread_rows(repo, number, None).await
    }

    async fn request_reviews(
        &self,
        repo: &RepoId,
        number: u64,
        reviewers: &[UserId],
        actor: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReviewRequest>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        locked_open(&mut tx, repo, number).await?;
        for reviewer in reviewers {
            let added = sqlx::query(
                "INSERT INTO pull_review_requests (repo, number, reviewer, requested_by, requested_at)
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
            )
            .bind(repo.as_str())
            .bind(column(number, "pull number")?)
            .bind(reviewer.as_str())
            .bind(actor.as_str())
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            if added.rows_affected() > 0 {
                insert_event(
                    &mut tx,
                    repo,
                    number,
                    PullEventKind::ReviewRequested,
                    actor,
                    now,
                    EventParts {
                        subject: Some(reviewer),
                        ..EventParts::default()
                    },
                )
                .await?;
            }
        }
        tx.commit().await.map_err(db)?;
        self.request_rows(repo, number).await
    }

    async fn remove_review_request(
        &self,
        repo: &RepoId,
        number: u64,
        reviewer: &UserId,
        actor: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReviewRequest>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        Self::locked_pull(&mut tx, repo, number).await?;
        let removed = sqlx::query(
            "DELETE FROM pull_review_requests WHERE repo = $1 AND number = $2 AND reviewer = $3",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(reviewer.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if removed.rows_affected() > 0 {
            insert_event(
                &mut tx,
                repo,
                number,
                PullEventKind::ReviewRequestRemoved,
                actor,
                now,
                EventParts {
                    subject: Some(reviewer),
                    ..EventParts::default()
                },
            )
            .await?;
        }
        tx.commit().await.map_err(db)?;
        self.request_rows(repo, number).await
    }

    async fn review_requests(&self, repo: &RepoId, number: u64) -> Result<Vec<ReviewRequest>> {
        self.request_rows(repo, number).await
    }

    async fn review_rule(&self, repo: &RepoId) -> Result<ReviewRule> {
        let row = sqlx::query(
            "SELECT required_approvals, dismiss_stale_approvals, block_on_requested_changes
             FROM pull_review_rules WHERE repo = $1",
        )
        .bind(repo.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        let Some(r) = row else {
            return Ok(ReviewRule::default());
        };
        Ok(ReviewRule {
            required_approvals: stored(
                r.get::<i32, _>("required_approvals"),
                "required_approvals",
            )?,
            dismiss_stale_approvals: r.get("dismiss_stale_approvals"),
            block_on_requested_changes: r.get("block_on_requested_changes"),
        })
    }

    async fn set_review_rule(&self, repo: &RepoId, rule: ReviewRule) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        sqlx::query(
            "INSERT INTO pull_review_rules (repo, required_approvals, dismiss_stale_approvals, block_on_requested_changes)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (repo) DO UPDATE SET required_approvals = $2, dismiss_stale_approvals = $3,
                 block_on_requested_changes = $4",
        )
        .bind(repo.as_str())
        .bind(column_i32(rule.required_approvals, "required approvals")?)
        .bind(rule.dismiss_stale_approvals)
        .bind(rule.block_on_requested_changes)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }
}
