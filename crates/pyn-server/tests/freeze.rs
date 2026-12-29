//! The HTTP contract of the owner freeze (decision #429): administrators and `manage_freeze` credentials set it,
//! members read it, and every write route under a frozen user or organization answers `owner_frozen`.

use crate::cred;
use cred::{Cred, WithCred};
use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuthProvider, RegistrationMode, Repositories, Rules, SystemClock,
    UserId,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

pub(crate) async fn server() -> Router {
    let clock = Arc::new(SystemClock);
    let objects = Arc::new(MemoryObjectStore::new());
    let audit = Arc::new(MemoryAuditStore::new());
    let meta = Arc::new(MemoryMetadataStore::new());
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    access.admin_for_tests(&UserId::new("root")).await.unwrap();
    let repos = Arc::new(Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::from_toml("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n")
            .unwrap(),
    ));
    router(AppState {
        repos,
        objects,
        access: access.clone(),
        auth: Arc::new(BearerAuth { access }),
        dev_auth: Some(Arc::new(DevHeaderAuth) as Arc<dyn AuthProvider>),
        trusted_proxies: Default::default(),
        updates: None,
        storage: Default::default(),
        certificate: Default::default(),
        ready: Default::default(),
    })
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

impl Reply {
    pub(crate) fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    pub(crate) fn code(&self) -> String {
        serde_json::from_slice::<api::ErrorBody>(&self.body)
            .map(|e| e.code)
            .unwrap_or_default()
    }

    pub(crate) fn is(&self, status: StatusCode, code: &str) -> bool {
        self.status == status && self.code() == code
    }
}

/// `who` is a dev-header user name, or a bearer secret (`pyn_...` token or `pyns_...` service credential).
pub(crate) async fn send(
    app: &Router,
    who: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> Reply {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    let builder = builder.cred(&Cred::who(who));
    let req = builder
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    Reply {
        status: r.status(),
        body: r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    }
}

pub(crate) async fn put(app: &Router, who: &str, uri: &str, bytes: &str) -> Reply {
    let builder = Request::builder().method("PUT").uri(uri);
    let builder = builder.cred(&Cred::who(who));
    let r = app
        .clone()
        .oneshot(builder.body(Body::from(bytes.to_string())).unwrap())
        .await
        .unwrap();
    Reply {
        status: r.status(),
        body: r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn token_for(app: &Router, name: &str) -> String {
    let body = json!({"username": name, "password": PASSWORD});
    let r = send(app, "root", "POST", "/v1/register", Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = send(app, "root", "POST", "/v1/login", Some(body)).await;
    r.json::<api::CreatedToken>().token
}

pub(crate) async fn service(app: &Router, name: &str, scopes: &[&str]) -> String {
    let r = send(
        app,
        "root",
        "POST",
        "/v1/admin/service-credentials",
        Some(json!({"name": name, "scopes": scopes})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    r.json::<api::CreatedServiceCredential>().secret
}

async fn freeze(app: &Router, who: &str, owner: &str, reason: &str) -> Reply {
    send(
        app,
        who,
        "PUT",
        &format!("/v1/admin/owners/{owner}/freeze"),
        Some(json!({"reason": reason})),
    )
    .await
}

async fn unfreeze(app: &Router, who: &str, owner: &str) -> Reply {
    send(
        app,
        who,
        "DELETE",
        &format!("/v1/admin/owners/{owner}/freeze"),
        None,
    )
    .await
}

pub(crate) struct Case {
    pub(crate) operation: &'static str,
    pub(crate) method: &'static str,
    pub(crate) uri: String,
    pub(crate) body: Option<Value>,
}

fn case(operation: &'static str, method: &'static str, uri: String, body: Option<Value>) -> Case {
    Case {
        operation,
        method,
        uri,
        body,
    }
}

/// Every write route that works on `owner`, with a body valid enough to reach the freeze check.
pub(crate) fn write_cases(owner: &str, org: bool, content: &str) -> Vec<Case> {
    let repo = format!("/v1/repos/{owner}/game");
    let mut cases = vec![
        case(
            "create_repo",
            "POST",
            "/v1/repos".into(),
            Some(json!({"starter_policy": false, "owner": owner, "name": "fresh"})),
        ),
        case(
            "fork_repo",
            "POST",
            format!("{repo}/forks"),
            Some(json!({"owner": owner, "name": "forked"})),
        ),
        case(
            "update_repo",
            "PATCH",
            repo.clone(),
            Some(json!({"visibility": "public"})),
        ),
        case("delete_repo", "DELETE", repo.clone(), None),
        case("put_icon", "PUT", format!("{repo}/icon"), None),
        case("delete_icon", "DELETE", format!("{repo}/icon"), None),
        case(
            "checkout",
            "POST",
            format!("{repo}/checkout"),
            Some(json!({"path": "Content/x.umap"})),
        ),
        case(
            "renew",
            "POST",
            format!("{repo}/renew"),
            Some(json!({"paths": ["Content/x.umap"]})),
        ),
        case(
            "checkin",
            "POST",
            format!("{repo}/checkin"),
            Some(json!({"path": "Source/a.cpp", "content": content, "message": "m"})),
        ),
        case(
            "changeset",
            "POST",
            format!("{repo}/changesets"),
            Some(
                json!({"entries": [{"path": "Source/b.cpp", "content": content}], "message": "m"}),
            ),
        ),
        case(
            "restore",
            "POST",
            format!("{repo}/restore"),
            Some(
                json!({"path": "Content/x.umap", "revision": 1, "base_revision": 2, "confirm": "Content/x.umap@r2"}),
            ),
        ),
        case(
            "push",
            "POST",
            format!("{repo}/push"),
            Some(json!({"branch": "side", "commits": [], "trees": []})),
        ),
        case(
            "push_packed",
            "POST",
            format!("{repo}/push/packed?branch=side"),
            Some(json!({})),
        ),
        case(
            "store_packed",
            "POST",
            format!("{repo}/objects/packed"),
            Some(json!({})),
        ),
        case(
            "create_branch",
            "POST",
            format!("{repo}/branches"),
            Some(json!({"name": "feat"})),
        ),
        case(
            "rename_branch",
            "PATCH",
            format!("{repo}/branches/old"),
            Some(json!({"name": "older"})),
        ),
        case(
            "delete_branch",
            "DELETE",
            format!("{repo}/branches/old"),
            None,
        ),
        case(
            "create_tag",
            "POST",
            format!("{repo}/tags"),
            Some(json!({"name": "v1"})),
        ),
        case("delete_tag", "DELETE", format!("{repo}/tags/v1"), None),
        case(
            "merge",
            "POST",
            format!("{repo}/merge"),
            Some(json!({"source": "old", "target": "main"})),
        ),
        case(
            "create_pull",
            "POST",
            format!("{repo}/pulls"),
            Some(json!({"title": "t", "head": "old"})),
        ),
        case(
            "update_pull",
            "PATCH",
            format!("{repo}/pulls/1"),
            Some(json!({"title": "t"})),
        ),
        case(
            "comment_pull",
            "POST",
            format!("{repo}/pulls/1/comments"),
            Some(json!({"body": "b"})),
        ),
        case("close_pull", "POST", format!("{repo}/pulls/1/close"), None),
        case(
            "reopen_pull",
            "POST",
            format!("{repo}/pulls/1/reopen"),
            None,
        ),
        case(
            "merge_pull",
            "POST",
            format!("{repo}/pulls/1/merge"),
            Some(json!({})),
        ),
        case(
            "submit_review",
            "POST",
            format!("{repo}/pulls/1/reviews"),
            Some(json!({"state": "comment", "body": "b"})),
        ),
        case(
            "dismiss_review",
            "POST",
            format!("{repo}/pulls/1/reviews/1/dismiss"),
            Some(json!({"message": "m"})),
        ),
        case(
            "create_thread",
            "POST",
            format!("{repo}/pulls/1/threads"),
            Some(json!({"path": "a", "side": "right", "line": 1, "body": "b"})),
        ),
        case(
            "reply_thread",
            "POST",
            format!("{repo}/pulls/1/threads/1/replies"),
            Some(json!({"body": "b"})),
        ),
        case(
            "resolve_thread",
            "POST",
            format!("{repo}/pulls/1/threads/1/resolve"),
            None,
        ),
        case(
            "unresolve_thread",
            "POST",
            format!("{repo}/pulls/1/threads/1/unresolve"),
            None,
        ),
        case(
            "request_reviewers",
            "POST",
            format!("{repo}/pulls/1/reviewers"),
            Some(json!({"reviewers": ["bob"]})),
        ),
        case(
            "remove_reviewer",
            "DELETE",
            format!("{repo}/pulls/1/reviewers/bob"),
            None,
        ),
        case(
            "set_review_rule",
            "PUT",
            format!("{repo}/review-rule"),
            Some(
                json!({"required_approvals": 1, "dismiss_stale_approvals": false, "block_on_requested_changes": false}),
            ),
        ),
        case(
            "create_issue",
            "POST",
            format!("{repo}/issues"),
            Some(json!({"title": "t"})),
        ),
        case(
            "update_issue",
            "PATCH",
            format!("{repo}/issues/1"),
            Some(json!({"title": "t"})),
        ),
        case(
            "close_issue",
            "POST",
            format!("{repo}/issues/1/close"),
            Some(json!({})),
        ),
        case(
            "reopen_issue",
            "POST",
            format!("{repo}/issues/1/reopen"),
            None,
        ),
        case(
            "create_issue_comment",
            "POST",
            format!("{repo}/issues/1/comments"),
            Some(json!({"body": "b"})),
        ),
        case(
            "update_issue_comment",
            "PATCH",
            format!("{repo}/issues/1/comments/1"),
            Some(json!({"body": "b"})),
        ),
        case(
            "delete_issue_comment",
            "DELETE",
            format!("{repo}/issues/1/comments/1"),
            None,
        ),
        case(
            "add_issue_label",
            "PUT",
            format!("{repo}/issues/1/labels/1"),
            None,
        ),
        case(
            "remove_issue_label",
            "DELETE",
            format!("{repo}/issues/1/labels/1"),
            None,
        ),
        case(
            "add_issue_assignee",
            "PUT",
            format!("{repo}/issues/1/assignees/bob"),
            None,
        ),
        case(
            "remove_issue_assignee",
            "DELETE",
            format!("{repo}/issues/1/assignees/bob"),
            None,
        ),
        case(
            "create_issue_label",
            "POST",
            format!("{repo}/labels"),
            Some(json!({"name": "bug", "color": "ff0000"})),
        ),
        case(
            "update_issue_label",
            "PATCH",
            format!("{repo}/labels/1"),
            Some(json!({"name": "x"})),
        ),
        case(
            "delete_issue_label",
            "DELETE",
            format!("{repo}/labels/1"),
            None,
        ),
        case(
            "create_milestone",
            "POST",
            format!("{repo}/milestones"),
            Some(json!({"title": "v1"})),
        ),
        case(
            "update_milestone",
            "PATCH",
            format!("{repo}/milestones/1"),
            Some(json!({"state": "closed"})),
        ),
        case(
            "delete_milestone",
            "DELETE",
            format!("{repo}/milestones/1"),
            None,
        ),
        case(
            "set_issue_milestone",
            "PUT",
            format!("{repo}/issues/1/milestone/1"),
            None,
        ),
        case(
            "clear_issue_milestone",
            "DELETE",
            format!("{repo}/issues/1/milestone"),
            None,
        ),
        case(
            "set_issue_settings",
            "PUT",
            format!("{repo}/issue-settings"),
            Some(json!({"open_to": "nobody"})),
        ),
        case(
            "assemble_object",
            "POST",
            format!("{repo}/objects/assemble"),
            Some(json!({"chunks": []})),
        ),
        case(
            "add_user",
            "POST",
            format!("{repo}/users"),
            Some(json!({"username": "erin", "password": PASSWORD, "role": "reader"})),
        ),
        case(
            "create_invite",
            "POST",
            format!("{repo}/invites"),
            Some(json!({"role": "reader", "hours": 2})),
        ),
        case(
            "revoke_invite",
            "DELETE",
            format!("{repo}/invites/nope"),
            None,
        ),
        case(
            "set_member",
            "PUT",
            format!("{repo}/members/dave"),
            Some(json!({"role": "reader"})),
        ),
        case(
            "remove_repo_member",
            "DELETE",
            format!("{repo}/members/dave"),
            None,
        ),
        case(
            "set_role",
            "PUT",
            format!("{repo}/roles/reader"),
            Some(json!({"permissions": ["read"]})),
        ),
    ];
    if org {
        let base = format!("/v1/orgs/{owner}");
        cases.extend([
            case(
                "add_member",
                "POST",
                format!("{base}/members"),
                Some(json!({"user": "carol"})),
            ),
            case(
                "cancel_invitation",
                "DELETE",
                format!("{base}/invitations/carol"),
                None,
            ),
            case(
                "accept_invitation",
                "POST",
                format!("/v1/me/invitations/{owner}/accept"),
                None,
            ),
            case(
                "set_member_role",
                "PATCH",
                format!("{base}/members/bob"),
                Some(json!({"role": "owner"})),
            ),
            case(
                "remove_member",
                "DELETE",
                format!("{base}/members/bob"),
                None,
            ),
            case(
                "set_org_settings",
                "PUT",
                format!("{base}/settings"),
                Some(json!({"exclusive_read_only": false})),
            ),
            case(
                "set_repo_policy",
                "PUT",
                format!("{base}/repo-policy"),
                Some(json!({"member_creation": "both"})),
            ),
            case(
                "set_org_requirement",
                "PUT",
                format!("{base}/two-factor"),
                Some(json!({"required": true})),
            ),
            case(
                "set_creation_rule",
                "PUT",
                format!("{base}/repo-policy/rules/allow/role/member"),
                Some(json!({"scope": "both"})),
            ),
            case(
                "remove_creation_rule",
                "DELETE",
                format!("{base}/repo-policy/rules/allow/role/member"),
                None,
            ),
            case(
                "create_team",
                "POST",
                format!("{base}/teams"),
                Some(json!({"name": "code"})),
            ),
            case(
                "update_team",
                "PATCH",
                format!("{base}/teams/art"),
                Some(json!({"name": "Art"})),
            ),
            case("delete_team", "DELETE", format!("{base}/teams/art"), None),
            case(
                "add_team_member",
                "PUT",
                format!("{base}/teams/art/members/alice"),
                None,
            ),
            case(
                "remove_team_member",
                "DELETE",
                format!("{base}/teams/art/members/bob"),
                None,
            ),
            case(
                "set_repo_team",
                "PUT",
                format!("{repo}/teams/art"),
                Some(json!({"role": "admin"})),
            ),
            case(
                "remove_repo_team",
                "DELETE",
                format!("{repo}/teams/art"),
                None,
            ),
            case(
                "set_base_role",
                "PUT",
                format!("{repo}/base-role"),
                Some(json!({"role": "reader"})),
            ),
            case(
                "create_repo_webhook",
                "POST",
                format!("{repo}/webhooks"),
                Some(json!({"name": "ci", "url": "https://example.com/hook"})),
            ),
            case(
                "update_repo_webhook",
                "PATCH",
                format!("{repo}/webhooks/1"),
                Some(json!({"enabled": false})),
            ),
            case(
                "delete_repo_webhook",
                "DELETE",
                format!("{repo}/webhooks/1"),
                None,
            ),
            case(
                "rotate_repo_webhook_secret",
                "POST",
                format!("{repo}/webhooks/1/secrets"),
                None,
            ),
            case(
                "retire_repo_webhook_secret",
                "DELETE",
                format!("{repo}/webhooks/1/secrets/1"),
                None,
            ),
            case(
                "redeliver_repo_webhook",
                "POST",
                format!("{repo}/webhooks/1/deliveries/x/redeliver"),
                None,
            ),
            case(
                "ping_repo_webhook",
                "POST",
                format!("{repo}/webhooks/1/ping"),
                None,
            ),
            case(
                "create_org_webhook",
                "POST",
                format!("{base}/webhooks"),
                Some(json!({"name": "ci", "url": "https://example.com/hook"})),
            ),
            case(
                "update_org_webhook",
                "PATCH",
                format!("{base}/webhooks/1"),
                Some(json!({"enabled": false})),
            ),
            case(
                "delete_org_webhook",
                "DELETE",
                format!("{base}/webhooks/1"),
                None,
            ),
            case(
                "rotate_org_webhook_secret",
                "POST",
                format!("{base}/webhooks/1/secrets"),
                None,
            ),
            case(
                "retire_org_webhook_secret",
                "DELETE",
                format!("{base}/webhooks/1/secrets/1"),
                None,
            ),
            case(
                "redeliver_org_webhook",
                "POST",
                format!("{base}/webhooks/1/deliveries/x/redeliver"),
                None,
            ),
            case(
                "ping_org_webhook",
                "POST",
                format!("{base}/webhooks/1/ping"),
                None,
            ),
            case(
                "update_org_profile",
                "PUT",
                format!("{base}/profile"),
                Some(json!({"description": "x"})),
            ),
            case("put_org_avatar", "PUT", format!("{base}/avatar"), None),
            case(
                "delete_org_avatar",
                "DELETE",
                format!("{base}/avatar"),
                None,
            ),
            case("delete_org", "DELETE", base, None),
        ]);
    }
    cases
}

pub(crate) const UPLOADS: [&str; 2] = ["put_object", "put_chunk"];

/// Operations that stay open under a freeze, and why.
const EXEMPT: &[(&str, &str)] = &[
    ("release", "releasing a lock continues"),
    ("force_unlock", "removing a lock continues"),
    ("owner_force_unlock", "removing a lock continues"),
    ("fetch", "a read"),
    ("fetch_packed", "a read"),
    ("preview_merge", "a read"),
    ("preview_policy", "a read"),
    ("missing_objects", "a read"),
    ("create_org", "makes a new owner, not a write under one"),
    ("decline_invitation", "declining only removes an offer"),
    (
        "put_watch",
        "the caller's own preference, not a change to the owner's data",
    ),
    (
        "delete_watch",
        "the caller's own preference, not a change to the owner's data",
    ),
    ("admin_create_org", "an operator action"),
    ("admin_delete_org", "an operator action"),
    ("set_owner_limits", "an operator action"),
    ("create_resource_owner", "an operator action"),
    ("delete_resource_owner", "an operator action"),
    ("set_resource_owner_limits", "an operator action"),
    ("add_resource_owner_member", "an operator action"),
    ("remove_resource_owner_member", "an operator action"),
    (
        "set_repo_storage_cap",
        "refused for the owner's own request, open to an operator (tests/repo_storage_cap.rs)",
    ),
    ("create_service_credential", "an operator action"),
    ("revoke_service_credential", "an operator action"),
    ("grant_admin", "an operator action"),
    ("set_access_mode", "an operator action"),
    ("set_registration_mode", "an operator action"),
    ("revoke_admin", "an operator action"),
    ("approve", "an operator action"),
    ("add_account", "an operator action"),
    ("resend_confirmation", "an operator action"),
    ("send_test_email", "an operator action that writes nothing"),
    (
        "create_server_invitation",
        "an operator action; a grant into a frozen owner is refused (tests/server_invitations.rs)",
    ),
    ("revoke_server_invitation", "an operator action"),
    ("create_announcement", "server-wide, not under an owner"),
    ("update_announcement", "server-wide, not under an owner"),
    ("delete_announcement", "server-wide, not under an owner"),
    ("disable", "an operator action"),
    ("enable", "an operator action"),
    ("admin_delete_account", "an operator action"),
    (
        "schedule_account_deletion",
        "refused as account_frozen while the account is frozen (core account_deletion tests)",
    ),
    (
        "restore_account_deletion",
        "undoing a deletion stays possible",
    ),
    (
        "start_access_session",
        "an operator action: a frozen account can still be looked at",
    ),
    ("end_access_session", "an operator action"),
    (
        "leave_access_session",
        "ends the administrator's own access session",
    ),
    ("freeze_owner", "an operator action"),
    ("unfreeze_owner", "an operator action"),
    ("restrict_repo", "an operator action"),
    ("lift_repo_restriction", "an operator action"),
    ("create_webhook", "server-wide, not under an owner"),
    ("update_webhook", "server-wide, not under an owner"),
    ("delete_webhook", "server-wide, not under an owner"),
    ("rotate_webhook_secret", "server-wide, not under an owner"),
    ("retire_webhook_secret", "server-wide, not under an owner"),
    ("redeliver_webhook", "server-wide, not under an owner"),
    ("add_key", "credentials stay manageable"),
    ("delete_key", "credentials stay manageable"),
    ("create_token", "credentials stay manageable"),
    ("revoke_token", "credentials stay manageable"),
    ("unlink_identity", "credentials stay manageable"),
    ("link", "credentials stay manageable"),
    ("change_password", "credentials stay manageable"),
    ("begin_totp", "credentials stay manageable"),
    ("confirm_totp", "credentials stay manageable"),
    ("recovery_codes", "credentials stay manageable"),
    ("remove_factor", "credentials stay manageable"),
    ("verify_second_factor", "credentials stay manageable"),
    ("begin_registration", "credentials stay manageable"),
    ("finish_registration", "credentials stay manageable"),
    ("rename_passkey", "credentials stay manageable"),
    ("remove_passkey", "credentials stay manageable"),
    ("begin_verify", "credentials stay manageable"),
    ("finish_verify", "credentials stay manageable"),
    ("reset_two_factor", "credentials stay manageable"),
    ("revoke_all_sessions", "credentials stay manageable"),
    ("set_server_requirement", "server administration"),
    ("dismiss_notice", "contact details stay manageable"),
    ("add_email", "contact details stay manageable"),
    ("resend_email", "contact details stay manageable"),
    ("set_primary_email", "contact details stay manageable"),
    ("delete_email", "contact details stay manageable"),
    ("set_commit_email", "contact details stay manageable"),
    ("update_preferences", "display choices stay manageable"),
    (
        "rename_account",
        "refused as owner_frozen while frozen (core self_service tests)",
    ),
    (
        "update_profile",
        "the account's own settings, not content under an owner",
    ),
    (
        "put_avatar",
        "the account's own settings, not content under an owner",
    ),
    (
        "delete_avatar",
        "the account's own settings, not content under an owner",
    ),
    (
        "put_star",
        "the account's own mark, not content under an owner",
    ),
    (
        "delete_star",
        "the account's own mark, not content under an owner",
    ),
    ("login", "sign-in is unchanged"),
    ("sign_in", "sign-in is unchanged"),
    ("begin_sign_in", "sign-in is unchanged"),
    ("finish_sign_in", "sign-in is unchanged"),
    ("sign_out", "sign-in is unchanged"),
    ("end_mine", "credentials stay manageable"),
    ("end_all_mine", "credentials stay manageable"),
    (
        "register",
        "sign-up; an invitation to a frozen owner is refused in core",
    ),
    ("resend_verification", "sign-up"),
    ("request_password_reset", "account recovery"),
    ("reset_password", "account recovery"),
    ("verify_email", "sign-up"),
    ("complete_setup", "first-run setup"),
];

#[tokio::test]
async fn every_write_operation_is_either_refused_under_a_freeze_or_listed_as_exempt() {
    let app = server().await;
    let doc: Value =
        serde_json::from_slice(&send(&app, "root", "GET", "/openapi.json", None).await.body)
            .unwrap();
    let mut writes = BTreeSet::new();
    for (_, item) in doc["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            if method != "get" {
                writes.insert(op["operationId"].as_str().unwrap().to_string());
            }
        }
    }
    let mut covered: BTreeSet<String> = UPLOADS.iter().map(|s| s.to_string()).collect();
    covered.extend(
        write_cases("acme", true, "c")
            .into_iter()
            .chain(write_cases("alice", false, "c"))
            .map(|c| c.operation.to_string()),
    );
    covered.extend(EXEMPT.iter().map(|(op, _)| op.to_string()));
    let unclassified: Vec<_> = writes.difference(&covered).collect();
    assert!(
        unclassified.is_empty(),
        "a write operation is neither tested under a freeze nor listed as exempt: {unclassified:?}"
    );
    let stale: Vec<_> = covered.difference(&writes).collect();
    assert!(stale.is_empty(), "no such operation: {stale:?}");
}

pub(crate) struct Fixture {
    pub(crate) app: Router,
    pub(crate) alice: String,
    pub(crate) bob: String,
    pub(crate) content: String,
}

pub(crate) async fn fixture() -> Fixture {
    let app = server().await;
    let alice = token_for(&app, "alice").await;
    let bob = token_for(&app, "bob").await;
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "acme"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs/acme/members",
        Some(json!({"user": "bob"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let r = send(&app, &bob, "POST", "/v1/me/invitations/acme/accept", None).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs/acme/teams",
        Some(json!({"name": "art"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    send(
        &app,
        &alice,
        "PUT",
        "/v1/orgs/acme/teams/art/members/bob",
        None,
    )
    .await;
    let mut content = String::new();
    for owner in ["alice", "acme"] {
        let r = send(
            &app,
            &alice,
            "POST",
            "/v1/repos",
            Some(json!({"starter_policy": false, "owner": owner, "name": "game"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "{owner}");
        let r = put(
            &app,
            &alice,
            &format!("/v1/repos/{owner}/game/objects"),
            "before",
        )
        .await;
        content = r.json::<api::PutObjectResponse>().content;
        let r = send(
            &app,
            &alice,
            "POST",
            &format!("/v1/repos/{owner}/game/checkin"),
            Some(json!({"path": "Source/a.cpp", "content": content, "message": "first"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{owner}: {}", r.code());
        let r = send(
            &app,
            &alice,
            "POST",
            &format!("/v1/repos/{owner}/game/branches"),
            Some(json!({"name": "old"})),
        )
        .await;
        assert!(r.status.is_success(), "{owner}: {}", r.code());
    }
    let r = send(
        &app,
        &alice,
        "PUT",
        "/v1/repos/acme/game/teams/art",
        Some(json!({"role": "writer"})),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.code());
    Fixture {
        app,
        alice,
        bob,
        content,
    }
}

pub(crate) async fn repo_state(app: &Router, who: &str, owner: &str) -> Vec<Value> {
    let mut seen = Vec::new();
    for uri in [
        format!("/v1/repos/{owner}/game"),
        format!("/v1/repos/{owner}/game/branches"),
        format!("/v1/repos/{owner}/game/locks"),
        format!("/v1/repos/{owner}/game/members"),
        format!("/v1/repos/{owner}/game/invites"),
        format!("/v1/repos/{owner}/game/roles"),
        format!("/v1/repos/{owner}/game/audit"),
        format!("/v1/repos?owner={owner}"),
        format!("/v1/repos?owner={owner}&include=public"),
    ] {
        let r = send(app, who, "GET", &uri, None).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.code());
        seen.push(serde_json::from_slice(&r.body).unwrap());
    }
    if owner == "acme" {
        for uri in [
            "/v1/orgs/acme/members",
            "/v1/orgs/acme/teams",
            "/v1/orgs/acme/repo-policy",
            "/v1/orgs/acme/audit",
        ] {
            let r = send(app, who, "GET", uri, None).await;
            assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.code());
            seen.push(serde_json::from_slice(&r.body).unwrap());
        }
    }
    seen
}

#[tokio::test]
async fn every_write_route_is_refused_for_a_frozen_user_and_organization_and_works_again_after() {
    let f = fixture().await;
    let root = "root";
    let billing = service(&f.app, "billing", &["manage_freeze"]).await;

    for (owner, org) in [("alice", false), ("acme", true)] {
        let r = if owner == "alice" {
            freeze(&f.app, &billing, owner, "plan lapsed").await
        } else {
            freeze(&f.app, root, owner, "abuse report").await
        };
        assert_eq!(r.status, StatusCode::OK, "{owner}");
        let frozen_before = repo_state(&f.app, &f.alice, owner).await;

        for actor in [f.alice.as_str(), "alice"] {
            for c in write_cases(owner, org, &f.content) {
                let r = send(&f.app, actor, c.method, &c.uri, c.body.clone()).await;
                assert!(
                    r.is(StatusCode::FORBIDDEN, "owner_frozen"),
                    "{owner} {} as {} {} {}: {} {}",
                    c.operation,
                    if actor == "alice" { "session" } else { "token" },
                    c.method,
                    c.uri,
                    r.status,
                    r.code()
                );
            }
            for route in UPLOADS {
                let uri = match route {
                    "put_object" => format!("/v1/repos/{owner}/game/objects"),
                    _ => format!("/v1/repos/{owner}/game/objects/chunk"),
                };
                let r = put(&f.app, actor, &uri, "more").await;
                assert!(
                    r.is(StatusCode::FORBIDDEN, "owner_frozen"),
                    "{owner} {route}"
                );
            }
        }
        if org {
            // A member with write access is refused too, not only the owner.
            let r = send(
                &f.app,
                &f.bob,
                "POST",
                "/v1/repos/acme/game/checkout",
                Some(json!({"path": "Content/x.umap"})),
            )
            .await;
            assert!(r.is(StatusCode::FORBIDDEN, "owner_frozen"), "{}", r.code());
        }
        assert_eq!(
            repo_state(&f.app, &f.alice, owner).await,
            frozen_before,
            "{owner}: a refused write leaves nothing behind"
        );

        let r = unfreeze(&f.app, root, owner).await;
        assert_eq!(r.status, StatusCode::OK);
        for c in write_cases(owner, org, &f.content) {
            let r = send(&f.app, &f.alice, c.method, &c.uri, c.body.clone()).await;
            assert_ne!(r.code(), "owner_frozen", "{owner} {}", c.operation);
        }
    }
}

#[tokio::test]
async fn reads_sign_in_and_releasing_a_lock_continue_under_a_freeze() {
    let f = fixture().await;
    let r = send(
        &f.app,
        &f.alice,
        "POST",
        "/v1/repos/alice/game/checkout",
        Some(json!({"path": "Content/held.umap"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.code());
    let held = f.alice.as_str();
    assert_eq!(
        freeze(&f.app, "root", "alice", "plan lapsed").await.status,
        StatusCode::OK
    );

    for uri in [
        "/v1/repos/alice/game",
        "/v1/repos/alice/game/files",
        "/v1/repos/alice/game/tree",
        "/v1/repos/alice/game/summary",
        "/v1/repos/alice/game/history?path=Source/a.cpp",
        "/v1/repos/alice/game/commits",
        "/v1/repos/alice/game/snapshot",
        "/v1/repos/alice/game/locks",
        "/v1/repos/alice/game/branches",
        "/v1/repos/alice/game/verify",
        "/v1/repos/alice/game/usage",
        "/v1/me",
        "/v1/me/locks",
        "/v1/me/activity",
        "/v1/owners/alice/limits",
        "/v1/owners/alice/usage",
        "/v1/owners/alice/freeze",
    ] {
        let r = send(&f.app, held, "GET", uri, None).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.code());
    }
    let r = send(
        &f.app,
        held,
        "POST",
        "/v1/repos/alice/game/fetch",
        Some(json!({"wants": [], "haves": []})),
    )
    .await;
    assert_ne!(r.code(), "owner_frozen");
    let r = send(
        &f.app,
        held,
        "POST",
        "/v1/repos/alice/game/objects/missing",
        Some(json!({"hashes": []})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    let login = send(
        &f.app,
        "root",
        "POST",
        "/v1/login",
        Some(json!({"username": "alice", "password": PASSWORD})),
    )
    .await;
    assert_eq!(login.status, StatusCode::OK);
    let r = send(
        &f.app,
        held,
        "POST",
        "/v1/repos/alice/game/release",
        Some(json!({"path": "Content/held.umap"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.code());
    let r = send(&f.app, held, "GET", "/v1/repos/alice/game/locks", None).await;
    assert_eq!(r.json::<api::LockPage>().locks.len(), 0);
    let r = send(
        &f.app,
        held,
        "POST",
        "/v1/tokens",
        Some(cred::token_body("ci", ["alice/game"], ["read"])),
    )
    .await;
    assert_ne!(r.code(), "owner_frozen");
    let r = send(
        &f.app,
        held,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "mine"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.code());
}

#[tokio::test]
async fn the_state_and_the_administrative_routes_enforce_who_may_set_and_see_it() {
    let f = fixture().await;
    let outsider = token_for(&f.app, "mallory").await;
    let accounts = service(&f.app, "accounts", &["manage_accounts"]).await;
    let billing = service(&f.app, "billing", &["manage_freeze"]).await;

    let r = freeze(&f.app, &f.alice, "acme", "x").await;
    assert!(r.is(StatusCode::FORBIDDEN, "server_admin_required"));
    let r = freeze(&f.app, &accounts, "acme", "x").await;
    assert!(r.is(StatusCode::FORBIDDEN, "service_scope_required"));
    let r = unfreeze(&f.app, &accounts, "acme").await;
    assert!(r.is(StatusCode::FORBIDDEN, "service_scope_required"));
    let r = freeze(&f.app, "root", "acme", "   ").await;
    assert!(r.is(StatusCode::BAD_REQUEST, "invalid_request"));
    let r = freeze(&f.app, "root", "nobody", "x").await;
    assert!(r.is(StatusCode::NOT_FOUND, "user_not_found"));

    let r = send(&f.app, &f.bob, "GET", "/v1/owners/acme/freeze", None).await;
    let calm = r.json::<api::OwnerFreeze>();
    assert!(!calm.frozen && calm.frozen_at.is_none() && calm.reason.is_none());
    assert_eq!(calm.kind, api::OwnerKind::Org);

    let r = freeze(&f.app, &billing, "acme", "plan lapsed").await;
    assert_eq!(r.status, StatusCode::OK);
    let set = r.json::<api::OwnerFreeze>();
    assert!(set.frozen && set.frozen_at.is_some());
    assert_eq!(set.reason.as_deref(), Some("plan lapsed"));
    for viewer in [&f.alice, &f.bob, &billing] {
        let r = send(&f.app, viewer, "GET", "/v1/owners/acme/freeze", None).await;
        assert_eq!(r.json::<api::OwnerFreeze>(), set);
    }
    let r = send(&f.app, &outsider, "GET", "/v1/owners/acme/freeze", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "not_namespace_owner"));
    let r = send(&f.app, &accounts, "GET", "/v1/owners/acme/freeze", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "service_scope_required"));
    let r = send(&f.app, &f.bob, "GET", "/v1/owners/alice/freeze", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "not_namespace_owner"));

    let r = freeze(&f.app, "root", "acme", "abuse report").await;
    assert_eq!(
        r.json::<api::OwnerFreeze>().reason.as_deref(),
        Some("abuse report")
    );
    let r = unfreeze(&f.app, &billing, "acme").await;
    assert!(!r.json::<api::OwnerFreeze>().frozen);
    let r = unfreeze(&f.app, &billing, "acme").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!r.json::<api::OwnerFreeze>().frozen);

    let r = send(&f.app, "root", "GET", "/v1/admin/audit", None).await;
    let actions: Vec<_> = r
        .json::<api::AuditPage>()
        .entries
        .into_iter()
        .filter(|e| e.action.starts_with("owner_"))
        .map(|e| (e.action, e.detail))
        .collect();
    assert_eq!(
        actions,
        [
            ("owner_unfrozen".to_string(), "acme unfrozen".to_string()),
            (
                "owner_frozen".to_string(),
                "acme frozen: abuse report".to_string()
            ),
            (
                "owner_frozen".to_string(),
                "acme frozen: plan lapsed".to_string()
            ),
        ]
    );
    let r = send(&f.app, &f.alice, "GET", "/v1/orgs/acme/audit", None).await;
    let org_actors: Vec<_> = r
        .json::<api::AuditPage>()
        .entries
        .into_iter()
        .filter(|e| e.action.starts_with("owner_"))
        .map(|e| e.actor)
        .collect();
    assert_eq!(org_actors, ["@service:billing", "root", "@service:billing"]);
}

#[tokio::test]
async fn reading_the_freeze_needs_a_full_scope_credential() {
    let f = fixture().await;
    let perms = ["read"];
    let mut tokens = Vec::new();
    for (session, repos) in [
        (&f.alice, ["alice/game"]),
        (&f.alice, ["acme/game"]),
        (&f.bob, ["acme/game"]),
    ] {
        let r = send(
            &f.app,
            session,
            "POST",
            "/v1/tokens",
            Some(cred::token_body("t", repos, perms)),
        )
        .await;
        assert!(
            r.status.is_success(),
            "{}",
            String::from_utf8_lossy(&r.body)
        );
        tokens.push(r.json::<api::CreatedToken>().token);
    }
    let [scoped, org_owner_scoped, member_scoped] = &tokens[..] else {
        unreachable!()
    };
    let billing = service(&f.app, "billing", &["manage_freeze"]).await;
    let accounts = service(&f.app, "accounts", &["manage_accounts"]).await;

    let get = |who: &str, owner: &str| {
        let (app, who, uri) = (
            f.app.clone(),
            who.to_string(),
            format!("/v1/owners/{owner}/freeze"),
        );
        async move { send(&app, &who, "GET", &uri, None).await }
    };
    assert_eq!(get("", "alice").await.status, StatusCode::UNAUTHORIZED);
    for (who, owner) in [
        (&f.alice, "alice"),
        (&f.alice, "acme"),
        (&f.bob, "acme"),
        (&billing, "alice"),
        (&"root".to_string(), "alice"),
        (&"alice".to_string(), "alice"),
    ] {
        let r = get(who, owner).await;
        assert_eq!(r.status, StatusCode::OK, "{owner}: {}", r.code());
    }
    for (who, owner) in [
        (scoped, "alice"),
        (org_owner_scoped, "acme"),
        (member_scoped, "acme"),
        (scoped, "nobody"),
    ] {
        let r = get(who, owner).await;
        assert!(
            r.is(StatusCode::FORBIDDEN, "forbidden"),
            "{owner}: {}",
            r.code()
        );
    }
    let r = get(&accounts, "alice").await;
    assert!(r.is(StatusCode::FORBIDDEN, "service_scope_required"));
}
