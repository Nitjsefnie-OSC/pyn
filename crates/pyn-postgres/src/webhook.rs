use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use pyn_core::audit::brief;
use pyn_core::{
    AccountId, Counted, Delivery, DeliveryQuery, DeliveryStatus, DueDelivery, EventDraft, Jitter,
    MAX_ACTIVE_SECRETS, NewSecret, NewSubscription, OutboxEvent, PynError, RepoId, Result,
    SealScheme, Subscription, SubscriptionCap, SubscriptionUpdate, UserId, WebhookScope,
    WebhookSecret, WebhookStore, is_repository_event, retry_delay,
};
use sqlx::Row;
use sqlx::postgres::PgRow;

use crate::num::{column_i32, stored};
use crate::schemes;
use crate::{PgMetadataStore, db};

const PURGE_BATCH: i64 = 5000;

const SUBSCRIPTION: &str =
    "id, repo_id, org_id, name, url, event_types, enabled, created_at, updated_at, created_by";
const SECRET: &str =
    "id, subscription_id, secret, encrypted, key_id, seal_scheme, created_at, retired_at";
const DELIVERY: &str = "id::text AS id, subscription_id, event_id, attempt_count, next_attempt_at, claimed_until, status, last_status_code, last_error, created_at, delivered_at, failed_at";

fn scope_from(repo_id: Option<String>, org_id: Option<String>) -> WebhookScope {
    match (repo_id, org_id) {
        (Some(id), _) => WebhookScope::Repository(RepoId::new(id)),
        (None, Some(id)) => WebhookScope::Organization(AccountId::new(id)),
        (None, None) => WebhookScope::Server,
    }
}

fn subscription_from(row: &PgRow) -> Subscription {
    Subscription {
        id: row.get("id"),
        scope: scope_from(row.get("repo_id"), row.get("org_id")),
        name: row.get("name"),
        url: row.get("url"),
        event_types: row.get("event_types"),
        enabled: row.get("enabled"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        created_by: UserId::new(row.get::<String, _>("created_by")),
    }
}

/// Locks and replaces the unencrypted secrets; returns how many.
pub(crate) async fn seal_plaintext_secrets_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    seal: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<NewSecret> + Send + Sync),
) -> Result<u64> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SECRET} FROM webhook_secrets WHERE NOT encrypted ORDER BY id FOR UPDATE"
    )))
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    for row in &rows {
        let current = secret_from(row)?;
        update_secret(tx, current.id, seal(&current)?).await?;
    }
    Ok(rows.len() as u64)
}

async fn update_secret(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: i64,
    new: NewSecret,
) -> Result<()> {
    let scheme = new.scheme().map(SealScheme::as_str);
    let (secret, encrypted, key_id) = new.into_parts();
    sqlx::query(
        "UPDATE webhook_secrets SET secret = $2, encrypted = $3, key_id = $4, seal_scheme = $5 WHERE id = $1",
    )
    .bind(id)
    .bind(secret)
    .bind(encrypted)
    .bind(key_id)
    .bind(scheme)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Rewrites each secret `reseal` answers for; returns how many.
pub(crate) async fn reseal_secrets_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    reseal: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<Option<NewSecret>> + Send + Sync),
) -> Result<u64> {
    // Blocks concurrent additions, so no secret slips in under the old key mid-rotation.
    sqlx::query("LOCK TABLE webhook_secrets IN EXCLUSIVE MODE")
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SECRET} FROM webhook_secrets ORDER BY id"
    )))
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let mut rewritten = 0;
    for row in &rows {
        let current = secret_from(row)?;
        let Some(new) = reseal(&current)? else {
            continue;
        };
        update_secret(tx, current.id, new).await?;
        rewritten += 1;
    }
    Ok(rewritten)
}

fn secret_from(row: &PgRow) -> Result<WebhookSecret> {
    let encrypted = row.get("encrypted");
    Ok(WebhookSecret {
        id: row.get("id"),
        subscription_id: row.get("subscription_id"),
        secret: row.get("secret"),
        encrypted,
        key_id: row.get("key_id"),
        seal_scheme: schemes::seal_scheme(row, encrypted)?,
        created_at: row.get("created_at"),
        retired_at: row.get("retired_at"),
    })
}

fn delivery_from(row: &PgRow) -> Result<Delivery> {
    Ok(Delivery {
        id: row.get("id"),
        subscription_id: row.get("subscription_id"),
        event_id: row.get("event_id"),
        attempt_count: stored(row.get::<i32, _>("attempt_count"), "attempt_count")?,
        next_attempt_at: row.get("next_attempt_at"),
        claimed_until: row.get("claimed_until"),
        status: DeliveryStatus::from_str(row.get("status"))?,
        last_status_code: row.get("last_status_code"),
        last_error: row.get("last_error"),
        created_at: row.get("created_at"),
        delivered_at: row.get("delivered_at"),
        failed_at: row.get("failed_at"),
    })
}

/// True for the canonical 8-4-4-4-12 hex form, so a malformed id reads as absent instead of a cast error.
fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Serializes lock events from the id they draw to commit, so they become visible in id order and a stream cursor skips none.
const LOCK_EVENT_ORDER: i64 = 0x7079_6e5f_6c6b_6576;

/// Serializes capped subscription creates, so each counts the ones before it.
const WEBHOOK_CAPS: i64 = 0x7079_6e5f_6863_6170;

/// Serializes the queueing of watchers' notifications until commit, so their ids become visible in order.
const WATCH_ORDER: i64 = 0x7079_6e5f_7761_7463;

async fn event_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_type: &str,
    payload: &str,
    now: Option<DateTime<Utc>>,
    repo_id: Option<&str>,
    owner_id: Option<&str>,
) -> Result<OutboxEvent> {
    let row = sqlx::query(
        "INSERT INTO webhook_events (event_type, payload, created_at, repo_id, owner_id)
             VALUES ($1, $2::text::jsonb, COALESCE($3::timestamptz, now()), $4, $5)
             RETURNING id, event_type, payload::text AS payload, created_at",
    )
    .bind(event_type)
    .bind(payload)
    .bind(now)
    .bind(repo_id)
    .bind(owner_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    Ok(OutboxEvent {
        id: row.get("id"),
        event_type: row.get("event_type"),
        payload: row.get("payload"),
        created_at: row.get("created_at"),
    })
}

async fn append_event_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_type: &str,
    payload: &str,
    now: Option<DateTime<Utc>>,
    repo_id: Option<&str>,
    owner_id: Option<&str>,
) -> Result<OutboxEvent> {
    if event_type.starts_with("lock.") {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(LOCK_EVENT_ORDER)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    let event = event_row(tx, event_type, payload, now, repo_id, owner_id).await?;
    sqlx::query(
        "INSERT INTO webhook_deliveries (subscription_id, event_id, next_attempt_at, created_at)
             SELECT id, $1, $3, $3 FROM webhook_subscriptions
             WHERE enabled AND (cardinality(event_types) = 0 OR $2 = ANY(event_types))
               AND CASE WHEN $4 THEN repo_id = $5
                        ELSE repo_id IS NULL AND (org_id IS NULL OR org_id = $6) END",
    )
    .bind(event.id)
    .bind(event_type)
    .bind(event.created_at)
    .bind(is_repository_event(event_type))
    .bind(repo_id)
    .bind(owner_id)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    if let Some(repo) = repo_id {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(WATCH_ORDER)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        sqlx::query(
            "INSERT INTO watch_notifications (user_id, repo, event_id)
             SELECT user_id, repo, $2 FROM repo_watches
             WHERE repo = $1 AND ((level = 'all' AND $3 NOT LIKE 'member.%') OR (level = 'locks' AND $3 LIKE 'lock.%'))",
        )
        .bind(repo)
        .bind(event.id)
        .bind(event_type)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(event)
}

impl PgMetadataStore {
    /// Queues `events` in `tx`, so they commit or roll back with the change that raised them.
    pub(crate) async fn queue_events(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        events: &[EventDraft],
    ) -> Result<()> {
        for e in events {
            append_event_in(
                tx,
                &e.event_type,
                &e.payload,
                self.bound_now(e.at),
                e.repo_id.as_deref(),
                e.owner_id.as_deref(),
            )
            .await?;
        }
        Ok(())
    }

    async fn delivery_by_id(&self, id: &str) -> Result<Option<Delivery>> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DELIVERY} FROM webhook_deliveries WHERE id = $1::uuid"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?
        .map(|r| delivery_from(&r))
        .transpose()
    }
}

#[async_trait]
impl WebhookStore for PgMetadataStore {
    async fn create_subscription(
        &self,
        new: NewSubscription,
        now: DateTime<Utc>,
    ) -> Result<Subscription> {
        self.create_capped_subscription(new, &[], now).await
    }

    async fn create_capped_subscription(
        &self,
        new: NewSubscription,
        caps: &[SubscriptionCap],
        now: DateTime<Utc>,
    ) -> Result<Subscription> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if !caps.is_empty() {
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(WEBHOOK_CAPS)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        for cap in caps {
            let held: i64 = match &cap.counted {
                Counted::Scope => sqlx::query_scalar(
                    "SELECT count(*) FROM webhook_subscriptions
                     WHERE repo_id IS NOT DISTINCT FROM $1 AND org_id IS NOT DISTINCT FROM $2",
                )
                .bind(new.scope.repo_id().map(RepoId::as_str))
                .bind(new.scope.org_id().map(AccountId::as_str))
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?,
                Counted::Repositories(repos) => sqlx::query_scalar(
                    "SELECT count(*) FROM webhook_subscriptions WHERE repo_id = ANY($1)",
                )
                .bind(repos.iter().map(RepoId::as_str).collect::<Vec<_>>())
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?,
            };
            let held: u64 = stored(held, "subscription count")?;
            if held >= cap.limit {
                return Err(PynError::WebhookLimitReached {
                    what: cap.what.clone(),
                    limit: cap.limit,
                });
            }
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO webhook_subscriptions (name, url, event_types, enabled, created_at, updated_at, created_by, repo_id, org_id)
             VALUES ($1, $2, $3, $4, COALESCE($5::timestamptz, now()), COALESCE($5::timestamptz, now()), $6, $7, $8)
             RETURNING {SUBSCRIPTION}"
        )))
        .bind(&new.name)
        .bind(&new.url)
        .bind(&new.event_types)
        .bind(new.enabled)
        .bind(self.bound_now(now))
        .bind(new.created_by.as_str())
        .bind(new.scope.repo_id().map(RepoId::as_str))
        .bind(new.scope.org_id().map(AccountId::as_str))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(subscription_from(&row))
    }

    async fn get_subscription(&self, id: i64) -> Result<Option<Subscription>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SUBSCRIPTION} FROM webhook_subscriptions WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(subscription_from))
    }

    async fn list_subscriptions(&self, scope: &WebhookScope) -> Result<Vec<Subscription>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SUBSCRIPTION} FROM webhook_subscriptions
             WHERE repo_id IS NOT DISTINCT FROM $1 AND org_id IS NOT DISTINCT FROM $2 ORDER BY id"
        )))
        .bind(scope.repo_id().map(RepoId::as_str))
        .bind(scope.org_id().map(AccountId::as_str))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().map(subscription_from).collect())
    }

    async fn count_subscriptions(&self, scope: &WebhookScope) -> Result<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_subscriptions
             WHERE repo_id IS NOT DISTINCT FROM $1 AND org_id IS NOT DISTINCT FROM $2",
        )
        .bind(scope.repo_id().map(RepoId::as_str))
        .bind(scope.org_id().map(AccountId::as_str))
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(n, "subscription count")
    }

    async fn count_subscriptions_in(&self, repos: &[RepoId]) -> Result<u64> {
        let ids: Vec<&str> = repos.iter().map(RepoId::as_str).collect();
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_subscriptions WHERE repo_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(n, "subscription count")
    }

    async fn update_subscription(
        &self,
        id: i64,
        update: SubscriptionUpdate,
        now: DateTime<Utc>,
    ) -> Result<Option<Subscription>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE webhook_subscriptions SET
                 name = COALESCE($2, name),
                 url = COALESCE($3, url),
                 event_types = COALESCE($4, event_types),
                 enabled = COALESCE($5, enabled),
                 updated_at = COALESCE($6::timestamptz, now())
             WHERE id = $1 RETURNING {SUBSCRIPTION}"
        )))
        .bind(id)
        .bind(&update.name)
        .bind(&update.url)
        .bind(&update.event_types)
        .bind(update.enabled)
        .bind(self.bound_now(now))
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(subscription_from))
    }

    async fn delete_subscription(&self, id: i64) -> Result<bool> {
        let done = sqlx::query("DELETE FROM webhook_subscriptions WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn add_secret(
        &self,
        subscription_id: i64,
        secret: NewSecret,
        now: DateTime<Utc>,
    ) -> Result<Option<WebhookSecret>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // The row lock serializes additions so the active count cannot race past the cap.
        let locked: Option<i64> =
            sqlx::query_scalar("SELECT id FROM webhook_subscriptions WHERE id = $1 FOR UPDATE")
                .bind(subscription_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if locked.is_none() {
            return Ok(None);
        }
        let active: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_secrets WHERE subscription_id = $1 AND retired_at IS NULL",
        )
        .bind(subscription_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if stored::<_, usize>(active, "active secrets")? >= MAX_ACTIVE_SECRETS {
            return Err(PynError::InvalidRequest(format!(
                "a webhook has at most {MAX_ACTIVE_SECRETS} active secrets; retire one first"
            )));
        }
        let scheme = secret.scheme().map(SealScheme::as_str);
        let (secret, encrypted, key_id) = secret.into_parts();
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO webhook_secrets (subscription_id, secret, encrypted, key_id, seal_scheme, created_at)
             VALUES ($1, $2, $3, $4, $6, COALESCE($5::timestamptz, now())) RETURNING {SECRET}"
        )))
        .bind(subscription_id)
        .bind(secret)
        .bind(encrypted)
        .bind(key_id)
        .bind(self.bound_now(now))
        .bind(scheme)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        secret_from(&row).map(Some)
    }

    async fn retire_secret(
        &self,
        subscription_id: i64,
        secret_id: i64,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE webhook_secrets SET retired_at = COALESCE($3::timestamptz, now())
             WHERE id = $1 AND subscription_id = $2 AND retired_at IS NULL",
        )
        .bind(secret_id)
        .bind(subscription_id)
        .bind(self.bound_now(now))
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn list_active_secrets(&self, subscription_id: i64) -> Result<Vec<WebhookSecret>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SECRET} FROM webhook_secrets
             WHERE subscription_id = $1 AND retired_at IS NULL ORDER BY id"
        )))
        .bind(subscription_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(secret_from).collect()
    }

    async fn reseal_secrets(
        &self,
        reseal: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<NewSecret> + Send + Sync),
    ) -> Result<u64> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let rewritten = reseal_secrets_in(&mut tx, &|row| reseal(row).map(Some)).await?;
        tx.commit().await.map_err(db)?;
        Ok(rewritten)
    }

    async fn append_event(
        &self,
        event_type: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<OutboxEvent> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let event = append_event_in(
            &mut tx,
            event_type,
            payload,
            self.bound_now(now),
            None,
            None,
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(event)
    }

    async fn append_direct_event(
        &self,
        subscription_id: i64,
        event_type: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<(OutboxEvent, Delivery)>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let found: Option<Option<String>> =
            sqlx::query_scalar("SELECT org_id FROM webhook_subscriptions WHERE id = $1 FOR SHARE")
                .bind(subscription_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        let Some(org) = found else {
            return Ok(None);
        };
        let event = event_row(
            &mut tx,
            event_type,
            payload,
            self.bound_now(now),
            None,
            org.as_deref(),
        )
        .await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO webhook_deliveries (subscription_id, event_id, next_attempt_at, created_at)
             VALUES ($1, $2, $3, $3) RETURNING {DELIVERY}"
        )))
        .bind(subscription_id)
        .bind(event.id)
        .bind(event.created_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Some((event, delivery_from(&row)?)))
    }

    async fn lock_events_after(
        &self,
        repo_id: &str,
        after: i64,
        limit: u32,
    ) -> Result<Vec<OutboxEvent>> {
        let rows = sqlx::query(
            "SELECT id, event_type, payload::text AS payload, created_at FROM webhook_events
             WHERE repo_id = $1 AND id > $2 AND event_type LIKE 'lock.%'
             ORDER BY id LIMIT $3",
        )
        .bind(repo_id)
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|row| OutboxEvent {
                id: row.get("id"),
                event_type: row.get("event_type"),
                payload: row.get("payload"),
                created_at: row.get("created_at"),
            })
            .collect())
    }

    async fn lock_events_head(&self) -> Result<i64> {
        sqlx::query_scalar(
            "SELECT COALESCE(max(id), 0) FROM webhook_events WHERE event_type LIKE 'lock.%'",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    async fn append_limit_reached(
        &self,
        owner: &UserId,
        owner_id: &AccountId,
        limit: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<OutboxEvent>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let admitted = sqlx::query(
            "INSERT INTO webhook_limit_events (owner, limit_kind, last_event_at)
             VALUES ($1, $2, COALESCE($3, now()))
             ON CONFLICT (owner, limit_kind) DO UPDATE SET last_event_at = EXCLUDED.last_event_at
             WHERE webhook_limit_events.last_event_at <= EXCLUDED.last_event_at - interval '1 hour'
             RETURNING owner",
        )
        .bind(owner.as_str())
        .bind(limit)
        .bind(self.bound_now(now))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if admitted.is_none() {
            return Ok(None);
        }
        let event = append_event_in(
            &mut tx,
            "owner.limit_reached",
            payload,
            self.bound_now(now),
            None,
            Some(owner_id.as_str()),
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(Some(event))
    }

    async fn claim_due(
        &self,
        limit: u32,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<Vec<DueDelivery>> {
        // SKIP LOCKED lets concurrent claimers pass over each other's rows; the lease covers a claimer that dies.
        let rows = sqlx::query(
            "WITH t AS (SELECT COALESCE($1::timestamptz, now()) AS now),
             due AS (
                 SELECT d.id FROM webhook_deliveries d
                 JOIN webhook_subscriptions s ON s.id = d.subscription_id, t
                 WHERE d.status = 'pending' AND s.enabled
                   AND d.next_attempt_at <= t.now
                   AND (d.claimed_until IS NULL OR d.claimed_until <= t.now)
                 ORDER BY d.next_attempt_at, d.event_id
                 LIMIT $2
                 FOR UPDATE OF d SKIP LOCKED
             ),
             claimed AS (
                 UPDATE webhook_deliveries d
                 SET claimed_until = t.now + make_interval(secs => $3)
                 FROM due, t WHERE d.id = due.id
                 RETURNING d.id::text AS id, d.subscription_id, d.event_id, d.attempt_count, d.next_attempt_at,
                           d.claimed_until, d.status, d.last_status_code, d.last_error, d.created_at,
                           d.delivered_at, d.failed_at
             )
             SELECT c.*, e.event_type, e.payload::text AS payload, e.created_at AS event_created_at,
                    s.repo_id, s.org_id, s.name, s.url, s.event_types, s.enabled,
                    s.created_at AS sub_created_at, s.updated_at AS sub_updated_at, s.created_by
             FROM claimed c
             JOIN webhook_events e ON e.id = c.event_id
             JOIN webhook_subscriptions s ON s.id = c.subscription_id
             ORDER BY c.next_attempt_at, c.event_id"
        )
        .bind(self.bound_now(now))
        .bind(i64::from(limit))
        .bind(lease.num_milliseconds() as f64 / 1000.0)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| {
                let delivery = delivery_from(r)?;
                Ok(DueDelivery {
                    event: OutboxEvent {
                        id: delivery.event_id,
                        event_type: r.get("event_type"),
                        payload: r.get("payload"),
                        created_at: r.get("event_created_at"),
                    },
                    subscription: Subscription {
                        id: delivery.subscription_id,
                        scope: scope_from(r.get("repo_id"), r.get("org_id")),
                        name: r.get("name"),
                        url: r.get("url"),
                        event_types: r.get("event_types"),
                        enabled: r.get("enabled"),
                        created_at: r.get("sub_created_at"),
                        updated_at: r.get("sub_updated_at"),
                        created_by: UserId::new(r.get::<String, _>("created_by")),
                    },
                    delivery,
                })
            })
            .collect()
    }

    async fn delivery_backlog(&self) -> Result<u64> {
        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_deliveries d
             JOIN webhook_subscriptions s ON s.id = d.subscription_id
             WHERE d.status = 'pending' AND s.enabled",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        Ok(u64::try_from(pending).unwrap_or(0))
    }

    async fn mark_delivered(
        &self,
        delivery_id: &str,
        status_code: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<Option<Delivery>> {
        if !is_uuid(delivery_id) {
            return Ok(None);
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE webhook_deliveries SET status = 'delivered', attempt_count = attempt_count + 1,
                 last_status_code = $2, last_error = NULL, claimed_until = NULL,
                 delivered_at = COALESCE($3::timestamptz, now())
             WHERE id = $1::uuid AND status = 'pending' RETURNING {DELIVERY}"
        )))
        .bind(delivery_id)
        .bind(status_code)
        .bind(self.bound_now(now))
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        match row {
            Some(r) => Ok(Some(delivery_from(&r)?)),
            None => self.delivery_by_id(delivery_id).await,
        }
    }

    async fn record_failure(
        &self,
        delivery_id: &str,
        status_code: Option<i32>,
        error: &str,
        now: DateTime<Utc>,
        jitter: &dyn Jitter,
    ) -> Result<Option<Delivery>> {
        if !is_uuid(delivery_id) {
            return Ok(None);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        let current: Option<(i32, String)> = sqlx::query_as(
            "SELECT attempt_count, status FROM webhook_deliveries WHERE id = $1::uuid FOR UPDATE",
        )
        .bind(delivery_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some((attempts, status)) = current else {
            return Ok(None);
        };
        if status != DeliveryStatus::Pending.as_str() {
            tx.rollback().await.map_err(db)?;
            return self.delivery_by_id(delivery_id).await;
        }
        let attempt = stored::<_, u32>(attempts, "attempt_count")?.saturating_add(1);
        let wait = retry_delay(attempt, jitter.unit());
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE webhook_deliveries SET attempt_count = $2, last_status_code = $3, last_error = $4,
                 claimed_until = NULL,
                 status = CASE WHEN $5::float8 IS NULL THEN 'failed' ELSE 'pending' END,
                 failed_at = CASE WHEN $5::float8 IS NULL THEN COALESCE($6::timestamptz, now()) END,
                 next_attempt_at = CASE WHEN $5::float8 IS NULL THEN next_attempt_at
                                        ELSE COALESCE($6::timestamptz, now()) + make_interval(secs => $5::float8) END
             WHERE id = $1::uuid RETURNING {DELIVERY}"
        )))
        .bind(delivery_id)
        .bind(column_i32(attempt, "attempt")?)
        .bind(status_code)
        .bind(brief(error))
        .bind(wait.map(|w| w.num_milliseconds() as f64 / 1000.0))
        .bind(self.bound_now(now))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Some(delivery_from(&row)?))
    }

    async fn list_deliveries(
        &self,
        subscription_id: i64,
        query: &DeliveryQuery,
    ) -> Result<Vec<Delivery>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DELIVERY} FROM webhook_deliveries
             WHERE subscription_id = $1
               AND ($2::text IS NULL OR status = $2)
               AND ($3::bigint IS NULL OR event_id < $3)
             ORDER BY event_id DESC LIMIT $4"
        )))
        .bind(subscription_id)
        .bind(query.status.map(DeliveryStatus::as_str))
        .bind(query.before_event)
        .bind(i64::from(query.limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(delivery_from).collect()
    }

    async fn get_delivery(&self, delivery_id: &str) -> Result<Option<Delivery>> {
        if !is_uuid(delivery_id) {
            return Ok(None);
        }
        self.delivery_by_id(delivery_id).await
    }

    async fn redeliver(&self, delivery_id: &str, now: DateTime<Utc>) -> Result<Option<Delivery>> {
        if !is_uuid(delivery_id) {
            return Ok(None);
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE webhook_deliveries SET status = 'pending', attempt_count = 0,
                 next_attempt_at = COALESCE($2::timestamptz, now()), claimed_until = NULL,
                 last_status_code = NULL, last_error = NULL, delivered_at = NULL, failed_at = NULL
             WHERE id = $1::uuid RETURNING {DELIVERY}"
        )))
        .bind(delivery_id)
        .bind(self.bound_now(now))
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(delivery_from).transpose()
    }

    async fn purge(&self, retention: Duration, now: DateTime<Utc>) -> Result<u64> {
        let mut purged = 0;
        loop {
            let done = sqlx::query(
                "DELETE FROM webhook_events WHERE id IN (
                     SELECT id FROM webhook_events
                     WHERE created_at < COALESCE($1::timestamptz, now()) - make_interval(secs => $2)
                     ORDER BY id LIMIT $3)",
            )
            .bind(self.bound_now(now))
            .bind(retention.num_milliseconds() as f64 / 1000.0)
            .bind(PURGE_BATCH)
            .execute(&self.pool)
            .await
            .map_err(db)?
            .rows_affected();
            purged += done;
            if done < PURGE_BATCH as u64 {
                return Ok(purged);
            }
        }
    }
}
