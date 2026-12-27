//! Account self-service in PostgreSQL: added email addresses, renames and the name-span ledger.

use chrono::{DateTime, Utc};
use pyn_core::{
    AccountEmail, AccountId, CommentOrder, CommitEmailChange, CommitEmailChoice, EmailAdd,
    EmailRemove, EventDraft, Preferences, PreferencesUpdate, PrimaryChange, PynError,
    RenameOutcome, RepoId, Result, UserId,
};
use sqlx::postgres::PgPoolOptions;

use crate::tls::{self, DatabaseTls};
use sqlx::{PgPool, Row};

use crate::agents::hold_account_locks;
use crate::{PgMetadataStore, PoolSettings, db, hold_deletions, migrate, pool_options};

/// The migration that added the deletion records pruning reads.
const DELETION_TIMES: i64 = 94;

async fn require_deletion_records(pool: &PgPool) -> Result<()> {
    let tracked: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(pool)
        .await
        .map_err(db)?;
    let applied: bool = tracked
        && sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1 AND success)",
        )
        .bind(DELETION_TIMES)
        .fetch_one(pool)
        .await
        .map_err(db)?;
    if !applied {
        return Err(PynError::Storage(format!(
            "the database schema is too old to prune (migration {DELETION_TIMES} is not applied); nothing was removed. \
             Start a server of this release on it once, then run the command again"
        )));
    }
    Ok(())
}

async fn require_every_migration(pool: &PgPool) -> Result<()> {
    if let Some(version) = migrate::first_pending(pool).await? {
        return Err(PynError::Storage(format!(
            "the database schema is older than this release (migration {version} is not applied); nothing was checked or changed. \
             Use the pyn-server of the release that wrote the database or its dump, or start a server of this release on it \
             once, then run the command again"
        )));
    }
    Ok(())
}

impl PgMetadataStore {
    /// Connects without applying migrations or backfills, for checking the object store; refused while a migration of
    /// this build is not applied. The check reads one listing while it looks up rows, so it needs several connections.
    pub async fn connect_for_checking(url: &str, settings: PoolSettings) -> Result<Self> {
        let url = &tls::secured_url(url, settings.tls).await?;
        let pool = pool_options(&settings, settings.max_connections.max(1))
            .acquire_timeout(settings.acquire_timeout)
            .connect(url)
            .await
            .map_err(db)?;
        require_every_migration(&pool).await?;
        Ok(Self::with_pool(pool))
    }

    /// Connects without applying migrations or backfills, for pruning; refused when the schema predates the records.
    pub async fn connect_for_pruning(url: &str, tls: DatabaseTls) -> Result<Self> {
        let url = &tls::secured_url(url, tls).await?;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(url)
            .await
            .map_err(db)?;
        require_deletion_records(&pool).await?;
        Ok(Self::with_pool(pool))
    }

    /// Ids of the repositories and accounts (organizations included) that were deleted, only those deleted before
    /// `before` when given, and none that exists now.
    pub async fn deleted_owners_and_repositories(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> Result<(Vec<RepoId>, Vec<AccountId>)> {
        let repos: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM deleted_repositories d WHERE ($1::timestamptz IS NULL OR d.deleted_at < $1)
                AND NOT EXISTS (SELECT 1 FROM repositories r WHERE r.id = d.id)",
        )
        .bind(before)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let accounts: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM deleted_accounts d WHERE ($1::timestamptz IS NULL OR d.deleted_at < $1)
                AND NOT EXISTS (SELECT 1 FROM users u WHERE u.account_id = d.id)",
        )
        .bind(before)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok((
            repos.into_iter().map(RepoId::new).collect(),
            accounts.into_iter().map(AccountId::new).collect(),
        ))
    }

    /// Ids of every repository and every account (organizations included) that exists now.
    pub async fn repository_and_account_ids(&self) -> Result<(Vec<RepoId>, Vec<AccountId>)> {
        let repos: Vec<String> = sqlx::query_scalar("SELECT id FROM repositories")
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        let accounts: Vec<String> = sqlx::query_scalar("SELECT account_id FROM users")
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        Ok((
            repos.into_iter().map(RepoId::new).collect(),
            accounts.into_iter().map(AccountId::new).collect(),
        ))
    }

    pub(crate) async fn emails_of(&self, user: &UserId) -> Result<Vec<AccountEmail>> {
        let rows = sqlx::query(
            "SELECT address, verified_at, created_at, primary_slot FROM (
                 SELECT email AS address, email_verified_at AS verified_at, created_at, true AS primary_slot
                   FROM users WHERE id = $1 AND email IS NOT NULL
                 UNION ALL
                 SELECT address, verified_at, created_at, false FROM account_emails WHERE user_id = $1
             ) a ORDER BY primary_slot DESC, created_at, address",
        )
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|r| AccountEmail {
                address: r.get("address"),
                verified_at: r.get("verified_at"),
                primary: r.get("primary_slot"),
                added_at: r.get("created_at"),
            })
            .collect())
    }

    pub(crate) async fn add_email_row(
        &self,
        user: &UserId,
        address: &str,
        now: DateTime<Utc>,
    ) -> Result<EmailAdd> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("pyn:email:{address}"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let holders: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM users WHERE email = $1
             UNION ALL SELECT user_id FROM account_emails WHERE address = $1",
        )
        .bind(address)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        if holders.iter().any(|h| h == user.as_str()) {
            return Ok(EmailAdd::Own);
        }
        if !holders.is_empty() {
            return Ok(EmailAdd::Taken);
        }
        sqlx::query(
            "INSERT INTO account_emails (user_id, address, created_at) VALUES ($1, $2, $3)",
        )
        .bind(user.as_str())
        .bind(address)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(EmailAdd::Added)
    }

    pub(crate) async fn confirm_email_row(
        &self,
        user: &UserId,
        address: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM users WHERE email = $1 AND email_verified_at IS NOT NULL AND id <> $2)",
        )
        .bind(address)
        .bind(user.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if taken {
            return Ok(false);
        }
        let done = sqlx::query(
            "UPDATE account_emails SET verified_at = $3
              WHERE user_id = $1 AND address = $2 AND verified_at IS NULL",
        )
        .bind(user.as_str())
        .bind(address)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        let promoted = sqlx::query(
            "UPDATE users SET email = $2, email_verified_at = $3 WHERE id = $1 AND email IS NULL",
        )
        .bind(user.as_str())
        .bind(address)
        .bind(now)
        .execute(&mut *tx)
        .await;
        match promoted {
            Ok(p) if p.rows_affected() > 0 => {
                sqlx::query("DELETE FROM account_emails WHERE user_id = $1 AND address = $2")
                    .bind(user.as_str())
                    .bind(address)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
            }
            Ok(_) => {}
            Err(e)
                if e.as_database_error()
                    .is_some_and(|d| d.is_unique_violation()) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(db(e)),
        }
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    pub(crate) async fn set_primary_row(
        &self,
        user: &UserId,
        address: &str,
    ) -> Result<PrimaryChange> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let slot = sqlx::query(
            "SELECT email, email_verified_at, created_at FROM users WHERE id = $1 FOR UPDATE",
        )
        .bind(user.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(slot) = slot else {
            return Ok(PrimaryChange::NotFound);
        };
        let current: Option<String> = slot.get("email");
        let current_verified: Option<DateTime<Utc>> = slot.get("email_verified_at");
        if current.as_deref() == Some(address) {
            return Ok(match current_verified {
                Some(_) => PrimaryChange::Changed,
                None => PrimaryChange::Unverified,
            });
        }
        let row = sqlx::query(
            "DELETE FROM account_emails WHERE user_id = $1 AND address = $2 RETURNING verified_at",
        )
        .bind(user.as_str())
        .bind(address)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(row) = row else {
            return Ok(PrimaryChange::NotFound);
        };
        let Some(verified): Option<DateTime<Utc>> = row.get("verified_at") else {
            return Ok(PrimaryChange::Unverified);
        };
        if let Some(old) = current {
            sqlx::query(
                "INSERT INTO account_emails (user_id, address, verified_at, created_at) VALUES ($1, $2, $3, $4)",
            )
            .bind(user.as_str())
            .bind(old)
            .bind(current_verified)
            .bind(slot.get::<DateTime<Utc>, _>("created_at"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        sqlx::query("UPDATE users SET email = $2, email_verified_at = $3 WHERE id = $1")
            .bind(user.as_str())
            .bind(address)
            .bind(verified)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(PrimaryChange::Changed)
    }

    pub(crate) async fn commit_email_of(&self, user: &UserId) -> Result<Option<CommitEmailChoice>> {
        let row = sqlx::query(
            "SELECT u.account_id,
                    CASE WHEN (u.email = u.commit_email AND u.email_verified_at IS NOT NULL)
                           OR EXISTS (SELECT 1 FROM account_emails e
                                       WHERE e.user_id = u.id AND e.address = u.commit_email
                                         AND e.verified_at IS NOT NULL)
                         THEN u.commit_email END AS chosen
               FROM users u WHERE u.id = $1",
        )
        .bind(user.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.map(|r| CommitEmailChoice {
            account: AccountId::new(r.get::<String, _>("account_id")),
            chosen: r.get("chosen"),
        }))
    }

    pub(crate) async fn set_commit_email_row(
        &self,
        user: &UserId,
        address: Option<&str>,
    ) -> Result<CommitEmailChange> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let slot =
            sqlx::query("SELECT email, email_verified_at FROM users WHERE id = $1 FOR UPDATE")
                .bind(user.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        let Some(slot) = slot else {
            return Ok(CommitEmailChange::NotFound);
        };
        if let Some(address) = address {
            let verified = if slot.get::<Option<String>, _>("email").as_deref() == Some(address) {
                Some(
                    slot.get::<Option<DateTime<Utc>>, _>("email_verified_at")
                        .is_some(),
                )
            } else {
                sqlx::query(
                    "SELECT verified_at FROM account_emails WHERE user_id = $1 AND address = $2",
                )
                .bind(user.as_str())
                .bind(address)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?
                .map(|r| r.get::<Option<DateTime<Utc>>, _>("verified_at").is_some())
            };
            match verified {
                None => return Ok(CommitEmailChange::NotFound),
                Some(false) => return Ok(CommitEmailChange::Unverified),
                Some(true) => {}
            }
        }
        sqlx::query("UPDATE users SET commit_email = $2 WHERE id = $1")
            .bind(user.as_str())
            .bind(address)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(CommitEmailChange::Changed)
    }

    pub(crate) async fn preferences_of(&self, user: &UserId) -> Result<Option<Preferences>> {
        let row = sqlx::query("SELECT comment_order FROM users WHERE id = $1 AND kind = 'user'")
            .bind(user.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        row.map(|r| preferences_from(&r)).transpose()
    }

    pub(crate) async fn update_preferences_row(
        &self,
        user: &UserId,
        update: &PreferencesUpdate,
    ) -> Result<Option<Preferences>> {
        let row = sqlx::query(
            "UPDATE users SET comment_order = COALESCE($2, comment_order)
              WHERE id = $1 AND kind = 'user' RETURNING comment_order",
        )
        .bind(user.as_str())
        .bind(update.comment_order.map(CommentOrder::as_str))
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.map(|r| preferences_from(&r)).transpose()
    }

    pub(crate) async fn remove_email_row(
        &self,
        user: &UserId,
        address: &str,
        keep_verified: bool,
    ) -> Result<EmailRemove> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let slot =
            sqlx::query("SELECT email, email_verified_at FROM users WHERE id = $1 FOR UPDATE")
                .bind(user.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        let Some(slot) = slot else {
            return Ok(EmailRemove::NotFound);
        };
        let current: Option<String> = slot.get("email");
        let current_verified: Option<DateTime<Utc>> = slot.get("email_verified_at");
        let primary = current.as_deref() == Some(address);
        let others = sqlx::query(
            "SELECT address, verified_at FROM account_emails WHERE user_id = $1 ORDER BY created_at, address",
        )
        .bind(user.as_str())
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let row_verified = others
            .iter()
            .find(|r| r.get::<String, _>("address") == address)
            .map(|r| r.get::<Option<DateTime<Utc>>, _>("verified_at").is_some());
        if !primary && row_verified.is_none() {
            return Ok(EmailRemove::NotFound);
        }
        let verified_now = others
            .iter()
            .filter(|r| r.get::<Option<DateTime<Utc>>, _>("verified_at").is_some())
            .count()
            + usize::from(current_verified.is_some());
        let removing_verified = if primary {
            current_verified.is_some()
        } else {
            row_verified == Some(true)
        };
        if keep_verified && removing_verified && verified_now == 1 {
            return Ok(EmailRemove::LastVerified);
        }
        sqlx::query("UPDATE users SET commit_email = NULL WHERE id = $1 AND commit_email = $2")
            .bind(user.as_str())
            .bind(address)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if !primary {
            sqlx::query("DELETE FROM account_emails WHERE user_id = $1 AND address = $2")
                .bind(user.as_str())
                .bind(address)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            tx.commit().await.map_err(db)?;
            return Ok(EmailRemove::Removed);
        }
        let next = others
            .iter()
            .find(|r| r.get::<Option<DateTime<Utc>>, _>("verified_at").is_some());
        match next {
            Some(r) => {
                let promoted: String = r.get("address");
                let verified: Option<DateTime<Utc>> = r.get("verified_at");
                sqlx::query("DELETE FROM account_emails WHERE user_id = $1 AND address = $2")
                    .bind(user.as_str())
                    .bind(&promoted)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
                sqlx::query("UPDATE users SET email = $2, email_verified_at = $3 WHERE id = $1")
                    .bind(user.as_str())
                    .bind(promoted)
                    .bind(verified)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
            }
            None => {
                sqlx::query(
                    "UPDATE users SET email = NULL, email_verified_at = NULL WHERE id = $1",
                )
                .bind(user.as_str())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            }
        }
        tx.commit().await.map_err(db)?;
        Ok(EmailRemove::Removed)
    }

    pub(crate) async fn rename_account_row(
        &self,
        user: &UserId,
        new: &UserId,
        at: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<RenameOutcome> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_deletions(&mut tx).await?;
        let found = sqlx::query(
            "SELECT account_id, created_at FROM users WHERE id = $1 AND kind = 'user' FOR UPDATE",
        )
        .bind(user.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(found) = found else {
            return Ok(RenameOutcome::NoAccount);
        };
        let account: String = found.get("account_id");
        let created: DateTime<Utc> = found.get("created_at");
        hold_account_locks(&mut tx, user).await?;
        let last: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT max(at) FROM account_renames WHERE account_id = $1")
                .bind(&account)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        // Commit times are whole seconds, so a span opens at the start of its second.
        let held_from = last.map_or(created, |l| l.max(created));
        let held_from = DateTime::from_timestamp(held_from.timestamp(), 0).unwrap_or(held_from);
        let renamed = sqlx::query("UPDATE users SET id = $2 WHERE id = $1")
            .bind(user.as_str())
            .bind(new.as_str())
            .execute(&mut *tx)
            .await;
        match renamed {
            Ok(_) => {}
            Err(e)
                if e.as_database_error()
                    .is_some_and(|d| d.is_unique_violation()) =>
            {
                return Ok(RenameOutcome::NameTaken);
            }
            Err(e) => return Err(db(e)),
        }
        for sql in [
            "UPDATE org_repo_creation_rules SET subject = $2 WHERE kind = 'user' AND subject = $1",
            "UPDATE invites SET used_by = $2 WHERE used_by = $1",
            "UPDATE invites SET created_by = $2 WHERE created_by = $1",
            "UPDATE server_invitations SET used_by = $2 WHERE used_by = $1",
            "UPDATE server_invitations SET created_by = $2 WHERE created_by = $1",
            "UPDATE announcements SET created_by = $2 WHERE created_by = $1",
            "UPDATE org_invitations SET invited_by = $2 WHERE invited_by = $1",
            "UPDATE webhook_subscriptions SET created_by = $2 WHERE created_by = $1",
            "UPDATE tokens SET owner = $2 WHERE owner = $1",
        ] {
            sqlx::query(sql)
                .bind(user.as_str())
                .bind(new.as_str())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        let repositories = rename_owner_in(&mut tx, user, new, at).await?;
        sqlx::query(
            "INSERT INTO account_renames (account_id, old_name, new_name, held_from, at) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&account)
        .bind(user.as_str())
        .bind(new.as_str())
        .bind(held_from)
        .bind(at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(RenameOutcome::Renamed {
            account: AccountId::new(account),
            repositories: repositories.into_iter().map(RepoId::new).collect(),
            owner_rows_moved: true,
        })
    }

    pub(crate) async fn current_names_of(
        &self,
        authors: &[(UserId, DateTime<Utc>)],
    ) -> Result<Vec<Option<UserId>>> {
        if authors.is_empty() {
            return Ok(Vec::new());
        }
        let names: Vec<String> = authors.iter().map(|(n, _)| n.to_string()).collect();
        let times: Vec<DateTime<Utc>> = authors.iter().map(|(_, t)| *t).collect();
        let rows = sqlx::query(
            "SELECT a.ord, (SELECT z.new_name FROM account_renames z
                             WHERE z.account_id = s.account_id ORDER BY z.at DESC LIMIT 1) AS current
               FROM unnest($1::text[], $2::timestamptz[]) WITH ORDINALITY AS a(name, at, ord)
               JOIN LATERAL (SELECT r.account_id FROM account_renames r
                              WHERE r.old_name = a.name AND r.held_from <= a.at AND a.at < r.at
                              ORDER BY r.held_from DESC LIMIT 1) s ON true",
        )
        .bind(names)
        .bind(times)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut out = vec![None; authors.len()];
        for r in rows {
            let ord: i64 = r.get("ord");
            let slot = usize::try_from(ord - 1)
                .ok()
                .and_then(|i| out.get_mut(i))
                .ok_or_else(|| {
                    pyn_core::PynError::Storage(format!("rename lookup ordinal {ord}"))
                })?;
            *slot = r.get::<Option<String>, _>("current").map(UserId::new);
        }
        Ok(out)
    }

    pub(crate) async fn rename_owner_rows(
        &self,
        old: &UserId,
        new: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_deletions(&mut tx).await?;
        hold_account_locks(&mut tx, old).await?;
        let moved = rename_owner_in(&mut tx, old, new, now).await?;
        tx.commit().await.map_err(db)?;
        Ok(moved)
    }
}

/// Moves what names `old` as an owner to `new` in the caller's transaction; returns the moved repository ids.
pub(crate) async fn rename_owner_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    old: &UserId,
    new: &UserId,
    now: DateTime<Utc>,
) -> Result<Vec<String>> {
    // The foreign key has moved them already when the account row was renamed first.
    sqlx::query("UPDATE repositories SET owner = $2 WHERE owner = $1")
        .bind(old.as_str())
        .bind(new.as_str())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    let moved: Vec<(String, String)> =
        sqlx::query_as("SELECT id, name FROM repositories WHERE owner = $1")
            .bind(new.as_str())
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?;
    for (id, name) in &moved {
        sqlx::query(
                "INSERT INTO repo_redirects (owner, name_lower, repo_id, created_at) VALUES ($1, lower($2), $3, $4)
                 ON CONFLICT (owner, name_lower) DO UPDATE SET repo_id = EXCLUDED.repo_id, created_at = EXCLUDED.created_at",
            )
            .bind(old.as_str())
            .bind(name)
            .bind(id)
            .bind(now)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    for sql in [
            "UPDATE locks SET owner = $2 WHERE owner = $1",
            "UPDATE branches SET created_by = $2 WHERE created_by = $1",
            "UPDATE pull_requests SET author = $2 WHERE author = $1",
            "UPDATE pull_requests SET merged_by = $2 WHERE merged_by = $1",
            "UPDATE pull_events SET actor = $2 WHERE actor = $1",
            "UPDATE pull_events SET subject = $2 WHERE subject = $1",
            "UPDATE pull_reviews SET reviewer = $2 WHERE reviewer = $1",
            "UPDATE pull_reviews SET dismissed_by = $2 WHERE dismissed_by = $1",
            "UPDATE pull_threads SET author = $2 WHERE author = $1",
            "UPDATE pull_threads SET resolved_by = $2 WHERE resolved_by = $1",
            "UPDATE pull_thread_comments SET author = $2 WHERE author = $1",
            // A leftover request under the new name would collide with the one moving to it.
            "DELETE FROM pull_review_requests n USING pull_review_requests o
              WHERE o.reviewer = $1 AND n.reviewer = $2 AND n.repo = o.repo AND n.number = o.number",
            "UPDATE pull_review_requests SET reviewer = $2 WHERE reviewer = $1",
            "UPDATE pull_review_requests SET requested_by = $2 WHERE requested_by = $1",
        ] {
            sqlx::query(sql)
                .bind(old.as_str())
                .bind(new.as_str())
                .execute(&mut **tx)
                .await
                .map_err(db)?;
        }
    Ok(moved.into_iter().map(|(id, _)| id).collect())
}

fn preferences_from(row: &sqlx::postgres::PgRow) -> Result<Preferences> {
    Ok(Preferences {
        comment_order: row
            .get::<Option<String>, _>("comment_order")
            .map(|s| CommentOrder::parse(&s))
            .transpose()?
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn pruning_refuses_an_older_schema_and_applies_nothing() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        require_deletion_records(store.pool()).await.unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = $1")
            .bind(DELETION_TIMES)
            .execute(store.pool())
            .await
            .unwrap();
        for _ in 0..2 {
            let error = require_deletion_records(store.pool()).await.unwrap_err();
            assert!(error.to_string().contains("too old to prune"), "{error}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn checking_refuses_a_schema_that_lacks_a_migration() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        require_every_migration(store.pool()).await.unwrap();
        for (change, lacking) in [
            (
                "UPDATE _sqlx_migrations SET success = false WHERE version = 125",
                "migration 125 is not applied",
            ),
            (
                "DELETE FROM _sqlx_migrations WHERE version = 125",
                "migration 125 is not applied",
            ),
            ("DROP TABLE _sqlx_migrations", "migration 1 is not applied"),
        ] {
            sqlx::query(change).execute(store.pool()).await.unwrap();
            let error = require_every_migration(store.pool()).await.unwrap_err();
            assert!(error.to_string().contains(lacking), "{change}: {error}");
        }
    }
}
