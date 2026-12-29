//! Web sessions: an HttpOnly cookie plus a CSRF header on state-changing requests.

use crate::extract::{Path, Query};
use crate::json::Json;
use axum::extract::{Request, State};
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use pyn_core::device_proof::DEVICE_PROOF_DAYS;
use pyn_core::{PynError, SessionRecord, UserId, account, session_credential};
use pyn_proto as api;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::caller::{AdminCaller, FullScopeCaller, SessionCaller};
use crate::client::{Client, ViaProxy};
use crate::origin::{self, Source};
use crate::{ApiError, ApiResult, AppState};

/// Leaves only the pyn cookies to be believed, under their plain names: with `secure` only `__Host-` ones count, so a
/// plain cookie another host planted is dropped. Two cookies for one session are refused.
pub(crate) async fn trusted_cookies(
    State(s): State<AppState>,
    ViaProxy(via_proxy): ViaProxy,
    mut req: Request,
    next: Next,
) -> Response {
    if req.headers().contains_key(COOKIE) {
        let secure = is_https(&s, req.headers(), via_proxy);
        match trusted(req.headers(), secure) {
            Ok(kept) => {
                let headers = req.headers_mut();
                headers.remove(COOKIE);
                if !kept.is_empty() {
                    headers.insert(COOKIE, crate::content_type::ascii_header(&kept));
                }
            }
            Err(e) => return ApiError::from(e).into_response(),
        }
    }
    next.run(req).await
}

fn trusted(headers: &HeaderMap, secure: bool) -> pyn_core::Result<String> {
    let mut kept = Vec::new();
    let (mut sessions, mut access_sessions) = (0, 0);
    for (name, value) in cookie_pairs(headers) {
        let name = match name.strip_prefix(api::HOST_COOKIE_PREFIX) {
            Some(bare) if secure => bare,
            None if secure && is_pyn_cookie(name) => continue,
            _ => name,
        };
        if !value.is_empty() {
            sessions += usize::from(name == api::SESSION_COOKIE);
            access_sessions += usize::from(name == api::ACCESS_SESSION_COOKIE);
        }
        kept.push(format!("{name}={value}"));
    }
    if sessions > 1 || access_sessions > 1 {
        return Err(PynError::Unauthenticated(
            "two session cookies were sent; clear this site's cookies and sign in again".into(),
        ));
    }
    Ok(kept.join("; "))
}

fn is_pyn_cookie(name: &str) -> bool {
    name == api::SESSION_COOKIE
        || name == api::ACCESS_SESSION_COOKIE
        || name == api::OIDC_BINDING_COOKIE
        || name.starts_with(api::DEVICE_COOKIE_PREFIX)
}

fn cookie_pairs(headers: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
}

pub(crate) fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    cookie_value(headers, api::SESSION_COOKIE)
}

pub(crate) fn access_cookie(headers: &HeaderMap) -> Option<&str> {
    cookie_value(headers, api::ACCESS_SESSION_COOKIE)
}

pub(crate) fn set_access_cookie(value: &str, max_age_secs: i64, secure: bool) -> HeaderValue {
    cookie(api::ACCESS_SESSION_COOKIE, value, max_age_secs, secure)
}

/// A new sign-in or a sign-out ends the access session the browser holds, then drops its cookie.
pub(crate) async fn drop_access_session(
    s: &AppState,
    headers: &HeaderMap,
    secure: bool,
    res: &mut Response,
) -> pyn_core::Result<()> {
    if let Some(raw) = access_cookie(headers) {
        s.access.leave_access_session(raw).await?;
        res.headers_mut()
            .append(SET_COOKIE, set_access_cookie("", 0, secure));
    }
    Ok(())
}

pub(crate) fn cookie_value<'a>(headers: &'a HeaderMap, wanted: &str) -> Option<&'a str> {
    cookie_pairs(headers)
        .find_map(|(name, value)| (name == wanted && !value.is_empty()).then_some(value))
}

/// Whether cookies are marked Secure: a trusted proxy reports HTTPS or the configured public URL is HTTPS.
pub(crate) fn is_https(s: &AppState, headers: &HeaderMap, via_proxy: bool) -> bool {
    (via_proxy && forwarded_https(headers))
        || s.access
            .public_url()
            .to_ascii_lowercase()
            .starts_with("https://")
}

fn forwarded_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"))
}

pub(crate) fn set_cookie(value: &str, max_age_secs: i64, secure: bool) -> HeaderValue {
    cookie(api::SESSION_COOKIE, value, max_age_secs, secure)
}

fn cookie(name: &str, value: &str, max_age_secs: i64, secure: bool) -> HeaderValue {
    cookie_at("/", name, value, max_age_secs, secure)
}

/// A `Secure` cookie is named `__Host-`, which a browser accepts only with `Path=/`, whatever `path` asks.
pub(crate) fn cookie_at(
    path: &str,
    name: &str,
    value: &str,
    max_age_secs: i64,
    secure: bool,
) -> HeaderValue {
    let (prefix, path, secure) = match secure {
        true => (api::HOST_COOKIE_PREFIX, "/", "; Secure"),
        false => ("", path, ""),
    };
    let cookie = format!(
        "{prefix}{name}={value}; Path={path}; Max-Age={max_age_secs}; HttpOnly; SameSite=Lax{secure}"
    );
    crate::content_type::ascii_header(&cookie)
}

/// One cookie per account, so accounts sharing a browser keep their own proofs.
fn device_cookie_name(username: &str) -> String {
    let digest = Sha256::digest(account::normalize_name(username).as_bytes());
    let short = hex::encode(digest);
    format!(
        "{}{}",
        api::DEVICE_COOKIE_PREFIX,
        short.get(..16).unwrap_or(&short)
    )
}

/// Adds the cookie holding this browser's proof for `user`.
pub(crate) fn remember_device(secure: bool, user: &UserId, proof: &str, res: &mut Response) {
    let max_age = DEVICE_PROOF_DAYS * 24 * 60 * 60;
    let name = device_cookie_name(user.as_str());
    res.headers_mut()
        .append(SET_COOKIE, cookie(&name, proof, max_age, secure));
}

fn info(session: &SessionRecord, password_change_required: bool) -> api::SessionInfo {
    api::SessionInfo {
        password_change_required,
        user: session.user.to_string(),
        csrf_token: session.csrf_token.clone(),
        expires_at: session.expires_at,
    }
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Whether a browser request from `source` may sign in or write with a cookie: the public URL's origin or an allowed one.
fn origin_permitted(s: &AppState, source: &Source) -> bool {
    let Source::Origin(origin) = source else {
        return false;
    };
    crate::origin::normalize(&s.access.public_url(), false).as_deref() == Some(origin)
        || s.access
            .allowed_origins()
            .iter()
            .any(|o| crate::origin::normalize(o, false).as_deref() == Some(origin))
}

/// Rejects a cookie-authenticated write, and any sign-in, from a foreign origin; then requires the CSRF token of
/// the access session if its cookie is held, else of the web session. A write by bearer token or the dev header is not browser-ambient and skips both checks.
pub(crate) async fn csrf_guard(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let safe = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let sign_in = req.method() == Method::POST
        && matches!(
            req.uri().path(),
            "/v1/session" | "/v1/session/passkey/begin" | "/v1/session/passkey/finish"
        );
    if crate::caller::uses_non_cookie_credential(&s, headers) {
        return next.run(req).await;
    }
    let given = headers.get(api::CSRF_HEADER).and_then(|v| v.to_str().ok());
    let acting = access_cookie(headers).map(session_credential::csrf_token);
    // A page showing an account must never be answered as anyone else, reads included.
    let from_access_page = given.is_some_and(|g| g.starts_with(session_credential::CSRF_PREFIX));
    let held = given
        .zip(acting.as_deref())
        .is_some_and(|(g, a)| same(g, a));
    if !sign_in && from_access_page && !held {
        return crate::ApiError::from(PynError::AccessSessionEnded).into_response();
    }
    if safe {
        return next.run(req).await;
    }
    // Leaving and signing out only give access up, so the web session's own token also does for them.
    let giving_up = req.method() == Method::DELETE
        && matches!(req.uri().path(), "/v1/session" | "/v1/session/access");
    let cookie = session_cookie(headers);
    if sign_in || cookie.is_some() {
        let source = origin::source(headers);
        // A browser always sends Origin on a cross-site POST; a sign-in with none carries no cookie (the CLI).
        let missing_ok = sign_in && source == Source::Absent;
        if !missing_ok && !origin_permitted(&s, &source) {
            return crate::ApiError::from(PynError::OriginNotAllowed).into_response();
        }
    }
    if sign_in {
        return next.run(req).await;
    }
    if let Some(cookie) = cookie {
        let own = |token: &str| given.is_some_and(|g| same(g, token));
        let passes = |web: &SessionRecord| match &acting {
            Some(_) => held || (giving_up && own(&web.csrf_token)),
            None => own(&web.csrf_token),
        };
        match s.access.find_session(cookie).await {
            Ok(Some(session)) if !passes(&session) => {
                return crate::ApiError::from(PynError::CsrfFailed).into_response();
            }
            Err(e) => return crate::ApiError::from(e).into_response(),
            _ => {}
        }
    }
    next.run(req).await
}

#[utoipa::path(post, tag = "Sign-in", summary = "Start a web session with a password", path = "/v1/session", request_body = api::LoginRequest, responses(
    (status = 200, body = api::SessionInfo, description = "sets the HttpOnly session cookie"),
    (status = 401, body = api::ErrorBody, description = "unauthenticated; or, after a right password, second_factor_required (the account has a second factor and no code was sent; `methods` lists what it can pass the step with) or second_factor_invalid"),
    (status = 403, body = api::ErrorBody, description = "right password, but the account cannot sign in: email_not_verified, approval_pending or account_disabled; or origin_not_allowed when the Origin (or Referer) is neither the public URL nor an allowed origin"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn sign_in(
    State(s): State<AppState>,
    Client(client): Client,
    ViaProxy(via_proxy): ViaProxy,
    headers: HeaderMap,
    Json(req): Json<api::LoginRequest>,
) -> ApiResult<Response> {
    let (record, cookie, proof) = s
        .access
        .start_session_from(
            &req.username,
            &req.password,
            req.code.as_deref(),
            req.remember,
            client.as_deref(),
            cookie_value(&headers, &device_cookie_name(&req.username)),
        )
        .await?;
    let change = s.access.password_change_required(&record.user).await?;
    let mut res = session_response_with(&s, &headers, via_proxy, &record, &cookie, change).await?;
    if let Some(proof) = proof {
        let secure = is_https(&s, &headers, via_proxy);
        remember_device(secure, &record.user, &proof, &mut res);
    }
    Ok(res)
}

/// The session's info with its cookie set.
pub(crate) async fn session_response(
    s: &AppState,
    headers: &HeaderMap,
    via_proxy: bool,
    record: &SessionRecord,
    cookie: &str,
) -> ApiResult<Response> {
    session_response_with(s, headers, via_proxy, record, cookie, false).await
}

async fn session_response_with(
    s: &AppState,
    headers: &HeaderMap,
    via_proxy: bool,
    record: &SessionRecord,
    cookie: &str,
    password_change_required: bool,
) -> ApiResult<Response> {
    let max_age = (record.expires_at - record.created_at).num_seconds();
    let mut res = Json(info(record, password_change_required)).into_response();
    let secure = is_https(s, headers, via_proxy);
    res.headers_mut()
        .insert(SET_COOKIE, set_cookie(cookie, max_age, secure));
    drop_access_session(s, headers, secure, &mut res).await?;
    Ok(res)
}

#[derive(Deserialize)]
pub(crate) struct CurrentQuery {
    #[serde(default)]
    optional: bool,
}

#[utoipa::path(get, tag = "Sign-in", summary = "Get the current web session", path = "/v1/session",
    params(("optional" = Option<bool>, Query, description = "`true` answers `200` with `null`, not `401`, when there is no live session")),
    responses(
    (status = 200, body = Option<api::SessionInfo>, description = "also answers while the account is scheduled for deletion, so it can be restored; `null` only with `optional=true` and no live session"),
    (status = 401, body = api::ErrorBody, description = "not signed in, without `optional=true`"),
))]
pub(crate) async fn current(
    State(s): State<AppState>,
    Query(q): Query<CurrentQuery>,
    caller: Result<SessionCaller, ApiError>,
) -> ApiResult<Json<Option<api::SessionInfo>>> {
    let SessionCaller(record) = match caller {
        Err(ApiError(PynError::Unauthenticated(_))) if q.optional => return Ok(Json(None)),
        found => found?,
    };
    let change = s.access.password_change_required(&record.user).await?;
    Ok(Json(Some(info(&record, change))))
}

#[utoipa::path(delete, tag = "Sign-in", summary = "End the current web session", path = "/v1/session", responses(
    (status = 204, description = "clears the cookie"),
    (status = 403, body = api::ErrorBody, description = "csrf_failed"),
))]
pub(crate) async fn sign_out(
    State(s): State<AppState>,
    ViaProxy(via_proxy): ViaProxy,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if let Some(cookie) = session_cookie(&headers) {
        s.access.end_session(cookie).await?;
    }
    let mut res = StatusCode::NO_CONTENT.into_response();
    let secure = is_https(&s, &headers, via_proxy);
    res.headers_mut()
        .insert(SET_COOKIE, set_cookie("", 0, secure));
    drop_access_session(&s, &headers, secure, &mut res).await?;
    Ok(res)
}

#[utoipa::path(get, tag = "Account", summary = "List your web sessions", path = "/v1/me/sessions", responses(
    (status = 200, body = Vec<api::WebSession>, description = "the caller's live web sessions, newest first"),
    (status = 401, body = api::ErrorBody),
))]
pub(crate) async fn list_mine(
    State(s): State<AppState>,
    headers: HeaderMap,
    FullScopeCaller(who): FullScopeCaller,
) -> ApiResult<Json<Vec<api::WebSession>>> {
    let sessions = s
        .access
        .list_sessions(&who, session_cookie(&headers))
        .await?;
    Ok(Json(
        sessions
            .into_iter()
            .map(|v| api::WebSession {
                id: v.id,
                created_at: v.created_at,
                last_used_at: v.last_used_at,
                expires_at: v.expires_at,
                current: v.current,
            })
            .collect(),
    ))
}

#[utoipa::path(delete, tag = "Account", summary = "End one of your web sessions", path = "/v1/me/sessions/{id}",
    params(("id" = String, Path, description = "the session's id")),
    responses(
    (status = 204, description = "ended; ending the calling session also clears its cookie"),
    (status = 403, body = api::ErrorBody, description = "csrf_failed"),
    (status = 404, body = api::ErrorBody, description = "session_not_found"),
))]
pub(crate) async fn end_mine(
    State(s): State<AppState>,
    headers: HeaderMap,
    ViaProxy(via_proxy): ViaProxy,
    FullScopeCaller(who): FullScopeCaller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let own = s
        .access
        .end_own_session(&who, session_cookie(&headers), &id)
        .await?;
    Ok(ended(&s, &headers, via_proxy, own))
}

#[utoipa::path(delete, tag = "Account", summary = "End all of your web sessions", path = "/v1/me/sessions", responses(
    (status = 204, description = "signed out everywhere: every web session ended, the calling one included, whose cookie is cleared"),
    (status = 403, body = api::ErrorBody, description = "csrf_failed"),
))]
pub(crate) async fn end_all_mine(
    State(s): State<AppState>,
    headers: HeaderMap,
    ViaProxy(via_proxy): ViaProxy,
    FullScopeCaller(who): FullScopeCaller,
) -> ApiResult<Response> {
    s.access.end_all_sessions(&who).await?;
    let own = matches!(who.credential, pyn_core::Credential::Session);
    Ok(ended(&s, &headers, via_proxy, own))
}

/// `204`, clearing the cookie when the caller's own session ended.
fn ended(s: &AppState, headers: &HeaderMap, via_proxy: bool, own: bool) -> Response {
    let mut res = StatusCode::NO_CONTENT.into_response();
    if own {
        res.headers_mut().insert(
            SET_COOKIE,
            set_cookie("", 0, is_https(s, headers, via_proxy)),
        );
    }
    res
}

/// End every session and sign-in token on the server, the caller's included
#[utoipa::path(post, tag = "Administration", path = "/v1/admin/revoke-all-sessions", request_body = api::RevokeAllSessions, responses(
    (status = 200, body = api::SessionsRevoked, description = "what was ended; the caller's own credential is among them"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required, or fresh_check_required"),
))]
pub(crate) async fn revoke_all_sessions(
    State(s): State<AppState>,
    headers: HeaderMap,
    AdminCaller(who): AdminCaller,
    Json(req): Json<api::RevokeAllSessions>,
) -> ApiResult<Json<api::SessionsRevoked>> {
    let access = s.access.clone();
    let cookie = session_cookie(&headers).map(str::to_string);
    // Its own task, so a client that goes away does not stop it part way.
    let done = tokio::spawn(crate::observe::follow(async move {
        access
            .revoke_all_sessions(&who, cookie.as_deref(), req.include_tokens)
            .await
    }))
    .await
    .map_err(|e| PynError::Storage(format!("revoking did not finish: {e}")))??;
    Ok(Json(api::SessionsRevoked {
        web_sessions: done.web_sessions,
        sign_in_tokens: done.sign_in_tokens,
        tokens: done.tokens,
        service_credentials: done.service_credentials,
        access_sessions: done.access_sessions,
        invitations: done.invitations,
        verification_links: done.verification_links,
    }))
}
