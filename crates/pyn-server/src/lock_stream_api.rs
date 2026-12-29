//! A repository's lock changes as a cursor long-poll, and the sweep that raises `lock.expiring` and `lock.expired`.

use std::sync::Arc;
use std::time::Duration;

use crate::extract::Query;
use crate::json::Json;
use axum::Extension;
use axum::extract::State;
use pyn_core::{OutboxEvent, PynError, Repositories};
use pyn_proto as api;
use serde::Deserialize;
use tokio::task::JoinHandle;

use crate::caller::RepoReader;
use crate::client::Client;
use crate::lock_waiters::{HeadFn, LockWaiters};
use crate::metrics::Metrics;
use crate::outsiders::Hide;
use crate::shutdown::Drain;
use crate::{ApiResult, AppState, RepoAddress};

const MAX_WAIT_SECS: u64 = 25;
const DEFAULT_LIMIT: u32 = 100;
const MAX_LIMIT: u32 = 500;

#[derive(Deserialize)]
pub(crate) struct StreamQuery {
    after: Option<String>,
    wait: Option<u64>,
    limit: Option<u32>,
}

fn cursor_of(raw: &str) -> Result<i64, PynError> {
    raw.parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| PynError::InvalidRequest(format!("{raw:?} is not a lock stream cursor")))
}

fn item(event: OutboxEvent, outsider: bool) -> ApiResult<api::LockStreamEvent> {
    let mut parsed: api::Event = serde_json::from_str(&event.payload)
        .map_err(|e| PynError::Storage(format!("lock event {}: {e}", event.id)))?;
    if outsider {
        parsed.hide_people();
    }
    Ok(api::LockStreamEvent {
        cursor: event.id.to_string(),
        event: parsed,
    })
}

/// Follow a repository's lock changes
///
/// Lock changes of the repository after a cursor, oldest first. Waits up to `wait` seconds for one when there is none, or less when the server starts shutting down. A caller with no role sees no holder, actor or reason.
#[utoipa::path(get, tag = "Locks", path = "/v1/repos/{owner}/{name}/locks/events", operation_id = "lock_events",
    params(RepoAddress,
        ("after" = Option<String>, Query, description = "cursor of the last event seen; without it the stream starts now and returns no events"),
        ("wait" = Option<u64>, Query, description = "seconds to hold the request open when nothing is new, default 0, at most 25"),
        ("limit" = Option<u32>, Query, description = "most events returned, default 100, at most 500")),
    responses((status = 200, body = api::LockStreamPage),
              (status = 400, body = api::ErrorBody, description = "invalid_request: the cursor is not one this server issued")))]
pub(crate) async fn lock_events(
    State(s): State<AppState>,
    RepoReader {
        repo,
        mut principal,
        identity,
    }: RepoReader,
    Extension(waiters): Extension<Arc<LockWaiters>>,
    Client(client): Client,
    Query(q): Query<StreamQuery>,
) -> ApiResult<Json<api::LockStreamPage>> {
    let Some(raw) = q.after.as_deref() else {
        let head = s.repos.lock_events_head().await?;
        return Ok(Json(api::LockStreamPage {
            events: Vec::new(),
            cursor: head.to_string(),
        }));
    };
    let after = cursor_of(raw)?;
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(MAX_WAIT_SECS));
    let mut waiter: Option<crate::lock_waiters::Waiter> = None;
    let mut waited = false;
    loop {
        let found = s
            .repos
            .lock_events_after(&repo.record, after, limit)
            .await?;
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if !found.is_empty() || left.is_zero() || s.ready.drain.is_draining() {
            if let (true, Some(who)) = (waited, identity.as_ref().filter(|w| w.agent().is_some())) {
                let who = s.access.with_current_blocks(who).await?;
                principal = s
                    .repos
                    .principal_for(&repo.record, Some(&who))
                    .await?
                    .ok_or_else(|| {
                        PynError::RepoNotFound(format!(
                            "{}/{}",
                            repo.record.owner, repo.record.name
                        ))
                    })?;
            }
            let events = found
                .into_iter()
                .map(|e| item(e, principal.outsider))
                .collect::<ApiResult<Vec<_>>>()?;
            let cursor = events
                .last()
                .map_or_else(|| raw.to_string(), |e| e.cursor.clone());
            return Ok(Json(api::LockStreamPage { events, cursor }));
        }
        // Joined after the first read and read again before waiting, so no change slips between the two; the wait
        // ends early once the server drains, so the client reconnects instead of holding the shutdown.
        waited = true;
        match waiter.as_mut() {
            Some(w) => w.changed(left, &s.ready.drain).await,
            None => {
                let repos = s.repos.clone();
                let head: HeadFn = Arc::new(move || {
                    let repos = repos.clone();
                    Box::pin(async move { repos.lock_events_head().await })
                });
                waiter = Some(waiters.join(client.as_deref(), head)?);
            }
        }
    }
}

/// Every `every`, applies owed changes of policy, raises `lock.expiring` for leases inside the warning lead and removes lapsed ones with `lock.expired`,
/// so a stream shows both when they happen. Each lease's events are claimed in the store, so every copy may run it.
pub fn spawn_sweep(
    repos: Arc<Repositories>,
    every: Duration,
    drain: Drain,
    metrics: Arc<Metrics>,
) -> JoinHandle<()> {
    metrics.job_started("lock_expiry");
    tokio::spawn(pyn_core::workload::background(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while drain.tick(&mut tick).await {
            let pass = async {
                let mut ok = true;
                match repos.warn_expiring_locks().await {
                    Ok(pass) => ok &= pass.failed == 0,
                    Err(e) => {
                        tracing::error!(error = %e, "lock expiring sweep failed");
                        ok = false;
                    }
                }
                match repos.sweep_expired_locks().await {
                    Ok(pass) => {
                        metrics.locks_expired(pass.done);
                        ok &= pass.failed == 0;
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "lock expiry sweep failed");
                        ok = false;
                    }
                }
                match repos.settle_pending_policies().await {
                    Ok(pass) => ok &= pass.failed == 0,
                    Err(e) => {
                        tracing::error!(error = %e, "policy sweep failed");
                        ok = false;
                    }
                }
                metrics.job_run("lock_expiry", ok);
            };
            crate::observe::job("lock_expiry", pass).await;
        }
    }))
}
