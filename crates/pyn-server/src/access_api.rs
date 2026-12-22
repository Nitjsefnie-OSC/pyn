//! Account endpoints: registration, sign-in, the caller's tokens and keys. None of them name a repository.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use crate::extract::{Path, Query};
use crate::json::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use pyn_core::{
    AgentAccess, Credential, GrantLevel, Identity, NewToken, Permission, PynError, Registration,
    RepoAccess, RepoId, SignUp, SshKeyRecord, TokenExpiry, TokenId, TokenRecord, TokenResource,
    UserId,
};
use pyn_proto as api;
use serde::Deserialize;

use crate::caller::{AccountCaller, AnyCaller, FullScopeCaller};
use crate::client::{Client, ViaProxy};
use crate::two_factor_api::require_fresh;
use crate::{ApiResult, AppState, open_visible};

pub(crate) fn names(permissions: &BTreeSet<Permission>) -> Vec<String> {
    permissions.iter().map(|p| p.as_str().to_string()).collect()
}

/// The grants a token was given; full access has no list.
fn permissions_dto(t: &TokenRecord) -> Vec<api::TokenPermission> {
    if t.agent == Some(AgentAccess::Full) {
        return Vec::new();
    }
    t.grants
        .iter()
        .map(|(r, l)| api::TokenPermission {
            resource: r.as_str().to_string(),
            level: l.as_str().to_string(),
        })
        .collect()
}

async fn token_info(
    s: &AppState,
    who: Option<&Identity>,
    t: TokenRecord,
) -> ApiResult<api::TokenInfo> {
    let repos = s.repos.known_addresses(&t.repos, who).await?;
    let permissions = permissions_dto(&t);
    Ok(api::TokenInfo {
        id: t.id.to_string(),
        user: t.user.to_string(),
        name: t.name,
        description: t.description,
        owner: t.owner.to_string(),
        repository_access: api::RepositoryAccess {
            mode: t.repo_access.as_str().to_string(),
            repos,
        },
        permissions,
        agent: t.agent.is_some(),
        full_access: t.agent == Some(AgentAccess::Full),
        sign_in: t.sign_in,
        created_at: t.created_at,
        expires_at: t.expires_at,
        revoked_at: t.revoked_at,
        last_used_at: t.last_used_at,
    })
}

#[utoipa::path(get, tag = "Account", summary = "Get the signed-in account", path = "/v1/me", responses(
    (status = 200, body = api::Account, description = "a full-scope credential gets its own full view; any narrower credential (a repository-scoped token) gets the public profile view, no visibility settings, no has_password and admin false. In an access session `access_session` is set, `commit_email` and `two_factor_required` are absent too and `password_change_required` is false"),
    (status = 403, body = api::ErrorBody, description = "access_session_ended: the access session cookie no longer works; DELETE /v1/session/access"),
    (status = 401, body = api::ErrorBody),
))]
pub(crate) async fn me(
    State(s): State<AppState>,
    headers: HeaderMap,
    AnyCaller(who): AnyCaller,
) -> ApiResult<Json<api::Account>> {
    let full = who.is_full_scope();
    let acting = match &who.credential {
        Credential::AccessSession(record) => Some(record),
        _ => None,
    };
    Ok(Json(api::Account {
        id: s.access.account_id(&who.user).await?.to_string(),
        user: who.user.to_string(),
        admin: s.access.is_server_admin(&who).await?,
        has_password: match full {
            true => Some(s.access.has_password(&who.user).await?),
            false => None,
        },
        password_change_required: acting.is_none()
            && s.access.password_change_required(&who.user).await?,
        profile: crate::profile_api::profile_dto(
            &who.user,
            s.access.profile_for(&who).await?,
            full,
        ),
        two_factor_required: match full {
            true => s
                .access
                .unmet_two_factor_requirement(&who.user)
                .await?
                .map(|r| {
                    crate::requirements_api::required_dto(&r, s.access.two_factor_enforced(&r))
                }),
            false => None,
        },
        commit_email: match acting {
            Some(_) => None,
            None => s.access.commit_address(&who.user).await?,
        },
        credential: calling_credential(&s, &who).await?,
        access_session: acting
            .zip(crate::session_api::access_cookie(&headers))
            .map(|(record, cookie)| crate::access_session_api::active(record, cookie)),
    }))
}

async fn calling_credential(
    s: &AppState,
    who: &Identity,
) -> ApiResult<Option<api::CallingCredential>> {
    let kind = match who.credential {
        Credential::Session => api::CredentialKind::Session,
        Credential::AccessSession(_) => api::CredentialKind::AccessSession,
        Credential::Token(_) => api::CredentialKind::Token,
        Credential::Unrestricted => api::CredentialKind::Development,
        // Refused by the route's extractor.
        Credential::Service(_) => return Ok(None),
    };
    let agent = match &who.credential {
        Credential::Token(t) if t.agent.is_some() => Some(api::AgentCredential {
            id: t.id.to_string(),
            name: t.name.clone(),
            repository_access: api::RepositoryAccess {
                mode: t.repo_access.as_str().to_string(),
                repos: s.repos.known_addresses(&t.repos, Some(who)).await?,
            },
            permissions: permissions_dto(t),
            full_access: t.agent == Some(AgentAccess::Full),
            expires_at: t.expires_at,
        }),
        _ => None,
    };
    Ok(Some(api::CallingCredential {
        kind,
        full_scope: who.is_full_scope(),
        agent,
    }))
}

#[utoipa::path(post, tag = "Tokens and SSH keys", summary = "Create an access token", path = "/v1/tokens", request_body = api::CreateTokenRequest, responses(
    (status = 200, body = api::CreatedToken),
    (status = 400, body = api::ErrorBody, description = "invalid_request: an unknown resource, level or access mode, a level above the resource's top one, a selected repository the owner does not own, an organization permission for an owner that is not an organization, an account permission for an owner that is not the caller's own account, a repository permission with public repository access, both expires_at and never, or for an agent token an owner, public access, a permission that is not a repository one, permissions with full_access, or a name with surrounding spaces or control characters"),
    (status = 409, body = api::ErrorBody, description = "agent_token_exists: a working agent token of the caller has that name, ignoring case"),
    (status = 403, body = api::ErrorBody, description = "forbidden: a grant adds nothing the caller holds in a selected repository"),
    (status = 403, body = api::ErrorBody, description = "not_org_member: the owner is an organization the caller is not in; not_org_owner: an organization grant that needs an owner (every write, invitations, audit log, creation policy) from a caller who is only a member"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found"),
))]
pub(crate) async fn create_token(
    State(s): State<AppState>,
    headers: HeaderMap,
    FullScopeCaller(who): FullScopeCaller,
    Json(req): Json<api::CreateTokenRequest>,
) -> ApiResult<Json<api::CreatedToken>> {
    require_fresh(&s, &who, &headers).await?;
    let mut grants = BTreeMap::new();
    for p in &req.permissions {
        let resource = TokenResource::from_str(&p.resource)?;
        let level = GrantLevel::from_str(&p.level)?;
        if grants.insert(resource, level).is_some() {
            return Err(PynError::InvalidRequest(format!(
                "permission {:?} is listed twice",
                p.resource
            ))
            .into());
        }
    }
    let expiry = match (req.expires_at, req.never) {
        (Some(_), true) => {
            return Err(PynError::InvalidRequest(
                "expires_at and never cannot both be given".into(),
            )
            .into());
        }
        (Some(at), false) => TokenExpiry::At(at),
        (None, true) => TokenExpiry::Never,
        (None, false) => TokenExpiry::Default,
    };
    let owner = req
        .owner
        .as_deref()
        .map_or_else(|| who.user.clone(), crate::owner_path::typed_owner);
    let mut repos: Vec<RepoId> = Vec::new();
    for address in &req.repository_access.repos {
        let (repo_owner, name) = address.split_once('/').ok_or_else(|| {
            PynError::InvalidRequest(format!("{address:?} is not an owner/name repository"))
        })?;
        let owner = crate::owner_path::typed_owner(repo_owner);
        let name = pyn_core::repo::normalize_name(name);
        let (open, _) = open_visible(&s, Some(&who), owner.as_str(), &name).await?;
        repos.push(open.record.id);
    }
    let request = NewToken {
        name: req.name,
        description: req.description,
        owner,
        expiry,
        repo_access: RepoAccess::from_str(&req.repository_access.mode)?,
        repos,
        grants,
        agent: match (req.agent, req.full_access) {
            (true, true) => Some(AgentAccess::Full),
            (true, false) => Some(AgentAccess::Granted),
            (false, true) => {
                return Err(
                    PynError::InvalidRequest("full_access is for an agent token".into()).into(),
                );
            }
            (false, false) => None,
        },
    };
    let cookie = crate::session_api::session_cookie(&headers);
    let (record, token) = s
        .access
        .create_token_with_cookie(&who, cookie, request)
        .await?;
    Ok(Json(api::CreatedToken {
        token,
        info: token_info(&s, Some(&who), record).await?,
        device_proof: None,
    }))
}

#[derive(Deserialize)]
pub(crate) struct TokensQuery {
    user: Option<String>,
}

#[utoipa::path(get, tag = "Tokens and SSH keys", summary = "List access tokens", path = "/v1/tokens",
    params(("user" = Option<String>, Query, description = "another user's tokens; needs manage_users in a repository that user belongs to")),
    responses((status = 200, body = Vec<api::TokenInfo>)))]
pub(crate) async fn list_tokens(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Query(q): Query<TokensQuery>,
) -> ApiResult<Json<Vec<api::TokenInfo>>> {
    let user = q.user.map_or_else(|| who.user.clone(), UserId::new);
    let mut infos = Vec::new();
    for t in s.access.list_tokens(&who, &user).await? {
        infos.push(token_info(&s, Some(&who), t).await?);
    }
    Ok(Json(infos))
}

#[utoipa::path(delete, tag = "Tokens and SSH keys", summary = "Revoke an access token", path = "/v1/tokens/{id}",
    params(("id" = String, Path, description = "the token's id")),
    responses(
    (status = 204),
    (status = 404, body = api::ErrorBody, description = "token_not_found"),
))]
pub(crate) async fn revoke_token(
    State(s): State<AppState>,
    headers: HeaderMap,
    FullScopeCaller(who): FullScopeCaller,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    require_fresh(&s, &who, &headers).await?;
    s.access.revoke_token(&who, &TokenId(id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, tag = "Sign-in", summary = "Get how new accounts can register", path = "/v1/registration", responses((status = 200, body = api::RegistrationInfo)))]
pub(crate) async fn registration(State(s): State<AppState>) -> Json<api::RegistrationInfo> {
    let mode = s.access.registration_mode();
    let open = mode == pyn_core::RegistrationMode::Open;
    let mut info = registration_info(&s, mode);
    info.email_verification &= open;
    info.approval &= open;
    Json(info)
}

/// The configured protections, whatever the mode; the open route masks them unless registration is open.
pub(crate) fn registration_info(
    s: &AppState,
    mode: pyn_core::RegistrationMode,
) -> api::RegistrationInfo {
    api::RegistrationInfo {
        registration: mode.as_str().to_string(),
        email_verification: s.access.requires_email_verification(),
        approval: s.access.requires_approval(),
    }
}

fn registered(up: SignUp) -> api::Registered {
    api::Registered {
        user: up.user.to_string(),
        status: up.status.to_string(),
    }
}

#[utoipa::path(post, tag = "Sign-in", summary = "Register an account", path = "/v1/register", request_body = api::RegisterRequest, responses(
    (status = 201, body = api::Registered, description = "status says what the account still needs; with an unverified address the answer is the same whether or not the address is already in use"),
    (status = 400, body = api::ErrorBody, description = "invalid_request or invalid_invite"),
    (status = 403, body = api::ErrorBody, description = "registration_closed"),
    (status = 409, body = api::ErrorBody, description = "user_exists"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn register(
    State(s): State<AppState>,
    Client(client): Client,
    Json(req): Json<api::RegisterRequest>,
) -> ApiResult<(StatusCode, Json<api::Registered>)> {
    let mut request = Registration::new(&req.username, &req.password);
    request.email = req.email.as_deref();
    request.invite = req.invite.as_deref();
    request.client = client.as_deref();
    let up = s.access.register(request).await?;
    Ok((StatusCode::CREATED, Json(registered(up))))
}

#[utoipa::path(post, tag = "Sign-in", summary = "Verify an email address with its token", path = "/v1/register/verify", request_body = api::VerifyEmailRequest, responses(
    (status = 200, body = api::Registered, description = "the address is confirmed; status is active or pending_approval"),
    (status = 400, body = api::ErrorBody, description = "invalid_verification: the link is unknown, used, expired or its address belongs to another account"),
))]
pub(crate) async fn verify_email(
    State(s): State<AppState>,
    Json(req): Json<api::VerifyEmailRequest>,
) -> ApiResult<Json<api::Registered>> {
    Ok(Json(registered(s.access.verify_email(&req.token).await?)))
}

#[utoipa::path(post, tag = "Sign-in", summary = "Resend a verification email", path = "/v1/register/resend", request_body = api::ResendVerificationRequest, responses(
    (status = 202, description = "always, whether or not a message was sent"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn resend_verification(
    State(s): State<AppState>,
    Client(client): Client,
    Json(req): Json<api::ResendVerificationRequest>,
) -> ApiResult<StatusCode> {
    s.access
        .resend_verification(&req.email, client.as_deref())
        .await?;
    Ok(StatusCode::ACCEPTED)
}

#[utoipa::path(post, tag = "Sign-in", summary = "Ask for a password-reset link", path = "/v1/password-reset", request_body = api::PasswordResetRequest, responses(
    (status = 202, description = "always, whether or not an account matched or a message was sent; the link goes to the account's verified address, works once and expires in 30 minutes"),
    (status = 404, body = api::ErrorBody, description = "password_reset_off: turned off, or the server cannot send mail (`password_reset` in `GET /v1/sign-in-options` is false)"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts, counted per client and per name like sign-in; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn request_password_reset(
    State(s): State<AppState>,
    Client(client): Client,
    Json(req): Json<api::PasswordResetRequest>,
) -> ApiResult<StatusCode> {
    s.access
        .check_password_reset_request(&req.account, client.as_deref())
        .await?;
    let access = s.access.clone();
    tokio::spawn(async move { access.send_password_reset(&req.account).await });
    Ok(StatusCode::ACCEPTED)
}

#[utoipa::path(post, tag = "Sign-in", summary = "Set a new password with a reset link's token", path = "/v1/password-reset/{token}",
    params(("token" = String, Path, description = "the token from the emailed link")),
    request_body = api::PasswordResetConfirm, responses(
    (status = 204, description = "the password is set and every session and sign-in token of the account has ended; a second factor stays in force and no session is started"),
    (status = 400, body = api::ErrorBody, description = "invalid_password_reset: the link is unknown, used or expired; or invalid_request for a password that breaks the rules (the link stays usable)"),
    (status = 404, body = api::ErrorBody, description = "password_reset_off"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn reset_password(
    State(s): State<AppState>,
    Client(client): Client,
    Path(token): Path<String>,
    Json(req): Json<api::PasswordResetConfirm>,
) -> ApiResult<StatusCode> {
    s.access
        .reset_password(&token, &req.new, client.as_deref())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(post, tag = "Sign-in", summary = "Sign in with a password and receive a token", path = "/v1/login", request_body = api::LoginRequest, responses(
    (status = 200, body = api::CreatedToken, description = "an account its owner scheduled for deletion signs in too, but the token works only on /v1/account/deletion until the account is restored; every other route answers account_pending_deletion"),
    (status = 401, body = api::ErrorBody, description = "unauthenticated; or, after a right password, second_factor_required (the account has a second factor and no code was sent; `methods` lists what it can pass the step with) or second_factor_invalid"),
    (status = 403, body = api::ErrorBody, description = "right password, but the account cannot sign in: email_not_verified, approval_pending or account_disabled"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn login(
    State(s): State<AppState>,
    Client(client): Client,
    Json(req): Json<api::LoginRequest>,
) -> ApiResult<Json<api::CreatedToken>> {
    let (record, token, device_proof) = s
        .access
        .login_from(
            &req.username,
            &req.password,
            req.code.as_deref(),
            client.as_deref(),
            req.device_proof.as_deref(),
        )
        .await?;
    Ok(Json(api::CreatedToken {
        token,
        info: token_info(&s, None, record).await?,
        device_proof,
    }))
}

#[utoipa::path(put, tag = "Account", summary = "Change your password", path = "/v1/me/password", request_body = api::ChangePasswordRequest, responses(
    (status = 204, description = "changed; sets the caller's new device proof cookie, as a sign-in does"),
    (status = 401, body = api::ErrorBody, description = "the current password is wrong"),
    (status = 403, body = api::ErrorBody, description = "fresh_check_required: the account has a second factor"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn change_password(
    State(s): State<AppState>,
    ViaProxy(via_proxy): ViaProxy,
    headers: HeaderMap,
    FullScopeCaller(who): FullScopeCaller,
    Json(req): Json<api::ChangePasswordRequest>,
) -> ApiResult<Response> {
    require_fresh(&s, &who, &headers).await?;
    let proof = s
        .access
        .change_password(
            &who,
            req.current.as_deref(),
            &req.new,
            crate::session_api::session_cookie(&headers),
        )
        .await?;
    let mut res = StatusCode::NO_CONTENT.into_response();
    if let Some(proof) = proof {
        let secure = crate::session_api::is_https(&s, &headers, via_proxy);
        crate::session_api::remember_device(secure, &who.user, &proof, &mut res);
    }
    Ok(res)
}

fn key_info(k: SshKeyRecord) -> api::SshKeyInfo {
    api::SshKeyInfo {
        id: k.id,
        user: k.user.to_string(),
        title: k.title,
        algorithm: k.algorithm,
        fingerprint: k.fingerprint,
        created_at: k.created_at,
        last_used_at: k.last_used_at,
    }
}

#[derive(Deserialize)]
pub(crate) struct KeysQuery {
    user: Option<String>,
}

#[utoipa::path(post, tag = "Tokens and SSH keys", summary = "Add an SSH key", path = "/v1/keys", request_body = api::AddKeyRequest, responses(
    (status = 200, body = api::SshKeyInfo),
    (status = 400, body = api::ErrorBody, description = "not a usable public key"),
    (status = 409, body = api::ErrorBody, description = "key_in_use"),
))]
pub(crate) async fn add_key(
    State(s): State<AppState>,
    headers: HeaderMap,
    AccountCaller(who): AccountCaller,
    Json(req): Json<api::AddKeyRequest>,
) -> ApiResult<Json<api::SshKeyInfo>> {
    require_fresh(&s, &who, &headers).await?;
    let key = s
        .access
        .add_ssh_key(&who, req.title.as_deref(), &req.key)
        .await?;
    Ok(Json(key_info(key)))
}

#[utoipa::path(get, tag = "Tokens and SSH keys", summary = "List SSH keys", path = "/v1/keys",
    params(("user" = Option<String>, Query, description = "another user's keys; server administrators only")),
    responses((status = 200, body = Vec<api::SshKeyInfo>),
              (status = 403, body = api::ErrorBody, description = "a token owned by the account lists only its own keys")))]
pub(crate) async fn list_keys(
    State(s): State<AppState>,
    AccountCaller(who): AccountCaller,
    Query(q): Query<KeysQuery>,
) -> ApiResult<Json<Vec<api::SshKeyInfo>>> {
    let user = q.user.map_or_else(|| who.user.clone(), UserId::new);
    let keys = s.access.list_ssh_keys(&who, &user).await?;
    Ok(Json(keys.into_iter().map(key_info).collect()))
}

#[utoipa::path(delete, tag = "Tokens and SSH keys", summary = "Delete an SSH key", path = "/v1/keys/{id}",
    params(("id" = String, Path, description = "the key's id"),
           ("user" = Option<String>, Query, description = "another user's key; needs manage_users")),
    responses((status = 204), (status = 403, body = api::ErrorBody, description = "a token owned by the account removes only its own keys"),
              (status = 404, body = api::ErrorBody, description = "key_not_found")))]
pub(crate) async fn delete_key(
    State(s): State<AppState>,
    headers: HeaderMap,
    AccountCaller(who): AccountCaller,
    Path(id): Path<String>,
    Query(q): Query<KeysQuery>,
) -> ApiResult<StatusCode> {
    require_fresh(&s, &who, &headers).await?;
    let user = q.user.map_or_else(|| who.user.clone(), UserId::new);
    s.access.delete_ssh_key(&who, &user, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
