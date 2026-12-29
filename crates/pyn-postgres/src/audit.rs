use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pyn_core::correlation::{self, Correlation};
use pyn_core::{
    AuditAction, AuditEvent, AuditQuery, AuditScope, AuditStore, NewAuditEvent, PynError, RepoPath,
    Result, StoredAction, UserId,
};
use sqlx::Row;
use sqlx::postgres::PgRow;

use crate::num::row_limit;
use crate::{PgMetadataStore, db, stored};

#[async_trait]
impl AuditStore for PgMetadataStore {
    fn inner(&self) -> Option<&dyn AuditStore> {
        None
    }

    async fn actor_appears(&self, actor: &UserId) -> Result<bool> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM audit_events WHERE lower(actor) = $1)")
            .bind(actor.as_str().to_lowercase())
            .fetch_one(&self.pool)
            .await
            .map_err(db)
    }

    async fn record(&self, scope: &AuditScope, event: NewAuditEvent) -> Result<()> {
        self.record_all(scope, vec![event]).await
    }

    async fn record_all(&self, scope: &AuditScope, events: Vec<NewAuditEvent>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        append(&mut tx, scope, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    async fn list(&self, scope: &AuditScope, query: &AuditQuery) -> Result<Vec<AuditEvent>> {
        let rows = sqlx::query(
            "SELECT id, at, actor, acting_admin, action, path, detail, time_names, time_values, hash, previous_hash, hash_version, request_id, operation_id FROM audit_events
             WHERE repo = $1
               AND ($2::text IS NULL OR path = $2)
               AND ($3::text IS NULL OR actor = $3)
               AND ($4::text IS NULL OR action = $4)
               AND ($5::bigint IS NULL OR id < $5)
               AND (cardinality($7::text[]) = 0 OR action = ANY($7))
               AND ($8::text IS NULL OR request_id = $8)
               AND ($9::text IS NULL OR operation_id = $9)
             ORDER BY id DESC LIMIT $6",
        )
        .bind(scope.key())
        .bind(query.path.as_ref().map(RepoPath::as_str))
        .bind(query.actor.as_ref().map(UserId::as_str))
        .bind(query.action.map(AuditAction::as_str))
        .bind(query.before)
        .bind(row_limit(query.limit))
        .bind(query.actions.iter().map(|a| a.as_str()).collect::<Vec<_>>())
        .bind(&query.request_id)
        .bind(&query.operation_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(event).collect()
    }

    async fn list_across(
        &self,
        scopes: &[AuditScope],
        query: &AuditQuery,
    ) -> Result<Vec<(AuditScope, AuditEvent)>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT id, repo, at, actor, acting_admin, action, path, detail, time_names, time_values, hash, previous_hash, hash_version, request_id, operation_id
             FROM audit_events
             WHERE repo = ANY($1)
               AND ($2::text IS NULL OR path = $2)
               AND ($3::text IS NULL OR actor = $3)
               AND ($4::text IS NULL OR action = $4)
               AND ($5::bigint IS NULL OR id < $5)
               AND (cardinality($7::text[]) = 0 OR action = ANY($7))
               AND ($8::text IS NULL OR request_id = $8)
               AND ($9::text IS NULL OR operation_id = $9)
             ORDER BY id DESC LIMIT $6",
        )
        .bind(scopes.iter().map(AuditScope::key).collect::<Vec<_>>())
        .bind(query.path.as_ref().map(RepoPath::as_str))
        .bind(query.actor.as_ref().map(UserId::as_str))
        .bind(query.action.map(AuditAction::as_str))
        .bind(query.before)
        .bind(row_limit(query.limit))
        .bind(query.actions.iter().map(|a| a.as_str()).collect::<Vec<_>>())
        .bind(&query.request_id)
        .bind(&query.operation_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| Ok((AuditScope::from_key(r.get("repo")), event(r)?)))
            .collect()
    }
}

/// Appends the events to the scope's log inside `tx`, chained to its newest one.
pub(crate) async fn append(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &AuditScope,
    events: Vec<NewAuditEvent>,
) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    // Serializes appends to one log so each event chains to the one before it.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(scope.key())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    let ids = correlation::current();
    let mut previous: Option<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT hash FROM audit_events WHERE repo = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(scope.key())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .flatten();
    // Events without named times go in batches; the others one by one, so the ids keep the chain's order.
    let mut batch: Vec<(NewAuditEvent, String, Option<String>, i32)> = Vec::new();
    for event in events {
        let hash = event.hash(scope, previous.as_deref());
        let version =
            i32::try_from(event.hash_version()).map_err(|e| PynError::Storage(e.to_string()))?;
        let single = !event.times.is_empty();
        let row = (event, hash.clone(), previous.clone(), version);
        previous = Some(hash);
        if single || batch.len() >= 2_000 {
            flush(tx, scope, ids.as_ref(), std::mem::take(&mut batch)).await?;
        }
        if single {
            insert_one(tx, scope, ids.as_ref(), &row).await?;
        } else {
            batch.push(row);
        }
    }
    flush(tx, scope, ids.as_ref(), batch).await?;
    Ok(())
}

type Chained = (NewAuditEvent, String, Option<String>, i32);

async fn insert_one(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &AuditScope,
    ids: Option<&Correlation>,
    (event, hash, previous, version): &Chained,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_events (repo, at, actor, action, path, detail, hash, previous_hash, acting_admin, time_names, time_values, hash_version, request_id, operation_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(scope.key())
    .bind(event.at)
    .bind(event.actor.as_str())
    .bind(event.action.as_str())
    .bind(event.path.as_ref().map(RepoPath::as_str))
    .bind(&event.detail)
    .bind(hash)
    .bind(previous)
    .bind(event.acting_admin.as_ref().map(UserId::as_str))
    .bind(event.times.keys().cloned().collect::<Vec<_>>())
    .bind(event.times.values().copied().collect::<Vec<_>>())
    .bind(version)
    .bind(ids.and_then(|c| c.request_id.as_deref()))
    .bind(ids.map(|c| c.operation_id.as_str()))
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn flush(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &AuditScope,
    ids: Option<&Correlation>,
    rows: Vec<Chained>,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO audit_events (repo, at, actor, action, path, detail, hash, previous_hash, acting_admin, time_names, time_values, hash_version, request_id, operation_id)
         SELECT $1, t.at, t.actor, t.action, t.path, t.detail, t.hash, t.previous, t.admin, '{}', '{}', t.version, $11, $12
         FROM UNNEST($2::timestamptz[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[], $8::text[],
                     $9::text[], $10::int[]) WITH ORDINALITY AS t(at, actor, action, path, detail, hash, previous, admin, version, n)
         ORDER BY t.n",
    )
    .bind(scope.key())
    .bind(rows.iter().map(|r| r.0.at).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.actor.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.action.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.path.as_ref().map(RepoPath::as_str)).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.detail.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.2.as_deref()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.acting_admin.as_ref().map(UserId::as_str)).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.3).collect::<Vec<_>>())
    .bind(ids.and_then(|c| c.request_id.as_deref()))
    .bind(ids.map(|c| c.operation_id.as_str()))
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

fn event(r: &PgRow) -> Result<AuditEvent> {
    Ok(AuditEvent {
        id: r.get("id"),
        at: r.get("at"),
        actor: UserId::new(r.get::<String, _>("actor")),
        acting_admin: r.get::<Option<String>, _>("acting_admin").map(UserId::new),
        action: StoredAction::from_stored(r.get("action")),
        path: r
            .get::<Option<String>, _>("path")
            .map(RepoPath::from_stored)
            .transpose()?,
        detail: r.get("detail"),
        times: r
            .get::<Vec<String>, _>("time_names")
            .into_iter()
            .zip(r.get::<Vec<DateTime<Utc>>, _>("time_values"))
            .collect(),
        hash: r.get::<Option<String>, _>("hash").unwrap_or_default(),
        previous: r.get("previous_hash"),
        hash_version: r
            .get::<Option<i32>, _>("hash_version")
            .map(|v| stored(v, "hash_version"))
            .transpose()?,
        request_id: r.get("request_id"),
        operation_id: r.get("operation_id"),
    })
}
