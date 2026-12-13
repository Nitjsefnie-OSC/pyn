//! Locks across one owner's repositories: the filtered list and the forced release of what it selects.

use axum::extract::State;
use chrono::Duration;
use pyn_core::{Claimant, ExpiringWithin, Identity, OwnerLock, OwnerLockFilter, PynError, UserId};
use pyn_proto as api;
use serde::Deserialize;

use crate::caller::AnyCaller;
use crate::extract::{Path, Query};
use crate::json::Json;
use crate::owner_path::typed_owner;
use crate::{ApiResult, AppState, lock_dto};

#[derive(Deserialize)]
pub(crate) struct OwnerLockParams {
    holder: Option<String>,
    repo: Option<String>,
    older_than_minutes: Option<u32>,
    expiring_within_minutes: Option<u32>,
    expiring: Option<bool>,
    after: Option<String>,
    limit: Option<usize>,
}

fn filter(
    holder: Option<String>,
    repo: Option<String>,
    older_than_minutes: Option<u32>,
    expiring_within_minutes: Option<u32>,
    expiring: bool,
) -> ApiResult<OwnerLockFilter> {
    let minutes = |m: u32| Duration::minutes(i64::from(m));
    let expiring = match (expiring, expiring_within_minutes) {
        (true, Some(_)) => {
            return Err(PynError::InvalidRequest(
                "pass expiring or expiring_within_minutes, not both".into(),
            )
            .into());
        }
        (true, None) => Some(ExpiringWithin::Lead),
        (false, m) => m.map(|m| ExpiringWithin::Within(minutes(m))),
    };
    Ok(OwnerLockFilter {
        holder: holder.filter(|h| !h.is_empty()).map(typed_owner),
        repo: repo.filter(|r| !r.is_empty()),
        older_than: older_than_minutes.map(minutes),
        expiring,
    })
}

fn owner_lock_dto(l: OwnerLock, viewer: &Claimant) -> (api::OwnerLock, bool) {
    (
        api::OwnerLock {
            owner: l.repo.owner.to_string(),
            name: l.repo.name,
            lock: lock_dto(l.lock, viewer),
        },
        l.outsider,
    )
}

/// The DTOs with each holder's identity, or none of the holder and times where the caller is an outsider.
async fn shown(
    s: &AppState,
    who: &Identity,
    found: Vec<OwnerLock>,
) -> ApiResult<Vec<api::OwnerLock>> {
    let viewer = who.claimant();
    let (mut locks, outsider): (Vec<_>, Vec<_>) = found
        .into_iter()
        .map(|l| owner_lock_dto(l, &viewer))
        .unzip();
    crate::self_service_api::annotate_held_each(
        s,
        locks.iter_mut().map(|l| &mut l.lock).zip(outsider),
    )
    .await?;
    Ok(locks)
}

#[utoipa::path(get, tag = "Locks", summary = "List locks across an owner's repositories", path = "/v1/owners/{owner}/locks", operation_id = "owner_locks",
    params(("owner" = String, Path, description = "a user or organization name"),
           ("holder" = Option<String>, Query, description = "only locks this account holds"),
           ("repo" = Option<String>, Query, description = "only this repository of the owner"),
           ("older_than_minutes" = Option<u32>, Query, description = "only locks held at least this many minutes"),
           ("expiring_within_minutes" = Option<u32>, Query, description = "only leases ending within this many minutes"),
           ("expiring" = Option<bool>, Query, description = "only leases ending within the server's lock.expiring lead (PYN_LOCK_EXPIRING_MINUTES, 30 minutes when that is 0); not with expiring_within_minutes"),
           ("after" = Option<String>, Query, description = "locks after this `owner/name/path`"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::OwnerLockPage, description = "live locks in the owner's repositories the caller can read and the credential covers; in a public repository where the caller has no role only the path, and none at all under a holder or time filter"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a malformed `after`, or both `expiring` and `expiring_within_minutes`"),
              (status = 401, body = api::ErrorBody)))]
pub(crate) async fn owner_locks(
    State(s): State<AppState>,
    AnyCaller(who): AnyCaller,
    Path(owner): Path<String>,
    Query(q): Query<OwnerLockParams>,
) -> ApiResult<Json<api::OwnerLockPage>> {
    let filter = filter(
        q.holder,
        q.repo,
        q.older_than_minutes,
        q.expiring_within_minutes,
        q.expiring.unwrap_or_default(),
    )?;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let (found, next_after) = s
        .repos
        .owner_locks(
            &who,
            &UserId::new(owner),
            &filter,
            q.after.as_deref(),
            limit,
        )
        .await?;
    Ok(Json(api::OwnerLockPage {
        locks: shown(&s, &who, found).await?,
        next_after,
    }))
}

#[utoipa::path(post, tag = "Locks", summary = "Force-unlock many locks across an owner's repositories", path = "/v1/owners/{owner}/force-unlock", operation_id = "owner_force_unlock",
    params(("owner" = String, Path, description = "a user or organization name")),
    request_body = api::OwnerForceUnlockRequest,
    responses((status = 200, body = api::OwnerForceUnlockResult, description = "each selected lock in a repository where the caller holds a role, removed on its own and recorded in that repository's audit log with the reason, or refused; a refusal leaves the others removed"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: no reason, no filter, or both `expiring` and `expiring_within_minutes`"),
              (status = 401, body = api::ErrorBody)))]
pub(crate) async fn owner_force_unlock(
    State(s): State<AppState>,
    AnyCaller(who): AnyCaller,
    Path(owner): Path<String>,
    Json(req): Json<api::OwnerForceUnlockRequest>,
) -> ApiResult<Json<api::OwnerForceUnlockResult>> {
    let filter = filter(
        req.holder,
        req.repo,
        req.older_than_minutes,
        req.expiring_within_minutes,
        req.expiring,
    )?;
    let done = s
        .repos
        .force_unlock_owner_locks(&who, &UserId::new(owner), &filter, &req.reason)
        .await?;
    Ok(Json(api::OwnerForceUnlockResult {
        released: shown(&s, &who, done.released).await?,
        refused: done
            .refused
            .into_iter()
            .map(|r| api::OwnerLockRefusal {
                owner: r.repo.owner.to_string(),
                name: r.repo.name,
                path: r.path.to_string(),
                code: r.error.code().to_string(),
                message: r.error.to_string(),
            })
            .collect(),
    }))
}
