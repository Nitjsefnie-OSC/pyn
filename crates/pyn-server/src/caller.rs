//! Who is calling: the extractors a handler takes to learn the caller, each tied to the reach declared for its route
//! in `routes.rs`. Only this module reads credentials; a handler that takes no extractor never sees an identity.

use std::collections::HashMap;

use axum::extract::FromRequestParts;
use std::net::IpAddr;

use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pyn_core::repositories::OpenRepo;
use pyn_core::{
    AccessMode, Credential, GrantLevel, GrantNeed, Identity, Principal, PynError,
    ServiceCredentialRecord, SessionRecord, UserId, Visibility, service_credential,
};
use pyn_proto as api;

use crate::client::source_ip;
use crate::extract::Path;
use crate::routes::{AgentClass, Declared, Reach, agent_class, is_write};
use crate::{ApiError, ApiResult, AppState, open_visible, session_api};

/// What identifying a caller reads from a request: its headers, the address it came from and the route it called.
#[derive(Clone, Copy)]
pub(crate) struct Req<'a> {
    pub(crate) headers: &'a HeaderMap,
    pub(crate) source: Option<IpAddr>,
    pub(crate) call: Option<Call<'a>>,
}

/// The method and route template of a request, and the path it actually used.
#[derive(Clone, Copy)]
pub(crate) struct Call<'a> {
    pub(crate) method: &'a Method,
    pub(crate) route: &'static str,
    pub(crate) path: &'a str,
}

impl Call<'_> {
    /// `owner/name` when the route addresses a repository, else empty.
    fn target(&self) -> String {
        let template = self.route.trim_matches('/').split('/');
        let actual: Vec<_> = self.path.trim_matches('/').split('/').collect();
        let (mut owner, mut name) = (None, None);
        for (i, part) in template.enumerate() {
            match part {
                "{owner}" => owner = actual.get(i),
                "{name}" => name = actual.get(i),
                _ => {}
            }
        }
        match (owner, name) {
            (Some(o), Some(n)) => format!("{o}/{n}"),
            _ => String::new(),
        }
    }
}

fn req<'a>(parts: &'a Parts, state: &AppState) -> Req<'a> {
    Req {
        headers: &parts.headers,
        source: source_ip(&parts.headers, &parts.extensions, &state.trusted_proxies),
        call: parts.extensions.get::<Declared>().map(|c| Call {
            method: &parts.method,
            route: c.1,
            path: parts.uri.path(),
        }),
    }
}

pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Whether the request is authenticated by a bearer token or the dev header rather than a cookie.
pub(crate) fn uses_non_cookie_credential(state: &AppState, headers: &HeaderMap) -> bool {
    bearer_token(headers).is_some()
        || (state.dev_auth.is_some()
            && headers
                .get(api::DEV_USER_HEADER)
                .is_some_and(|v| v.to_str().is_ok()))
}

/// Names the account behind a bearer token, the dev header or a session cookie. A service credential is refused, and
/// so is an account that must set up a second factor and has not.
async fn identify(state: &AppState, req: Req<'_>) -> ApiResult<Identity> {
    let who = identify_admin(state, req).await?;
    if let Credential::Service(c) = &who.credential {
        return Err(refuse(
            state,
            c,
            req,
            PynError::ServiceCredentialNotAllowed,
            "route not open to service credentials",
        )
        .await);
    }
    Ok(who)
}

/// Audits a refused service credential request and returns the refusal.
async fn refuse(
    state: &AppState,
    credential: &ServiceCredentialRecord,
    req: Req<'_>,
    error: PynError,
    reason: &str,
) -> ApiError {
    state
        .access
        .record_service_refusal(credential, reason, req.source)
        .await;
    error.into()
}

/// Like `identify`, but a service credential is accepted too.
async fn identify_admin(state: &AppState, req: Req<'_>) -> ApiResult<Identity> {
    let who = authenticate(state, req).await?;
    refuse_session(state, &who, req).await?;
    state.access.enforce_two_factor(&who).await?;
    Ok(who)
}

/// Notes a call of an access session to a route it may not use, and refuses it. Any other credential passes.
async fn refuse_session(state: &AppState, who: &Identity, req: Req<'_>) -> ApiResult<()> {
    if !matches!(who.credential, Credential::AccessSession(_)) {
        return Ok(());
    }
    note_reach(state, who, req, true).await?;
    Err(PynError::AccessSessionNotAllowed.into())
}

/// Counts an access session's call in its audit trail; a call that cannot be recorded is not served.
async fn note_reach(
    state: &AppState,
    who: &Identity,
    req: Req<'_>,
    refused: bool,
) -> ApiResult<()> {
    let Some(call) = req.call else {
        return Ok(());
    };
    state
        .access
        .note_access_session_reach(
            who,
            call.method.as_str(),
            call.route,
            &call.target(),
            refused,
        )
        .await?;
    Ok(())
}

/// Like `identify`, but an access session is accepted: the routes that serve an administrator acting as the account.
async fn identify_acting(state: &AppState, req: Req<'_>) -> ApiResult<Identity> {
    let who = authenticate(state, req).await?;
    if matches!(who.credential, Credential::AccessSession(_)) {
        note_reach(state, &who, req, false).await?;
        return Ok(who);
    }
    state.access.enforce_two_factor(&who).await?;
    if let Credential::Service(c) = &who.credential {
        return Err(refuse(
            state,
            c,
            req,
            PynError::ServiceCredentialNotAllowed,
            "route not open to service credentials",
        )
        .await);
    }
    Ok(who)
}

/// Like `identify`, but an account that must set up a second factor is accepted: the enrolment routes need it.
async fn identify_enrolling(state: &AppState, req: Req<'_>) -> ApiResult<Identity> {
    let who = authenticate(state, req).await?;
    refuse_session(state, &who, req).await?;
    if let Credential::Service(c) = &who.credential {
        return Err(refuse(
            state,
            c,
            req,
            PynError::ServiceCredentialNotAllowed,
            "route not open to service credentials",
        )
        .await);
    }
    Ok(who)
}

async fn authenticate(state: &AppState, req: Req<'_>) -> ApiResult<Identity> {
    let headers = req.headers;
    let dev_user = headers
        .get(api::DEV_USER_HEADER)
        .and_then(|v| v.to_str().ok());
    let who = match (bearer_token(headers), &state.dev_auth, dev_user) {
        (Some(token), _, _) => state.auth.authenticate(token, req.source).await?,
        (None, Some(dev), Some(user)) => {
            let who = dev.authenticate(user, req.source).await?;
            state.access.reject_org(&who.user).await?;
            who
        }
        _ => match session_api::session_cookie(headers) {
            Some(cookie) => match session_api::access_cookie(headers) {
                Some(access) => {
                    state
                        .access
                        .authenticate_access_session(access, cookie)
                        .await?
                }
                None => state.access.authenticate_session(cookie).await?.0,
            },
            None => return Err(PynError::Unauthenticated("missing credentials".into()).into()),
        },
    };
    crate::observe::note_account(&who.user);
    enforce_password_change(state, &who, req).await?;
    refuse_agent_final(&who, req)?;
    Ok(who)
}

/// Refuses an agent token's write on a route that is the person's to make, whatever its grants.
fn refuse_agent_final(who: &Identity, req: Req<'_>) -> ApiResult<()> {
    if let Some(c) = req.call
        && who.agent().is_some()
        && is_write(c.method, c.route)
        && agent_class(c.method, c.route) == AgentClass::Never
    {
        return Err(PynError::AgentNotAllowed.into());
    }
    Ok(())
}

/// Routes an account with a one-time password may still call: `GET /v1/me` and `PUT /v1/me/password`. Sign-in,
/// session reads and sign-out never identify through here.
async fn enforce_password_change(state: &AppState, who: &Identity, req: Req<'_>) -> ApiResult<()> {
    let open = req.call.is_some_and(|c| {
        matches!(
            (c.method.as_str(), c.route),
            ("GET", "/v1/me") | ("PUT", "/v1/me/password")
        )
    });
    if open {
        return Ok(());
    }
    state.access.enforce_password_change(who).await?;
    Ok(())
}

/// Like `identify`, but a request with no credential at all is anonymous; a bad one still fails.
async fn identify_optional(
    state: &AppState,
    req: Req<'_>,
    acting: bool,
) -> ApiResult<Option<Identity>> {
    if !sends_credential(state, req.headers) {
        return Ok(None);
    }
    if acting {
        return identify_acting(state, req).await.map(Some);
    }
    identify(state, req).await.map(Some)
}

fn sends_credential(state: &AppState, headers: &HeaderMap) -> bool {
    let dev = state.dev_auth.is_some() && headers.contains_key(api::DEV_USER_HEADER);
    bearer_token(headers).is_some() || dev || session_api::session_cookie(headers).is_some()
}

/// The password of a Basic header, which is where git-lfs puts its token. None unless it decodes to a non-empty one.
fn basic_password(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let raw = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let (_, password) = raw.split_once(':')?;
    (!password.is_empty()).then(|| password.to_string())
}

/// The headers of an LFS request with a Basic token rewritten as the Bearer one the rest of the server reads.
pub(crate) fn with_bearer(headers: &HeaderMap) -> HeaderMap {
    let mut out = headers.clone();
    let value = basic_password(headers)
        .and_then(|token| HeaderValue::from_str(&format!("Bearer {token}")).ok());
    if let Some(value) = value {
        out.insert(AUTHORIZATION, value);
    }
    out
}

/// Applies the access mode to a route declared `reach`. On a private server a signed-out caller is refused: a
/// repository route answers as for a private repository, any other with `unauthenticated`. A credential that is sent
/// is validated by the route's own extractor, except on `Public` routes, which read none.
pub(crate) async fn admit(
    state: &AppState,
    req: Req<'_>,
    reach: Reach,
    repo: Option<String>,
) -> ApiResult<()> {
    let headers = req.headers;
    if state.access.access_mode() == AccessMode::Public {
        return Ok(());
    }
    let signed_in = match reach {
        Reach::Public => identify_optional(state, req, true).await?.is_some(),
        Reach::PublicLfsRead(_) => {
            sends_credential(state, headers) || basic_password(headers).is_some()
        }
        _ => sends_credential(state, headers),
    };
    if signed_in {
        return Ok(());
    }
    match (reach, repo) {
        (Reach::PublicRepoRead(_), Some(repo)) => Err(PynError::RepoNotFound(repo).into()),
        _ => Err(PynError::Unauthenticated("sign in to use this server".into()).into()),
    }
}

/// Like `identify`, but an account its owner scheduled for deletion is accepted: its restore routes need it.
async fn identify_pending_ok(state: &AppState, req: Req<'_>) -> ApiResult<Identity> {
    let headers = req.headers;
    let who = match (bearer_token(headers), session_api::session_cookie(headers)) {
        (Some(token), _) if !service_credential::is_service(token) => {
            state.access.identify_allowing_pending(token).await?
        }
        (None, Some(cookie)) if session_api::access_cookie(headers).is_none() => {
            state
                .access
                .authenticate_session_allowing_pending(cookie)
                .await?
                .0
        }
        _ => identify_admin(state, req).await?,
    };
    enforce_password_change(state, &who, req).await?;
    refuse_session(state, &who, req).await?;
    if let Credential::Service(c) = &who.credential {
        return Err(refuse(
            state,
            c,
            req,
            PynError::ServiceCredentialNotAllowed,
            "route not open to service credentials",
        )
        .await);
    }
    Ok(who)
}

fn declared(parts: &Parts) -> Reach {
    parts
        .extensions
        .get::<Declared>()
        .map_or(Reach::Open, |d| d.0)
}

/// A handler took an extractor its route's declared reach does not allow: a bug, never a client error.
fn mismatch(extractor: &str, reach: Reach) -> ApiError {
    ApiError(PynError::Storage(format!(
        "{extractor} on a route declared {}",
        reach.label()
    )))
}

/// The caller of a route declared `any_credential`.
pub(crate) struct AnyCaller(pub(crate) Identity);

impl FromRequestParts<AppState> for AnyCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        match declared(parts) {
            Reach::AnyCredential => Ok(Self(identify_acting(s, req(parts, s)).await?)),
            other => Err(mismatch("AnyCaller", other)),
        }
    }
}

/// The caller of a route declared `optional_sign_in`: anonymous without a credential.
pub(crate) struct OptionalCaller(pub(crate) Option<Identity>);

impl FromRequestParts<AppState> for OptionalCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        match declared(parts) {
            Reach::OptionalSignIn => Ok(Self(identify_optional(s, req(parts, s), true).await?)),
            other => Err(mismatch("OptionalCaller", other)),
        }
    }
}

/// The caller of a route declared `optional_full_scope`: anonymous without a credential, else full scope.
pub(crate) struct OptionalFullScopeCaller(pub(crate) Option<Identity>);

impl FromRequestParts<AppState> for OptionalFullScopeCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        match declared(parts) {
            Reach::OptionalFullScope => {
                let who = identify_optional(s, req(parts, s), false).await?;
                if let Some(who) = &who {
                    who.require_full_scope()?;
                }
                Ok(Self(who))
            }
            other => Err(mismatch("OptionalFullScopeCaller", other)),
        }
    }
}

/// The caller of a route declared `full_scope`, `full_scope_pending` or `full_scope_enrolment`.
pub(crate) struct FullScopeCaller(pub(crate) Identity);

impl FromRequestParts<AppState> for FullScopeCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let who = match declared(parts) {
            Reach::FullScope => identify(s, req(parts, s)).await?,
            Reach::FullScopePending => identify_pending_ok(s, req(parts, s)).await?,
            Reach::FullScopeEnrolment => identify_enrolling(s, req(parts, s)).await?,
            other => return Err(mismatch("FullScopeCaller", other)),
        };
        who.require_full_scope()?;
        Ok(Self(who))
    }
}

/// The caller of a route declared `namespace`.
pub(crate) struct NamespaceCaller(pub(crate) Identity);

impl FromRequestParts<AppState> for NamespaceCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        match declared(parts) {
            Reach::Namespace => {
                let who = identify(s, req(parts, s)).await?;
                who.require_namespace_management()?;
                Ok(Self(who))
            }
            other => Err(mismatch("NamespaceCaller", other)),
        }
    }
}

/// The caller of a route declared `org_scoped`, with the grant for the organization in the
/// path already checked.
pub(crate) struct OrgCaller(pub(crate) Identity);

impl FromRequestParts<AppState> for OrgCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let reach = declared(parts);
        let Reach::OrgScoped(need) = reach else {
            return Err(mismatch("OrgCaller", reach));
        };
        let who = identify(s, req(parts, s)).await?;
        let Path(params) = Path::<HashMap<String, String>>::from_request_parts(parts, s)
            .await
            .map_err(|_| {
                PynError::InvalidRequest("an organization route without an organization".into())
            })?;
        let org = UserId::new(params.get("org").cloned().unwrap_or_default());
        who.require_org_grant(&org, need).map_err(|e| match e {
            PynError::AgentTokensBlocked(_) => e,
            _ => PynError::GrantRequired(need),
        })?;
        Ok(Self(who))
    }
}

/// The caller of a route declared `account_scoped`, with the grant already checked.
pub(crate) struct AccountCaller(pub(crate) Identity);

impl FromRequestParts<AppState> for AccountCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let Reach::AccountScoped(need) = declared(parts) else {
            return Err(mismatch("AccountCaller", declared(parts)));
        };
        let who = identify(s, req(parts, s)).await?;
        who.require_account_grant(need)
            .map_err(|_| PynError::GrantRequired(need))?;
        Ok(Self(who))
    }
}

/// The caller of a route declared `admin_only` or `admin_session`.
pub(crate) struct AdminCaller(pub(crate) Identity);

impl FromRequestParts<AppState> for AdminCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        match declared(parts) {
            reach @ (Reach::AdminOnly | Reach::AdminSession) => {
                let r = req(parts, s);
                let who = identify_admin(s, r).await?;
                if !s.access.is_server_admin(&who).await? {
                    if let Credential::Service(c) = &who.credential {
                        let err = PynError::ServerAdminRequired;
                        return Err(refuse(s, c, r, err, "server administrator required").await);
                    }
                    return Err(PynError::ServerAdminRequired.into());
                }
                if reach == Reach::AdminSession && who.credential != Credential::Session {
                    return Err(PynError::WebSessionRequired.into());
                }
                Ok(Self(who))
            }
            other => Err(mismatch("AdminCaller", other)),
        }
    }
}

/// The caller of a route declared `service` or `full_scope_or_service`.
pub(crate) struct ServiceCaller(pub(crate) Identity);

impl FromRequestParts<AppState> for ServiceCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let reach = declared(parts);
        let (Reach::Service(scope) | Reach::FullScopeOrService(scope)) = reach else {
            return Err(mismatch("ServiceCaller", reach));
        };
        let r = req(parts, s);
        let who = identify_admin(s, r).await?;
        match &who.credential {
            Credential::Service(c) if c.scopes.contains(&scope) => {}
            Credential::Service(c) => {
                let why = format!("scope {scope} required");
                return Err(refuse(s, c, r, PynError::ServiceScopeRequired(scope), &why).await);
            }
            _ if matches!(reach, Reach::Service(_)) => {
                if !s.access.is_server_admin(&who).await? {
                    return Err(PynError::ServerAdminRequired.into());
                }
            }
            _ => who.require_full_scope()?,
        }
        Ok(Self(who))
    }
}

/// The caller of a route declared `session`.
pub(crate) struct SessionCaller(pub(crate) SessionRecord);

impl FromRequestParts<AppState> for SessionCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        match declared(parts) {
            Reach::Session => {
                let cookie = session_api::session_cookie(&parts.headers)
                    .ok_or_else(|| PynError::Unauthenticated("not signed in".into()))?;
                let (_, record) = s
                    .access
                    .authenticate_session_allowing_pending(cookie)
                    .await?;
                Ok(Self(record))
            }
            other => Err(mismatch("SessionCaller", other)),
        }
    }
}

async fn address(parts: &mut Parts, s: &AppState) -> ApiResult<(String, String)> {
    let Path(params) = Path::<HashMap<String, String>>::from_request_parts(parts, s)
        .await
        .map_err(|_| PynError::InvalidRequest("a repository route without an address".into()))?;
    match (params.get("owner"), params.get("name")) {
        (Some(owner), Some(name)) => Ok((owner.clone(), name.clone())),
        _ => Err(PynError::InvalidRequest("a repository route without an address".into()).into()),
    }
}

/// The signed-in caller of a repository route and what they may do there.
pub(crate) struct RepoCaller {
    pub(crate) repo: OpenRepo,
    pub(crate) principal: Principal,
    pub(crate) identity: Identity,
}

impl FromRequestParts<AppState> for RepoCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let Reach::RepoScoped(need) = declared(parts) else {
            return Err(mismatch("RepoCaller", declared(parts)));
        };
        let identity = identify_acting(s, req(parts, s)).await?;
        let (owner, name) = address(parts, s).await?;
        let (repo, principal) = open_visible(s, Some(&identity), &owner, &name).await?;
        agent_may_call(&identity, &principal, req(parts, s).call, need)?;
        meets(Some(&identity), &repo, &principal, need)?;
        Ok(Self {
            repo,
            principal,
            identity,
        })
    }
}

impl RepoCaller {
    /// Checks a need beyond the route's declared one, as the route's own is checked.
    pub(crate) fn require(&self, need: GrantNeed) -> ApiResult<()> {
        meets(Some(&self.identity), &self.repo, &self.principal, need)
    }

    pub(crate) fn may_read_contents(&self) -> bool {
        may_read_contents(&self.identity, &self.repo, &self.principal)
    }
}

fn may_read_contents(identity: &Identity, repo: &OpenRepo, principal: &Principal) -> bool {
    let need = GrantNeed::new(pyn_core::TokenResource::Contents, GrantLevel::Read);
    meets(Some(identity), repo, principal, need).is_ok()
}

/// A write by an agent token needs a write grant on the resource, also where the route asks others only to read it, such
/// as a comment on a pull request. None writes where the organization turned agent tokens off.
fn agent_may_call(
    who: &Identity,
    principal: &Principal,
    call: Option<Call<'_>>,
    need: GrantNeed,
) -> ApiResult<()> {
    if call.is_none_or(|c| is_write(c.method, c.route)) {
        principal.require_unblocked()?;
        who.require_agent_write(need)?;
    }
    Ok(())
}

/// Checks a route's declared need: a token's grants, then the principal's permissions (the role as the token narrows
/// it). A read of a public repository needs neither, as anyone may make it.
fn meets(
    identity: Option<&Identity>,
    repo: &OpenRepo,
    principal: &Principal,
    need: GrantNeed,
) -> ApiResult<()> {
    let public_read =
        repo.record.visibility == Visibility::Public && need.level == GrantLevel::Read;
    if let (Some(who), false) = (identity, public_read) {
        who.require_grant(need)?;
    }
    principal.require_need(need)?;
    Ok(())
}

/// The caller of a repository route that a public repository serves without a credential.
pub(crate) struct RepoReader {
    pub(crate) repo: OpenRepo,
    pub(crate) principal: Principal,
    pub(crate) identity: Option<Identity>,
}

impl FromRequestParts<AppState> for RepoReader {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let Reach::PublicRepoRead(need) = declared(parts) else {
            return Err(mismatch("RepoReader", declared(parts)));
        };
        let identity = identify_optional(s, req(parts, s), true).await?;
        let (owner, name) = address(parts, s).await?;
        let (repo, principal) = open_visible(s, identity.as_ref(), &owner, &name).await?;
        meets(identity.as_ref(), &repo, &principal, need)?;
        Ok(Self {
            repo,
            principal,
            identity,
        })
    }
}

/// The caller of an LFS or tus route. Authorizing is left to the handler: these routes answer in their own error format
/// and read their body first.
pub(crate) struct LfsCaller {
    state: AppState,
    source: Option<IpAddr>,
    called: Option<(Method, &'static str, Reach, String)>,
    need: GrantNeed,
    anonymous_read: bool,
}

impl FromRequestParts<AppState> for LfsCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let need = match declared(parts) {
            Reach::RepoScoped(need) | Reach::PublicLfsRead(need) => need,
            other => return Err(mismatch("LfsCaller", other)),
        };
        Ok(Self {
            state: s.clone(),
            source: req(parts, s).source,
            called: parts
                .extensions
                .get::<Declared>()
                .map(|c| (parts.method.clone(), c.1, c.0, parts.uri.path().to_string())),
            need,
            anonymous_read: matches!(declared(parts), Reach::PublicLfsRead(_)),
        })
    }
}

impl LfsCaller {
    fn req<'a>(&'a self, headers: &'a HeaderMap) -> Req<'a> {
        Req {
            headers,
            source: self.source,
            call: self.called.as_ref().map(|(method, route, _, path)| Call {
                method,
                route,
                path,
            }),
        }
    }

    /// Authenticates with `headers` and opens the named repository, meeting the declared need.
    pub(crate) async fn authorize(
        &self,
        headers: &HeaderMap,
        owner: &str,
        name: &str,
    ) -> ApiResult<(OpenRepo, Principal, Identity)> {
        let identity = identify_acting(&self.state, self.req(headers)).await?;
        let (repo, principal) = open_visible(&self.state, Some(&identity), owner, name).await?;
        agent_may_call(&identity, &principal, self.req(headers).call, self.need)?;
        meets(Some(&identity), &repo, &principal, self.need)?;
        Ok((repo, principal, identity))
    }

    /// Whether the caller's credential and role may read contents.
    pub(crate) fn may_read_contents(
        identity: &Identity,
        repo: &OpenRepo,
        principal: &Principal,
    ) -> bool {
        may_read_contents(identity, repo, principal)
    }

    /// Like `authorize`, but a request with no credential opens a public repository as an anonymous reader. Only a route
    /// declared `public_lfs_read` may call it.
    pub(crate) async fn authorize_reader(
        &self,
        headers: &HeaderMap,
        owner: &str,
        name: &str,
    ) -> ApiResult<(OpenRepo, Principal)> {
        if !self.anonymous_read {
            return Err(ApiError(PynError::Storage(
                "authorize_reader on a route not declared public_lfs_read".into(),
            )));
        }
        // A credential that is sent must be valid: one that does not parse never falls back to anonymous.
        if headers.contains_key(AUTHORIZATION) && bearer_token(headers).is_none() {
            return Err(PynError::Unauthenticated("unreadable credentials".into()).into());
        }
        let identity = identify_optional(&self.state, self.req(headers), true).await?;
        let (repo, principal) = open_visible(&self.state, identity.as_ref(), owner, name).await?;
        meets(identity.as_ref(), &repo, &principal, self.need)?;
        Ok((repo, principal))
    }
}
