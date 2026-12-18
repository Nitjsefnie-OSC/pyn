//! Recent activity across the caller's repositories, for the dashboard.

use axum::extract::State;
use pyn_core::pull::{PullActivity, PullActivityAction};
use pyn_core::{Activity, ActivityEvent, ActivityKind, ActivityQuery};
use pyn_proto as api;
use serde::Deserialize;

use crate::caller::AnyCaller;
use crate::extract::Query;
use crate::json::Json;
use crate::outsiders::Hide;
use crate::{ApiResult, AppState, audit_entry_dto};

#[derive(Deserialize)]
pub(crate) struct ActivityParams {
    owner: Option<String>,
    name: Option<String>,
    kind: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
}

fn kind_dto(kind: ActivityKind) -> api::ActivityKind {
    match kind {
        ActivityKind::Push => api::ActivityKind::Push,
        ActivityKind::Branch => api::ActivityKind::Branch,
        ActivityKind::Tag => api::ActivityKind::Tag,
        ActivityKind::Lock => api::ActivityKind::Lock,
        ActivityKind::Access => api::ActivityKind::Access,
        ActivityKind::Pull => api::ActivityKind::Pull,
    }
}

fn entry_dto(a: Activity) -> api::RecentActivity {
    let (owner, name, kind) = (a.repo.owner.to_string(), a.repo.name, kind_dto(a.kind));
    match a.event {
        ActivityEvent::Audit(event) => {
            let e = audit_entry_dto(event, true);
            api::RecentActivity {
                id: e.id,
                at: e.at,
                owner,
                name,
                kind,
                action: e.action,
                actor: Some(e.actor),
                actor_current: None,
                actor_public: None,
                acting_admin: e.acting_admin,
                path: e.path,
                pull: None,
                detail: e.detail,
                times: e.times,
            }
        }
        ActivityEvent::Pull(p) => api::RecentActivity {
            id: p.id,
            at: p.at,
            owner,
            name,
            kind,
            action: p.action.as_str().to_string(),
            actor: Some(p.actor.to_string()),
            actor_current: None,
            actor_public: None,
            acting_admin: p.acting_admin.as_ref().map(ToString::to_string),
            path: None,
            detail: pull_detail(&p),
            pull: Some(api::ActivityPull {
                number: p.number,
                title: p.title,
                review_state: match p.action {
                    PullActivityAction::Reviewed(state) => Some(state.as_str().to_string()),
                    _ => None,
                },
            }),
            times: Default::default(),
        },
    }
}

fn pull_detail(p: &PullActivity) -> String {
    match p.action {
        PullActivityAction::Reviewed(state) => {
            format!("#{} {} ({})", p.number, p.title, state.as_str())
        }
        _ => format!("#{} {}", p.number, p.title),
    }
}

#[utoipa::path(get, tag = "Account", summary = "List your activity feed", path = "/v1/me/activity",
    params(("owner" = Option<String>, Query, description = "only repositories of this user or organization"),
           ("name" = Option<String>, Query, description = "only the repository `owner/name`; needs `owner`"),
           ("kind" = Option<String>, Query, description = "only this kind: push, branch, tag, lock, access or pull"),
           ("before" = Option<i64>, Query, description = "entries older than this id"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::RecentActivityPage, description = "events in the repositories where the caller holds a role or watches (not at `ignore`), that they may read and their credential covers, newest first; access changes only where they hold view_audit or manage_users; a token sees push, branch, tag and pull request events of a private repository only with `contents:read`, and lock events only with `locks:read`; no actor in a public repository where the caller holds no role"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: an unknown kind, or `name` without `owner`"),
              (status = 401, body = api::ErrorBody)))]
pub(crate) async fn my_activity(
    State(s): State<AppState>,
    AnyCaller(who): AnyCaller,
    Query(q): Query<ActivityParams>,
) -> ApiResult<Json<api::RecentActivityPage>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let query = ActivityQuery {
        owner: q.owner.map(crate::owner_path::typed_owner),
        name: q.name.map(|n| pyn_core::repo::normalize_name(&n)),
        kind: q.kind.map(|k| k.parse()).transpose()?,
        before: q.before,
        limit: limit + 1,
    };
    let mut found = s.repos.activity(&who, &query).await?;
    let next_before = if found.len() > limit {
        found.truncate(limit);
        found.last().map(|e| e.event.id())
    } else {
        None
    };
    let outsider: Vec<bool> = found.iter().map(|a| a.outsider).collect();
    let mut entries: Vec<_> = found.into_iter().map(entry_dto).collect();
    // A rename rewrites the names on pull requests, so theirs are current already; audit entries keep the old ones.
    let (mut pulls, mut audited): (Vec<_>, Vec<_>) =
        entries.iter_mut().partition(|e| e.pull.is_some());
    crate::self_service_api::annotate(&s, &mut audited).await?;
    crate::self_service_api::annotate_identities(&s, &mut pulls).await?;
    for (entry, hidden) in entries.iter_mut().zip(outsider) {
        if hidden {
            entry.hide_people();
        }
    }
    Ok(Json(api::RecentActivityPage {
        entries,
        next_before,
    }))
}
