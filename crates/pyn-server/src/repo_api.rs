//! Repository registry and the repository-scoped access endpoints (members, roles, invitations).

use std::str::FromStr;

use crate::extract::{Path, Query};
use crate::json::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chrono::Duration;
use pyn_core::{
    AccountStatus, GrantLevel, GrantNeed, Identity, InviteId, InviteRecord, MAX_INVITE_HOURS,
    OwnerProfile, Permission, PynError, ReadOnlySource, RepoAbout, RepoFacts, RepoRecord,
    RepoSettings, RepoUpdate, Role, TokenResource, UserId, WatchLevel,
};
use pyn_proto as api;
use serde::Deserialize;

use crate::access_api::names;
use crate::caller::{
    AnyCaller, FullScopeCaller, NamespaceCaller, OptionalCaller, RepoCaller, RepoReader,
};
use crate::{ApiResult, AppState, FileContent, RepoAddress};

pub(crate) fn visibility_dto(v: pyn_core::Visibility) -> api::Visibility {
    match v {
        pyn_core::Visibility::Public => api::Visibility::Public,
        pyn_core::Visibility::Private => api::Visibility::Private,
    }
}

fn visibility_from(v: api::Visibility) -> pyn_core::Visibility {
    match v {
        api::Visibility::Public => pyn_core::Visibility::Public,
        api::Visibility::Private => pyn_core::Visibility::Private,
    }
}

fn links_from(links: Vec<api::RepoLink>) -> Vec<pyn_core::RepoLink> {
    links
        .into_iter()
        .map(|l| pyn_core::RepoLink {
            name: l.name,
            url: l.url,
        })
        .collect()
}

pub(crate) async fn repo_info(
    s: &AppState,
    r: RepoRecord,
    role: Option<Role>,
    who: Option<&Identity>,
) -> ApiResult<api::RepoInfo> {
    repo_infos(s, vec![(r, role)], who)
        .await?
        .pop()
        .ok_or_else(|| PynError::Storage("a repository has no listing entry".into()).into())
}

/// The infos of a listing, in its order, reading what the repositories share once for the whole list.
pub(crate) async fn repo_infos(
    s: &AppState,
    found: Vec<(RepoRecord, Option<Role>)>,
    who: Option<&Identity>,
) -> ApiResult<Vec<api::RepoInfo>> {
    let (records, roles): (Vec<_>, Vec<_>) = found.into_iter().unzip();
    let owners: Vec<UserId> = records.iter().map(|r| r.owner.clone()).collect();
    let identities = owner_identities(s, &owners).await?;
    let facts = s.repos.facts(&records, who).await?;
    Ok(records
        .into_iter()
        .zip(roles)
        .zip(identities.into_iter().zip(facts))
        .map(|((record, role), (identity, facts))| info(record, role, facts, identity))
        .collect())
}

/// The public identity of each owner, one read per distinct name: an active user's as a stranger sees it (a hidden
/// display name or avatar is null), an organization's avatar; `None` for any other account.
async fn owner_identities(
    s: &AppState,
    owners: &[UserId],
) -> ApiResult<Vec<Option<api::PublicIdentity>>> {
    let mut distinct: Vec<UserId> = Vec::new();
    for o in owners {
        if !distinct.contains(o) {
            distinct.push(o.clone());
        }
    }
    let found = s.access.owner_profiles(&distinct).await?;
    let known: std::collections::HashMap<UserId, Option<api::PublicIdentity>> = distinct
        .into_iter()
        .zip(found)
        .map(|(owner, profile)| {
            let identity = profile.map(|p| match p {
                OwnerProfile::User(p) => {
                    let p = crate::profile_api::profile_dto(&owner, p, false);
                    api::PublicIdentity {
                        user: owner.to_string(),
                        display_name: p.display_name,
                        avatar_url: p.avatar_url,
                    }
                }
                OwnerProfile::Org(p) => api::PublicIdentity {
                    user: owner.to_string(),
                    display_name: None,
                    avatar_url: crate::profile_api::org_avatar_url(&owner, p.avatar.as_ref()),
                },
            });
            (owner, identity)
        })
        .collect();
    Ok(owners
        .iter()
        .map(|o| known.get(o).cloned().flatten())
        .collect())
}

fn info(
    r: RepoRecord,
    role: Option<Role>,
    facts: RepoFacts,
    owner_identity: Option<api::PublicIdentity>,
) -> api::RepoInfo {
    let RepoFacts {
        default_branch,
        owner_id,
        lock_limit: limit,
        read_only,
        code,
        stars,
        watch,
        fork_of,
        fork_count,
    } = facts;
    let fork_of = fork_of.map(|src| api::RepoRef {
        owner: src.owner.to_string(),
        name: src.name,
    });
    let languages: Vec<api::LanguageShare> = code
        .languages
        .iter()
        .map(|l| api::LanguageShare {
            name: l.name.clone(),
            bytes: l.bytes,
        })
        .collect();
    let icon_url = icon_url(&r);
    api::RepoInfo {
        id: r.id.to_string(),
        owner_id: owner_id.to_string(),
        owner: r.owner.to_string(),
        owner_identity,
        name: r.name,
        default_branch,
        description: r.about.description,
        links: r
            .about
            .links
            .into_iter()
            .map(|l| api::RepoLink {
                name: l.name,
                url: l.url,
            })
            .collect(),
        topics: r.about.topics,
        icon_url,
        language: languages.first().map(|l| l.name.clone()),
        languages,
        updated_at: code.updated_at,
        fork_of,
        fork_count,
        restriction: r.restriction.map(crate::freeze_api::restriction_dto),
        allow_private_forks: r.settings.allow_private_forks,
        visibility: visibility_dto(r.visibility),
        lease_hours: r.settings.lease_hours,
        max_locks_per_user: limit.max,
        max_locks_per_user_setting: r.settings.max_locks,
        max_locks_set_by_policy: limit.from_policy,
        max_lease_hours: limit.max_lease_hours,
        exclusive_read_only: read_only.enabled,
        exclusive_read_only_source: match read_only.source {
            ReadOnlySource::Repository => api::ReadOnlySource::Repository,
            ReadOnlySource::Organization => api::ReadOnlySource::Organization,
            ReadOnlySource::Default => api::ReadOnlySource::Default,
        },
        created_at: r.created_at,
        star_count: stars.count,
        starred: stars.starred,
        role: role.map(|r| r.to_string()),
        watching: watch.level.map(watch_level_dto),
        watcher_count: watch.watchers,
    }
}

/// The icon address of a repository, carrying the start of the image's hash so a new image is a new URL.
fn icon_url(r: &RepoRecord) -> Option<String> {
    let icon = r.about.icon.as_ref()?;
    Some(format!(
        "/v1/repos/{}/{}/icon?v={}",
        r.owner,
        r.name,
        crate::content_type::short_hex(&icon.content)
    ))
}

fn watch_level_dto(l: WatchLevel) -> api::WatchLevel {
    match l {
        WatchLevel::All => api::WatchLevel::All,
        WatchLevel::Locks => api::WatchLevel::Locks,
        WatchLevel::Ignore => api::WatchLevel::Ignore,
    }
}

fn watch_level_from(l: api::WatchLevel) -> WatchLevel {
    match l {
        api::WatchLevel::All => WatchLevel::All,
        api::WatchLevel::Locks => WatchLevel::Locks,
        api::WatchLevel::Ignore => WatchLevel::Ignore,
    }
}

/// What a repository listing holds besides the repositories the caller has a role in.
#[derive(Clone, Copy, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RepoInclude {
    Public,
}

#[derive(Deserialize)]
pub(crate) struct ListReposQuery {
    owner: Option<String>,
    include: Option<RepoInclude>,
    q: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

#[utoipa::path(get, tag = "Repositories", summary = "List repositories you can access", path = "/v1/repos",
    params(("owner" = Option<String>, Query, description = "only this owner's repositories"),
           ("include" = inline(Option<RepoInclude>), Query, description = "`public`, which needs `owner`: also list that owner's public repositories, with a null `role` where the caller has none"),
           ("q" = Option<String>, Query, description = "only repositories whose `owner/name` contains this text, case-insensitively (at most 64 characters); not with `include`"),
           ("after" = Option<String>, Query, description = "return repositories after this `owner/name`"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::RepoPage, description = "the repositories the caller has a role in; public repositories without a role are listed only with `include=public`"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a malformed `after`, an unknown `include`, `include` without `owner` or with `q`, or a `q` over 64 characters"),
              (status = 401, body = api::ErrorBody)))]
pub(crate) async fn list_repos(
    State(s): State<AppState>,
    AnyCaller(who): AnyCaller,
    Query(q): Query<ListReposQuery>,
) -> ApiResult<Json<api::RepoPage>> {
    let owner = q.owner.map(crate::owner_path::typed_owner);
    let after = q.after.as_deref();
    let limit = crate::page_size(q.limit);
    let (found, next_after) = match (q.include, owner) {
        (Some(_), _) if q.q.as_deref().is_some_and(|t| !t.trim().is_empty()) => {
            return Err(
                PynError::InvalidRequest("`q` does not combine with `include`".into()).into(),
            );
        }
        (None, owner) => {
            s.repos
                .list(&who, owner.as_ref(), q.q.as_deref(), after, limit)
                .await?
        }
        (Some(RepoInclude::Public), Some(owner)) => {
            s.repos
                .visible_page(&owner, Some(&who), after, limit)
                .await?
        }
        (Some(RepoInclude::Public), None) => {
            return Err(PynError::InvalidRequest("`include` needs `owner`".into()).into());
        }
    };
    let repos = repo_infos(&s, found, Some(&who)).await?;
    Ok(Json(api::RepoPage { repos, next_after }))
}

#[derive(Deserialize)]
pub(crate) struct ExploreQuery {
    after: Option<String>,
    limit: Option<usize>,
}

/// Explore public repositories
///
/// Works without credentials; private repositories never appear.
#[utoipa::path(get, tag = "Repositories", path = "/v1/explore/repos",
    params(("after" = Option<String>, Query, description = "return repositories after this `owner/name`"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::RepoPage, description = "public repositories; `role` is the caller's, if they have one (a scoped token has none outside its repositories)"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a malformed `after`"),
              (status = 401, body = api::ErrorBody, description = "credentials were sent but are not valid")))]
pub(crate) async fn explore_repos(
    State(s): State<AppState>,
    OptionalCaller(who): OptionalCaller,
    Query(q): Query<ExploreQuery>,
) -> ApiResult<Json<api::RepoPage>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let (found, next_after) = s
        .repos
        .list_public(who.as_ref(), q.after.as_deref(), limit)
        .await?;
    let repos = repo_infos(&s, found, who.as_ref()).await?;
    Ok(Json(api::RepoPage { repos, next_after }))
}

#[derive(Deserialize)]
pub(crate) struct PageQuery {
    pub(crate) after: Option<String>,
    pub(crate) limit: Option<usize>,
}

#[utoipa::path(get, tag = "Locks", summary = "List the locks you hold", path = "/v1/me/locks",
    params(("after" = Option<String>, Query, description = "return locks after this `owner/name/path`"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::MyLockPage, description = "live locks in repositories the caller can read (a scoped token: only its repositories; an agent token: only its own locks), ordered by repository then path"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a malformed `after`"),
              (status = 401, body = api::ErrorBody)))]
pub(crate) async fn my_locks(
    State(s): State<AppState>,
    AnyCaller(who): AnyCaller,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<api::MyLockPage>> {
    let (found, next_after) = s
        .repos
        .locks_of(&who, q.after.as_deref(), crate::page_size(q.limit))
        .await?;
    let viewer = who.claimant();
    let locks = found
        .into_iter()
        .map(|(r, l)| api::MyLock {
            yours: viewer.yours(&l),
            agent: viewer.agent_of(&l).map(crate::agent_dto),
            owner: r.owner.to_string(),
            name: r.name,
            path: l.path.to_string(),
            acquired_at: l.acquired_at,
            expires_at: l.expires_at,
        })
        .collect();
    Ok(Json(api::MyLockPage { locks, next_after }))
}

#[utoipa::path(get, tag = "Locks", summary = "Count the locks you hold", path = "/v1/me/locks/summary",
    responses((status = 200, body = api::MyLockSummary, description = "how many locks `GET /v1/me/locks` lists in all, and how many of those leases end within the server's `lock.expiring` lead, with the lead in minutes; `expiring_within_hour` is deprecated"),
              (status = 401, body = api::ErrorBody)))]
pub(crate) async fn my_lock_summary(
    State(s): State<AppState>,
    AnyCaller(who): AnyCaller,
) -> ApiResult<Json<api::MyLockSummary>> {
    let counts = s
        .repos
        .lock_counts_of(&who, chrono::Duration::hours(1))
        .await?;
    Ok(Json(api::MyLockSummary {
        held: counts.held,
        expiring_within_hour: counts.ending_within,
        expiring_soon: counts.expiring_soon,
        expiring_lead_minutes: u32::try_from(s.repos.lock_expiring_lead().num_minutes())
            .unwrap_or(u32::MAX),
    }))
}

#[utoipa::path(post, tag = "Repositories", summary = "Create a repository", path = "/v1/repos", request_body = api::CreateRepoRequest, responses(
    (status = 201, body = api::RepoInfo, description = "the caller becomes its admin"),
    (status = 400, body = api::ErrorBody, description = "invalid_repo_name, invalid_branch_name or invalid_request (a lease or lock limit out of range, a description or link that does not validate, import_policy without starter_policy false) or invalid_rules (import_policy does not parse)"),
    (status = 403, body = api::ErrorBody, description = "not_namespace_owner; in an organization not_org_member or repo_create_forbidden (the policy refuses that visibility); or a token without manage_roles or limited to repositories"),
    (status = 409, body = api::ErrorBody, description = "repo_exists, or org_deleting: the organization is being deleted"),
))]
pub(crate) async fn create_repo(
    State(s): State<AppState>,
    NamespaceCaller(who): NamespaceCaller,
    Json(req): Json<api::CreateRepoRequest>,
) -> ApiResult<(StatusCode, Json<api::RepoInfo>)> {
    let owner = req
        .owner
        .map_or_else(|| who.user.clone(), crate::owner_path::typed_owner);
    let settings = (req.lease_hours.is_some()
        || req.max_locks_per_user.is_some()
        || req.allow_private_forks.is_some())
    .then(|| {
        let defaults = RepoSettings::default();
        RepoSettings {
            lease_hours: req.lease_hours.unwrap_or(defaults.lease_hours),
            max_locks: req.max_locks_per_user,
            allow_private_forks: req.allow_private_forks.unwrap_or_default(),
        }
    });
    let starter = req
        .starter_policy
        .unwrap_or(true)
        .then_some(match req.starter_default {
            Some(api::Mode::Exclusive) => pyn_core::Mode::Exclusive,
            _ => pyn_core::Mode::Shared,
        });
    let record = s
        .repos
        .create_with_starter(
            &who,
            &owner,
            &req.name,
            req.visibility.map(visibility_from),
            settings,
            starter,
            RepoAbout {
                description: req.description,
                links: req.links.map(links_from).unwrap_or_default(),
                topics: req.topics.unwrap_or_default(),
                icon: None,
            },
            req.default_branch.as_deref(),
            req.import_policy,
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(repo_info(&s, record, Some(Role::Admin), Some(&who)).await?),
    ))
}

/// Get a repository
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Repositories", path = "/v1/repos/{owner}/{name}", params(RepoAddress), responses(
    (status = 200, body = api::RepoInfo),
    (status = 404, body = api::ErrorBody, description = "repo_not_found"),
))]
pub(crate) async fn get_repo(
    State(s): State<AppState>,
    RepoReader {
        identity: who,
        repo: open,
        ..
    }: RepoReader,
) -> ApiResult<Json<api::RepoInfo>> {
    let role = s.access.role_for(&open.record.id, who.as_ref()).await?;
    Ok(Json(repo_info(&s, open.record, role, who.as_ref()).await?))
}

#[utoipa::path(patch, tag = "Repositories", summary = "Update a repository's name, visibility or settings", path = "/v1/repos/{owner}/{name}", params(RepoAddress), request_body = api::UpdateRepoRequest, responses(
    (status = 200, body = api::RepoInfo),
    (status = 400, body = api::ErrorBody, description = "invalid_request, including a lock limit change while the policy file sets one and a description or link that does not validate, or invalid_branch_name"),
    (status = 403, body = api::ErrorBody, description = "only the owner, with admin rights in the repository"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found, or branch_not_found for default_branch"),
    (status = 409, body = api::ErrorBody, description = "repo_exists, default_branch_policy_differs: making that branch the default would change the policy a branch reads, or policy_changed: a branch moved while a default branch change was checked (send it again)"),
))]
pub(crate) async fn update_repo(
    State(s): State<AppState>,
    RepoCaller {
        identity: who,
        repo: open,
        ..
    }: RepoCaller,
    Json(req): Json<api::UpdateRepoRequest>,
) -> ApiResult<Json<api::RepoInfo>> {
    if req.name.is_some() || req.visibility.is_some() {
        who.refuse_agent()?;
    }
    let update = RepoUpdate {
        name: req.name,
        visibility: req.visibility.map(visibility_from),
        settings: (req.lease_hours.is_some()
            || req.max_locks_per_user.is_some()
            || req.allow_private_forks.is_some())
        .then(|| {
            let current = open.record.settings;
            RepoSettings {
                lease_hours: req.lease_hours.unwrap_or(current.lease_hours),
                max_locks: req.max_locks_per_user.unwrap_or(current.max_locks),
                allow_private_forks: req
                    .allow_private_forks
                    .unwrap_or(current.allow_private_forks),
            }
        }),
        description: req.description,
        links: req.links.map(links_from),
        topics: req.topics,
        default_branch: req.default_branch,
        ..RepoUpdate::default()
    };
    let record = s.repos.update(&who, &open.record, update).await?;
    let role = s.access.role_in(&record.id, &who.user).await?;
    Ok(Json(repo_info(&s, record, role, Some(&who)).await?))
}

#[utoipa::path(put, tag = "Repositories", summary = "Upload a repository's icon", path = "/v1/repos/{owner}/{name}/icon", params(RepoAddress),
    request_body(content = inline(FileContent), content_type = "image/png", description = "the image bytes (png, jpeg or webp, at most 1 MiB); the type is judged from the bytes, not the `Content-Type` header; what is stored is the picture encoded again, without its metadata"),
    responses((status = 200, body = api::RepoInfo, description = "the repository with the new `icon_url`"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: an empty body"),
              (status = 403, body = api::ErrorBody, description = "only the owner, with admin rights in the repository"),
              (status = 404, body = api::ErrorBody, description = "repo_not_found"),
              (status = 409, body = api::ErrorBody, description = "owner_frozen"),
              (status = 413, body = api::ErrorBody, description = "object_too_large: over 1 MiB"),
              (status = 415, body = api::ErrorBody, description = "unsupported_image: not a png, jpeg or webp that can be decoded, or over 4096 pixels a side or 64 MiB decoded"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: too many icon changes in an hour")))]
pub(crate) async fn put_icon(
    State(s): State<AppState>,
    headers: HeaderMap,
    RepoCaller {
        identity: who,
        repo: open,
        ..
    }: RepoCaller,
    body: Body,
) -> ApiResult<Json<api::RepoInfo>> {
    let bytes = crate::profile_api::avatar_bytes(&headers, body).await?;
    let record = s.repos.set_icon(&who, &open.record, Some(bytes)).await?;
    edited_info(&s, record, &who).await
}

#[utoipa::path(delete, tag = "Repositories", summary = "Remove a repository's icon", path = "/v1/repos/{owner}/{name}/icon", params(RepoAddress),
    responses((status = 200, body = api::RepoInfo, description = "the repository without an icon; removing none is not an error"),
              (status = 403, body = api::ErrorBody, description = "only the owner, with admin rights in the repository"),
              (status = 404, body = api::ErrorBody, description = "repo_not_found"),
              (status = 409, body = api::ErrorBody, description = "owner_frozen"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: too many icon changes in an hour")))]
pub(crate) async fn delete_icon(
    State(s): State<AppState>,
    RepoCaller {
        identity: who,
        repo: open,
        ..
    }: RepoCaller,
) -> ApiResult<Json<api::RepoInfo>> {
    let record = s.repos.set_icon(&who, &open.record, None).await?;
    edited_info(&s, record, &who).await
}

#[utoipa::path(get, tag = "Repositories", summary = "Get a repository's icon", path = "/v1/repos/{owner}/{name}/icon",
    params(RepoAddress,
           ("v" = Option<String>, Query, description = "the version from `icon_url`; it only keeps caches of different images apart, and every response must be revalidated")),
    responses((status = 200, content_type = "image/png", body = inline(FileContent), description = "the image, as `image/png`, `image/jpeg` or `image/webp` according to its bytes; readable by whoever can read the repository, with an `ETag` and `Cache-Control`"),
              (status = 304, description = "`If-None-Match` matches the current image"),
              (status = 404, body = api::ErrorBody, description = "repo_not_found, or icon_not_found when the repository has none")))]
pub(crate) async fn get_icon(
    State(s): State<AppState>,
    headers: HeaderMap,
    RepoReader { repo: open, .. }: RepoReader,
) -> ApiResult<Response> {
    let (icon, bytes) = s.repos.icon(&open.record).await?;
    Ok(crate::profile_api::avatar_response(&headers, &icon, bytes))
}

/// The edited repository as its editor sees it.
async fn edited_info(
    s: &AppState,
    record: RepoRecord,
    who: &Identity,
) -> ApiResult<Json<api::RepoInfo>> {
    let role = s.access.role_in(&record.id, &who.user).await?;
    Ok(Json(repo_info(s, record, role, Some(who)).await?))
}

#[utoipa::path(delete, tag = "Repositories", summary = "Delete a repository", path = "/v1/repos/{owner}/{name}", params(RepoAddress), responses(
    (status = 204, description = "removes the repository's files, history, locks and access; its audit log is kept"),
    (status = 403, body = api::ErrorBody, description = "only the owner, with admin rights in the repository"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found"),
    (status = 503, body = api::ErrorBody, description = "server_busy: a long write to the repository or an account rename holds the deletion up; nothing changed; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn delete_repo(
    State(s): State<AppState>,
    RepoCaller {
        identity: who,
        repo: open,
        ..
    }: RepoCaller,
) -> ApiResult<StatusCode> {
    s.repos.delete(&who, &open.record).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(post, tag = "Repositories", summary = "Fork a repository", path = "/v1/repos/{owner}/{name}/forks", params(RepoAddress), request_body = api::ForkRepoRequest, responses(
    (status = 201, body = api::RepoInfo, description = "the fork, with the source's visibility, history (only the default branch's unless default_branch_only is false) and policy and no locks; the caller becomes its admin"),
    (status = 400, body = api::ErrorBody, description = "invalid_repo_name"),
    (status = 403, body = api::ErrorBody, description = "fork_forbidden: a private source that does not allow forks; not_namespace_owner, not_org_member or repo_create_forbidden for the target owner; or a token without manage_roles, without contents:read for a private source, or limited to repositories"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found: no such repository, or one the caller cannot read"),
    (status = 409, body = api::ErrorBody, description = "repo_exists, repo_limit_reached, fork_limit_reached, storage_limit_reached (what the fork copies counts in full against the target owner), or org_deleting"),
))]
pub(crate) async fn fork_repo(
    State(s): State<AppState>,
    NamespaceCaller(who): NamespaceCaller,
    Path((owner, name)): Path<(String, String)>,
    Json(req): Json<api::ForkRepoRequest>,
) -> ApiResult<(StatusCode, Json<api::RepoInfo>)> {
    let target = req
        .owner
        .map_or_else(|| who.user.clone(), crate::owner_path::typed_owner);
    let record = s
        .repos
        .fork(
            &who,
            &owner,
            &name,
            &target,
            req.name.as_deref(),
            req.default_branch_only.unwrap_or(true),
        )
        .await?;
    let role = s.access.role_in(&record.id, &who.user).await?;
    Ok((
        StatusCode::CREATED,
        Json(repo_info(&s, record, role, Some(&who)).await?),
    ))
}

#[utoipa::path(get, tag = "Repositories", summary = "List a repository's forks", path = "/v1/repos/{owner}/{name}/forks",
    params(RepoAddress,
           ("after" = Option<String>, Query, description = "return forks after this `owner/name`"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses(
    (status = 200, body = api::RepoPage, description = "the forks of the repository the caller may see, ordered by owner then name"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: a malformed `after`"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found"),
))]
pub(crate) async fn list_forks(
    State(s): State<AppState>,
    RepoReader {
        identity: who,
        repo: open,
        ..
    }: RepoReader,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<api::RepoPage>> {
    let (found, next_after) = s
        .repos
        .forks_visible(
            &open.record,
            who.as_ref(),
            q.after.as_deref(),
            crate::page_size(q.limit),
        )
        .await?;
    let repos = repo_infos(&s, found, who.as_ref()).await?;
    Ok(Json(api::RepoPage { repos, next_after }))
}

fn star_dto(s: pyn_core::StarState) -> api::StarState {
    api::StarState {
        starred: s.starred,
        count: s.count,
    }
}

#[utoipa::path(get, tag = "Repositories", summary = "Get a repository's star state", path = "/v1/repos/{owner}/{name}/star", params(RepoAddress), responses(
    (status = 200, body = api::StarState, description = "whether the caller starred the repository, and how many accounts did"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found: no such repository, or one the caller cannot read"),
))]
pub(crate) async fn get_star(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<api::StarState>> {
    let (open, _) = s.repos.open_visible(&owner, &name, Some(&who)).await?;
    let state = s.repos.star_state(&open.record, Some(&who.user)).await?;
    Ok(Json(star_dto(state)))
}

#[utoipa::path(put, tag = "Repositories", summary = "Star a repository", path = "/v1/repos/{owner}/{name}/star", params(RepoAddress), responses(
    (status = 200, body = api::StarState, description = "starred; starring again changes nothing"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found: no such repository, or one the caller cannot read"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts: too many stars and unstars in an hour"),
))]
pub(crate) async fn put_star(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<api::StarState>> {
    let (_, state) = s.repos.set_star(&who, &owner, &name, true).await?;
    Ok(Json(star_dto(state)))
}

#[utoipa::path(delete, tag = "Repositories", summary = "Unstar a repository", path = "/v1/repos/{owner}/{name}/star", params(RepoAddress), responses(
    (status = 200, body = api::StarState, description = "unstarred; removing a star that is not there changes nothing"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found: no such repository, or one the caller cannot read"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts: too many stars and unstars in an hour"),
))]
pub(crate) async fn delete_star(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<api::StarState>> {
    let (_, state) = s.repos.set_star(&who, &owner, &name, false).await?;
    Ok(Json(star_dto(state)))
}

fn watch_dto(s: pyn_core::WatchState) -> api::WatchState {
    api::WatchState {
        level: s.level.map(watch_level_dto),
        watchers: s.watchers,
    }
}

#[utoipa::path(get, tag = "Repositories", summary = "Get your watch setting for a repository", path = "/v1/repos/{owner}/{name}/watch", params(RepoAddress), responses(
    (status = 200, body = api::WatchState, description = "the caller's watch level (null when they chose none) and how many accounts watch the repository"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found: no such repository, or one the caller cannot read"),
))]
pub(crate) async fn get_watch(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<api::WatchState>> {
    let (open, _) = s.repos.open_visible(&owner, &name, Some(&who)).await?;
    let state = s.repos.watch_state(&open.record, Some(&who.user)).await?;
    Ok(Json(watch_dto(state)))
}

#[utoipa::path(put, tag = "Repositories", summary = "Watch a repository", path = "/v1/repos/{owner}/{name}/watch", params(RepoAddress), request_body = api::SetWatchRequest, responses(
    (status = 200, body = api::WatchState, description = "the level is set, replacing an earlier one; setting the same level again changes nothing"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found: no such repository, or one the caller cannot read"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts: too many watch changes in an hour"),
))]
pub(crate) async fn put_watch(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Path((owner, name)): Path<(String, String)>,
    Json(req): Json<api::SetWatchRequest>,
) -> ApiResult<Json<api::WatchState>> {
    let level = Some(watch_level_from(req.level));
    let (_, state) = s.repos.set_watch(&who, &owner, &name, level).await?;
    Ok(Json(watch_dto(state)))
}

#[utoipa::path(delete, tag = "Repositories", summary = "Stop watching a repository", path = "/v1/repos/{owner}/{name}/watch", params(RepoAddress), responses(
    (status = 200, body = api::WatchState, description = "the caller's level is removed (they watch nothing, the default); removing a level that is not there changes nothing"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found: no such repository, or one the caller cannot read"),
    (status = 429, body = api::ErrorBody, description = "too_many_attempts: too many watch changes in an hour"),
))]
pub(crate) async fn delete_watch(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Json<api::WatchState>> {
    let (_, state) = s.repos.set_watch(&who, &owner, &name, None).await?;
    Ok(Json(watch_dto(state)))
}

#[derive(Deserialize)]
pub(crate) struct NewestFirstQuery {
    pub(crate) before: Option<String>,
    pub(crate) limit: Option<usize>,
}

#[utoipa::path(get, tag = "Repositories", summary = "List the repositories you watch", path = "/v1/me/watching",
    params(("before" = Option<String>, Query, description = "the previous page's `next_before`; omit for the first page"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::WatchedRepoPage, description = "the repositories the caller watches (an ignored one included) that they can still read, most recently changed first; one they lost access to is left out until access returns"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a malformed `before`"),
              (status = 401, body = api::ErrorBody)))]
pub(crate) async fn list_watching(
    State(s): State<AppState>,
    FullScopeCaller(who): FullScopeCaller,
    Query(q): Query<NewestFirstQuery>,
) -> ApiResult<Json<api::WatchedRepoPage>> {
    let (found, next_before) = s
        .repos
        .watched_by(&who, q.before.as_deref(), crate::page_size(q.limit))
        .await?;
    let (found, watches): (Vec<_>, Vec<_>) = found
        .into_iter()
        .map(|(record, role, level, updated_at)| ((record, role), (level, updated_at)))
        .unzip();
    let infos = repo_infos(&s, found, Some(&who)).await?;
    let repos = infos
        .into_iter()
        .zip(watches)
        .map(|(repo, (level, updated_at))| api::WatchedRepo {
            level: watch_level_dto(level),
            updated_at,
            repo,
        })
        .collect();
    Ok(Json(api::WatchedRepoPage { repos, next_before }))
}

#[utoipa::path(get, tag = "Repository access", summary = "Get your permissions in a repository", path = "/v1/repos/{owner}/{name}/me", params(RepoAddress), responses(
    (status = 200, body = api::Me),
    (status = 404, body = api::ErrorBody, description = "repo_not_found"),
))]
pub(crate) async fn repo_me(
    State(s): State<AppState>,
    caller: RepoCaller,
) -> ApiResult<Json<api::Me>> {
    let delete_reach = GrantNeed::new(TokenResource::Administration, GrantLevel::Write);
    let can_delete = caller.require(delete_reach).is_ok()
        && s.repos
            .may_delete(&caller.identity, &caller.repo.record)
            .await?;
    let who = caller.principal;
    Ok(Json(api::Me {
        user_id: s.access.account_id(&who.user).await?.to_string(),
        user: who.user.to_string(),
        permissions: names(&who.permissions),
        can_delete,
        outsider: who.outsider,
    }))
}

fn parse_permissions(
    names: &[String],
) -> Result<std::collections::BTreeSet<Permission>, pyn_core::PynError> {
    names.iter().map(|n| Permission::from_str(n)).collect()
}

#[utoipa::path(get, tag = "Repository access", summary = "List the permissions of each role", path = "/v1/repos/{owner}/{name}/roles", params(RepoAddress),
    responses((status = 200, body = Vec<api::RoleGrant>),
              (status = 403, body = api::ErrorBody, description = "not_repo_member: the caller holds no role in the repository"),
              (status = 404, body = api::ErrorBody, description = "repo_not_found")))]
pub(crate) async fn list_roles(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
) -> ApiResult<Json<Vec<api::RoleGrant>>> {
    let defs = s
        .access
        .role_definitions(&who, &repo.record.id, &repo.record.address())
        .await?;
    let grants = Role::ALL
        .into_iter()
        .map(|role| api::RoleGrant {
            role: role.to_string(),
            permissions: names(defs.get(role)),
        })
        .collect();
    Ok(Json(grants))
}

#[utoipa::path(put, tag = "Repository access", summary = "Set the permissions of a role", path = "/v1/repos/{owner}/{name}/roles/{role}",
    params(RepoAddress, ("role" = String, Path, description = "the role's name")), request_body = api::SetRoleRequest, responses(
    (status = 204),
    (status = 403, body = api::ErrorBody, description = "needs manage_roles and, unless exempt from the rank check, every permission the role holds or gains"),
    (status = 409, body = api::ErrorBody, description = "role_changed: the role changed while the edit was checked"),
))]
pub(crate) async fn set_role(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Path((_, _, role)): Path<(String, String, String)>,
    Json(req): Json<api::SetRoleRequest>,
) -> ApiResult<StatusCode> {
    let permissions = parse_permissions(&req.permissions)?;
    s.access
        .set_role_permissions(&who, &repo.record.id, Role::from_str(&role)?, permissions)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, tag = "Repository access", summary = "List who has access to a repository", path = "/v1/repos/{owner}/{name}/members", operation_id = "repo_list_members",
    params(RepoAddress,
           ("after" = Option<String>, Query, description = "return members after this user name"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::MemberPage, description = "everyone with access, one row each: the effective role and its source (direct, team or org_owner); needs manage_users")))]
pub(crate) async fn list_members(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<api::MemberPage>> {
    let (members, next_after) = s
        .access
        .members_page(
            &who,
            &repo.record.id,
            q.after.as_deref(),
            crate::page_size(q.limit),
        )
        .await?;
    let mut members: Vec<_> = members
        .into_iter()
        .map(|m| api::Member {
            user: m.user.to_string(),
            identity: None,
            role: m.role.to_string(),
            source: m.source.to_string(),
        })
        .collect();
    crate::self_service_api::annotate_identities(&s, &mut members).await?;
    Ok(Json(api::MemberPage {
        members,
        next_after,
    }))
}

#[utoipa::path(put, tag = "Repository access", summary = "Set a user's role in a repository", path = "/v1/repos/{owner}/{name}/members/{user}",
    params(RepoAddress, ("user" = String, Path, description = "the member's user name")), request_body = api::SetMemberRequest, responses(
    (status = 204),
    (status = 403, body = api::ErrorBody, description = "needs manage_users and every permission the role grants"),
    (status = 404, body = api::ErrorBody, description = "user_not_found: the account must already exist, it is never created here"),
    (status = 409, body = api::ErrorBody, description = "last_admin: the owner of a personal repository always holds admin and cannot be given a lesser role; user_not_org_member, also when they leave the organization while this is checked; role_changed: the person was given another role while this was checked (asking for the role they now have is a 204)"),
))]
pub(crate) async fn set_member(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Path((_, _, user)): Path<(String, String, String)>,
    Json(req): Json<api::SetMemberRequest>,
) -> ApiResult<StatusCode> {
    s.access
        .set_user_role(
            &who,
            &repo.record.id,
            &UserId::new(user),
            Role::from_str(&req.role)?,
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(delete, tag = "Repository access", summary = "Remove a user's direct role in a repository", path = "/v1/repos/{owner}/{name}/members/{user}",
    params(RepoAddress, ("user" = String, Path, description = "the member's user name")), responses(
    (status = 204, description = "removing the role of someone who holds no direct one changes nothing; access through a team or the organization stays, and so do the person's live locks until they are released, forced or lapse"),
    (status = 403, body = api::ErrorBody, description = "needs manage_users and every permission of the role being removed"),
    (status = 404, body = api::ErrorBody, description = "repo_not_found or user_not_found"),
    (status = 409, body = api::ErrorBody, description = "last_admin: the owner of a personal repository always holds admin; user_not_org_member: on an organization's repository, the person holds no direct role and is no member of the organization, whether or not the account exists; role_changed: the role changed while this was checked"),
))]
pub(crate) async fn remove_repo_member(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Path((_, _, user)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    s.access
        .remove_user_role(&who, &repo.record.id, &UserId::new(user))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn invite_info(i: InviteRecord) -> api::InviteInfo {
    api::InviteInfo {
        id: i.id.to_string(),
        role: i.role.to_string(),
        created_by: i.created_by.to_string(),
        created_at: i.created_at,
        expires_at: i.expires_at,
        used_at: i.used_at,
        used_by: i.used_by.map(|u| u.to_string()),
        revoked_at: i.revoked_at,
    }
}

#[utoipa::path(post, tag = "Repository access", summary = "Create an account with a role in a repository", path = "/v1/repos/{owner}/{name}/users", params(RepoAddress), request_body = api::AddUserRequest, responses(
    (status = 201, body = api::Registered),
    (status = 403, body = api::ErrorBody, description = "needs manage_users and a full-scope credential"),
    (status = 409, body = api::ErrorBody, description = "user_exists"),
))]
pub(crate) async fn add_user(
    State(s): State<AppState>,
    RepoCaller {
        identity: who,
        repo,
        ..
    }: RepoCaller,
    Json(req): Json<api::AddUserRequest>,
) -> ApiResult<(StatusCode, Json<api::Registered>)> {
    let role = Role::from_str(&req.role)?;
    let user = s
        .access
        .add_user(&who, &repo.record.id, &req.username, &req.password, role)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(api::Registered {
            user: user.to_string(),
            status: AccountStatus::Active.to_string(),
        }),
    ))
}

#[utoipa::path(post, tag = "Repository access", summary = "Create a repository invitation code", path = "/v1/repos/{owner}/{name}/invites", params(RepoAddress), request_body = api::CreateInviteRequest, responses(
    (status = 200, body = api::CreatedInvite),
    (status = 403, body = api::ErrorBody, description = "needs a full-scope credential, manage_users and every permission the role grants"),
    (status = 409, body = api::ErrorBody, description = "invite_limit_reached: the server caps open and used codes per account"),
))]
pub(crate) async fn create_invite(
    State(s): State<AppState>,
    RepoCaller {
        identity: who,
        repo,
        ..
    }: RepoCaller,
    Json(req): Json<api::CreateInviteRequest>,
) -> ApiResult<Json<api::CreatedInvite>> {
    let role = Role::from_str(&req.role)?;
    let valid_for = Duration::try_hours(req.hours).ok_or_else(|| {
        PynError::InvalidRequest(format!(
            "an invitation is valid for 1 to {MAX_INVITE_HOURS} hours"
        ))
    })?;
    let (record, code) = s
        .access
        .create_invite(&who, &repo.record.id, role, valid_for)
        .await?;
    Ok(Json(api::CreatedInvite {
        code,
        info: invite_info(record),
    }))
}

#[utoipa::path(get, tag = "Repository access", summary = "List repository invitations", path = "/v1/repos/{owner}/{name}/invites", params(RepoAddress),
    responses((status = 200, body = Vec<api::InviteInfo>)))]
pub(crate) async fn list_invites(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
) -> ApiResult<Json<Vec<api::InviteInfo>>> {
    let invites = s.access.list_invites(&who, &repo.record.id).await?;
    Ok(Json(invites.into_iter().map(invite_info).collect()))
}

#[utoipa::path(delete, tag = "Repository access", summary = "Revoke a repository invitation", path = "/v1/repos/{owner}/{name}/invites/{id}",
    params(RepoAddress, ("id" = String, Path, description = "the invitation's id")),
    responses((status = 204), (status = 400, body = api::ErrorBody)))]
pub(crate) async fn revoke_invite(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Path((_, _, id)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    s.access
        .revoke_invite(&who, &repo.record.id, &InviteId(id))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
