//! Organizations: namespaces that own repositories.

use crate::extract::{Path, Query};
use crate::json::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::str::FromStr;

use pyn_core::{AccountRecord, AuditQuery, OrgAdd, OrgInvitation, OrgRole, UserId, VERIFY_BUDGET};
use pyn_proto as api;
use serde::Deserialize;

use crate::caller::{AnyCaller, FullScopeCaller, NamespaceCaller, OrgCaller};
use crate::{ApiResult, AppState};

pub(crate) fn org_info(org: AccountRecord, role: Option<OrgRole>) -> api::OrgInfo {
    api::OrgInfo {
        id: org.id.to_string(),
        name: org.user.to_string(),
        created_at: org.created_at,
        role: role.map(|r| r.to_string()),
    }
}

#[utoipa::path(post, tag = "Organizations", summary = "Create an organization", path = "/v1/orgs", request_body = api::CreateOrgRequest, responses(
    (status = 201, body = api::OrgInfo, description = "the caller becomes its first owner"),
    (status = 400, body = api::ErrorBody, description = "invalid_request (bad name) or reserved_name"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required when the server limits creation to administrators, or a token without manage_roles or limited to repositories"),
    (status = 409, body = api::ErrorBody, description = "user_exists: the name is taken by a user or organization"),
))]
pub(crate) async fn create_org(
    State(s): State<AppState>,
    NamespaceCaller(who): NamespaceCaller,
    Json(req): Json<api::CreateOrgRequest>,
) -> ApiResult<(StatusCode, Json<api::OrgInfo>)> {
    let org = s.access.create_org(&who, &req.name).await?;
    Ok((
        StatusCode::CREATED,
        Json(org_info(org, Some(OrgRole::Owner))),
    ))
}

#[utoipa::path(get, tag = "Organizations", summary = "List your organizations", path = "/v1/orgs",
    responses((status = 200, body = Vec<api::OrgInfo>, description = "the organizations the caller belongs to, ordered by name"),
              (status = 401, body = api::ErrorBody),
              (status = 403, body = api::ErrorBody, description = "a token that is not full-scope")))]
pub(crate) async fn list_orgs(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
) -> ApiResult<Json<Vec<api::OrgInfo>>> {
    let orgs = s.access.orgs_for(&who).await?;
    Ok(Json(
        orgs.into_iter()
            .map(|(org, role)| org_info(org, Some(role)))
            .collect(),
    ))
}

#[utoipa::path(get, tag = "Organizations", summary = "List the organizations you belong to", path = "/v1/me/orgs",
    responses((status = 200, body = Vec<api::OrgInfo>, description = "the organizations the caller belongs to, each with the caller's role, ordered by name"),
              (status = 401, body = api::ErrorBody),
              (status = 403, body = api::ErrorBody, description = "a token that is not full-scope")))]
pub(crate) async fn my_orgs(
    state: State<AppState>,
    caller: FullScopeCaller,
) -> ApiResult<Json<Vec<api::OrgInfo>>> {
    list_orgs(state, caller).await
}

#[utoipa::path(get, tag = "Organizations", summary = "Get an organization", path = "/v1/orgs/{org}",
    params(("org" = String, Path, description = "the organization's name")),
    responses((status = 200, body = api::OrgInfo, description = "any signed-in account can look an organization up; role is the caller's and is absent for a token that is not full-scope"),
              (status = 404, body = api::ErrorBody, description = "org_not_found (also for a user name)")))]
pub(crate) async fn get_org(
    State(s): State<AppState>,
    AnyCaller(who): AnyCaller,
    Path(name): Path<String>,
) -> ApiResult<Json<api::OrgInfo>> {
    let name = UserId::new(name);
    let org = s.access.org(&name).await?;
    let role = s.access.org_role_for(&who, &name).await?;
    Ok(Json(org_info(org, role)))
}

#[utoipa::path(delete, tag = "Organizations", summary = "Delete an organization that has no repositories", path = "/v1/orgs/{org}",
    params(("org" = String, Path, description = "the organization's name")),
    responses((status = 204, description = "its audit log is kept"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner"),
              (status = 404, body = api::ErrorBody, description = "org_not_found"),
              (status = 409, body = api::ErrorBody, description = "org_not_empty: it still owns repositories; org_deleting: another delete of it is in flight")))]
pub(crate) async fn delete_org(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    s.access.delete_org(&who, &UserId::new(name)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(crate) struct OrgAuditParams {
    request_id: Option<String>,
    operation_id: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
pub(crate) struct OrgAuditVerifyParams {
    cursor: Option<String>,
    paged: Option<bool>,
}

#[utoipa::path(get, tag = "Organizations", summary = "List an organization's audit log", path = "/v1/orgs/{org}/audit",
    params(("org" = String, Path, description = "the organization's name"),
           ("request_id" = Option<String>, Query, description = "only events this request caused"),
           ("operation_id" = Option<String>, Query, description = "only events of this user action"),
           ("before" = Option<i64>, Query, description = "events older than this id"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 500")),
    responses((status = 200, body = api::AuditPage, description = "organization events (created, deleted, member added, removed or changed), newest first"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found")))]
pub(crate) async fn org_audit(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path(name): Path<String>,
    Query(q): Query<OrgAuditParams>,
) -> ApiResult<Json<api::AuditPage>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let query = AuditQuery {
        request_id: crate::id_filter("request_id", q.request_id)?,
        operation_id: crate::id_filter("operation_id", q.operation_id)?,
        before: q.before,
        limit: limit + 1,
        ..Default::default()
    };
    let mut events = s.access.org_audit(&who, &UserId::new(name), &query).await?;
    let next_before = if events.len() > limit {
        events.truncate(limit);
        events.last().map(|e| e.id)
    } else {
        None
    };
    let mut entries: Vec<_> = events
        .into_iter()
        .map(|e| crate::audit_entry_dto(e, false))
        .collect();
    crate::self_service_api::annotate(&s, &mut entries).await?;
    Ok(Json(api::AuditPage {
        entries,
        next_before,
    }))
}

#[utoipa::path(get, tag = "Organizations", summary = "Verify an organization's audit log", path = "/v1/orgs/{org}/audit/verify",
    params(("org" = String, Path, description = "the organization's name"),
           ("cursor" = Option<String>, Query, description = "the previous step's next_cursor; omit for the first step"),
           ("paged" = Option<bool>, Query, description = "true to accept a partial report with next_cursor; otherwise a log that needs more than one step is invalid_request")),
    responses((status = 200, body = api::VerifyReport, description = "hash and link breaks, by event id"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a bad cursor, or when the check needs more than one step and paged is not set"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found")))]
pub(crate) async fn verify_org_audit(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path(name): Path<String>,
    Query(q): Query<OrgAuditVerifyParams>,
) -> ApiResult<Json<api::VerifyReport>> {
    let report = s
        .access
        .verify_org_audit(&who, &UserId::new(name), q.cursor.as_deref(), VERIFY_BUDGET)
        .await?;
    crate::verify_response(report, q.paged)
}

#[utoipa::path(get, tag = "Organizations", summary = "List organization members", path = "/v1/orgs/{org}/members", operation_id = "org_list_members",
    params(("org" = String, Path, description = "the organization's name"),
           ("after" = Option<String>, Query, description = "return members after this user name"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::OrgMemberPage, description = "ordered by user name; any member may list"),
              (status = 403, body = api::ErrorBody, description = "not_org_member, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found")))]
pub(crate) async fn list_members(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path(org): Path<String>,
    Query(q): Query<crate::repo_api::PageQuery>,
) -> ApiResult<Json<api::OrgMemberPage>> {
    let (members, next_after) = s
        .access
        .org_members_page(
            &who,
            &UserId::new(org),
            q.after.as_deref(),
            crate::page_size(q.limit),
        )
        .await?;
    let mut members: Vec<_> = members.into_iter().map(member_info).collect();
    crate::self_service_api::annotate_identities(&s, &mut members).await?;
    Ok(Json(api::OrgMemberPage {
        members,
        next_after,
    }))
}

fn member_info((user, role): (UserId, OrgRole)) -> api::OrgMember {
    api::OrgMember {
        user: user.to_string(),
        identity: None,
        role: role.to_string(),
    }
}

#[utoipa::path(post, tag = "Organizations", summary = "Add or invite an organization member", path = "/v1/orgs/{org}/members",
    params(("org" = String, Path, description = "the organization's name")),
    request_body = api::AddOrgMemberRequest,
    responses((status = 202, body = api::OrgInvitation, description = "invited: the user becomes a member when they accept"),
              (status = 201, body = api::OrgMember, description = "added without an invitation: only a server administrator, and only when the server's org member add setting is `direct`"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: bad role, or the name is an organization"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found, or user_not_found"),
              (status = 409, body = api::ErrorBody, description = "already_org_member, already_invited, or member_limit_reached: members and pending invitations fill the organization")))]
pub(crate) async fn add_member(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path(org): Path<String>,
    Json(req): Json<api::AddOrgMemberRequest>,
) -> ApiResult<Response> {
    let role = req
        .role
        .as_deref()
        .map_or(Ok(OrgRole::Member), parse_role)?;
    let user = crate::owner_path::typed_owner(req.user);
    let added = s
        .access
        .add_org_member(&who, &UserId::new(org), &user, role)
        .await?;
    Ok(match added {
        OrgAdd::Added => (StatusCode::CREATED, Json(member_info((user, role)))).into_response(),
        OrgAdd::Invited(i) => (StatusCode::ACCEPTED, Json(invitation_info(i))).into_response(),
    })
}

fn invitation_info(i: OrgInvitation) -> api::OrgInvitation {
    api::OrgInvitation {
        org: i.org.to_string(),
        user: i.user.to_string(),
        role: i.role.to_string(),
        invited_by: i.invited_by.to_string(),
        created_at: i.created_at,
        expires_at: i.expires_at,
    }
}

#[utoipa::path(get, tag = "Organizations", summary = "List an organization's invitations", path = "/v1/orgs/{org}/invitations",
    params(("org" = String, Path, description = "the organization's name")),
    responses((status = 200, body = Vec<api::OrgInvitation>, description = "pending invitations ordered by user name; expired ones are gone"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found")))]
pub(crate) async fn list_invitations(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path(org): Path<String>,
) -> ApiResult<Json<Vec<api::OrgInvitation>>> {
    let found = s.access.org_invitations(&who, &UserId::new(org)).await?;
    Ok(Json(found.into_iter().map(invitation_info).collect()))
}

#[utoipa::path(delete, tag = "Organizations", summary = "Cancel an organization invitation", path = "/v1/orgs/{org}/invitations/{user}",
    params(("org" = String, Path, description = "the organization's name"),
           ("user" = String, Path, description = "the invited user's name")),
    responses((status = 204, description = "the invitation is withdrawn"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found, or org_invitation_not_found")))]
pub(crate) async fn cancel_invitation(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path((org, user)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    s.access
        .cancel_org_invitation(&who, &UserId::new(org), &UserId::new(user))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, tag = "Organizations", summary = "List organization invitations sent to you", path = "/v1/me/invitations",
    responses((status = 200, body = Vec<api::OrgInvitation>, description = "the caller's pending organization invitations, ordered by organization name"),
              (status = 401, body = api::ErrorBody),
              (status = 403, body = api::ErrorBody, description = "a token that is not full-scope")))]
pub(crate) async fn my_invitations(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
) -> ApiResult<Json<Vec<api::OrgInvitation>>> {
    let found = s.access.my_org_invitations(&who).await?;
    Ok(Json(found.into_iter().map(invitation_info).collect()))
}

#[utoipa::path(post, tag = "Organizations", summary = "Accept an organization invitation", path = "/v1/me/invitations/{org}/accept",
    params(("org" = String, Path, description = "the inviting organization's name")),
    responses((status = 200, body = api::OrgInfo, description = "the caller is now a member, with the offered role"),
              (status = 403, body = api::ErrorBody, description = "a token without manage_roles or limited to repositories"),
              (status = 404, body = api::ErrorBody, description = "org_not_found, or org_invitation_not_found"),
              (status = 409, body = api::ErrorBody, description = "member_limit_reached: the organization is full; the invitation stays")))]
pub(crate) async fn accept_invitation(
    State(s): State<AppState>,
    NamespaceCaller(who): NamespaceCaller,
    Path(org): Path<String>,
) -> ApiResult<Json<api::OrgInfo>> {
    let (org, role) = s
        .access
        .accept_org_invitation(&who, &UserId::new(org))
        .await?;
    Ok(Json(org_info(org, Some(role))))
}

#[utoipa::path(post, tag = "Organizations", summary = "Decline an organization invitation", path = "/v1/me/invitations/{org}/decline",
    params(("org" = String, Path, description = "the inviting organization's name")),
    responses((status = 204, description = "the invitation is gone"),
              (status = 403, body = api::ErrorBody, description = "a token without manage_roles or limited to repositories"),
              (status = 404, body = api::ErrorBody, description = "org_not_found, or org_invitation_not_found")))]
pub(crate) async fn decline_invitation(
    State(s): State<AppState>,
    NamespaceCaller(who): NamespaceCaller,
    Path(org): Path<String>,
) -> ApiResult<StatusCode> {
    s.access
        .decline_org_invitation(&who, &UserId::new(org))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn parse_role(role: &str) -> Result<OrgRole, pyn_core::PynError> {
    OrgRole::from_str(role).map_err(|_| {
        pyn_core::PynError::InvalidRequest(format!("unknown role {role:?}; use owner or member"))
    })
}

#[utoipa::path(patch, tag = "Organizations", summary = "Change an organization member's role", path = "/v1/orgs/{org}/members/{user}",
    params(("org" = String, Path, description = "the organization's name"),
           ("user" = String, Path, description = "the member's user name")),
    request_body = api::SetOrgRoleRequest,
    responses((status = 200, body = api::OrgMember),
              (status = 400, body = api::ErrorBody, description = "invalid_request: bad role"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found, or org_member_not_found"),
              (status = 409, body = api::ErrorBody, description = "last_org_owner: the only owner cannot be demoted")))]
pub(crate) async fn set_member_role(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path((org, user)): Path<(String, String)>,
    Json(req): Json<api::SetOrgRoleRequest>,
) -> ApiResult<Json<api::OrgMember>> {
    let role = parse_role(&req.role)?;
    let user = UserId::new(user);
    s.access
        .set_org_member_role(&who, &UserId::new(org), &user, role)
        .await?;
    Ok(Json(member_info((user, role))))
}

#[utoipa::path(delete, tag = "Organizations", summary = "Remove an organization member", path = "/v1/orgs/{org}/members/{user}",
    params(("org" = String, Path, description = "the organization's name"),
           ("user" = String, Path, description = "the member's user name")),
    responses((status = 204, description = "also deletes their direct roles on the organization's repositories; a member may remove themselves"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner (removing someone else), or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found, or org_member_not_found"),
              (status = 409, body = api::ErrorBody, description = "last_org_owner: the only owner cannot leave")))]
pub(crate) async fn remove_member(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path((org, user)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    s.access
        .remove_org_member(&who, &UserId::new(org), &UserId::new(user))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
