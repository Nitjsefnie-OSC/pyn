//! `GET /v1/me/activity`: recent events across the caller's repositories, only where they may read them.

use std::sync::Arc;

use crate::cred;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cred::{Cred, WithCred};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessMode, AccessService, AuthProvider, RegistrationMode, Repositories, Rules,
    SystemClock,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use serde_json::json;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

async fn server() -> Router {
    let clock = Arc::new(SystemClock);
    let objects = Arc::new(MemoryObjectStore::new());
    let audit = Arc::new(MemoryAuditStore::new());
    let meta = Arc::new(MemoryMetadataStore::new().with_audit_ids(&audit));
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            access_mode: AccessMode::Public,
            require_email_verification: false,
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

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn code(&self) -> String {
        self.json::<api::ErrorBody>().code
    }
}

/// `who` is a bearer token, or empty for no credentials.
async fn call(
    app: &Router,
    who: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> Reply {
    let bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .cred(&Cred::who(who))
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    let (parts, body) = r.into_parts();
    Reply {
        status: parts.status,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn ok(app: &Router, who: &str, method: &str, uri: &str, body: Option<serde_json::Value>) {
    let r = call(app, who, method, uri, body).await;
    assert!(
        r.status.is_success(),
        "{method} {uri}: {}",
        String::from_utf8_lossy(&r.body)
    );
}

async fn token_for(app: &Router, name: &str) -> String {
    let body = json!({"username": name, "password": PASSWORD});
    let r = call(app, "", "POST", "/v1/register", Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = call(app, "", "POST", "/v1/login", Some(body)).await;
    r.json::<api::CreatedToken>().token
}

async fn page(app: &Router, who: &str, query: &str) -> api::RecentActivityPage {
    let r = call(app, who, "GET", &format!("/v1/me/activity{query}"), None).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    r.json()
}

/// Each entry as `owner/name action`.
fn seen(page: &api::RecentActivityPage) -> Vec<String> {
    page.entries
        .iter()
        .map(|e| format!("{}/{} {}", e.owner, e.name, e.action))
        .collect()
}

struct World {
    app: Router,
    alice: String,
    bob: String,
    carol: String,
}

/// alice owns private `game` and public `open`, bob owns private `secret` and public `tools`; carol reads `game`.
async fn world() -> World {
    let app = server().await;
    let (alice, bob, carol) = (
        token_for(&app, "alice").await,
        token_for(&app, "bob").await,
        token_for(&app, "carol").await,
    );
    for (who, name, visibility) in [
        (&alice, "game", "private"),
        (&alice, "open", "public"),
        (&bob, "secret", "private"),
        (&bob, "tools", "public"),
    ] {
        let body = json!({"name": name, "visibility": visibility});
        ok(&app, who, "POST", "/v1/repos", Some(body)).await;
    }
    ok(
        &app,
        &alice,
        "PUT",
        "/v1/repos/alice/game/members/carol",
        Some(json!({"role": "reader"})),
    )
    .await;
    for (who, repo) in [
        (&alice, "alice/game"),
        (&bob, "bob/secret"),
        (&bob, "bob/tools"),
    ] {
        let body = json!({"path": "Content/a.umap", "base_revision": null});
        ok(
            &app,
            who,
            "POST",
            &format!("/v1/repos/{repo}/checkout"),
            Some(body),
        )
        .await;
    }
    World {
        app,
        alice,
        bob,
        carol,
    }
}

#[tokio::test]
async fn activity_lists_the_callers_repositories_newest_first() {
    let w = world().await;
    let all = page(&w.app, &w.alice, "").await;
    assert_eq!(
        seen(&all),
        [
            "alice/game checkout",
            "alice/game member_added",
            "alice/open checkin",
            "alice/open member_added",
            "alice/game checkin",
            "alice/game member_added",
        ]
    );
    assert!(all.entries.windows(2).all(|p| p[0].id > p[1].id));
    assert_eq!(all.next_before, None);
    let lock = &all.entries[0];
    assert_eq!(lock.kind, api::ActivityKind::Lock);
    assert_eq!(lock.path.as_deref(), Some("Content/a.umap"));
    assert_eq!(lock.actor.as_deref(), Some("alice"));
    assert!(lock.actor_public.is_some());
    assert_eq!(all.entries[1].kind, api::ActivityKind::Access);
    assert_eq!(all.entries[2].kind, api::ActivityKind::Push);

    let bob = page(&w.app, &w.bob, "").await;
    assert!(
        seen(&bob).iter().all(|e| e.starts_with("bob/")),
        "{:?}",
        seen(&bob)
    );
}

#[tokio::test]
async fn activity_shows_readers_no_access_changes_and_no_unread_repositories() {
    let w = world().await;
    assert_eq!(
        seen(&page(&w.app, &w.carol, "").await),
        ["alice/game checkout", "alice/game checkin"]
    );

    ok(
        &w.app,
        &w.carol,
        "PUT",
        "/v1/repos/bob/tools/watch",
        Some(json!({"level": "all"})),
    )
    .await;
    assert_eq!(
        seen(&page(&w.app, &w.carol, "").await),
        [
            "bob/tools checkout",
            "alice/game checkout",
            "bob/tools checkin",
            "alice/game checkin"
        ],
        "a watched public repository joins, without its access changes"
    );
    let r = call(
        &w.app,
        &w.carol,
        "PUT",
        "/v1/repos/bob/secret/watch",
        Some(json!({"level": "all"})),
    )
    .await;
    assert!(!r.status.is_success());

    ok(
        &w.app,
        &w.bob,
        "PATCH",
        "/v1/repos/bob/tools",
        Some(json!({"visibility": "private"})),
    )
    .await;
    assert_eq!(
        seen(&page(&w.app, &w.carol, "").await),
        ["alice/game checkout", "alice/game checkin"],
        "a watched repository carol can no longer read leaves"
    );
}

#[tokio::test]
async fn activity_filters_and_pages() {
    let w = world().await;
    assert_eq!(
        seen(&page(&w.app, &w.alice, "?owner=alice&name=open").await),
        ["alice/open checkin", "alice/open member_added"]
    );
    assert_eq!(
        seen(&page(&w.app, &w.alice, "?owner=Alice&name=%20OPEN").await),
        ["alice/open checkin", "alice/open member_added"],
        "a typed name finds the repository"
    );
    assert_eq!(
        seen(&page(&w.app, &w.alice, "?kind=lock").await),
        ["alice/game checkout"]
    );
    assert!(
        page(&w.app, &w.alice, "?owner=bob")
            .await
            .entries
            .is_empty()
    );

    let mut ids = Vec::new();
    let mut before = String::new();
    loop {
        let p = page(&w.app, &w.alice, &format!("?limit=1{before}")).await;
        assert!(p.entries.len() <= 1);
        ids.extend(p.entries.iter().map(|e| e.id));
        match p.next_before {
            Some(next) => before = format!("&before={next}"),
            None => break,
        }
    }
    let all: Vec<_> = page(&w.app, &w.alice, "")
        .await
        .entries
        .iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(ids, all);

    for query in ["?name=game", "?kind=pushes"] {
        let r = call(
            &w.app,
            &w.alice,
            "GET",
            &format!("/v1/me/activity{query}"),
            None,
        )
        .await;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::BAD_REQUEST, "invalid_request".into()),
            "{query}"
        );
    }
    let r = call(&w.app, "", "GET", "/v1/me/activity", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// A pull request from a new branch `branch` of `repo`.
async fn propose(app: &Router, who: &str, repo: &str, branch: &str) {
    let base = format!("/v1/repos/{repo}");
    let new = json!({"name": branch});
    ok(app, who, "POST", &format!("{base}/branches"), Some(new)).await;
    let r = call(
        app,
        who,
        "PUT",
        &format!("{base}/objects"),
        Some(json!(branch)),
    )
    .await;
    let content = r.json::<api::PutObjectResponse>().content;
    let file = json!({"path": format!("Source/{branch}.txt"), "content": content,
        "base_revision": null, "message": "add", "branch": branch});
    ok(app, who, "POST", &format!("{base}/checkin"), Some(file)).await;
    let pull = json!({"title": format!("Add {branch}"), "head": branch});
    ok(app, who, "POST", &format!("{base}/pulls"), Some(pull)).await;
}

#[tokio::test]
async fn activity_shows_pull_requests_to_those_who_read_the_repository() {
    let w = world().await;
    let (app, alice, bob, carol) = (&w.app, &w.alice, &w.bob, &w.carol);
    let member = "/v1/repos/alice/game/members/carol";
    let writer = Some(json!({"role": "writer"}));
    ok(app, alice, "PUT", member, writer).await;
    propose(app, alice, "alice/game", "f").await;
    let pull = "/v1/repos/alice/game/pulls/1";
    let comment = json!({"body": "hello"});
    ok(
        app,
        carol,
        "POST",
        &format!("{pull}/comments"),
        Some(comment),
    )
    .await;
    let review = json!({"state": "request_changes", "body": "fix it"});
    ok(app, carol, "POST", &format!("{pull}/reviews"), Some(review)).await;
    ok(app, alice, "POST", &format!("{pull}/close"), None).await;
    ok(app, alice, "POST", &format!("{pull}/reopen"), None).await;
    ok(
        app,
        alice,
        "POST",
        &format!("{pull}/merge"),
        Some(json!({})),
    )
    .await;

    let pulls = page(app, carol, "?kind=pull").await;
    assert_eq!(
        seen(&pulls),
        [
            "alice/game pull_merged",
            "alice/game pull_reopened",
            "alice/game pull_closed",
            "alice/game pull_reviewed",
            "alice/game pull_opened",
        ]
    );
    let reviewed = &pulls.entries[3];
    assert_eq!(reviewed.kind, api::ActivityKind::Pull);
    assert_eq!(reviewed.actor.as_deref(), Some("carol"));
    assert!(reviewed.actor_public.is_some());
    assert_eq!(reviewed.detail, "#1 Add f (request_changes)");
    assert_eq!(
        reviewed.pull,
        Some(api::ActivityPull {
            number: 1,
            title: "Add f".into(),
            review_state: Some("request_changes".into()),
        })
    );
    assert_eq!(pulls.entries[4].detail, "#1 Add f");
    assert!(page(app, bob, "?kind=pull").await.entries.is_empty());

    let all = page(app, alice, "").await;
    assert!(all.entries.windows(2).all(|p| p[0].id > p[1].id));
    assert!(all.entries.iter().any(|e| e.pull.is_none()));
    assert!(
        all.entries.iter().any(|e| e.action == "branch_merged"),
        "the merge of the branch keeps its own entry"
    );
    let (mut paged, mut before) = (Vec::new(), String::new());
    loop {
        let p = page(app, alice, &format!("?limit=2{before}")).await;
        paged.extend(p.entries);
        match p.next_before {
            Some(next) => before = format!("&before={next}"),
            None => break,
        }
    }
    assert_eq!(paged, all.entries);
    let in_open = page(app, alice, "?owner=alice&name=open&kind=pull").await;
    assert!(in_open.entries.is_empty());

    propose(app, alice, "alice/open", "g").await;
    let watch = Some(json!({"level": "all"}));
    ok(app, carol, "PUT", "/v1/repos/alice/open/watch", watch).await;
    let watched = page(app, carol, "?kind=pull&owner=alice&name=open").await;
    assert_eq!(seen(&watched), ["alice/open pull_opened"]);
    assert_eq!(
        watched.entries[0].actor, None,
        "a watcher without a role is told no names"
    );
}

async fn token_with(app: &Router, who: &str, grant: (&str, &str)) -> String {
    let body = cred::grants_body(grant.0, "alice", &["game", "open"], &[grant]);
    let r = call(app, who, "POST", "/v1/tokens", Some(body)).await;
    assert!(
        r.status.is_success(),
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    r.json::<api::CreatedToken>().token
}

#[tokio::test]
async fn activity_keeps_pull_requests_from_a_token_that_cannot_read_them() {
    let w = world().await;
    let app = &w.app;
    propose(app, &w.alice, "alice/game", "f").await;
    propose(app, &w.alice, "alice/open", "g").await;
    for (resource, level, private) in [
        ("contents", "read", true),
        ("locks", "read", false),
        ("members", "read", false),
    ] {
        let token = token_with(app, &w.alice, (resource, level)).await;
        let listed = call(app, &token, "GET", "/v1/repos/alice/game/pulls", None).await;
        assert_eq!(listed.status.is_success(), private, "{resource}");
        let mut expected = vec!["alice/open pull_opened"];
        if private {
            expected.push("alice/game pull_opened");
        }
        assert_eq!(
            seen(&page(app, &token, "?kind=pull").await),
            expected,
            "{resource}"
        );
    }
}

#[tokio::test]
async fn pull_activity_names_the_person_whatever_names_were_taken_since() {
    let w = world().await;
    let app = &w.app;
    let role = Some(json!({"role": "writer"}));
    let member = "/v1/repos/alice/game/members/carol";
    ok(app, &w.alice, "PUT", member, role).await;
    propose(app, &w.carol, "alice/game", "f").await;
    for (who, name) in [(&w.bob, "bobby"), (&w.carol, "bob")] {
        let rename = json!({"username": name, "password": PASSWORD});
        ok(app, who, "PUT", "/v1/me/username", Some(rename)).await;
        let profile = json!({"display_name": format!("Now {name}")});
        ok(app, who, "PUT", "/v1/me/profile", Some(profile)).await;
    }
    let entry = &page(app, &w.alice, "?kind=pull").await.entries[0];
    assert_eq!(entry.actor.as_deref(), Some("bob"));
    assert_eq!(entry.actor_current, None);
    let shown = entry.actor_public.as_ref().unwrap();
    assert_eq!(
        (shown.user.as_str(), shown.display_name.as_deref()),
        ("bob", Some("Now bob"))
    );
}

#[tokio::test]
async fn a_token_sees_only_the_kinds_its_grants_could_read_elsewhere() {
    let w = world().await;
    let app = &w.app;
    for repo in ["alice/game", "alice/open"] {
        propose(app, &w.alice, repo, "p").await;
        let base = format!("/v1/repos/{repo}");
        ok(
            app,
            &w.alice,
            "POST",
            &format!("{base}/branches"),
            Some(json!({"name": "f"})),
        )
        .await;
        ok(
            app,
            &w.alice,
            "POST",
            &format!("{base}/tags"),
            Some(json!({"name": "t"})),
        )
        .await;
        let lock = json!({"path": "Content/z.umap", "base_revision": null});
        ok(
            app,
            &w.alice,
            "POST",
            &format!("{base}/checkout"),
            Some(lock),
        )
        .await;
    }
    for (resource, level, private) in [
        ("contents", "read", vec!["push", "branch", "tag", "pull"]),
        ("locks", "read", vec!["lock"]),
        ("members", "read", vec![]),
        ("members", "write", vec!["access"]),
        ("audit", "read", vec![]),
        ("policy", "write", vec![]),
    ] {
        let body = cred::grants_body("t", "alice", &["game", "open"], &[(resource, level)]);
        let r = call(app, &w.alice, "POST", "/v1/tokens", Some(body)).await;
        assert!(
            r.status.is_success(),
            "{}",
            String::from_utf8_lossy(&r.body)
        );
        let token = r.json::<api::CreatedToken>().token;
        for (kind, route) in [
            ("push", "history?path=.pyn/pyn.toml"),
            ("branch", "branches"),
            ("pull", "pulls"),
            ("tag", "tags"),
            ("lock", "locks"),
            ("access", ""),
        ] {
            let what = format!("{resource}:{level} {kind}");
            let wanted = private.contains(&kind);
            let listed = |repo: &'static str| {
                let query = format!("?owner=alice&name={repo}&kind={kind}");
                let token = &token;
                async move { !page(app, token, &query).await.entries.is_empty() }
            };
            assert_eq!(listed("game").await, wanted, "{what}");
            if !route.is_empty() {
                assert!(listed("open").await, "{what}: a public read needs no grant");
                let uri = format!("/v1/repos/alice/game/{route}");
                let status = call(app, &token, "GET", &uri, None).await.status;
                assert_eq!(status.is_success(), wanted, "{what}: the route agrees");
            }
        }
    }
}
