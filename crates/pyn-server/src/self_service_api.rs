//! The caller's own email addresses, username (#982) and preferences, the moved-address header and current author
//! names.

use crate::extract::Path;
use crate::json::Json;
use crate::two_factor_api::require_fresh;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use pyn_core::profile::Profile;
use pyn_core::{
    AccountEmail, CommentOrder, Preferences, PreferencesUpdate, Principal, PynError, UserId,
};
use pyn_proto as api;

use crate::caller::FullScopeCaller;
use crate::outsiders::Hide;
use crate::{ApiResult, AppState};

fn email_dto(e: AccountEmail) -> api::AccountEmail {
    api::AccountEmail {
        address: e.address,
        verified: e.verified_at.is_some(),
        verified_at: e.verified_at,
        primary: e.primary,
        added_at: e.added_at,
    }
}

#[utoipa::path(get, tag = "Account", summary = "List your email addresses", path = "/v1/me/emails", responses(
    (status = 200, body = Vec<api::AccountEmail>, description = "the caller's addresses, the primary first"),
))]
pub(crate) async fn list_emails(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
) -> ApiResult<Json<Vec<api::AccountEmail>>> {
    let held = s.access.list_emails(&who).await?;
    Ok(Json(held.into_iter().map(email_dto).collect()))
}

#[utoipa::path(post, tag = "Account", summary = "Add an email address", path = "/v1/me/emails", request_body = api::AddEmailRequest, responses(
    (status = 403, body = api::ErrorBody, description = "fresh_check_required: the account has a second factor"),
    (status = 201, body = api::AccountEmail, description = "added unverified; a link was mailed"),
    (status = 400, body = api::ErrorBody, description = "not a valid address"),
    (status = 409, body = api::ErrorBody, description = "email_unavailable (held by or pending for another account, never says whose), or email_refused"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts"),
))]
pub(crate) async fn add_email(
    State(s): State<AppState>,
    headers: HeaderMap,
    FullScopeCaller(who): FullScopeCaller,
    Json(req): Json<api::AddEmailRequest>,
) -> ApiResult<(StatusCode, Json<api::AccountEmail>)> {
    require_fresh(&s, &who, &headers).await?;
    s.access.add_email(&who, &req.address).await?;
    let address = pyn_core::account::normalize_email(&req.address)?;
    let added = s
        .access
        .list_emails(&who)
        .await?
        .into_iter()
        .find(|e| e.address == address)
        .ok_or(PynError::EmailNotFound)?;
    Ok((StatusCode::CREATED, Json(email_dto(added))))
}

#[utoipa::path(post, tag = "Account", summary = "Resend the verification of an email address", path = "/v1/me/emails/{address}/resend", params(("address" = String, Path, description = "an unverified address of the caller")), responses(
    (status = 202),
    (status = 404, body = api::ErrorBody, description = "email_not_found (not held, or already verified)"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts"),
))]
pub(crate) async fn resend_email(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Path(address): Path<String>,
) -> ApiResult<StatusCode> {
    s.access.resend_email(&who, &address).await?;
    Ok(StatusCode::ACCEPTED)
}

#[utoipa::path(put, tag = "Account", summary = "Make an email address primary", path = "/v1/me/emails/{address}/primary", params(("address" = String, Path, description = "a verified address of the caller")), responses(
    (status = 403, body = api::ErrorBody, description = "fresh_check_required: the account has a second factor"),
    (status = 204),
    (status = 404, body = api::ErrorBody, description = "email_not_found"),
    (status = 409, body = api::ErrorBody, description = "email_refused: the address is not verified"),
))]
pub(crate) async fn set_primary_email(
    State(s): State<AppState>,
    headers: HeaderMap,
    FullScopeCaller(who): FullScopeCaller,
    Path(address): Path<String>,
) -> ApiResult<StatusCode> {
    require_fresh(&s, &who, &headers).await?;
    s.access.set_primary_email(&who, &address).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(delete, tag = "Account", summary = "Remove an email address", path = "/v1/me/emails/{address}", params(("address" = String, Path, description = "an address of the caller")), responses(
    (status = 204),
    (status = 404, body = api::ErrorBody, description = "email_not_found"),
    (status = 409, body = api::ErrorBody, description = "email_refused: the last verified address, on a server that requires one"),
))]
pub(crate) async fn delete_email(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Path(address): Path<String>,
) -> ApiResult<StatusCode> {
    s.access.remove_email(&who, &address).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn commit_email_dto(c: pyn_core::CommitEmail) -> api::CommitEmail {
    api::CommitEmail {
        keep_private: c.keep_private(),
        address: c.address().to_string(),
        private_address: c.private_address,
        chosen: c.chosen,
    }
}

#[utoipa::path(get, tag = "Account", summary = "Get your commit email setting", path = "/v1/me/commit-email", responses(
    (status = 200, body = api::CommitEmail, description = "the email the server records on the caller's commits"),
))]
pub(crate) async fn get_commit_email(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
) -> ApiResult<Json<api::CommitEmail>> {
    Ok(Json(commit_email_dto(s.access.commit_email(&who).await?)))
}

#[utoipa::path(put, tag = "Account", summary = "Set your commit email", path = "/v1/me/commit-email", request_body = api::SetCommitEmailRequest, responses(
    (status = 200, body = api::CommitEmail, description = "the setting as it now stands"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: an address with keep_private, or not a valid address"),
    (status = 404, body = api::ErrorBody, description = "email_not_found: not an address of the caller (or no primary to default to)"),
    (status = 409, body = api::ErrorBody, description = "email_refused: the address is not verified"),
))]
pub(crate) async fn set_commit_email(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Json(req): Json<api::SetCommitEmailRequest>,
) -> ApiResult<Json<api::CommitEmail>> {
    let set = s
        .access
        .set_commit_email(&who, req.keep_private, req.address.as_deref())
        .await?;
    Ok(Json(commit_email_dto(set)))
}

fn comment_order_dto(o: CommentOrder) -> api::CommentOrder {
    match o {
        CommentOrder::OldestFirst => api::CommentOrder::OldestFirst,
        CommentOrder::NewestFirst => api::CommentOrder::NewestFirst,
    }
}

fn preferences_dto(p: Preferences) -> api::Preferences {
    api::Preferences {
        comment_order: comment_order_dto(p.comment_order),
    }
}

#[utoipa::path(get, tag = "Account", summary = "Get your preferences", path = "/v1/me/preferences", responses(
    (status = 200, body = api::Preferences, description = "the caller's preferences, defaults for those never set"),
))]
pub(crate) async fn get_preferences(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
) -> ApiResult<Json<api::Preferences>> {
    Ok(Json(preferences_dto(s.access.preferences(&who).await?)))
}

#[utoipa::path(patch, tag = "Account", summary = "Update your preferences", path = "/v1/me/preferences", request_body = api::UpdatePreferencesRequest, responses(
    (status = 200, body = api::Preferences, description = "the preferences as they now stand; absent fields kept"),
    (status = 422, body = api::ErrorBody, description = "invalid_request: an unknown preference or value"),
))]
pub(crate) async fn update_preferences(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Json(req): Json<api::UpdatePreferencesRequest>,
) -> ApiResult<Json<api::Preferences>> {
    let update = PreferencesUpdate {
        comment_order: req.comment_order.map(|o| match o {
            api::CommentOrder::OldestFirst => CommentOrder::OldestFirst,
            api::CommentOrder::NewestFirst => CommentOrder::NewestFirst,
        }),
    };
    Ok(Json(preferences_dto(
        s.access.update_preferences(&who, &update).await?,
    )))
}

#[utoipa::path(put, tag = "Account", summary = "Change your username", path = "/v1/me/username", request_body = api::RenameRequest, responses(
    (status = 200, body = api::Renamed, description = "renamed; the old name is free for anyone, and each repository's old address redirects until a live repository takes it"),
    (status = 400, body = api::ErrorBody, description = "invalid_request or reserved_name"),
    (status = 401, body = api::ErrorBody, description = "the password is wrong"),
    (status = 403, body = api::ErrorBody, description = "owner_frozen"),
    (status = 409, body = api::ErrorBody, description = "user_exists: a user or organization holds the name"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts"),
))]
pub(crate) async fn rename_account(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Json(req): Json<api::RenameRequest>,
) -> ApiResult<Json<api::Renamed>> {
    let done = s
        .access
        .rename_account(&who, &req.username, req.password.as_deref())
        .await?;
    Ok(Json(api::Renamed {
        old_name: done.old.to_string(),
        new_name: done.new.to_string(),
        repositories: done.repositories,
    }))
}

/// Adds `X-Pyn-Moved-To: owner/name` to a successful response for a repository address that only a rename keeps alive.
pub(crate) async fn moved_to_header(
    State(s): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let address = repo_address(request.uri().path());
    let mut response = next.run(request).await;
    if !response.status().is_success() {
        return response;
    }
    if let Some((owner, name)) = address
        && let Ok(Some(moved)) = s.repos.moved_to(&owner, &name).await
        && let Ok(value) = HeaderValue::from_str(&moved)
    {
        response.headers_mut().insert(api::MOVED_TO_HEADER, value);
    }
    response
}

fn repo_address(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/v1/repos/")?;
    let mut parts = rest.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    (!owner.is_empty() && !name.is_empty()).then(|| (owner.to_string(), name.to_string()))
}

/// A response item that names an account at a point in time and can carry that account's current name.
pub(crate) trait Named {
    fn written(&self) -> (UserId, chrono::DateTime<chrono::Utc>);
    fn set_current(&mut self, now: Option<String>);
    fn set_public(&mut self, who: Option<api::PublicIdentity>);
}

/// A response item for one account, named by `user`, that carries that account's public identity.
pub(crate) trait Identified {
    fn user(&self) -> UserId;
    fn set_identity(&mut self, who: Option<api::PublicIdentity>);
}

impl<T: Named> Named for &mut T {
    fn written(&self) -> (UserId, chrono::DateTime<chrono::Utc>) {
        (**self).written()
    }
    fn set_current(&mut self, now: Option<String>) {
        (**self).set_current(now);
    }
    fn set_public(&mut self, who: Option<api::PublicIdentity>) {
        (**self).set_public(who);
    }
}

impl<T: Identified> Identified for &mut T {
    fn user(&self) -> UserId {
        (**self).user()
    }
    fn set_identity(&mut self, who: Option<api::PublicIdentity>) {
        (**self).set_identity(who);
    }
}

impl Identified for api::RecentActivity {
    fn user(&self) -> UserId {
        UserId::new(self.actor.as_deref().unwrap_or_default())
    }
    fn set_identity(&mut self, who: Option<api::PublicIdentity>) {
        self.actor_public = who;
    }
}

impl Identified for api::Lock {
    fn user(&self) -> UserId {
        UserId::new(self.owner.as_deref().unwrap_or_default())
    }
    fn set_identity(&mut self, who: Option<api::PublicIdentity>) {
        self.identity = who;
    }
}

impl Identified for api::Member {
    fn user(&self) -> UserId {
        UserId::new(&self.user)
    }
    fn set_identity(&mut self, who: Option<api::PublicIdentity>) {
        self.identity = who;
    }
}

impl Identified for api::OrgMember {
    fn user(&self) -> UserId {
        UserId::new(&self.user)
    }
    fn set_identity(&mut self, who: Option<api::PublicIdentity>) {
        self.identity = who;
    }
}

impl Named for api::Revision {
    fn written(&self) -> (UserId, chrono::DateTime<chrono::Utc>) {
        (UserId::new(&self.author), self.created_at)
    }
    fn set_current(&mut self, now: Option<String>) {
        self.author_current = now;
    }
    fn set_public(&mut self, who: Option<api::PublicIdentity>) {
        self.author_public = who;
    }
}

impl Named for api::StrandedVersion {
    fn written(&self) -> (UserId, chrono::DateTime<chrono::Utc>) {
        (UserId::new(&self.author), self.created_at)
    }
    fn set_current(&mut self, now: Option<String>) {
        self.author_current = now;
    }
    fn set_public(&mut self, who: Option<api::PublicIdentity>) {
        self.author_public = who;
    }
}

impl Named for api::Commit {
    fn written(&self) -> (UserId, chrono::DateTime<chrono::Utc>) {
        (
            UserId::new(&self.author.name),
            self.authored_at.unwrap_or(self.created_at),
        )
    }
    fn set_current(&mut self, now: Option<String>) {
        self.author_current = now;
    }
    fn set_public(&mut self, who: Option<api::PublicIdentity>) {
        self.author_public = who;
    }
}

impl Named for api::ActivityEntry {
    fn written(&self) -> (UserId, chrono::DateTime<chrono::Utc>) {
        (
            UserId::new(self.actor.as_deref().unwrap_or_default()),
            self.at,
        )
    }
    fn set_current(&mut self, now: Option<String>) {
        self.actor_current = now;
    }
    fn set_public(&mut self, who: Option<api::PublicIdentity>) {
        self.actor_public = who;
    }
}

impl Named for api::RecentActivity {
    fn written(&self) -> (UserId, chrono::DateTime<chrono::Utc>) {
        (
            UserId::new(self.actor.as_deref().unwrap_or_default()),
            self.at,
        )
    }
    fn set_current(&mut self, now: Option<String>) {
        self.actor_current = now;
    }
    fn set_public(&mut self, who: Option<api::PublicIdentity>) {
        self.actor_public = who;
    }
}

impl Named for api::AuditEntry {
    fn written(&self) -> (UserId, chrono::DateTime<chrono::Utc>) {
        (UserId::new(&self.actor), self.at)
    }
    fn set_current(&mut self, now: Option<String>) {
        self.actor_current = now;
    }
    fn set_public(&mut self, who: Option<api::PublicIdentity>) {
        self.actor_public = who;
    }
}

pub(crate) fn public_identity(user: &UserId, profile: Profile) -> api::PublicIdentity {
    let p = crate::profile_api::profile_dto(user, profile, false);
    api::PublicIdentity {
        user: user.to_string(),
        display_name: p.display_name,
        avatar_url: p.avatar_url,
    }
}

/// The public identity of each account, one lookup per distinct name; `None` where no active account holds it.
pub(crate) async fn identities(
    s: &AppState,
    users: &[UserId],
) -> ApiResult<Vec<Option<api::PublicIdentity>>> {
    let mut distinct: Vec<UserId> = Vec::new();
    for u in users {
        if !distinct.contains(u) {
            distinct.push(u.clone());
        }
    }
    let found = s.access.public_profiles(&distinct).await?;
    let known: std::collections::HashMap<_, _> = distinct
        .into_iter()
        .zip(
            found
                .into_iter()
                .map(|f| f.map(|(user, profile)| public_identity(&user, profile))),
        )
        .collect();
    Ok(users
        .iter()
        .map(|u| known.get(u).cloned().flatten())
        .collect())
}

/// Fills the public identity of every item's account.
pub(crate) async fn annotate_identities<T: Identified>(
    s: &AppState,
    items: &mut [T],
) -> ApiResult<()> {
    let users: Vec<_> = items.iter().map(Identified::user).collect();
    for (item, who) in items.iter_mut().zip(identities(s, &users).await?) {
        item.set_identity(who);
    }
    Ok(())
}

/// For each author name and time, the renamed current name (decision #986) and the public identity of the account.
async fn resolve(
    s: &AppState,
    asked: &[(UserId, chrono::DateTime<chrono::Utc>)],
) -> ApiResult<Vec<(Option<String>, Option<api::PublicIdentity>)>> {
    let names = s.access.current_names(asked).await?;
    let users: Vec<_> = asked
        .iter()
        .zip(&names)
        .map(|((written, _), now)| now.clone().unwrap_or_else(|| written.clone()))
        .collect();
    let who = identities(s, &users).await?;
    Ok(names
        .into_iter()
        .map(|n| n.map(|n| n.to_string()))
        .zip(who)
        .collect())
}

/// Fills the current name and public identity on every item; the one resolver all history surfaces share.
pub(crate) async fn annotate<T: Named>(s: &AppState, items: &mut [T]) -> ApiResult<()> {
    let asked: Vec<_> = items.iter().map(Named::written).collect();
    for (item, (now, who)) in items.iter_mut().zip(resolve(s, &asked).await?) {
        item.set_current(now);
        item.set_public(who);
    }
    Ok(())
}

/// Like `annotate`, for revisions and the stranded versions they report.
pub(crate) async fn annotate_revisions(
    s: &AppState,
    revisions: &mut [api::Revision],
) -> ApiResult<()> {
    annotate(s, revisions).await?;
    for r in revisions.iter_mut().filter(|r| !r.stranded.is_empty()) {
        annotate(s, &mut r.stranded).await?;
    }
    Ok(())
}

/// Like `annotate_revisions`, for commits and the revisions inside them.
pub(crate) async fn annotate_commits(s: &AppState, commits: &mut [api::Commit]) -> ApiResult<()> {
    annotate(s, commits).await?;
    for c in commits.iter_mut() {
        annotate_revisions(s, &mut c.revisions).await?;
    }
    Ok(())
}

/// Like `annotate`, for each tree entry's last change and lock holder.
pub(crate) async fn annotate_tree(
    s: &AppState,
    viewer: &Principal,
    entries: &mut [api::TreeEntry],
) -> ApiResult<()> {
    let asked: Vec<_> = entries
        .iter()
        .filter_map(|e| e.last_change.as_ref())
        .map(Named::written)
        .collect();
    let mut found = resolve(s, &asked).await?.into_iter();
    for r in entries.iter_mut().filter_map(|e| e.last_change.as_mut()) {
        let (now, who) = found.next().unwrap_or_default();
        r.set_current(now);
        r.set_public(who);
    }
    annotate_held(
        s,
        viewer,
        entries.iter_mut().filter_map(|e| e.lock.as_mut()),
    )
    .await
}

/// Fills the public identity of each lock holder for a member; an outsider sees only that the path is locked. Every
/// response carrying a lock goes through here.
pub(crate) async fn annotate_held<'a>(
    s: &AppState,
    viewer: &Principal,
    locks: impl Iterator<Item = &'a mut api::Lock>,
) -> ApiResult<()> {
    annotate_held_each(s, locks.map(|l| (l, viewer.outsider))).await
}

/// Like `annotate_held`, for locks of several repositories, each paired with whether the caller is an outsider there.
pub(crate) async fn annotate_held_each<'a>(
    s: &AppState,
    locks: impl Iterator<Item = (&'a mut api::Lock, bool)>,
) -> ApiResult<()> {
    let mut shown = Vec::new();
    for (l, outsider) in locks {
        if outsider {
            l.hide_people();
        } else {
            shown.push(l);
        }
    }
    let users: Vec<_> = shown.iter().map(|l| l.user()).collect();
    for (l, who) in shown.into_iter().zip(identities(s, &users).await?) {
        l.set_identity(who);
    }
    Ok(())
}

/// Fills each actor's current name and identity for a member; an outsider sees what happened but not who did it.
pub(crate) async fn annotate_activity(
    s: &AppState,
    viewer: &Principal,
    entries: &mut [api::ActivityEntry],
) -> ApiResult<()> {
    if viewer.outsider {
        entries.iter_mut().for_each(Hide::hide_people);
        return Ok(());
    }
    annotate(s, entries).await
}
