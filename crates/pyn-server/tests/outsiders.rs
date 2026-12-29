//! A public repository read by someone with no role in it, signed out or signed in: everything readable, but no lock
//! holder, lock times or actor on any route, while members see them as before.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::cred;
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{Duration, Utc};
use cred::{Cred, WithCred};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore, MemoryWebhookStore,
};
use pyn_core::{
    AccessConfig, AccessMode, AccessService, AuthProvider, ManualClock, RegistrationMode,
    Repositories, Rules, WebhookSettings,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::events::WebhookLimitEvents;
use pyn_server::routes::{Reach, declarations};
use pyn_server::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const RULES: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
const REPO: &str = "/v1/repos/alice/open";
/// Holds the live lock and had one forced away, but never commits: the name must never reach an outsider.
const HOLDER: &str = "hank";

struct World {
    app: Router,
    repos: Arc<Repositories>,
    clock: Arc<ManualClock>,
    alice: Cred,
    hank: Cred,
    carol: Cred,
    head: String,
    blob: String,
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn call(app: &Router, cred: &Cred, method: Method, uri: &str, body: Option<Value>) -> Reply {
    let mut b = Request::builder().method(method).uri(uri).cred(cred);
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    let r = app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let status = r.status();
    Reply {
        status,
        body: r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn ok(app: &Router, cred: &Cred, method: Method, uri: &str, body: Option<Value>) -> Value {
    let r = call(app, cred, method.clone(), uri, body).await;
    assert!(
        r.status.is_success(),
        "{method} {uri}: {} {}",
        r.status,
        r.text()
    );
    if r.body.is_empty() {
        Value::Null
    } else {
        r.json()
    }
}

async fn account(app: &Router, name: &str) -> Cred {
    let body = json!({"username": name, "password": PASSWORD});
    let r = call(
        app,
        &Cred::SignedOut,
        Method::POST,
        "/v1/register",
        Some(body.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let r = call(app, &Cred::SignedOut, Method::POST, "/v1/login", Some(body)).await;
    Cred::token(r.json()["token"].as_str().unwrap())
}

async fn blob(app: &Router, cred: &Cred, text: &str) -> String {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("{REPO}/objects"))
        .cred(cred)
        .body(Body::from(text.to_string()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice::<api::PutObjectResponse>(&bytes)
        .unwrap()
        .content
}

/// `alice/open`, public: alice commits on `main` and `topic` and opens a pull request from `topic`; hank, a writer,
/// had a lock forced away and holds `Content/m.umap`; carol has no role and watches the repository.
async fn world() -> World {
    let clock = Arc::new(ManualClock::new(Utc::now()));
    let hooks = Arc::new(MemoryWebhookStore::new());
    let meta = Arc::new(MemoryMetadataStore::new().with_outbox(hooks.clone()));
    let objects = Arc::new(MemoryObjectStore::new());
    let audit = Arc::new(MemoryAuditStore::new());
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new().with_outbox(hooks.clone())),
            clock.clone(),
            Arc::new(WebhookLimitEvents::new(
                hooks.clone(),
                "https://pyn.example".into(),
            )),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            access_mode: AccessMode::Public,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone())
        .with_webhooks(hooks.clone(), WebhookSettings::default()),
    );
    let repos = Arc::new(Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock.clone(),
        Rules::from_toml(RULES).unwrap(),
    ));
    let app = router(AppState {
        repos: repos.clone(),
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
    let (alice, hank, carol) = (
        account(&app, "alice").await,
        account(&app, HOLDER).await,
        account(&app, "carol").await,
    );
    let body = json!({"name": "open", "visibility": "public", "starter_policy": false});
    ok(&app, &alice, Method::POST, "/v1/repos", Some(body)).await;
    let role = json!({"role": "writer"});
    let uri = format!("{REPO}/members/{HOLDER}");
    ok(&app, &alice, Method::PUT, &uri, Some(role)).await;

    let (one, two) = (
        blob(&app, &alice, "one\n").await,
        blob(&app, &alice, "two\n").await,
    );
    let checkin = |path: &str, content: &str, branch: &str, base: Option<u64>| json!({"path": path, "content": content, "base_revision": base, "message": "m", "branch": branch});
    let post = |cred: &Cred, route: &str, body: Value| {
        let (app, cred, uri) = (app.clone(), cred.clone(), format!("{REPO}/{route}"));
        async move { ok(&app, &cred, Method::POST, &uri, Some(body)).await }
    };
    let first = post(
        &alice,
        "checkin",
        checkin("Source/a.txt", &one, "main", None),
    )
    .await["commit"]
        .clone();
    post(&alice, "checkout", json!({"path": "Content/m.umap"})).await;
    post(
        &alice,
        "checkin",
        checkin("Content/m.umap", &one, "main", None),
    )
    .await;
    post(&alice, "branches", json!({"name": "topic"})).await;
    post(
        &alice,
        "checkout",
        json!({"path": "Content/m.umap", "branch": "topic", "base_revision": 1}),
    )
    .await;
    let m = checkin("Content/m.umap", &two, "topic", Some(1));
    post(&alice, "checkin", m).await;
    // A shared file has no revision number: the write names the commit its copy is at.
    let mut edit = checkin("Source/a.txt", &two, "topic", None);
    edit["base_commit"] = first;
    post(&alice, "checkin", edit).await;
    post(&alice, "tags", json!({"name": "v1"})).await;
    post(&alice, "pulls", json!({"title": "Edit", "head": "topic"})).await;
    post(&alice, "issues", json!({"title": "Track"})).await;
    post(&alice, "milestones", json!({"title": "v1"})).await;

    post(&hank, "checkout", json!({"path": "Content/b.umap"})).await;
    let reason = json!({"path": "Content/b.umap", "reason": format!("{HOLDER} is away")});
    post(&alice, "force-unlock", reason).await;
    post(
        &hank,
        "checkout",
        json!({"path": "Content/m.umap", "base_revision": 1}),
    )
    .await;
    ok(
        &app,
        &carol,
        Method::PUT,
        &format!("{REPO}/watch"),
        Some(json!({"level": "all"})),
    )
    .await;

    let branch = ok(
        &app,
        &alice,
        Method::GET,
        &format!("{REPO}/branches/main"),
        None,
    )
    .await;
    World {
        app,
        repos,
        clock,
        alice,
        hank,
        carol,
        head: branch["commit"].as_str().unwrap().to_string(),
        blob: one,
    }
}

impl World {
    async fn get(&self, cred: &Cred, route: &str) -> Value {
        ok(
            &self.app,
            cred,
            Method::GET,
            &format!("{REPO}/{route}"),
            None,
        )
        .await
    }

    fn outsiders(&self) -> [(&'static str, Cred); 2] {
        [
            ("signed out", Cred::SignedOut),
            ("no role", self.carol.clone()),
        ]
    }
}

fn keys(v: &Value) -> Vec<&str> {
    let mut k: Vec<_> = v.as_object().unwrap().keys().map(String::as_str).collect();
    k.sort_unstable();
    k
}

/// The lock objects anywhere in a response: objects with a `path` and, for a member, an `owner`.
fn locks_in<'a>(v: &'a Value, out: &mut Vec<&'a Value>, key: Option<&str>) {
    match v {
        Value::Object(m) => {
            if matches!(key, Some("lock" | "locks")) && m.contains_key("path") {
                out.push(v);
            }
            for (k, child) in m {
                locks_in(child, out, Some(k));
            }
        }
        Value::Array(items) => items.iter().for_each(|i| locks_in(i, out, key)),
        _ => {}
    }
}

fn locks_of(v: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    if v.is_array() {
        locks_in(v, &mut out, Some("locks"));
    } else {
        locks_in(v, &mut out, None);
    }
    out
}

const LOCK_ROUTES: [&str; 7] = [
    "locks",
    "files",
    "tree?path=Content",
    "summary",
    "diff?head=topic",
    "pulls/1",
    "pulls/1/diff",
];

#[tokio::test]
async fn every_lock_route_shows_an_outsider_the_locked_path_and_a_member_its_holder() {
    let w = world().await;
    for route in LOCK_ROUTES {
        for member in [&w.alice, &w.hank] {
            let found = w.get(member, route).await;
            let locks = locks_of(&found);
            assert!(!locks.is_empty(), "{route}: {found}");
            for lock in locks {
                assert_eq!(
                    keys(lock),
                    [
                        "acquired_at",
                        "expires_at",
                        "identity",
                        "owner",
                        "path",
                        "yours"
                    ],
                    "{route}"
                );
                assert_eq!(lock["owner"], HOLDER, "{route}");
            }
        }
        for (who, cred) in w.outsiders() {
            let found = w.get(&cred, route).await;
            let locks = locks_of(&found);
            assert!(!locks.is_empty(), "{route} {who}: {found}");
            for lock in locks {
                assert_eq!(keys(lock), ["path"], "{route} {who}");
                assert_eq!(lock["path"], "Content/m.umap", "{route} {who}");
            }
        }
    }
}

#[tokio::test]
async fn the_summary_keeps_its_counts_and_activity_but_drops_the_actors_for_an_outsider() {
    let w = world().await;
    let member = w.get(&w.alice, "summary").await;
    let actors: Vec<_> = member["activity"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["actor"].as_str().unwrap())
        .collect();
    assert!(actors.contains(&HOLDER), "{actors:?}");
    for (who, cred) in w.outsiders() {
        let seen = w.get(&cred, "summary").await;
        for field in ["files", "exclusive_files", "shared_files", "branch_count"] {
            assert_eq!(seen[field], member[field], "{field} {who}");
        }
        let activity = seen["activity"].as_array().unwrap();
        assert_eq!(activity.len(), actors.len(), "{who}");
        for (a, m) in activity.iter().zip(member["activity"].as_array().unwrap()) {
            assert_eq!(
                (&a["id"], &a["action"], &a["path"]),
                (&m["id"], &m["action"], &m["path"])
            );
            assert_eq!(keys(a), ["action", "at", "id", "path"], "{who}");
        }
    }
}

#[tokio::test]
async fn the_lock_stream_names_nobody_to_an_outsider() {
    let w = world().await;
    // A release, then hank's live lock nears its end and lapses: every lock event type is in the stream.
    for route in ["checkout", "release"] {
        let uri = format!("{REPO}/{route}");
        let body = json!({"path": "Content/r.umap"});
        ok(&w.app, &w.hank, Method::POST, &uri, Some(body)).await;
    }
    w.clock.advance(Duration::hours(8) - Duration::minutes(10));
    assert!(w.repos.warn_expiring_locks().await.unwrap().done > 0);
    w.clock.advance(Duration::hours(1));
    assert!(w.repos.sweep_expired_locks().await.unwrap().done > 0);

    let member = w.get(&w.hank, "locks/events?after=0").await;
    let events = member["events"].as_array().unwrap();
    let seen_types: BTreeSet<_> = events
        .iter()
        .map(|e| e["event"]["type"].as_str().unwrap())
        .collect();
    let lock_types: BTreeSet<_> = api::KNOWN_EVENT_TYPES
        .into_iter()
        .filter(|t| t.starts_with("lock."))
        .collect();
    assert_eq!(seen_types, lock_types, "raise every lock event type here");
    for kind in &lock_types {
        assert!(
            events
                .iter()
                .any(|e| e["event"]["type"] == *kind && e["event"]["data"]["holder"] == HOLDER),
            "{kind}: no event of hank's lock"
        );
    }
    let forced = events
        .iter()
        .find(|e| e["event"]["type"] == "lock.forced")
        .unwrap();
    assert_eq!(forced["event"]["data"]["actor"], "alice");
    for id in ["request_id", "operation_id"] {
        assert!(forced["event"][id].is_string(), "{id}: {forced}");
    }
    for (who, cred) in w.outsiders() {
        let seen = w.get(&cred, "locks/events?after=0").await;
        assert!(!seen.to_string().contains(HOLDER), "{who}: {seen}");
        let seen = seen["events"].as_array().unwrap();
        assert_eq!(seen.len(), events.len(), "{who}");
        for (s, m) in seen.iter().zip(events) {
            assert_eq!(s["event"]["type"], m["event"]["type"]);
            for id in ["request_id", "operation_id"] {
                assert!(s["event"].get(id).is_none(), "{id} {who}: {s}");
            }
            let data = &s["event"]["data"];
            assert_eq!(data["path"], m["event"]["data"]["path"]);
            for hidden in ["holder", "actor", "acting_admin"] {
                assert!(data.get(hidden).is_none(), "{hidden} {who}: {data}");
            }
            if s["event"]["type"] == "lock.forced" {
                assert!(data["reason"].is_null(), "{who}: {data}");
            }
        }
    }
}

#[tokio::test]
async fn recent_activity_of_a_watched_public_repository_names_no_actor() {
    let w = world().await;
    let mine = ok(&w.app, &w.carol, Method::GET, "/v1/me/activity", None).await;
    let entries = mine["entries"].as_array().unwrap();
    assert!(!entries.is_empty());
    for e in entries {
        for hidden in ["actor", "actor_current", "actor_public", "acting_admin"] {
            assert!(e.get(hidden).is_none(), "{hidden}: {e}");
        }
    }
    let forced = entries
        .iter()
        .find(|e| e["action"] == "force_unlock")
        .unwrap();
    assert_eq!(forced["detail"], "lock removed");

    let theirs = ok(&w.app, &w.hank, Method::GET, "/v1/me/activity", None).await;
    let forced = theirs["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "force_unlock")
        .unwrap();
    assert_eq!(forced["actor"], "alice");
    assert!(forced["detail"].as_str().unwrap().contains(HOLDER));
}

#[tokio::test]
async fn git_lfs_lock_listings_leave_out_the_holder_and_time_for_an_outsider() {
    let w = world().await;
    let lfs = |cred: Cred, method: Method, route: &'static str| {
        let app = w.app.clone();
        async move {
            let mut b = Request::builder()
                .method(method.clone())
                .uri(format!("{REPO}/info/lfs/{route}"))
                .header("accept", "application/vnd.git-lfs+json")
                .cred(&cred);
            let body = if method == Method::POST {
                b = b.header("content-type", "application/vnd.git-lfs+json");
                Body::from("{}")
            } else {
                Body::empty()
            };
            let r = app.oneshot(b.body(body).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{route}");
            let bytes = r.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        }
    };
    let member = lfs(w.alice.clone(), Method::GET, "locks").await;
    assert_eq!(member["locks"][0]["owner"]["name"], HOLDER);
    assert!(member["locks"][0]["locked_at"].is_string());
    let listed = lfs(w.carol.clone(), Method::GET, "locks").await;
    assert_eq!(keys(&listed["locks"][0]), ["id", "path"]);
    let verified = lfs(w.carol.clone(), Method::POST, "locks/verify").await;
    assert!(verified["ours"].as_array().unwrap().is_empty());
    assert_eq!(keys(&verified["theirs"][0]), ["id", "path"]);
}

/// Fills a route's address with what `world` made.
fn fill(w: &World, path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let end = rest[start..].find('}').unwrap() + start;
        out.push_str(match rest[start + 1..end].trim_start_matches('*') {
            "owner" => "alice",
            "name" => "open",
            "number" | "milestone" => "1",
            "commit" => &w.head,
            "branch" => "topic",
            "tag" => "v1",
            "id" => &w.blob,
            other => panic!("no value for {{{other}}} in {path}"),
        });
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    if path.ends_with("/commits/messages") {
        return format!("{out}?ids={}", w.head);
    }
    let query = match path.rsplit('/').next().unwrap_or_default() {
        "content" | "lines" => "?path=Content/m.umap",
        "diff" if !path.contains("/pulls/") => "?head=topic",
        "compare" => "?base=main&head=topic",
        "events" if path.ends_with("locks/events") => "?after=0",
        "verify" => "?path=Content/m.umap",
        _ => "",
    };
    out + query
}

#[tokio::test]
async fn no_public_read_of_the_repository_names_the_lock_holder_to_an_outsider() {
    let w = world().await;
    let mut walked = 0;
    for d in declarations() {
        let public = matches!(d.reach, Reach::PublicRepoRead(_));
        if d.method != Method::GET || !public || d.path.contains("/info/lfs/") {
            continue;
        }
        let uri = fill(&w, d.path);
        for (who, cred) in w.outsiders() {
            let r = call(&w.app, &cred, Method::GET, &uri, None).await;
            let absent = d.path.ends_with("/icon") && r.status == StatusCode::NOT_FOUND;
            assert!(
                r.status.is_success() || absent,
                "{uri} {who}: {} {}",
                r.status,
                r.text()
            );
            assert!(
                !r.text().contains(HOLDER),
                "{uri} {who} names the holder: {}",
                r.text()
            );
        }
        walked += 1;
    }
    assert!(walked > 30, "only {walked} routes walked");
    let r = call(&w.app, &w.carol, Method::GET, "/v1/me/activity", None).await;
    assert!(!r.text().contains(HOLDER), "{}", r.text());
    for query in ["", "?holder=hank", "?older_than_minutes=0"] {
        let uri = format!("/v1/owners/alice/locks{query}");
        let r = call(&w.app, &w.carol, Method::GET, &uri, None).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
        assert!(!r.text().contains(HOLDER), "{uri}: {}", r.text());
    }
    let r = call(
        &w.app,
        &w.alice,
        Method::GET,
        &format!("{REPO}/locks"),
        None,
    )
    .await;
    assert!(r.text().contains(HOLDER), "a member still sees the holder");
}

#[tokio::test]
async fn the_permissions_answer_tells_a_reader_from_an_account_with_no_role() {
    let w = world().await;
    let role = json!({"role": "reader"});
    let member = format!("{REPO}/members/carol");
    let carol = async || {
        let me = w.get(&w.carol, "me").await;
        (me["permissions"].clone(), me["outsider"].clone())
    };
    assert_eq!(carol().await, (json!(["read"]), json!(true)));
    ok(&w.app, &w.alice, Method::PUT, &member, Some(role)).await;
    assert_eq!(carol().await, (json!(["read"]), json!(false)));
}

#[tokio::test]
async fn an_account_with_no_role_fetches_a_public_repository_but_cannot_write_or_lock() {
    let w = world().await;
    let fetched = ok(
        &w.app,
        &w.carol,
        Method::POST,
        &format!("{REPO}/fetch"),
        Some(json!({})),
    )
    .await;
    let fetched: api::FetchResponse = serde_json::from_value(fetched).unwrap();
    assert!(fetched.refs.iter().any(|r| r.branch == "main"));
    assert!(!fetched.commits.is_empty());
    let packed = call(
        &w.app,
        &w.carol,
        Method::POST,
        &format!("{REPO}/fetch/packed"),
        Some(json!({"blobs_at": "main"})),
    )
    .await;
    assert_eq!(packed.status, StatusCode::OK, "{}", packed.text());
    for path in ["Content/m.umap", "Source/a.txt"] {
        let r = call(
            &w.app,
            &w.carol,
            Method::GET,
            &format!("{REPO}/content?path={path}"),
            None,
        )
        .await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (StatusCode::OK, "one\n"),
            "{path}"
        );
    }
    let r = call(
        &w.app,
        &w.carol,
        Method::GET,
        &format!("{REPO}/objects/{}", w.blob),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    let content = blob(&w.app, &w.alice, "three\n").await;
    let writes = [
        ("checkout", json!({"path": "Content/c.umap"})),
        (
            "checkin",
            json!({"path": "Source/b.txt", "content": content, "base_revision": null, "message": "m"}),
        ),
        ("branches", json!({"name": "mine"})),
        (
            "force-unlock",
            json!({"path": "Content/m.umap", "reason": "mine"}),
        ),
    ];
    for (route, body) in writes {
        let r = call(
            &w.app,
            &w.carol,
            Method::POST,
            &format!("{REPO}/{route}"),
            Some(body),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{route}: {}", r.text());
    }
    let r = call(
        &w.app,
        &Cred::SignedOut,
        Method::POST,
        &format!("{REPO}/checkout"),
        Some(json!({"path": "Content/c.umap"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text());
    let r = call(&w.app, &w.hank, Method::GET, &format!("{REPO}/locks"), None).await;
    let locks = serde_json::from_slice::<api::LockPage>(&r.body)
        .unwrap()
        .locks;
    assert_eq!(locks.len(), 1, "no write by carol left a lock behind");
}
