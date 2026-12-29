//! Branches: listing, creating, renaming and deleting them.

use crate::extract::{Path, Query};
use crate::json::Json;
use axum::extract::State;
use axum::http::StatusCode;
use pyn_core::repositories::OpenRepo;
use pyn_core::{
    Branch, BranchStatus, BranchView, COMPARE_MAX_COMMITS, COMPARE_MAX_PATHS, ChangeKind, PynError,
};
use pyn_proto as api;
use serde::Deserialize;

use crate::caller::{RepoCaller, RepoReader};
use crate::{ApiResult, AppState, RepoAddress};

/// The branch with what the store's branch does not carry: the head's committed time and author, the distance from the
/// default branch and its age. `caller` is the signed-in account, if any.
async fn branch_dto(
    s: &AppState,
    repo: &OpenRepo,
    b: Branch,
    caller: Option<&str>,
) -> ApiResult<api::Branch> {
    let status = repo
        .service
        .branch_status(&b, s.repos.branch_stale_after())
        .await?;
    with_status(repo, b, status, caller).await
}

async fn with_status(
    repo: &OpenRepo,
    b: Branch,
    status: BranchStatus,
    caller: Option<&str>,
) -> ApiResult<api::Branch> {
    let updated_at = repo.service.branch_updated_at(&b).await?;
    let yours = BranchView::Yours.keeps(&b, &status, caller);
    Ok(api::Branch {
        updated_by: status.updated_by,
        ahead: status.ahead,
        behind: status.behind,
        counts_capped: status.counts_capped,
        yours,
        stale: status.stale,
        active: !status.stale,
        name: b.name,
        commit: b.head.map(|h| h.to_hex()),
        default: b.default,
        created_at: b.created_at,
        created_by: b.created_by.to_string(),
        updated_at,
    })
}

/// List branches
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Branches and tags", path = "/v1/repos/{owner}/{name}/branches",
    params(RepoAddress,
           ("filter" = Option<String>, Query, description = "`yours`, `active` or `stale`: keep only those branches; every branch if omitted"),
           ("after" = Option<String>, Query, description = "return branches after this branch name"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::BranchPage, description = "the default branch first, then by name"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for an unknown filter")))]
pub(crate) async fn list_branches(
    State(s): State<AppState>,
    RepoReader {
        repo,
        principal,
        identity,
        ..
    }: RepoReader,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<api::BranchPage>> {
    let view = match q.filter.as_deref() {
        None => BranchView::All,
        Some("yours") => BranchView::Yours,
        Some("active") => BranchView::Active,
        Some("stale") => BranchView::Stale,
        Some(other) => {
            return Err(PynError::InvalidRequest(format!(
                "filter is not yours, active or stale: {other:?}"
            ))
            .into());
        }
    };
    let caller = identity
        .is_some()
        .then(|| principal.user.as_str().to_string());
    let (found, next_after) = repo
        .service
        .branch_page(
            view,
            caller.as_deref(),
            s.repos.branch_stale_after(),
            q.after.as_deref(),
            crate::page_size(q.limit),
        )
        .await?;
    let mut branches = Vec::with_capacity(found.len());
    for (b, status) in found {
        branches.push(with_status(&repo, b, status, caller.as_deref()).await?);
    }
    Ok(Json(api::BranchPage {
        branches,
        next_after,
    }))
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    filter: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

#[utoipa::path(get, tag = "Branches and tags", summary = "Get a branch", path = "/v1/repos/{owner}/{name}/branches/{branch}",
    params(RepoAddress, ("branch" = String, Path, description = "the branch's name; a slash may be sent as is or as %2F")),
    responses((status = 200, body = api::Branch),
              (status = 404, body = api::ErrorBody, description = "branch_not_found")))]
pub(crate) async fn get_branch(
    State(s): State<AppState>,
    RepoReader {
        repo,
        principal,
        identity,
    }: RepoReader,
    Path((_, _, branch)): Path<(String, String, String)>,
) -> ApiResult<Json<api::Branch>> {
    let caller = identity.is_some().then(|| principal.user.as_str());
    Ok(Json(
        branch_dto(&s, &repo, repo.service.branch(&branch).await?, caller).await?,
    ))
}

#[utoipa::path(post, tag = "Branches and tags", path = "/v1/repos/{owner}/{name}/branches", params(RepoAddress),
    request_body = api::CreateBranchRequest,
    responses((status = 200, body = api::Branch),
              (status = 400, body = api::ErrorBody, description = "invalid_branch_name, commit_not_found or ambiguous_commit for the start point, or invalid_request when the repository has no commit to start from"),
              (status = 403, body = api::ErrorBody, description = "needs the checkin permission"),
              (status = 409, body = api::ErrorBody, description = "branch_exists: the name is taken, or is a folder of another branch's name")))]
/// Create a branch at a commit
pub(crate) async fn create_branch(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Json(req): Json<api::CreateBranchRequest>,
) -> ApiResult<Json<api::Branch>> {
    let made = repo
        .service
        .create_branch(&who, &req.name, req.start.as_deref())
        .await?;
    Ok(Json(
        branch_dto(&s, &repo, made, Some(who.user.as_str())).await?,
    ))
}

#[derive(Deserialize)]
pub(crate) struct DeleteQuery {
    force: Option<bool>,
}

#[utoipa::path(delete, tag = "Branches and tags", path = "/v1/repos/{owner}/{name}/branches/{branch}",
    params(RepoAddress,
           ("branch" = String, Path, description = "the branch's name; a slash may be sent as is or as %2F"),
           ("force" = Option<bool>, Query, description = "delete a branch whose commits are not all on the default branch")),
    responses((status = 204),
              (status = 400, body = api::ErrorBody, description = "invalid_request for the default branch"),
              (status = 403, body = api::ErrorBody, description = "needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "branch_not_found"),
              (status = 409, body = api::ErrorBody, description = "branch_not_merged without force")))]
/// Delete a branch's name; its commits stay
pub(crate) async fn delete_branch(
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Path((_, _, branch)): Path<(String, String, String)>,
    Query(q): Query<DeleteQuery>,
) -> ApiResult<StatusCode> {
    repo.service
        .delete_branch(&who, &branch, q.force.unwrap_or(false))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(patch, tag = "Branches and tags", path = "/v1/repos/{owner}/{name}/branches/{branch}",
    params(RepoAddress, ("branch" = String, Path, description = "the branch's name; a slash may be sent as is or as %2F")),
    request_body = api::RenameBranchRequest,
    responses((status = 200, body = api::Branch),
              (status = 400, body = api::ErrorBody, description = "invalid_branch_name, or invalid_request for the default branch"),
              (status = 403, body = api::ErrorBody, description = "needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "branch_not_found"),
              (status = 409, body = api::ErrorBody, description = "branch_exists")))]
/// Rename a branch other than the default one
pub(crate) async fn rename_branch(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Path((_, _, branch)): Path<(String, String, String)>,
    Json(req): Json<api::RenameBranchRequest>,
) -> ApiResult<Json<api::Branch>> {
    let renamed = repo.service.rename_branch(&who, &branch, &req.name).await?;
    Ok(Json(
        branch_dto(&s, &repo, renamed, Some(who.user.as_str())).await?,
    ))
}

#[derive(Deserialize)]
pub(crate) struct CompareQuery {
    base: Option<String>,
    head: String,
}

/// Compare how far two revisions have diverged
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Commits and history", path = "/v1/repos/{owner}/{name}/compare",
    params(RepoAddress,
           ("base" = Option<String>, Query, description = "a branch, or a commit id or abbreviation; the default branch if omitted"),
           ("head" = String, Query, description = "a branch, or a commit id or abbreviation")),
    responses((status = 200, body = api::BranchComparison),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a branch with no commits or a history too long to walk, ambiguous_commit"),
              (status = 404, body = api::ErrorBody, description = "commit_not_found: neither a branch nor a commit")))]
/// How far `head` is from `base`: commits ahead and behind, and the paths it changes since their merge base.
pub(crate) async fn compare(
    RepoReader { repo, .. }: RepoReader,
    Query(q): Query<CompareQuery>,
) -> ApiResult<Json<api::BranchComparison>> {
    let c = repo.service.compare(q.base.as_deref(), &q.head).await?;
    let status = match (c.ahead, c.behind) {
        (0, 0) => api::CompareStatus::Identical,
        (_, 0) => api::CompareStatus::Ahead,
        (0, _) => api::CompareStatus::Behind,
        _ => api::CompareStatus::Diverged,
    };
    Ok(Json(api::BranchComparison {
        base: c.base,
        base_commit: c.base_commit.to_hex(),
        head: c.head,
        head_commit: c.head_commit.to_hex(),
        merge_base: c.merge_base.map(|m| m.to_hex()),
        status,
        ahead: c.ahead,
        behind: c.behind,
        max_commits: u32::try_from(COMPARE_MAX_COMMITS).unwrap_or(u32::MAX),
        counts_capped: c.counts_capped,
        changes: c
            .changes
            .into_iter()
            .map(|c| api::CompareChange {
                path: c.path.to_string(),
                kind: match c.kind {
                    ChangeKind::Added => api::CompareChangeKind::Added,
                    ChangeKind::Modified => api::CompareChangeKind::Modified,
                    ChangeKind::Deleted => api::CompareChangeKind::Deleted,
                },
            })
            .collect(),
        max_changes: u32::try_from(COMPARE_MAX_PATHS).unwrap_or(u32::MAX),
        truncated: c.changes_truncated,
        submodules: c.submodules.into_iter().map(crate::link_dto).collect(),
    }))
}
