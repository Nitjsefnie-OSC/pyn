//! Issues over HTTP: what each caller reads, what each may write, and the limits.

use std::sync::Arc;

use crate::cred;
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::Utc;
use cred::{Cred, WithCred};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessMode, AccessService, AuthProvider, ManualClock, RateLimits,
    RegistrationMode, Repositories, Rules,
};
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const REPO: &str = "/v1/repos/alice/game";
const PASSWORD: &str = "correct horse battery";

struct World {
    app: Router,
    /// Admin of the repository.
    alice: Cred,
    /// Reader.
    rita: Cred,
    /// Writer.
    walt: Cred,
    /// No role.
    olive: Cred,
    out: Cred,
}

async fn call(
    app: &Router,
    who: &Cred,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri).cred(who);
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    let r = app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let status = r.status();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

impl World {
    async fn send(
        &self,
        who: &Cred,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        call(&self.app, who, method, &format!("{REPO}{path}"), body).await
    }

    async fn get(&self, who: &Cred, path: &str) -> (StatusCode, Value) {
        self.send(who, Method::GET, path, None).await
    }

    async fn ok(&self, who: &Cred, method: Method, path: &str, body: Option<Value>) -> Value {
        let (status, v) = self.send(who, method.clone(), path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {v}");
        v
    }

    async fn post(&self, who: &Cred, path: &str, body: Value) -> Value {
        self.ok(who, Method::POST, path, Some(body)).await
    }

    async fn refused(
        &self,
        who: &Cred,
        method: Method,
        path: &str,
        body: Option<Value>,
        code: &str,
    ) {
        let (status, v) = self.send(who, method.clone(), path, body).await;
        assert_eq!(v["code"], code, "{method} {path}: {status} {v}");
    }
}

async fn world(limits: RateLimits) -> World {
    let clock = Arc::new(ManualClock::new(Utc::now()));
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
            access_mode: AccessMode::Public,
            limits,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    let repos = Arc::new(Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    ));
    let app = router(AppState {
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
    });
    let mut creds = Vec::new();
    for user in ["alice", "rita", "walt", "olive"] {
        let body = json!({"username": user, "password": PASSWORD});
        let (status, v) = call(
            &app,
            &Cred::SignedOut,
            Method::POST,
            "/v1/register",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        let (_, v) = call(
            &app,
            &Cred::SignedOut,
            Method::POST,
            "/v1/login",
            Some(body),
        )
        .await;
        creds.push(Cred::token(v["token"].as_str().unwrap()));
    }
    let [alice, rita, walt, olive] = <[Cred; 4]>::try_from(creds).ok().unwrap();
    let w = World {
        app,
        alice,
        rita,
        walt,
        olive,
        out: Cred::SignedOut,
    };
    let new = json!({"name": "game", "visibility": "public", "starter_policy": false});
    let (status, v) = call(&w.app, &w.alice, Method::POST, "/v1/repos", Some(new)).await;
    assert!(status.is_success(), "{v}");
    for (user, role) in [("rita", "reader"), ("walt", "writer")] {
        w.ok(
            &w.alice,
            Method::PUT,
            &format!("/members/{user}"),
            Some(json!({"role": role})),
        )
        .await;
    }
    w
}

/// Issue 1 is public with an internal comment, issue 2 is internal.
async fn seeded() -> World {
    let w = world(RateLimits::default()).await;
    w.post(&w.alice, "/issues", json!({"title": "shown"})).await;
    w.post(
        &w.alice,
        "/issues/1/comments",
        json!({"body": "open words"}),
    )
    .await;
    w.post(
        &w.alice,
        "/issues/1/comments",
        json!({"body": "hush words", "internal": true}),
    )
    .await;
    w.post(
        &w.alice,
        "/issues",
        json!({"title": "hush title", "internal": true}),
    )
    .await;
    w.post(
        &w.alice,
        "/issues/2/comments",
        json!({"body": "hush words"}),
    )
    .await;
    w.ok(
        &w.alice,
        Method::PATCH,
        "/issues/2",
        Some(json!({"title": "hush renamed"})),
    )
    .await;
    w
}

/// Signed out and role-less see nothing internal on the route; a member does.
async fn leaks_nothing(w: &World, path: &str) {
    for (who, cred) in [("signed out", &w.out), ("role-less", &w.olive)] {
        let (status, v) = w.get(cred, path).await;
        assert!(status.is_success(), "{path} {who}: {status} {v}");
        assert!(!v.to_string().contains("hush"), "{path} {who}: {v}");
    }
    let (status, v) = w.get(&w.rita, path).await;
    assert!(status.is_success(), "{path} member: {status} {v}");
}

#[tokio::test]
async fn the_issue_list_leaks_nothing_internal() {
    let w = seeded().await;
    leaks_nothing(&w, "/issues").await;
    let (_, v) = w.get(&w.olive, "/issues").await;
    assert_eq!(
        (&v["total"], &v["issues"][0]["comments"]),
        (&json!(1), &json!(1))
    );
    let (_, v) = w.get(&w.rita, "/issues").await;
    assert_eq!(
        (&v["total"], &v["issues"][1]["comments"]),
        (&json!(2), &json!(2))
    );
}

#[tokio::test]
async fn one_issue_leaks_nothing_internal() {
    let w = seeded().await;
    leaks_nothing(&w, "/issues/1").await;
    for cred in [&w.out, &w.olive] {
        w.refused(cred, Method::GET, "/issues/2", None, "issue_not_found")
            .await;
    }
    w.ok(&w.rita, Method::GET, "/issues/2", None).await;
}

#[tokio::test]
async fn the_comments_of_an_issue_leak_nothing_internal() {
    let w = seeded().await;
    leaks_nothing(&w, "/issues/1/comments").await;
    for cred in [&w.out, &w.olive] {
        w.refused(
            cred,
            Method::GET,
            "/issues/2/comments",
            None,
            "issue_not_found",
        )
        .await;
    }
    let (_, v) = w.get(&w.rita, "/issues/1/comments").await;
    assert_eq!(v["comments"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn the_timeline_of_an_issue_leaks_nothing_internal() {
    let w = seeded().await;
    w.ok(
        &w.walt,
        Method::PATCH,
        "/issues/1",
        Some(json!({"title": "hush", "internal": true})),
    )
    .await;
    w.ok(
        &w.walt,
        Method::PATCH,
        "/issues/1",
        Some(json!({"title": "shown", "internal": false})),
    )
    .await;
    leaks_nothing(&w, "/issues/1/events").await;
    for cred in [&w.out, &w.olive] {
        w.refused(
            cred,
            Method::GET,
            "/issues/2/events",
            None,
            "issue_not_found",
        )
        .await;
    }
}

#[tokio::test]
async fn labels_and_settings_are_read_by_anyone_who_reads_the_repository() {
    let w = seeded().await;
    w.post(
        &w.alice,
        "/labels",
        json!({"name": "bug", "color": "FF0000"}),
    )
    .await;
    for path in ["/labels", "/issue-settings"] {
        leaks_nothing(&w, path).await;
    }
}

#[tokio::test]
async fn an_account_without_a_role_writes_only_its_own_and_never_internal() {
    let w = seeded().await;
    w.refused(
        &w.out,
        Method::POST,
        "/issues",
        Some(json!({"title": "t"})),
        "unauthenticated",
    )
    .await;
    let mine = w.post(&w.olive, "/issues", json!({"title": "mine"})).await;
    assert_eq!(mine["number"], 3);
    w.post(&w.olive, "/issues/1/comments", json!({"body": "me too"}))
        .await;
    w.ok(
        &w.olive,
        Method::PATCH,
        "/issues/3",
        Some(json!({"body": "more"})),
    )
    .await;
    for (path, body) in [
        ("/issues", json!({"title": "t", "internal": true})),
        ("/issues/1/comments", json!({"body": "b", "internal": true})),
    ] {
        w.refused(
            &w.olive,
            Method::POST,
            path,
            Some(body),
            "issues_restricted",
        )
        .await;
    }
    for (method, path, body) in [
        (Method::PATCH, "/issues/1", Some(json!({"title": "x"}))),
        (Method::PATCH, "/issues/3", Some(json!({"internal": true}))),
        (Method::POST, "/issues/1/close", Some(json!({}))),
        (
            Method::PATCH,
            "/issues/1/comments/1",
            Some(json!({"body": "x"})),
        ),
        (Method::PUT, "/issues/3/assignees/walt", None),
        (Method::DELETE, "/issues/1/comments/1", None),
        (
            Method::POST,
            "/labels",
            Some(json!({"name": "x", "color": "000000"})),
        ),
    ] {
        w.refused(&w.olive, method, path, body, "forbidden").await;
    }
    w.refused(
        &w.olive,
        Method::PATCH,
        "/issues/2",
        Some(json!({"body": "x"})),
        "issue_not_found",
    )
    .await;
}

#[tokio::test]
async fn an_author_reopens_only_what_they_closed() {
    let w = seeded().await;
    w.post(&w.olive, "/issues", json!({"title": "mine"})).await;
    w.post(&w.olive, "/issues/3/close", json!({})).await;
    w.ok(&w.olive, Method::POST, "/issues/3/reopen", None).await;
    w.post(&w.walt, "/issues/3/close", json!({"reason": "not_planned"}))
        .await;
    w.refused(
        &w.olive,
        Method::POST,
        "/issues/3/reopen",
        None,
        "forbidden",
    )
    .await;
    w.refused(
        &w.olive,
        Method::POST,
        "/issues/3/close",
        Some(json!({})),
        "forbidden",
    )
    .await;
    w.ok(&w.walt, Method::POST, "/issues/3/reopen", None).await;
}

#[tokio::test]
async fn each_role_does_what_it_is_for() {
    let w = seeded().await;
    w.refused(
        &w.rita,
        Method::PATCH,
        "/issues/1",
        Some(json!({"title": "x"})),
        "forbidden",
    )
    .await;
    let label = json!({"name": "bug", "color": "ff0000"});
    w.refused(
        &w.walt,
        Method::POST,
        "/labels",
        Some(label.clone()),
        "forbidden",
    )
    .await;
    let id = w.post(&w.alice, "/labels", label).await["id"]
        .as_u64()
        .unwrap();
    w.ok(
        &w.walt,
        Method::PUT,
        &format!("/issues/1/labels/{id}"),
        None,
    )
    .await;
    let issue = w
        .ok(&w.walt, Method::PUT, "/issues/1/assignees/rita", None)
        .await;
    assert_eq!(issue["assignees"][0]["user"], "rita");
    w.refused(
        &w.walt,
        Method::PUT,
        "/issues/1/assignees/olive",
        None,
        "invalid_request",
    )
    .await;
    let (_, shown) = w.get(&w.out, "/issues/1").await;
    assert_eq!(shown["assignees"][0]["user"], "rita");
    let (_, v) = w.get(&w.out, "/issues?label=BUG").await;
    assert_eq!(v["total"], 1);
    w.ok(&w.walt, Method::DELETE, "/issues/1/comments/1", None)
        .await;
    let closed = json!({"open_to": "nobody"});
    w.refused(
        &w.walt,
        Method::PUT,
        "/issue-settings",
        Some(closed),
        "forbidden",
    )
    .await;
}

#[tokio::test]
async fn the_repository_setting_limits_who_opens_and_comments() {
    let w = seeded().await;
    let open = json!({"title": "t"});
    for (open_to, member) in [("members", true), ("nobody", false)] {
        w.ok(
            &w.alice,
            Method::PUT,
            "/issue-settings",
            Some(json!({"open_to": open_to})),
        )
        .await;
        w.refused(
            &w.olive,
            Method::POST,
            "/issues",
            Some(open.clone()),
            "issues_restricted",
        )
        .await;
        let body = Some(json!({"body": "b"}));
        w.refused(
            &w.olive,
            Method::POST,
            "/issues/1/comments",
            body,
            "issues_restricted",
        )
        .await;
        let (status, v) = w
            .send(&w.rita, Method::POST, "/issues", Some(open.clone()))
            .await;
        assert_eq!(status.is_success(), member, "{open_to}: {v}");
    }
}

#[tokio::test]
async fn hourly_limits_differ_for_members_and_outsiders() {
    let w = world(RateLimits {
        issues_per_outsider: 1,
        issues_per_member: 2,
        comments_per_outsider: 1,
        comments_per_member: 0,
        ..RateLimits::default()
    })
    .await;
    for (who, allowed) in [(&w.olive, 1), (&w.rita, 2)] {
        for _ in 0..allowed {
            w.post(who, "/issues", json!({"title": "t"})).await;
        }
        w.refused(
            who,
            Method::POST,
            "/issues",
            Some(json!({"title": "t"})),
            "too_many_attempts",
        )
        .await;
    }
    w.post(&w.olive, "/issues/1/comments", json!({"body": "b"}))
        .await;
    w.refused(
        &w.olive,
        Method::POST,
        "/issues/1/comments",
        Some(json!({"body": "b"})),
        "too_many_attempts",
    )
    .await;
    for _ in 0..3 {
        w.post(&w.rita, "/issues/1/comments", json!({"body": "b"}))
            .await;
    }
}

#[tokio::test]
async fn sizes_are_limited() {
    let w = world(RateLimits::default()).await;
    for body in [
        json!({"title": "x".repeat(257)}),
        json!({"title": "t", "body": "x".repeat(64 * 1024 + 1)}),
        json!({"title": "t", "type": "story"}),
    ] {
        w.refused(
            &w.alice,
            Method::POST,
            "/issues",
            Some(body),
            "invalid_request",
        )
        .await;
    }
    w.post(&w.alice, "/issues", json!({"title": "x".repeat(256)}))
        .await;
    w.refused(
        &w.alice,
        Method::POST,
        "/issues/1/comments",
        Some(json!({"body": " "})),
        "invalid_request",
    )
    .await;
}

#[tokio::test]
async fn a_token_needs_the_issues_grant_and_then_follows_its_persons_role() {
    let w = seeded().await;
    w.ok(&w.walt, Method::GET, "/issues/2", None).await;
    w.post(&w.walt, "/issues/1/comments", json!({"body": "b"}))
        .await;

    let token = async |name: &str, resource: &str, level: &str| {
        let req = json!({"name": name, "owner": "alice", "repository_access": {"mode": "all"},
            "permissions": [{"resource": resource, "level": level}]});
        let (status, v) = call(&w.app, &w.alice, Method::POST, "/v1/tokens", Some(req)).await;
        assert!(status.is_success(), "{v}");
        Cred::token(v["token"].as_str().unwrap())
    };
    let none = token("contents", "contents", "write").await;
    w.refused(&none, Method::GET, "/issues/2", None, "issue_not_found")
        .await;
    w.refused(
        &none,
        Method::POST,
        "/issues",
        Some(json!({"title": "t"})),
        "forbidden",
    )
    .await;
    let read = token("read", "issues", "read").await;
    w.ok(&read, Method::GET, "/issues/2", None).await;
    for token in [&none, &read] {
        let (status, v) = w.get(token, "/assignees").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    }
    w.refused(
        &read,
        Method::POST,
        "/issues",
        Some(json!({"title": "t"})),
        "forbidden",
    )
    .await;
    let write = token("write", "issues", "write").await;
    w.ok(&write, Method::GET, "/assignees", None).await;
    w.ok(
        &write,
        Method::PATCH,
        "/issues/2",
        Some(json!({"title": "t"})),
    )
    .await;
    w.ok(
        &write,
        Method::POST,
        "/labels",
        Some(json!({"name": "l", "color": "000000"})),
    )
    .await;
}

#[tokio::test]
async fn a_comment_on_an_internal_issue_stays_internal_once_published() {
    let w = seeded().await;
    let said = w
        .post(&w.walt, "/issues/2/comments", json!({"body": "hush late"}))
        .await;
    assert_eq!(said["internal"], true);
    w.ok(
        &w.walt,
        Method::PATCH,
        "/issues/2",
        Some(json!({"title": "shown", "internal": false})),
    )
    .await;
    leaks_nothing(&w, "/issues/2/comments").await;
}

#[tokio::test]
async fn only_the_author_edits_a_comment_and_another_body_edit_is_recorded() {
    let w = seeded().await;
    w.post(&w.olive, "/issues", json!({"title": "mine"})).await;
    w.post(&w.olive, "/issues/3/comments", json!({"body": "b"}))
        .await;
    let id = w.get(&w.olive, "/issues/3/comments").await.1["comments"][0]["id"]
        .as_u64()
        .unwrap();
    let path = format!("/issues/3/comments/{id}");
    for cred in [&w.walt, &w.alice] {
        w.refused(
            cred,
            Method::PATCH,
            &path,
            Some(json!({"body": "x"})),
            "issues_restricted",
        )
        .await;
    }
    w.ok(&w.olive, Method::PATCH, &path, Some(json!({"body": "c"})))
        .await;
    for cred in [&w.olive, &w.walt] {
        let body = json!({"body": format!("by {}", std::ptr::from_ref(cred) as usize)});
        w.ok(cred, Method::PATCH, "/issues/3", Some(body)).await;
    }
    let (_, v) = w.get(&w.out, "/issues/3/events").await;
    let edits: Vec<_> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "body_edited")
        .map(|e| e["actor"]["user"].clone())
        .collect();
    assert_eq!(edits, [json!("walt")]);
    w.ok(&w.walt, Method::DELETE, &path, None).await;
}

#[tokio::test]
async fn the_setting_stops_text_edits_and_reopening_without_triage() {
    let w = seeded().await;
    w.post(&w.olive, "/issues", json!({"title": "mine"})).await;
    w.post(&w.olive, "/issues/3/comments", json!({"body": "b"}))
        .await;
    w.post(&w.olive, "/issues/3/close", json!({})).await;
    let id = w.get(&w.olive, "/issues/3/comments").await.1["comments"][0]["id"]
        .as_u64()
        .unwrap();
    w.ok(
        &w.alice,
        Method::PUT,
        "/issue-settings",
        Some(json!({"open_to": "nobody"})),
    )
    .await;
    for (method, path, body) in [
        (
            Method::PATCH,
            "/issues/3".to_string(),
            Some(json!({"title": "x"})),
        ),
        (
            Method::PATCH,
            format!("/issues/3/comments/{id}"),
            Some(json!({"body": "x"})),
        ),
        (Method::POST, "/issues/3/reopen".to_string(), None),
    ] {
        w.refused(&w.olive, method, &path, body, "issues_restricted")
            .await;
    }
    w.ok(&w.walt, Method::POST, "/issues/3/reopen", None).await;
    w.post(&w.olive, "/issues/3/close", json!({})).await;
}

#[tokio::test]
async fn edits_closes_and_reopens_are_counted() {
    let w = world(RateLimits {
        comments_per_outsider: 4,
        ..RateLimits::default()
    })
    .await;
    w.post(&w.olive, "/issues", json!({"title": "mine"})).await;
    w.post(&w.olive, "/issues/1/comments", json!({"body": "b"}))
        .await;
    let id = w.get(&w.olive, "/issues/1/comments").await.1["comments"][0]["id"]
        .as_u64()
        .unwrap();
    let comment = format!("/issues/1/comments/{id}");
    w.ok(
        &w.olive,
        Method::PATCH,
        "/issues/1",
        Some(json!({"body": "x"})),
    )
    .await;
    w.ok(
        &w.olive,
        Method::PATCH,
        &comment,
        Some(json!({"body": "x"})),
    )
    .await;
    w.post(&w.olive, "/issues/1/close", json!({})).await;
    w.ok(&w.olive, Method::POST, "/issues/1/reopen", None).await;
    for (method, path, body) in [
        (Method::PATCH, "/issues/1", Some(json!({"body": "y"}))),
        (Method::PATCH, comment.as_str(), Some(json!({"body": "y"}))),
        (Method::POST, "/issues/1/close", Some(json!({}))),
        (Method::POST, "/issues/1/reopen", None),
    ] {
        w.refused(&w.olive, method, path, body, "too_many_attempts")
            .await;
    }
}

#[tokio::test]
async fn an_issues_token_reads_no_locks_and_forks_nothing_private() {
    let w = seeded().await;
    let new = json!({"name": "vault", "visibility": "private"});
    let (status, v) = call(&w.app, &w.alice, Method::POST, "/v1/repos", Some(new)).await;
    assert!(status.is_success(), "{v}");
    let lock = json!({"path": "art/hero.bin"});
    let uri = "/v1/repos/alice/vault/info/lfs/locks";
    let (status, v) = call(&w.app, &w.alice, Method::POST, uri, Some(lock)).await;
    assert!(status.is_success(), "{v}");

    let token = async |name: &str, permissions: Value| {
        let req = json!({"name": name, "owner": "alice", "repository_access": {"mode": "all"},
            "permissions": permissions});
        let (status, v) = call(&w.app, &w.alice, Method::POST, "/v1/tokens", Some(req)).await;
        assert!(status.is_success(), "{v}");
        Cred::token(v["token"].as_str().unwrap())
    };
    let held = async |cred: &Cred| {
        let (_, list) = call(&w.app, cred, Method::GET, "/v1/me/locks", None).await;
        let (_, sum) = call(&w.app, cred, Method::GET, "/v1/me/locks/summary", None).await;
        (list["locks"].as_array().unwrap().len(), sum["held"].clone())
    };
    let issues = token("issues", json!([{"resource": "issues", "level": "write"}])).await;
    assert_eq!(held(&issues).await, (0, json!(0)));
    let locks = token("locks", json!([{"resource": "locks", "level": "read"}])).await;
    assert_eq!(held(&locks).await, (1, json!(1)));

    let admin = token(
        "admin",
        json!([{"resource": "issues", "level": "read"},
            {"resource": "administration", "level": "write"}]),
    )
    .await;
    let uri = "/v1/repos/alice/vault/forks";
    let fork = json!({"name": "copy"});
    let (status, v) = call(&w.app, &admin, Method::POST, uri, Some(fork)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
}

#[tokio::test]
async fn milestones_are_managed_by_writers_and_read_by_anyone() {
    let w = seeded().await;
    let new = json!({"title": "v1", "due_on": "2027-03-01"});
    for who in [&w.rita, &w.olive] {
        let body = Some(new.clone());
        w.refused(who, Method::POST, "/milestones", body, "forbidden")
            .await;
    }
    let made = w.post(&w.walt, "/milestones", new.clone()).await;
    assert_eq!(
        (&made["number"], &made["due_on"], &made["state"]),
        (&json!(1), &json!("2027-03-01"), &json!("open"))
    );
    w.refused(
        &w.walt,
        Method::POST,
        "/milestones",
        Some(json!({"title": "V1"})),
        "milestone_exists",
    )
    .await;
    let cleared = w
        .ok(
            &w.walt,
            Method::PATCH,
            "/milestones/1",
            Some(json!({"due_on": null, "state": "closed"})),
        )
        .await;
    assert!(cleared["due_on"].is_null() && cleared["closed_at"].is_string());
    let (_, open) = w.get(&w.out, "/milestones").await;
    assert_eq!(
        open,
        json!({"milestones": [], "next_after": null, "total": 0})
    );
    let (_, all) = w.get(&w.out, "/milestones?state=all").await;
    assert_eq!(all["milestones"][0]["title"], "v1");
    // Neither of these is a transition.
    for body in [json!({"state": "closed"}), json!({"title": "v1"})] {
        w.ok(&w.walt, Method::PATCH, "/milestones/1", Some(body))
            .await;
    }

    for who in [&w.rita, &w.olive] {
        for (method, path) in [
            (Method::PUT, "/issues/1/milestone/1"),
            (Method::DELETE, "/issues/1/milestone"),
            (Method::DELETE, "/milestones/1"),
        ] {
            w.refused(who, method, path, None, "forbidden").await;
        }
    }
    let held = w
        .ok(&w.walt, Method::PUT, "/issues/1/milestone/1", None)
        .await;
    assert_eq!(held["milestone"], json!({"number": 1, "title": "v1"}));
    let (_, listed) = w.get(&w.out, "/issues?milestone=1").await;
    assert_eq!(listed["total"], 1);
    let (_, none) = w.get(&w.out, "/issues?milestone=none").await;
    assert_eq!(none["total"], 0);
    w.refused(
        &w.out,
        Method::GET,
        "/issues?milestone=v1",
        None,
        "invalid_request",
    )
    .await;

    let (status, _) = w.send(&w.walt, Method::DELETE, "/milestones/1", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, kept) = w.get(&w.out, "/issues/1").await;
    assert_eq!(
        (&kept["number"], &kept["milestone"]),
        (&json!(1), &Value::Null)
    );
    let (_, audit) = w.get(&w.alice, "/audit").await;
    let audit = audit.to_string();
    for line in ["created: v1", "closed: v1", "deleted: v1"] {
        assert!(audit.contains(&format!("milestone 1 {line}")), "{audit}");
    }
    assert_eq!(audit.matches("milestone 1 ").count(), 3, "{audit}");
}

#[tokio::test]
async fn milestones_are_listed_in_pages() {
    let w = world(RateLimits::default()).await;
    for n in 0..31 {
        let new = json!({"title": format!("m{n}")});
        w.post(&w.walt, "/milestones", new).await;
    }
    let (_, first) = w.get(&w.out, "/milestones").await;
    assert_eq!(first["total"], 31);
    assert_eq!(first["milestones"].as_array().unwrap().len(), 30);
    let after = first["next_after"].as_str().unwrap();
    let (_, rest) = w.get(&w.out, &format!("/milestones?after={after}")).await;
    assert_eq!(rest["milestones"][0]["number"], 31);
    assert!(rest["next_after"].is_null(), "{rest}");
    let (_, capped) = w.get(&w.out, "/milestones?limit=1000").await;
    assert_eq!(capped["milestones"].as_array().unwrap().len(), 31);
    w.refused(
        &w.out,
        Method::GET,
        "/milestones?after=nope",
        None,
        "invalid_request",
    )
    .await;
}

#[tokio::test]
async fn labelling_and_milestoning_an_issue_are_counted() {
    let w = world(RateLimits {
        comments_per_member: 4,
        ..RateLimits::default()
    })
    .await;
    w.post(&w.walt, "/issues", json!({"title": "t"})).await;
    let label = json!({"name": "bug", "color": "ff0000"});
    let label = w.post(&w.alice, "/labels", label).await["id"].clone();
    w.post(&w.alice, "/milestones", json!({"title": "v1"}))
        .await;
    let labelled = format!("/issues/1/labels/{label}");
    let writes = [
        (Method::PUT, labelled.as_str()),
        (Method::DELETE, labelled.as_str()),
        (Method::PUT, "/issues/1/milestone/1"),
        (Method::DELETE, "/issues/1/milestone"),
    ];
    for (method, path) in writes.clone() {
        w.ok(&w.walt, method, path, None).await;
    }
    for (method, path) in writes {
        w.refused(&w.walt, method, path, None, "too_many_attempts")
            .await;
    }
}

#[tokio::test]
async fn milestones_count_nothing_internal_for_people_without_a_role() {
    let w = seeded().await;
    w.post(&w.alice, "/milestones", json!({"title": "v1"}))
        .await;
    for n in [1, 2] {
        w.ok(
            &w.alice,
            Method::PUT,
            &format!("/issues/{n}/milestone/1"),
            None,
        )
        .await;
    }
    for (who, open) in [(&w.rita, 2), (&w.olive, 1), (&w.out, 1)] {
        let (_, one) = w.get(who, "/milestones/1").await;
        assert_eq!(one["open_issues"], open, "{one}");
        let (_, all) = w.get(who, "/milestones").await;
        assert_eq!(all["milestones"][0]["open_issues"], open, "{all}");
        for filter in ["1", "*"] {
            let (_, page) = w.get(who, &format!("/issues?milestone={filter}")).await;
            assert_eq!(page["total"], open, "{page}");
        }
    }
}

#[tokio::test]
async fn a_search_and_its_count_leak_nothing_internal() {
    let w = seeded().await;
    for cred in [&w.out, &w.olive] {
        let v = w.get(cred, "/issues?q=hush").await.1;
        assert_eq!(
            (v["total"].clone(), v["issues"].clone()),
            (json!(0), json!([]))
        );
        assert_eq!(
            w.get(cred, "/issues?q=open+words&state=open").await.1["total"],
            1
        );
    }
    assert_eq!(w.get(&w.rita, "/issues?q=hush").await.1["total"], 2);
    let long = format!("/issues?q={}", "a".repeat(257));
    w.refused(&w.rita, Method::GET, &long, None, "invalid_request")
        .await;
}

#[tokio::test]
async fn searches_are_rate_limited_and_plain_lists_are_not() {
    let w = world(RateLimits {
        search_per_caller: 2,
        ..RateLimits::default()
    })
    .await;
    for _ in 0..2 {
        w.ok(&w.olive, Method::GET, "/issues?q=x", None).await;
    }
    w.refused(
        &w.olive,
        Method::GET,
        "/issues?q=x",
        None,
        "too_many_attempts",
    )
    .await;
    w.ok(&w.olive, Method::GET, "/issues?q=+", None).await;
    w.ok(&w.olive, Method::GET, "/issues", None).await;
    w.ok(&w.rita, Method::GET, "/issues?q=x", None).await;
}

#[tokio::test]
async fn whoever_may_assign_lists_the_accounts_that_can_be_assigned() {
    let w = world(RateLimits::default()).await;
    let names = |v: &Value| {
        let found = v["assignees"].as_array().unwrap();
        found.iter().map(|a| a["user"].clone()).collect::<Vec<_>>()
    };
    for cred in [&w.alice, &w.walt] {
        let v = w.get(cred, "/assignees").await.1;
        assert_eq!(names(&v), ["alice", "rita", "walt"]);
        assert!(!v.to_string().contains("email"), "{v}");
    }
    let first = w.get(&w.walt, "/assignees?limit=2").await.1;
    assert_eq!(names(&first), ["alice", "rita"]);
    assert_eq!(first["next_after"], "rita");
    let rest = w.get(&w.walt, "/assignees?limit=2&after=rita").await.1;
    assert_eq!(
        (names(&rest), rest["next_after"].clone()),
        (vec![json!("walt")], Value::Null)
    );
    assert_eq!(names(&w.get(&w.walt, "/assignees?q=RI").await.1), ["rita"]);
    assert!(names(&w.get(&w.walt, "/assignees?q=ita").await.1).is_empty());
    for cred in [&w.rita, &w.olive, &w.out] {
        let (status, v) = w.get(cred, "/assignees").await;
        assert!(status.is_client_error(), "{status} {v}");
    }
}
