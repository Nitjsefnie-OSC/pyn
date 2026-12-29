//! Merging a branch or commit into a branch: a preview, and the write.

use crate::json::Json;
use axum::Extension;
use axum::extract::State;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pyn_core::merge::{
    Change, Conflict, ConflictKind, FastForward, Inputs, MergeOutcome, MergeReport, MergeRequest,
    Resolution, Side,
};
use pyn_core::{ObjectId, PynError, RepoPath};
use pyn_proto as api;

use crate::caller::RepoCaller;
use crate::request_limits::WriteSlots;
use crate::{
    ApiResult, AppState, RepoAddress, file_mode_dto, file_mode_from, mode_dto, stranded_dto,
};

fn object_id(algorithm: pyn_core::Algorithm, hex: &str, what: &str) -> Result<ObjectId, PynError> {
    ObjectId::from_hex(algorithm, hex)
        .map_err(|_| PynError::InvalidRequest(format!("{what} {hex:?} is not an object id")))
}

fn request_from(
    algorithm: pyn_core::Algorithm,
    req: api::MergeRequest,
) -> Result<MergeRequest, PynError> {
    let resolutions = req
        .resolutions
        .into_iter()
        .map(|r| {
            Ok(Resolution {
                path: RepoPath::new(r.path)?,
                content: object_id(algorithm, &r.content, "content")?,
                file_mode: file_mode_from(r.file_mode),
            })
        })
        .collect::<Result<_, PynError>>()?;
    Ok(MergeRequest {
        source: req.source,
        target: req.target,
        fast_forward: match req.fast_forward.unwrap_or_default() {
            api::MergeFastForward::Allow => FastForward::Allow,
            api::MergeFastForward::Never => FastForward::Never,
            api::MergeFastForward::Only => FastForward::Only,
        },
        message: req.message,
        expect_target: req
            .expect_target
            .as_deref()
            .map(|h| object_id(algorithm, h, "expect_target"))
            .transpose()?,
        resolutions,
    })
}

fn side_dto(s: Side) -> api::MergeSide {
    api::MergeSide {
        revision: s.revision.map(|r| r.0),
        content: s.content.to_hex(),
        file_mode: file_mode_dto(s.file_mode),
    }
}

fn inputs_dto(i: Inputs) -> api::MergeInputs {
    api::MergeInputs {
        base: i.base.map(side_dto),
        ours: i.ours.map(side_dto),
        theirs: i.theirs.map(side_dto),
        base_inline: i.base_inline.map(|b| STANDARD.encode(b)),
    }
}

fn change_dto(c: Change) -> api::MergeChange {
    api::MergeChange {
        path: c.path.to_string(),
        mode: mode_dto(c.mode),
        content: c.content.to_hex(),
        file_mode: file_mode_dto(c.file_mode),
        revision: c.revision.map(|r| r.0),
        inputs: c.inputs.map(inputs_dto),
    }
}

fn conflict_dto(c: Conflict) -> api::MergeConflict {
    api::MergeConflict {
        path: c.path.to_string(),
        mode: mode_dto(c.mode),
        kind: match c.kind {
            ConflictKind::Content => api::MergeConflictKind::Content,
            ConflictKind::BothAdded => api::MergeConflictKind::BothAdded,
            ConflictKind::Binary => api::MergeConflictKind::Binary,
            ConflictKind::DeleteModify => api::MergeConflictKind::DeleteModify,
            ConflictKind::FileMode => api::MergeConflictKind::FileMode,
            ConflictKind::ExclusiveConversion => api::MergeConflictKind::ExclusiveConversion,
        },
        inputs: inputs_dto(c.inputs),
        conversion: c.conversion.map(|n| api::MergeConversion {
            revision: n.revision.0,
            policy_revision: n.policy.map(|p| p.0),
            by: n.by.to_string(),
            at: n.at,
            diverged_revision: n.diverged.map(|r| r.0),
            diverged_commit: Some(n.diverged_commit.to_hex()),
            diverged_by: n.diverged_by.to_string(),
            diverged_at: n.diverged_at,
        }),
    }
}

fn report_dto(r: MergeReport) -> api::MergeReport {
    api::MergeReport {
        target: r.target,
        target_commit: r.target_head.map(|h| h.to_hex()),
        source: r.source.to_hex(),
        bases: r.bases.iter().map(ObjectId::to_hex).collect(),
        virtual_base: r.virtual_base,
        outcome: match r.outcome {
            MergeOutcome::UpToDate => api::MergeOutcome::UpToDate,
            MergeOutcome::FastForward => api::MergeOutcome::FastForward,
            MergeOutcome::Merge => api::MergeOutcome::Merge,
            MergeOutcome::Conflicted => api::MergeOutcome::Conflicted,
        },
        changes: r.changes.into_iter().map(change_dto).collect(),
        removed: Some(r.removed.iter().map(ToString::to_string).collect()),
        conflicts: r.conflicts.into_iter().map(conflict_dto).collect(),
        commit: r.commit.map(|c| c.to_hex()),
        stranded: r.stranded.into_iter().map(stranded_dto).collect(),
        submodules: r.submodules.into_iter().map(crate::link_dto).collect(),
    }
}

#[utoipa::path(post, tag = "Branches and tags", path = "/v1/repos/{owner}/{name}/merge/preview", params(RepoAddress),
    request_body = api::MergeRequest,
    responses((status = 200, body = api::MergeReport, description = "what the merge would do and what would conflict; nothing is written, and `message`, `expect_target` and `resolutions` are ignored"),
              (status = 404, body = api::ErrorBody, description = "branch_not_found, or commit_not_found for the source"),
              (status = 400, body = api::ErrorBody, description = "ambiguous_commit for the source, or invalid_request"),
              (status = 409, body = api::ErrorBody, description = "not_fast_forward when only a fast-forward was asked for; merge_conflict when both sides changed a submodule")))]
/// Preview a merge
pub(crate) async fn preview_merge(
    State(s): State<AppState>,
    RepoCaller { repo, .. }: RepoCaller,
    Json(req): Json<api::MergeRequest>,
) -> ApiResult<Json<api::MergeReport>> {
    let report = repo
        .service
        .merge_preview(&request_from(repo.service.algorithm(), req)?)
        .await?;
    let mut report = report_dto(report);
    crate::self_service_api::annotate(&s, &mut report.stranded).await?;
    Ok(Json(report))
}

#[utoipa::path(post, tag = "Branches and tags", path = "/v1/repos/{owner}/{name}/merge", params(RepoAddress),
    request_body = api::MergeRequest,
    responses((status = 200, body = api::MergeReport, description = "the outcome and, unless the source was already in the target, the commit the target now points at"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a resolution the merge does not need, object_missing for resolved content that was not uploaded, ambiguous_commit for the source, invalid_path for a path no client can write"),
              (status = 403, body = api::ErrorBody, description = "needs the checkin permission, and the edit_policy permission when the merge brings a different policy file into the default branch"),
              (status = 404, body = api::ErrorBody, description = "branch_not_found, or commit_not_found for the source"),
              (status = 409, body = api::ErrorBody, description = "path_collision when the write adds another spelling of a path the branch has; merge_conflict when a conflict has no resolution (nothing is written), merge_stale when the target moved, not_fast_forward, lock_required, lock_held or stale_base for a resolution on an exclusive path, lock_held when the merge moves an exclusive path someone else holds (force_unlock does not override it: remove the lock first); review_required when the default branch needs approvals and the caller is not a repository administrator; policy_changed when a policy commit or a review rule change landed while the write was checked (send it again)")))]
/// Merge a branch or commit into a branch
pub(crate) async fn merge(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Extension(slots): Extension<WriteSlots>,
    Json(req): Json<api::MergeRequest>,
) -> ApiResult<Json<api::MergeReport>> {
    let _slot = slots.acquire().await?;
    let report = repo
        .service
        .merge(&who, request_from(repo.service.algorithm(), req)?)
        .await?;
    let mut report = report_dto(report);
    crate::self_service_api::annotate(&s, &mut report.stranded).await?;
    Ok(Json(report))
}
