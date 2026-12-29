//! Issues, their comments and timeline, labels, milestones and who may open them.

use crate::extract::{Path, Query};
use crate::json::Json;
use axum::extract::State;
use axum::http::StatusCode;
use pyn_core::issue::{
    CloseReason, Issue, IssueCaller, IssueComment, IssueEdit, IssueEvent, IssueFilter,
    IssueOpeners, IssueState, IssueType, IssueVisibility, Label, LabelEdit, Milestone,
    MilestoneCursor, MilestoneEdit, MilestoneFilter, NewLabel, SearchQuery,
};
use pyn_core::repositories::OpenRepo;
use pyn_core::service::OpenIssue;
use pyn_core::{Identity, Principal, UserId};
use pyn_proto as api;
use serde::Deserialize;

use crate::caller::{RepoCaller, RepoReader};
use crate::client::Client;
use crate::pulls_api::{Idents, idents, who};
use crate::self_service_api::public_identity;
use crate::{ApiResult, AppState, RepoAddress};

async fn caller(
    s: &AppState,
    repo: &OpenRepo,
    identity: Option<&Identity>,
    principal: Principal,
) -> ApiResult<IssueCaller> {
    Ok(s.access
        .issue_caller(&repo.record.id, &repo.record.owner, identity, principal)
        .await?)
}

async fn reading(s: &AppState, r: RepoReader) -> ApiResult<(OpenRepo, IssueCaller)> {
    let c = caller(s, &r.repo, r.identity.as_ref(), r.principal).await?;
    Ok((r.repo, c))
}

async fn writing(s: &AppState, r: RepoCaller) -> ApiResult<(OpenRepo, IssueCaller)> {
    let c = caller(s, &r.repo, Some(&r.identity), r.principal).await?;
    Ok((r.repo, c))
}

fn label_dto(l: &Label) -> api::IssueLabel {
    api::IssueLabel {
        id: l.id,
        name: l.name.clone(),
        color: l.color.clone(),
        description: l.description.clone(),
    }
}

fn reason_dto(r: CloseReason) -> api::IssueCloseReason {
    match r {
        CloseReason::Completed => api::IssueCloseReason::Completed,
        CloseReason::NotPlanned => api::IssueCloseReason::NotPlanned,
        CloseReason::Duplicate => api::IssueCloseReason::Duplicate,
    }
}

fn reason_of(r: api::IssueCloseReason) -> CloseReason {
    match r {
        api::IssueCloseReason::Completed => CloseReason::Completed,
        api::IssueCloseReason::NotPlanned => CloseReason::NotPlanned,
        api::IssueCloseReason::Duplicate => CloseReason::Duplicate,
    }
}

fn openers_dto(o: IssueOpeners) -> api::IssueSettings {
    api::IssueSettings {
        open_to: match o {
            IssueOpeners::Everyone => api::IssueOpeners::Everyone,
            IssueOpeners::Members => api::IssueOpeners::Members,
            IssueOpeners::Nobody => api::IssueOpeners::Nobody,
        },
    }
}

fn state_dto(s: IssueState) -> api::IssueState {
    match s {
        IssueState::Open => api::IssueState::Open,
        IssueState::Closed => api::IssueState::Closed,
    }
}

fn milestone_dto(m: Milestone) -> api::Milestone {
    api::Milestone {
        number: m.number,
        title: m.title,
        description: m.description,
        due_on: m.due_on,
        state: state_dto(m.state),
        created_at: m.created_at,
        updated_at: m.updated_at,
        closed_at: m.closed_at,
        open_issues: m.open_issues,
        closed_issues: m.closed_issues,
    }
}

fn issue_users(i: &Issue) -> impl Iterator<Item = UserId> + '_ {
    std::iter::once(i.author.clone())
        .chain(i.closed_by.clone())
        .chain(i.assignees.iter().cloned())
}

fn summary_dto(i: &Issue, ids: &Idents) -> api::IssueSummary {
    api::IssueSummary {
        number: i.number,
        title: i.title.clone(),
        issue_type: i.issue_type.as_str().to_string(),
        state: state_dto(i.state),
        state_reason: i.state_reason.map(reason_dto),
        internal: i.visibility == IssueVisibility::Internal,
        author: who(ids, &i.author),
        created_at: i.created_at,
        updated_at: i.updated_at,
        closed_at: i.closed_at,
        closed_by: i.closed_by.as_ref().map(|u| who(ids, u)),
        assignees: i.assignees.iter().map(|u| who(ids, u)).collect(),
        labels: i.labels.iter().map(label_dto).collect(),
        milestone: i.milestone.as_ref().map(|m| api::IssueMilestone {
            number: m.number,
            title: m.title.clone(),
        }),
        comments: i.comments,
    }
}

async fn issue_dto(s: &AppState, i: Issue) -> ApiResult<Json<api::Issue>> {
    let ids = idents(s, issue_users(&i).collect()).await?;
    Ok(Json(api::Issue {
        summary: summary_dto(&i, &ids),
        body: i.body,
    }))
}

fn comment_dto(c: &IssueComment, ids: &Idents) -> api::IssueComment {
    api::IssueComment {
        id: c.id,
        author: who(ids, &c.author),
        body: c.body.clone(),
        internal: c.visibility == IssueVisibility::Internal,
        created_at: c.created_at,
        edited_at: c.edited_at,
    }
}

fn event_dto(e: &IssueEvent, ids: &Idents) -> api::IssueEvent {
    api::IssueEvent {
        id: e.id,
        kind: e.kind.as_str().to_string(),
        actor: who(ids, &e.actor),
        at: e.at,
        internal: e.visibility == IssueVisibility::Internal,
        subject: e.subject.as_ref().map(|u| who(ids, u)),
        from: e.from.clone(),
        to: e.to.clone(),
    }
}

async fn one_comment(s: &AppState, c: IssueComment) -> ApiResult<Json<api::IssueComment>> {
    let ids = idents(s, vec![c.author.clone()]).await?;
    Ok(Json(comment_dto(&c, &ids)))
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    state: Option<String>,
    #[serde(rename = "type")]
    issue_type: Option<String>,
    author: Option<String>,
    assignee: Option<String>,
    label: Option<String>,
    milestone: Option<String>,
    q: Option<String>,
    before: Option<u64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
pub(crate) struct PageQuery {
    after: Option<u64>,
    limit: Option<usize>,
}

/// List issues
///
/// Readable without credentials when the repository is public. Internal issues are listed and counted only for people
/// with a role, and internal comments are searched only for them.
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues",
    params(RepoAddress,
           ("state" = Option<String>, Query, description = "open or closed; both if omitted"),
           ("type" = Option<String>, Query, description = "epic, issue, task or bug"),
           ("author" = Option<String>, Query, description = "only this account's issues"),
           ("assignee" = Option<String>, Query, description = "only issues assigned to this account"),
           ("label" = Option<String>, Query, description = "only issues with the label of this name"),
           ("milestone" = Option<String>, Query, description = "a milestone's number, `none`, or `*` for any"),
           ("q" = Option<String>, Query, description = "words to find in titles, descriptions and comments: `\"a phrase\"`, `or`, `-excluded`; best matches first; at most 256 characters and 16 words"),
           ("before" = Option<u64>, Query, description = "the `next_before` of the previous page"),
           ("limit" = Option<usize>, Query, description = "1 to 100, default 30")),
    responses((status = 200, body = api::IssuePage),
              (status = 400, body = api::ErrorBody, description = "invalid_request for an unknown state, type or milestone, or a search too long"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: searched too often; Retry-After says how many seconds to wait")))]
pub(crate) async fn list_issues(
    State(s): State<AppState>,
    reader: RepoReader,
    Client(client): Client,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<api::IssuePage>> {
    let search =
        q.q.as_deref()
            .map(SearchQuery::parse)
            .transpose()?
            .flatten();
    if search.is_some() {
        let user = reader.identity.as_ref().map(|i| &i.user);
        s.access.limit_search(user, client.as_deref()).await?;
    }
    let (repo, caller) = reading(&s, reader).await?;
    let label = match &q.label {
        Some(name) => {
            let name = name.to_lowercase();
            let labels = repo.service.list_labels().await?;
            // No label has id 0, so an unknown name matches nothing.
            Some(
                labels
                    .iter()
                    .find(|l| l.name.to_lowercase() == name)
                    .map_or(0, |l| l.id),
            )
        }
        None => None,
    };
    let filter = IssueFilter {
        state: q.state.as_deref().map(IssueState::parse).transpose()?,
        issue_type: q.issue_type.as_deref().map(IssueType::parse).transpose()?,
        author: q.author.as_deref().map(UserId::new),
        assignee: q.assignee.as_deref().map(UserId::new),
        label,
        milestone: q
            .milestone
            .as_deref()
            .map(MilestoneFilter::parse)
            .transpose()?,
        search,
    };
    let (issues, total, limit) = repo
        .service
        .list_issues(&caller, &filter, q.before, q.limit)
        .await?;
    let ids = idents(&s, issues.iter().flat_map(issue_users).collect()).await?;
    let next_before = (issues.len() == limit)
        .then(|| issues.last().map(|i| i.number))
        .flatten();
    Ok(Json(api::IssuePage {
        issues: issues.iter().map(|i| summary_dto(i, &ids)).collect(),
        next_before,
        total,
    }))
}

#[derive(Deserialize)]
pub(crate) struct AssigneeQuery {
    q: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

/// Who can be assigned to issues
///
/// For people who may assign: the `checkin` permission here, and `issues` write on a token.
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/assignees",
    params(RepoAddress,
           ("q" = Option<String>, Query, description = "keeps accounts whose name or visible display name starts with this text, ignoring case; at most 64 characters"),
           ("after" = Option<String>, Query, description = "return accounts after this account name"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::IssueAssigneeCandidates, description = "active accounts with a role here, never with an email address, role or hidden field"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a search over 64 characters"),
              (status = 403, body = api::ErrorBody, description = "without the checkin permission, or a token without issues write")))]
pub(crate) async fn issue_assignee_candidates(
    State(s): State<AppState>,
    r: RepoCaller,
    Query(q): Query<AssigneeQuery>,
) -> ApiResult<Json<api::IssueAssigneeCandidates>> {
    let (repo, caller) = writing(&s, r).await?;
    repo.service.require_assigner(&caller)?;
    let (found, next_after) = s
        .access
        .assignable_accounts(
            &repo.record.id,
            q.q.as_deref(),
            q.after.as_deref(),
            crate::page_size(q.limit),
        )
        .await?;
    Ok(Json(api::IssueAssigneeCandidates {
        assignees: found
            .into_iter()
            .map(|(user, profile)| public_identity(&user, profile))
            .collect(),
        next_after,
    }))
}

/// Open an issue
#[utoipa::path(post, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues", params(RepoAddress),
    request_body = api::CreateIssue,
    responses((status = 200, body = api::Issue),
              (status = 400, body = api::ErrorBody, description = "invalid_request: bad title, body or type"),
              (status = 403, body = api::ErrorBody, description = "issues_restricted: the repository limits who may open issues, or an internal issue was asked for without a role"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn create_issue(
    State(s): State<AppState>,
    writer: RepoCaller,
    Json(req): Json<api::CreateIssue>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let issue_type = req
        .issue_type
        .as_deref()
        .map(IssueType::parse)
        .transpose()?
        .unwrap_or_default();
    let open = OpenIssue {
        title: req.title,
        body: req.body.unwrap_or_default(),
        issue_type,
        internal: req.internal.unwrap_or(false),
    };
    let issue = repo
        .service
        .open_issue(&caller, open, s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}

/// One issue
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number")),
    responses((status = 200, body = api::Issue),
              (status = 404, body = api::ErrorBody, description = "issue_not_found, also for an internal issue the caller cannot see")))]
pub(crate) async fn get_issue(
    State(s): State<AppState>,
    reader: RepoReader,
    Path((_, _, number)): Path<(String, String, u64)>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = reading(&s, reader).await?;
    let issue = repo.service.get_issue(&caller, number).await?;
    issue_dto(&s, issue).await
}

/// Edit an issue
#[utoipa::path(patch, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number")),
    request_body = api::UpdateIssue,
    responses((status = 200, body = api::Issue),
              (status = 403, body = api::ErrorBody, description = "forbidden: not the author and no checkin permission; visibility needs it"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found")))]
pub(crate) async fn update_issue(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number)): Path<(String, String, u64)>,
    Json(req): Json<api::UpdateIssue>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let edit = IssueEdit {
        title: req.title,
        body: req.body,
        issue_type: req
            .issue_type
            .as_deref()
            .map(IssueType::parse)
            .transpose()?,
        visibility: req.internal.map(|internal| match internal {
            true => IssueVisibility::Internal,
            false => IssueVisibility::Public,
        }),
    };
    let issue = repo
        .service
        .edit_issue(&caller, number, edit, s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}

/// Close an issue
#[utoipa::path(post, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/close",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number")),
    request_body = api::CloseIssue,
    responses((status = 200, body = api::Issue),
              (status = 403, body = api::ErrorBody, description = "forbidden: not the author and no checkin permission, or closed by someone else; issues_restricted: the repository's setting (reopening)"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn close_issue(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number)): Path<(String, String, u64)>,
    Json(req): Json<api::CloseIssue>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let reason = req.reason.map_or(CloseReason::Completed, reason_of);
    let issue = repo
        .service
        .set_issue_state(&caller, number, Some(reason), s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}

/// Reopen an issue
#[utoipa::path(post, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/reopen",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number")),
    responses((status = 200, body = api::Issue),
              (status = 403, body = api::ErrorBody, description = "forbidden: not the author and no checkin permission, or closed by someone else; issues_restricted: the repository's setting (reopening)"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn reopen_issue(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number)): Path<(String, String, u64)>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let issue = repo
        .service
        .set_issue_state(&caller, number, None, s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}

/// The comments of an issue
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/comments",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("after" = Option<u64>, Query, description = "the `next_after` of the previous page"),
           ("limit" = Option<usize>, Query, description = "1 to 100, default 30")),
    responses((status = 200, body = api::IssueCommentPage),
              (status = 404, body = api::ErrorBody, description = "issue_not_found")))]
pub(crate) async fn list_issue_comments(
    State(s): State<AppState>,
    reader: RepoReader,
    Path((_, _, number)): Path<(String, String, u64)>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<api::IssueCommentPage>> {
    let (repo, caller) = reading(&s, reader).await?;
    let (comments, limit) = repo
        .service
        .issue_comments(&caller, number, q.after, q.limit)
        .await?;
    let ids = idents(&s, comments.iter().map(|c| c.author.clone()).collect()).await?;
    let next_after = (comments.len() == limit)
        .then(|| comments.last().map(|c| c.id))
        .flatten();
    Ok(Json(api::IssueCommentPage {
        comments: comments.iter().map(|c| comment_dto(c, &ids)).collect(),
        next_after,
    }))
}

/// Comment on an issue
#[utoipa::path(post, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/comments",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number")),
    request_body = api::CreateIssueComment,
    responses((status = 200, body = api::IssueComment),
              (status = 403, body = api::ErrorBody, description = "issues_restricted"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn create_issue_comment(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number)): Path<(String, String, u64)>,
    Json(req): Json<api::CreateIssueComment>,
) -> ApiResult<Json<api::IssueComment>> {
    let (repo, caller) = writing(&s, writer).await?;
    let comment = repo
        .service
        .comment_issue(
            &caller,
            number,
            req.body,
            req.internal.unwrap_or(false),
            s.access.as_ref(),
        )
        .await?;
    one_comment(&s, comment).await
}

/// Edit a comment
#[utoipa::path(patch, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/comments/{id}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("id" = u64, Path, description = "the comment's id")),
    request_body = api::UpdateIssueComment,
    responses((status = 200, body = api::IssueComment),
              (status = 403, body = api::ErrorBody, description = "forbidden: not the author; issues_restricted: a writer editing someone else's comment, or the repository's setting"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found or issue_comment_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn update_issue_comment(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number, id)): Path<(String, String, u64, u64)>,
    Json(req): Json<api::UpdateIssueComment>,
) -> ApiResult<Json<api::IssueComment>> {
    let (repo, caller) = writing(&s, writer).await?;
    let comment = repo
        .service
        .edit_issue_comment(&caller, number, id, &req.body, s.access.as_ref())
        .await?;
    one_comment(&s, comment).await
}

/// Delete a comment
#[utoipa::path(delete, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/comments/{id}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("id" = u64, Path, description = "the comment's id")),
    responses((status = 204),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found or issue_comment_not_found")))]
pub(crate) async fn delete_issue_comment(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number, id)): Path<(String, String, u64, u64)>,
) -> ApiResult<StatusCode> {
    let (repo, caller) = writing(&s, writer).await?;
    repo.service
        .delete_issue_comment(&caller, number, id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The timeline of an issue
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/events",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("after" = Option<u64>, Query, description = "the `next_after` of the previous page"),
           ("limit" = Option<usize>, Query, description = "1 to 100, default 30")),
    responses((status = 200, body = api::IssueEventPage),
              (status = 404, body = api::ErrorBody, description = "issue_not_found")))]
pub(crate) async fn issue_events(
    State(s): State<AppState>,
    reader: RepoReader,
    Path((_, _, number)): Path<(String, String, u64)>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<api::IssueEventPage>> {
    let (repo, caller) = reading(&s, reader).await?;
    let (events, limit) = repo
        .service
        .issue_timeline(&caller, number, q.after, q.limit)
        .await?;
    let users = events
        .iter()
        .flat_map(|e| std::iter::once(e.actor.clone()).chain(e.subject.clone()))
        .collect();
    let ids = idents(&s, users).await?;
    let next_after = (events.len() == limit)
        .then(|| events.last().map(|e| e.id))
        .flatten();
    Ok(Json(api::IssueEventPage {
        events: events.iter().map(|e| event_dto(e, &ids)).collect(),
        next_after,
    }))
}

/// Put a label on an issue
#[utoipa::path(put, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/labels/{label}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("label" = u64, Path, description = "the label's id")),
    responses((status = 200, body = api::Issue),
              (status = 400, body = api::ErrorBody, description = "invalid_request: 50 labels at most"),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found or label_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn add_issue_label(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number, label)): Path<(String, String, u64, u64)>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let issue = repo
        .service
        .set_issue_label(&caller, number, label, true, s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}

/// Take a label off an issue
#[utoipa::path(delete, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/labels/{label}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("label" = u64, Path, description = "the label's id")),
    responses((status = 200, body = api::Issue),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found or label_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn remove_issue_label(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number, label)): Path<(String, String, u64, u64)>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let issue = repo
        .service
        .set_issue_label(&caller, number, label, false, s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}

/// Assign someone to an issue
#[utoipa::path(put, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/assignees/{user}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("user" = String, Path, description = "someone with a role in the repository")),
    responses((status = 200, body = api::Issue),
              (status = 400, body = api::ErrorBody, description = "invalid_request: no role here, or 10 assignees already"),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found")))]
pub(crate) async fn add_issue_assignee(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number, user)): Path<(String, String, u64, String)>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let issue = repo
        .service
        .set_issue_assignee(&caller, number, &UserId::new(user), true, s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}

/// Take someone off an issue
#[utoipa::path(delete, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/assignees/{user}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("user" = String, Path, description = "the assignee")),
    responses((status = 200, body = api::Issue),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found")))]
pub(crate) async fn remove_issue_assignee(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number, user)): Path<(String, String, u64, String)>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let issue = repo
        .service
        .set_issue_assignee(
            &caller,
            number,
            &UserId::new(user),
            false,
            s.access.as_ref(),
        )
        .await?;
    issue_dto(&s, issue).await
}

/// The labels of a repository
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/labels", params(RepoAddress),
    responses((status = 200, body = Vec<api::IssueLabel>, description = "by name; 1000 at most")))]
pub(crate) async fn list_issue_labels(
    State(_): State<AppState>,
    RepoReader { repo, .. }: RepoReader,
) -> ApiResult<Json<Vec<api::IssueLabel>>> {
    let labels = repo.service.list_labels().await?;
    Ok(Json(labels.iter().map(label_dto).collect()))
}

/// Create a label
#[utoipa::path(post, tag = "Issues", path = "/v1/repos/{owner}/{name}/labels", params(RepoAddress),
    request_body = api::CreateIssueLabel,
    responses((status = 200, body = api::IssueLabel),
              (status = 400, body = api::ErrorBody, description = "invalid_request: bad name, color or description, or 1000 labels already"),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the edit_policy permission"),
              (status = 409, body = api::ErrorBody, description = "label_exists")))]
pub(crate) async fn create_issue_label(
    State(s): State<AppState>,
    writer: RepoCaller,
    Json(req): Json<api::CreateIssueLabel>,
) -> ApiResult<Json<api::IssueLabel>> {
    let (repo, caller) = writing(&s, writer).await?;
    let new = NewLabel {
        name: req.name,
        color: req.color,
        description: req.description.unwrap_or_default(),
    };
    let label = repo.service.create_label(&caller, new).await?;
    Ok(Json(label_dto(&label)))
}

/// Edit a label
#[utoipa::path(patch, tag = "Issues", path = "/v1/repos/{owner}/{name}/labels/{label}",
    params(RepoAddress, ("label" = u64, Path, description = "the label's id")),
    request_body = api::UpdateIssueLabel,
    responses((status = 200, body = api::IssueLabel),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the edit_policy permission"),
              (status = 404, body = api::ErrorBody, description = "label_not_found"),
              (status = 409, body = api::ErrorBody, description = "label_exists")))]
pub(crate) async fn update_issue_label(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, label)): Path<(String, String, u64)>,
    Json(req): Json<api::UpdateIssueLabel>,
) -> ApiResult<Json<api::IssueLabel>> {
    let (repo, caller) = writing(&s, writer).await?;
    let edit = LabelEdit {
        name: req.name,
        color: req.color,
        description: req.description,
    };
    let label = repo.service.edit_label(&caller, label, edit).await?;
    Ok(Json(label_dto(&label)))
}

/// Delete a label
#[utoipa::path(delete, tag = "Issues", path = "/v1/repos/{owner}/{name}/labels/{label}",
    params(RepoAddress, ("label" = u64, Path, description = "the label's id")),
    responses((status = 204, description = "taken off every issue"),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the edit_policy permission"),
              (status = 404, body = api::ErrorBody, description = "label_not_found")))]
pub(crate) async fn delete_issue_label(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, label)): Path<(String, String, u64)>,
) -> ApiResult<StatusCode> {
    let (repo, caller) = writing(&s, writer).await?;
    repo.service.delete_label(&caller, label).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Who may open issues
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/issue-settings", params(RepoAddress),
    responses((status = 200, body = api::IssueSettings)))]
pub(crate) async fn get_issue_settings(
    State(_): State<AppState>,
    RepoReader { repo, .. }: RepoReader,
) -> ApiResult<Json<api::IssueSettings>> {
    Ok(Json(openers_dto(repo.service.issue_openers().await?)))
}

/// Set who may open issues
#[utoipa::path(put, tag = "Issues", path = "/v1/repos/{owner}/{name}/issue-settings", params(RepoAddress),
    request_body = api::IssueSettings,
    responses((status = 200, body = api::IssueSettings),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the manage_roles permission")))]
pub(crate) async fn set_issue_settings(
    State(s): State<AppState>,
    writer: RepoCaller,
    Json(req): Json<api::IssueSettings>,
) -> ApiResult<Json<api::IssueSettings>> {
    let (repo, caller) = writing(&s, writer).await?;
    let openers = match req.open_to {
        api::IssueOpeners::Everyone => IssueOpeners::Everyone,
        api::IssueOpeners::Members => IssueOpeners::Members,
        api::IssueOpeners::Nobody => IssueOpeners::Nobody,
    };
    repo.service.set_issue_openers(&caller, openers).await?;
    Ok(Json(openers_dto(openers)))
}

#[derive(Deserialize)]
pub(crate) struct MilestoneQuery {
    state: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

/// The milestones of a repository
///
/// By due date, the undated last. The counts hold the issues the caller can read.
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/milestones",
    params(RepoAddress,
           ("state" = Option<String>, Query, description = "open (the default), closed or all"),
           ("after" = Option<String>, Query, description = "the `next_after` of the previous page"),
           ("limit" = Option<usize>, Query, description = "1 to 100, default 30")),
    responses((status = 200, body = api::MilestonePage),
              (status = 400, body = api::ErrorBody, description = "invalid_request for an unknown state or cursor")))]
pub(crate) async fn list_milestones(
    State(s): State<AppState>,
    reader: RepoReader,
    Query(q): Query<MilestoneQuery>,
) -> ApiResult<Json<api::MilestonePage>> {
    let (repo, caller) = reading(&s, reader).await?;
    let state = match q.state.as_deref() {
        Some("all") => None,
        Some(state) => Some(IssueState::parse(state)?),
        None => Some(IssueState::Open),
    };
    let after = q.after.as_deref().map(MilestoneCursor::parse).transpose()?;
    let (found, total, limit) = repo
        .service
        .list_milestones(&caller, state, after, q.limit)
        .await?;
    let next_after = (found.len() == limit)
        .then(|| found.last().map(|m| m.cursor().to_string()))
        .flatten();
    Ok(Json(api::MilestonePage {
        milestones: found.into_iter().map(milestone_dto).collect(),
        next_after,
        total,
    }))
}

/// One milestone
#[utoipa::path(get, tag = "Issues", path = "/v1/repos/{owner}/{name}/milestones/{milestone}",
    params(RepoAddress, ("milestone" = u64, Path, description = "the milestone's number")),
    responses((status = 200, body = api::Milestone),
              (status = 404, body = api::ErrorBody, description = "milestone_not_found")))]
pub(crate) async fn get_milestone(
    State(s): State<AppState>,
    reader: RepoReader,
    Path((_, _, milestone)): Path<(String, String, u64)>,
) -> ApiResult<Json<api::Milestone>> {
    let (repo, caller) = reading(&s, reader).await?;
    let found = repo.service.get_milestone(&caller, milestone).await?;
    Ok(Json(milestone_dto(found)))
}

/// Create a milestone
#[utoipa::path(post, tag = "Issues", path = "/v1/repos/{owner}/{name}/milestones", params(RepoAddress),
    request_body = api::CreateMilestone,
    responses((status = 200, body = api::Milestone),
              (status = 400, body = api::ErrorBody, description = "invalid_request: bad title, description or date, or 1000 milestones already"),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 409, body = api::ErrorBody, description = "milestone_exists"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn create_milestone(
    State(s): State<AppState>,
    writer: RepoCaller,
    Json(req): Json<api::CreateMilestone>,
) -> ApiResult<Json<api::Milestone>> {
    let (repo, caller) = writing(&s, writer).await?;
    let made = repo
        .service
        .create_milestone(
            &caller,
            &req.title,
            req.description.unwrap_or_default(),
            req.due_on,
            s.access.as_ref(),
        )
        .await?;
    Ok(Json(milestone_dto(made)))
}

/// Edit, close or reopen a milestone
#[utoipa::path(patch, tag = "Issues", path = "/v1/repos/{owner}/{name}/milestones/{milestone}",
    params(RepoAddress, ("milestone" = u64, Path, description = "the milestone's number")),
    request_body = api::UpdateMilestone,
    responses((status = 200, body = api::Milestone),
              (status = 400, body = api::ErrorBody, description = "invalid_request: bad title, description or date"),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "milestone_not_found"),
              (status = 409, body = api::ErrorBody, description = "milestone_exists"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn update_milestone(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, milestone)): Path<(String, String, u64)>,
    Json(req): Json<api::UpdateMilestone>,
) -> ApiResult<Json<api::Milestone>> {
    let (repo, caller) = writing(&s, writer).await?;
    let edit = MilestoneEdit {
        title: req.title,
        description: req.description,
        due_on: req.due_on,
        state: req.state.map(|s| match s {
            api::IssueState::Open => IssueState::Open,
            api::IssueState::Closed => IssueState::Closed,
        }),
    };
    let after = repo
        .service
        .edit_milestone(&caller, milestone, edit, s.access.as_ref())
        .await?;
    Ok(Json(milestone_dto(after)))
}

/// Delete a milestone
#[utoipa::path(delete, tag = "Issues", path = "/v1/repos/{owner}/{name}/milestones/{milestone}",
    params(RepoAddress, ("milestone" = u64, Path, description = "the milestone's number")),
    responses((status = 204, description = "its issues stay, in no milestone"),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "milestone_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn delete_milestone(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, milestone)): Path<(String, String, u64)>,
) -> ApiResult<StatusCode> {
    let (repo, caller) = writing(&s, writer).await?;
    repo.service
        .delete_milestone(&caller, milestone, s.access.as_ref())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Put an issue in a milestone
///
/// An issue is in one milestone at most: this moves it out of any other.
#[utoipa::path(put, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/milestone/{milestone}",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number"),
           ("milestone" = u64, Path, description = "the milestone's number")),
    responses((status = 200, body = api::Issue),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found or milestone_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn set_issue_milestone(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number, milestone)): Path<(String, String, u64, u64)>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let issue = repo
        .service
        .set_issue_milestone(&caller, number, Some(milestone), s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}

/// Take an issue out of its milestone
#[utoipa::path(delete, tag = "Issues", path = "/v1/repos/{owner}/{name}/issues/{number}/milestone",
    params(RepoAddress, ("number" = u64, Path, description = "the issue's number")),
    responses((status = 200, body = api::Issue),
              (status = 403, body = api::ErrorBody, description = "forbidden: needs the checkin permission"),
              (status = 404, body = api::ErrorBody, description = "issue_not_found"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the account's hourly limit")))]
pub(crate) async fn clear_issue_milestone(
    State(s): State<AppState>,
    writer: RepoCaller,
    Path((_, _, number)): Path<(String, String, u64)>,
) -> ApiResult<Json<api::Issue>> {
    let (repo, caller) = writing(&s, writer).await?;
    let issue = repo
        .service
        .set_issue_milestone(&caller, number, None, s.access.as_ref())
        .await?;
    issue_dto(&s, issue).await
}
