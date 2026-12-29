//! Server administration: accounts, organizations, service credentials and the server audit log.

use std::str::FromStr;

use crate::access_api::registration_info;
use crate::extract::{Path, Query};
use crate::json::Json;
use crate::two_factor_api::require_fresh;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use pyn_core::{
    AccessMode, AccountDeletion, AccountRecord, AccountStatus, AuditQuery, OrgRole,
    RegistrationMode, ServiceCredentialLimits, ServiceCredentialRecord, ServiceScope, UserId,
    VERIFY_BUDGET,
};
use pyn_proto as api;
use serde::Deserialize;

use crate::caller::{AdminCaller, ServiceCaller};
use crate::{ApiResult, AppState};

pub(crate) fn info(a: AccountRecord) -> api::AccountInfo {
    info_with(a, None)
}

fn info_with(a: AccountRecord, deletion: Option<AccountDeletion>) -> api::AccountInfo {
    api::AccountInfo {
        id: a.id.to_string(),
        status: a.status().to_string(),
        user: a.user.to_string(),
        email: a.email,
        email_verified: a.email_verified_at.is_some(),
        disabled_at: a.disabled_at,
        disabled_reason: a.disabled_reason,
        purge_at: deletion.map(|d| d.purge_at),
        admin: a.is_admin,
        created_at: a.created_at,
    }
}

#[derive(Deserialize)]
pub(crate) struct AccountsQuery {
    status: Option<String>,
    limit: Option<usize>,
}

#[utoipa::path(get, tag = "Administration", summary = "List accounts", path = "/v1/admin/users",
    params(("status" = Option<String>, Query, description = "only accounts in this state: pending_verification, pending_approval, active or disabled"),
           ("limit" = Option<usize>, Query, description = "default 100, max 500")),
    responses((status = 200, body = Vec<api::AccountInfo>, description = "oldest first"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required, or service_scope_required for a service credential without manage_accounts")))]
pub(crate) async fn list_accounts(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Query(q): Query<AccountsQuery>,
) -> ApiResult<Json<Vec<api::AccountInfo>>> {
    let status = q
        .status
        .as_deref()
        .map(AccountStatus::from_str)
        .transpose()?;
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let accounts = s
        .access
        .list_accounts_with_deletions(&who, status, limit)
        .await?;
    Ok(Json(
        accounts
            .into_iter()
            .map(|(account, deletion)| info_with(account, deletion))
            .collect(),
    ))
}

#[derive(Deserialize)]
pub(crate) struct AdminListQuery {
    q: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

#[utoipa::path(get, tag = "Administration", summary = "List every repository", path = "/v1/admin/repositories",
    params(("q" = Option<String>, Query, description = "only repositories whose `owner/name` contains this text, case-insensitive; at most 64 characters"),
           ("after" = Option<String>, Query, description = "return repositories after this `owner/name`"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::AdminRepoPage, description = "every repository, private ones included, ordered by owner then name"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a malformed `after` or a `q` over 64 characters"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required")))]
pub(crate) async fn list_repositories(
    State(s): State<AppState>,
    AdminCaller(who): AdminCaller,
    Query(q): Query<AdminListQuery>,
) -> ApiResult<Json<api::AdminRepoPage>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let (found, next_after) = s
        .repos
        .list_all(&who, q.q.as_deref(), q.after.as_deref(), limit)
        .await?;
    Ok(Json(api::AdminRepoPage {
        repos: found
            .into_iter()
            .map(|r| api::AdminRepoEntry {
                id: r.id.to_string(),
                owner: r.owner.to_string(),
                name: r.name,
                visibility: crate::repo_api::visibility_dto(r.visibility),
                created_at: r.created_at,
            })
            .collect(),
        next_after,
    }))
}

#[utoipa::path(get, tag = "Administration", summary = "List every organization", path = "/v1/admin/organizations",
    params(("q" = Option<String>, Query, description = "only organizations whose name contains this text, case-insensitive; at most 64 characters"),
           ("after" = Option<String>, Query, description = "return organizations after this name"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::AdminOrgPage, description = "every organization ordered by name"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a `q` over 64 characters"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required")))]
pub(crate) async fn list_organizations(
    State(s): State<AppState>,
    AdminCaller(who): AdminCaller,
    Query(q): Query<AdminListQuery>,
) -> ApiResult<Json<api::AdminOrgPage>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let after = q.after.map(UserId::new);
    let (found, next_after) = s
        .access
        .list_orgs_page(&who, q.q.as_deref(), after.as_ref(), limit)
        .await?;
    Ok(Json(api::AdminOrgPage {
        organizations: found
            .into_iter()
            .map(|(a, members)| api::AdminOrgEntry {
                id: a.id.to_string(),
                name: a.user.to_string(),
                created_at: a.created_at,
                member_count: members,
            })
            .collect(),
        next_after,
    }))
}

#[utoipa::path(post, tag = "Administration", summary = "Approve a pending account", path = "/v1/admin/users/{user}/approve",
    params(("user" = String, Path, description = "the account's user name")),
    responses(
    (status = 200, body = api::AccountInfo),
    (status = 400, body = api::ErrorBody, description = "invalid_request: the account is not waiting for approval"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also a service credential acting on an administrator), or service_scope_required for a service credential without manage_accounts"),
    (status = 404, body = api::ErrorBody, description = "user_not_found"),
))]
pub(crate) async fn approve(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(user): Path<String>,
) -> ApiResult<Json<api::AccountInfo>> {
    let account = s.access.approve_account(&who, &UserId::new(user)).await?;
    Ok(Json(info(account)))
}

#[utoipa::path(post, tag = "Administration", summary = "Disable an account", path = "/v1/admin/users/{user}/disable",
    params(("user" = String, Path, description = "the account's user name")),
    request_body = api::DisableAccountRequest, responses(
    (status = 200, body = api::AccountInfo, description = "sessions end at once; tokens and keys stop working"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: one's own account"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also a service credential acting on an administrator), or service_scope_required for a service credential without manage_accounts"),
    (status = 404, body = api::ErrorBody, description = "user_not_found"),
    (status = 409, body = api::ErrorBody, description = "last_server_admin: the account is the only active administrator"),
))]
pub(crate) async fn disable(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(user): Path<String>,
    Json(req): Json<api::DisableAccountRequest>,
) -> ApiResult<Json<api::AccountInfo>> {
    let account = s
        .access
        .disable_account(&who, &UserId::new(user), req.reason.as_deref())
        .await?;
    Ok(Json(info(account)))
}

#[utoipa::path(post, tag = "Administration", summary = "Re-enable an account", path = "/v1/admin/users/{user}/enable",
    params(("user" = String, Path, description = "the account's user name")),
    responses(
    (status = 200, body = api::AccountInfo),
    (status = 400, body = api::ErrorBody, description = "invalid_request: the account is not disabled"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also a service credential acting on an administrator), or service_scope_required for a service credential without manage_accounts"),
    (status = 404, body = api::ErrorBody, description = "user_not_found"),
))]
pub(crate) async fn enable(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(user): Path<String>,
) -> ApiResult<Json<api::AccountInfo>> {
    let account = s.access.enable_account(&who, &UserId::new(user)).await?;
    Ok(Json(info(account)))
}

#[utoipa::path(put, tag = "Administration", summary = "Set the server access mode", path = "/v1/admin/access", request_body = api::ServerAccess, responses(
    (status = 200, body = api::ServerAccess, description = "the mode now in force; it applies to the next request, and setting the current mode changes nothing"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: not private or public"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also for any service credential), or fresh_check_required"),
))]
pub(crate) async fn set_access_mode(
    State(s): State<AppState>,
    headers: HeaderMap,
    AdminCaller(who): AdminCaller,
    Json(req): Json<api::ServerAccess>,
) -> ApiResult<Json<api::ServerAccess>> {
    require_fresh(&s, &who, &headers).await?;
    let mode = s
        .access
        .set_access_mode(&who, AccessMode::from_str(&req.access_mode)?)
        .await?;
    Ok(Json(api::ServerAccess {
        access_mode: mode.as_str().to_string(),
    }))
}

#[utoipa::path(get, tag = "Administration", summary = "Get who can create an account and how sign-up is protected", path = "/v1/admin/registration", responses(
    (status = 200, body = api::RegistrationInfo, description = "email_verification and approval are the configured values in every mode, so they can be checked before registration is opened"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also for any service credential)"),
))]
pub(crate) async fn registration_settings(
    State(s): State<AppState>,
    AdminCaller(_): AdminCaller,
) -> Json<api::RegistrationInfo> {
    Json(registration_info(&s, s.access.registration_mode()))
}

#[utoipa::path(put, tag = "Administration", summary = "Set who can create an account", path = "/v1/admin/registration", request_body = api::ServerRegistration, responses(
    (status = 200, body = api::RegistrationInfo, description = "the stored mode and the configured protections, as `GET /v1/admin/registration` reports them; setting the stored mode again changes nothing"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: not open, invite or closed"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also for any service credential), or fresh_check_required"),
))]
pub(crate) async fn set_registration_mode(
    State(s): State<AppState>,
    headers: HeaderMap,
    AdminCaller(who): AdminCaller,
    Json(req): Json<api::ServerRegistration>,
) -> ApiResult<Json<api::RegistrationInfo>> {
    require_fresh(&s, &who, &headers).await?;
    let mode = s
        .access
        .set_registration_mode(&who, RegistrationMode::from_str(&req.registration)?)
        .await?;
    Ok(Json(registration_info(&s, mode)))
}

#[utoipa::path(put, tag = "Administration", summary = "Make a user a server administrator", path = "/v1/admin/users/{user}/admin",
    params(("user" = String, Path, description = "the account's user name")),
    responses(
    (status = 200, body = api::AccountInfo, description = "the account is now an administrator; granting again changes nothing"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: the account is not active"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required: also for any service credential; or fresh_check_required"),
    (status = 404, body = api::ErrorBody, description = "user_not_found"),
))]
pub(crate) async fn grant_admin(
    State(s): State<AppState>,
    headers: HeaderMap,
    AdminCaller(who): AdminCaller,
    Path(user): Path<String>,
) -> ApiResult<Json<api::AccountInfo>> {
    require_fresh(&s, &who, &headers).await?;
    let account = s.access.grant_admin(&who, &UserId::new(user)).await?;
    Ok(Json(info(account)))
}

#[utoipa::path(delete, tag = "Administration", summary = "Remove a user's administrator rights", path = "/v1/admin/users/{user}/admin",
    params(("user" = String, Path, description = "the account's user name")),
    responses(
    (status = 200, body = api::AccountInfo, description = "the account is no longer an administrator; revoking from a non-administrator changes nothing"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required: also for any service credential; or fresh_check_required"),
    (status = 404, body = api::ErrorBody, description = "user_not_found"),
    (status = 409, body = api::ErrorBody, description = "last_server_admin: no other active administrator would remain"),
))]
pub(crate) async fn revoke_admin(
    State(s): State<AppState>,
    headers: HeaderMap,
    AdminCaller(who): AdminCaller,
    Path(user): Path<String>,
) -> ApiResult<Json<api::AccountInfo>> {
    require_fresh(&s, &who, &headers).await?;
    let account = s.access.revoke_admin(&who, &UserId::new(user)).await?;
    Ok(Json(info(account)))
}

#[derive(Deserialize)]
pub(crate) struct AuditParams {
    request_id: Option<String>,
    operation_id: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
}

#[utoipa::path(get, tag = "Administration", summary = "List the server audit log", path = "/v1/admin/audit", operation_id = "admin_audit",
    params(("request_id" = Option<String>, Query, description = "only events this request caused"),
           ("operation_id" = Option<String>, Query, description = "only events of this user action"),
           ("before" = Option<i64>, Query, description = "events older than this id"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 500")),
    responses((status = 200, body = api::AuditPage, description = "account, administrator and setup events"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required: service credentials cannot read the log")))]
pub(crate) async fn audit(
    State(s): State<AppState>,
    AdminCaller(who): AdminCaller,
    Query(q): Query<AuditParams>,
) -> ApiResult<Json<api::AuditPage>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let query = AuditQuery {
        request_id: crate::id_filter("request_id", q.request_id)?,
        operation_id: crate::id_filter("operation_id", q.operation_id)?,
        before: q.before,
        limit: limit + 1,
        ..Default::default()
    };
    let mut events = s.access.server_audit(&who, &query).await?;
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

#[derive(Deserialize)]
pub(crate) struct AuditVerifyParams {
    cursor: Option<String>,
    paged: Option<bool>,
}

#[utoipa::path(get, tag = "Administration", summary = "Verify the server audit log", path = "/v1/admin/audit/verify", operation_id = "admin_verify_audit",
    params(("cursor" = Option<String>, Query, description = "the previous step's next_cursor; omit for the first step"),
           ("paged" = Option<bool>, Query, description = "true to accept a partial report with next_cursor; otherwise a log that needs more than one step is invalid_request")),
    responses((status = 200, body = api::VerifyReport, description = "hash and link breaks, by event id"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a bad cursor, or when the check needs more than one step and paged is not set"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required")))]
pub(crate) async fn verify_audit(
    State(s): State<AppState>,
    AdminCaller(who): AdminCaller,
    Query(q): Query<AuditVerifyParams>,
) -> ApiResult<Json<api::VerifyReport>> {
    let report = s
        .access
        .verify_server_audit(&who, q.cursor.as_deref(), VERIFY_BUDGET)
        .await?;
    crate::verify_response(report, q.paged)
}

#[utoipa::path(post, tag = "Administration", summary = "Create an organization owned by a given user", path = "/v1/admin/orgs", operation_id = "admin_create_org", request_body = api::AdminCreateOrgRequest, responses(
    (status = 201, body = api::OrgInfo, description = "the named user becomes its first owner"),
    (status = 400, body = api::ErrorBody, description = "invalid_request (bad name) or reserved_name"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also a service credential naming an administrator as owner), or service_scope_required for a service credential without manage_organizations"),
    (status = 404, body = api::ErrorBody, description = "user_not_found: the owner"),
    (status = 409, body = api::ErrorBody, description = "user_exists: the name is taken by a user or organization"),
))]
pub(crate) async fn create_org(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Json(req): Json<api::AdminCreateOrgRequest>,
) -> ApiResult<(StatusCode, Json<api::OrgInfo>)> {
    let org = s
        .access
        .admin_create_org(&who, &req.name, &crate::owner_path::typed_owner(req.owner))
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(api::OrgInfo {
            id: org.id.to_string(),
            name: org.user.to_string(),
            created_at: org.created_at,
            role: Some(OrgRole::Owner.to_string()),
        }),
    ))
}

#[utoipa::path(delete, tag = "Administration", summary = "Delete any organization that has no repositories", path = "/v1/admin/orgs/{org}", operation_id = "admin_delete_org",
    params(("org" = String, Path, description = "the organization's name")),
    responses((status = 204, description = "its audit log is kept"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required, or service_scope_required for a service credential without manage_organizations"),
              (status = 404, body = api::ErrorBody, description = "org_not_found"),
              (status = 409, body = api::ErrorBody, description = "org_not_empty or org_deleting")))]
pub(crate) async fn delete_org(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    s.access.admin_delete_org(&who, &UserId::new(name)).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn credential_info(c: ServiceCredentialRecord) -> api::ServiceCredentialInfo {
    api::ServiceCredentialInfo {
        name: c.name,
        scopes: c.scopes.iter().map(|s| s.to_string()).collect(),
        created_by: c.created_by.to_string(),
        created_at: c.created_at,
        revoked_at: c.revoked_at,
        last_used_at: c.last_used_at,
        last_used_from: c.last_used_from,
        expires_at: c.expires_at,
        allowed_sources: c.allowed_sources,
        rate_limit_per_minute: c.rate_limit_per_minute,
    }
}

#[utoipa::path(post, tag = "Administration", summary = "Create a service credential", path = "/v1/admin/service-credentials", request_body = api::CreateServiceCredentialRequest, responses(
    (status = 201, body = api::CreatedServiceCredential, description = "the secret is shown once"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: bad name, no scope, an unknown scope, an expiry not in the future, a malformed source range or a rate limit below 1"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required: a service credential cannot create credentials; or fresh_check_required"),
    (status = 409, body = api::ErrorBody, description = "service_credential_exists: names are never reused"),
))]
pub(crate) async fn create_service_credential(
    State(s): State<AppState>,
    headers: HeaderMap,
    AdminCaller(who): AdminCaller,
    Json(req): Json<api::CreateServiceCredentialRequest>,
) -> ApiResult<(StatusCode, Json<api::CreatedServiceCredential>)> {
    require_fresh(&s, &who, &headers).await?;
    let scopes = req
        .scopes
        .iter()
        .map(|n| n.parse::<ServiceScope>())
        .collect::<Result<_, _>>()?;
    let (record, secret) = s
        .access
        .create_service_credential_with_cookie(
            &who,
            crate::session_api::session_cookie(&headers),
            &req.name,
            scopes,
            ServiceCredentialLimits {
                expires_at: req.expires_at,
                allowed_sources: req.allowed_sources,
                rate_limit_per_minute: req.rate_limit_per_minute,
            },
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(api::CreatedServiceCredential {
            secret,
            info: credential_info(record),
        }),
    ))
}

#[utoipa::path(get, tag = "Administration", summary = "List service credentials", path = "/v1/admin/service-credentials",
    responses((status = 200, body = Vec<api::ServiceCredentialInfo>, description = "oldest first, revoked ones included"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required")))]
pub(crate) async fn list_service_credentials(
    State(s): State<AppState>,
    AdminCaller(who): AdminCaller,
) -> ApiResult<Json<Vec<api::ServiceCredentialInfo>>> {
    let all = s.access.list_service_credentials(&who).await?;
    Ok(Json(all.into_iter().map(credential_info).collect()))
}

#[utoipa::path(delete, tag = "Administration", summary = "Revoke a service credential", path = "/v1/admin/service-credentials/{name}",
    params(("name" = String, Path, description = "the credential's name")),
    responses((status = 204, description = "revoked at once; revoking again is harmless"),
              (status = 403, body = api::ErrorBody, description = "server_admin_required; or fresh_check_required"),
              (status = 404, body = api::ErrorBody, description = "service_credential_not_found")))]
pub(crate) async fn revoke_service_credential(
    State(s): State<AppState>,
    headers: HeaderMap,
    AdminCaller(who): AdminCaller,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    require_fresh(&s, &who, &headers).await?;
    s.access.revoke_service_credential(&who, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, tag = "Administration", summary = "Get the result of the release update check", path = "/v1/admin/update", responses(
    (status = 200, body = api::UpdateStatus, description = "whether a newer release exists, from the server's cached lookup; `enabled` is false unless the operator set PYN_UPDATE_CHECK=on"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required"),
))]
pub(crate) async fn update_status(
    State(s): State<AppState>,
    AdminCaller(_): AdminCaller,
) -> Json<api::UpdateStatus> {
    Json(match &s.updates {
        Some(checker) => checker.status(),
        None => crate::update_check::disabled(env!("CARGO_PKG_VERSION")),
    })
}
