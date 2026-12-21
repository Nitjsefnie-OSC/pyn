//! Per-owner limits and usage. Limits are opt-in: with none set nothing is enforced.

use crate::extract::Path;
use crate::json::Json;
use axum::extract::State;
use pyn_core::{AccountKind, LimitsChange, UserId};
use pyn_proto as api;

use crate::caller::{RepoCaller, RepoReader, ServiceCaller};
use crate::{ApiResult, AppState, RepoAddress};

fn limits_dto(l: pyn_core::Limits) -> api::Limits {
    api::Limits {
        repositories: l.repositories,
        members: l.members,
        owned_orgs: l.owned_orgs,
        storage_bytes: l.storage_bytes,
    }
}

pub(crate) fn kind_dto(kind: AccountKind) -> api::OwnerKind {
    match kind {
        AccountKind::User => api::OwnerKind::User,
        AccountKind::Org => api::OwnerKind::Org,
    }
}

/// `disk` adds the bytes on disk that no limit counts.
pub(crate) fn usage_dto(u: pyn_core::Usage, disk: bool) -> api::Usage {
    api::Usage {
        repositories: u.repositories,
        members: u.members,
        owned_orgs: u.owned_orgs,
        stored_bytes: u.stored_bytes,
        lfs_bytes: u.lfs_bytes,
        failed_bytes: u.failed_bytes,
        unnamed_bytes: disk.then_some(u.unnamed_bytes),
        open_upload_bytes: disk.then_some(u.open_upload_bytes),
        still_counting: u.still_counting,
    }
}

fn owner_limits_dto(l: pyn_core::OwnerLimits) -> api::OwnerLimits {
    api::OwnerLimits {
        owner_id: l.id.to_string(),
        kind: kind_dto(l.kind),
        effective: limits_dto(l.effective),
        own: limits_dto(l.own),
        resource_owner: crate::resource_owner_api::resource_owner_ref(l.resource_owner),
    }
}

#[utoipa::path(get, tag = "Usage and limits", summary = "List default limits and per-owner overrides", path = "/v1/admin/limits", operation_id = "list_limits",
    responses((status = 200, body = api::LimitsListing, description = "the server default and every owner with limits of its own"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required, or service_scope_required for a service credential without manage_limits")))]
pub(crate) async fn list_limits(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
) -> ApiResult<Json<api::LimitsListing>> {
    let owners = s.access.list_owner_limits(&who).await?;
    Ok(Json(api::LimitsListing {
        defaults: limits_dto(s.access.default_limits()),
        owners: owners
            .into_iter()
            .map(|(owner, limits)| api::OwnerLimitsEntry {
                owner: owner.to_string(),
                limits: owner_limits_dto(limits),
            })
            .collect(),
    }))
}

#[utoipa::path(get, tag = "Usage and limits", summary = "Get an owner's limits", path = "/v1/owners/{owner}/limits", operation_id = "owner_limits",
    params(("owner" = String, Path, description = "a user or organization name")),
    responses((status = 200, body = api::OwnerLimits, description = "all limits null means unlimited"),
              (status = 403, body = api::ErrorBody, description = "not_namespace_owner (also for a name that does not exist) or not_org_owner (a member who does not own it): only the owner, an administrator or a service credential with manage_limits may look; forbidden for a repository-scoped or otherwise limited token"),
              (status = 404, body = api::ErrorBody, description = "user_not_found, for an administrator or a service credential only")))]
pub(crate) async fn owner_limits(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(owner): Path<String>,
) -> ApiResult<Json<api::OwnerLimits>> {
    let limits = s.access.owner_limits(&who, &UserId::new(owner)).await?;
    Ok(Json(owner_limits_dto(limits)))
}

#[utoipa::path(patch, tag = "Usage and limits", summary = "Set an owner's limits", path = "/v1/admin/owners/{owner}/limits", operation_id = "set_owner_limits",
    params(("owner" = String, Path, description = "a user or organization name")),
    request_body = api::SetLimitsRequest, responses(
    (status = 200, body = api::OwnerLimits, description = "lowering a limit below current use deletes nothing; it only stops growth"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: a value out of range, or a member limit on a user or an owned-organization limit on an organization"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also a service credential acting on an administrator), or service_scope_required for a service credential without manage_limits"),
    (status = 404, body = api::ErrorBody, description = "user_not_found"),
))]
pub(crate) async fn set_owner_limits(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(owner): Path<String>,
    Json(req): Json<api::SetLimitsRequest>,
) -> ApiResult<Json<api::OwnerLimits>> {
    let change = LimitsChange {
        repositories: req.repositories,
        members: req.members,
        owned_orgs: req.owned_orgs,
        storage_bytes: req.storage_bytes,
    };
    let limits = s
        .access
        .set_owner_limits(&who, &UserId::new(owner), change)
        .await?;
    Ok(Json(owner_limits_dto(limits)))
}

#[utoipa::path(get, tag = "Usage and limits", summary = "Get an owner's usage", path = "/v1/owners/{owner}/usage", operation_id = "owner_usage",
    params(("owner" = String, Path, description = "a user or organization name")),
    responses((status = 200, body = api::OwnerUsage, description = "usage next to the limits in force, with every repository the owner has"),
              (status = 403, body = api::ErrorBody, description = "not_namespace_owner (also for a name that does not exist) or not_org_owner (a member who does not own it): only the owner, an administrator or a service credential with manage_limits may look; forbidden for a repository-scoped or otherwise limited token"),
              (status = 404, body = api::ErrorBody, description = "user_not_found, for an administrator or a service credential only")))]
pub(crate) async fn owner_usage(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(owner): Path<String>,
) -> ApiResult<Json<api::OwnerUsage>> {
    let report = s
        .repos
        .owner_report(&who, &UserId::new(owner.clone()))
        .await?;
    let disk = s.access.sees_disk_usage(&who).await?;
    Ok(Json(api::OwnerUsage {
        owner,
        owner_id: report.limits.id.to_string(),
        limits: owner_limits_dto(report.limits),
        usage: usage_dto(report.usage, disk),
        resource_owner_usage: report.resource_owner_usage.map(|u| usage_dto(u, disk)),
        repositories: report
            .repositories
            .into_iter()
            .map(|(record, used)| repo_usage_dto(&record, used, disk))
            .collect(),
    }))
}

fn repo_usage_dto(
    record: &pyn_core::RepoRecord,
    used: pyn_core::RepoUsage,
    disk: bool,
) -> api::RepoUsage {
    api::RepoUsage {
        repository: record.address(),
        repo_id: record.id.to_string(),
        stored_bytes: used.stored_bytes,
        lfs_bytes: used.lfs_bytes,
        failed_bytes: used.failed_bytes,
        unnamed_bytes: disk.then_some(used.unnamed_bytes),
        open_upload_bytes: disk.then_some(used.open_upload_bytes),
        still_counting: used.still_counting,
        files: used.files,
        revisions: used.revisions,
        storage_cap: record.storage_cap,
    }
}

#[utoipa::path(get, tag = "Usage and limits", summary = "Get a repository's storage usage", path = "/v1/repos/{owner}/{name}/usage", operation_id = "repo_usage", params(RepoAddress),
    responses((status = 200, body = api::RepoUsage, description = "readable by anyone who can read the repository")))]
pub(crate) async fn repo_usage(
    State(s): State<AppState>,
    RepoReader {
        repo: open,
        identity,
        ..
    }: RepoReader,
) -> ApiResult<Json<api::RepoUsage>> {
    let used = s.repos.repo_usage(&open.record).await?;
    let disk = match &identity {
        Some(who) => s.access.sees_disk_usage(who).await?,
        None => false,
    };
    Ok(Json(repo_usage_dto(&open.record, used, disk)))
}

#[utoipa::path(get, tag = "Usage and limits", summary = "Break down a repository's storage usage", path = "/v1/repos/{owner}/{name}/usage/breakdown", operation_id = "repo_usage_breakdown", params(RepoAddress),
    responses((status = 200, body = api::RepoUsageBreakdown, description = "stored bytes by top-level folder and the largest paths"),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the manage_roles permission (repository admin)"),
              (status = 404, body = api::ErrorBody, description = "repo_not_found")))]
pub(crate) async fn repo_usage_breakdown(
    State(s): State<AppState>,
    RepoCaller {
        identity: who,
        repo: open,
        ..
    }: RepoCaller,
) -> ApiResult<Json<api::RepoUsageBreakdown>> {
    let used = s.repos.repo_usage(&open.record).await?;
    let breakdown = s.repos.repo_breakdown(&who, &open.record).await?;
    Ok(Json(api::RepoUsageBreakdown {
        repository: open.record.address(),
        repo_id: open.record.id.to_string(),
        stored_bytes: used.stored_bytes,
        lfs_bytes: used.lfs_bytes,
        storage_cap: open.record.storage_cap,
        folders: breakdown
            .folders
            .into_iter()
            .map(|f| api::FolderUsage {
                folder: f.folder,
                stored_bytes: f.stored_bytes,
                files: f.files,
            })
            .collect(),
        largest_paths: breakdown
            .largest_paths
            .into_iter()
            .map(|p| api::PathUsage {
                path: p.path,
                stored_bytes: p.stored_bytes,
                revisions: p.revisions,
            })
            .collect(),
    }))
}

#[utoipa::path(put, tag = "Usage and limits", summary = "Set a repository's storage cap", path = "/v1/repos/{owner}/{name}/storage-cap", operation_id = "set_repo_storage_cap", params(RepoAddress),
    request_body = api::SetRepoStorageCapRequest, responses(
    (status = 200, body = api::RepoStorageCap, description = "a cap below current use deletes nothing; writes that add stored bytes are refused with repo_storage_limit_reached until use falls under it"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: a value out of range"),
    (status = 403, body = api::ErrorBody, description = "not_namespace_owner or not_org_owner: only the owner, a server administrator or a service credential with manage_limits; service_scope_required for a service credential without manage_limits; owner_frozen for the owner's own request while it is frozen; server_admin_required for a service credential acting on an administrator"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found"),
))]
pub(crate) async fn set_repo_storage_cap(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path((owner, name)): Path<(String, String)>,
    Json(req): Json<api::SetRepoStorageCapRequest>,
) -> ApiResult<Json<api::RepoStorageCap>> {
    let record = s
        .repos
        .set_storage_cap(&who, &UserId::new(owner), &name, req.storage_bytes)
        .await?;
    Ok(Json(api::RepoStorageCap {
        repository: record.address(),
        repo_id: record.id.to_string(),
        storage_bytes: record.storage_cap,
    }))
}
