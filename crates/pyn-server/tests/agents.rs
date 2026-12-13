//! Agent tokens over HTTP: whose lock it is, who is told that an agent holds it, and that nobody else can tell.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Duration, TimeZone, Utc};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore, MemoryWebhookStore,
};
use pyn_core::{
    AccessConfig, AccessService, AccessStore, AuthProvider, Credential, Identity, ManualClock,
    NewSubscription, RegistrationMode, RepoPath, Repositories, RevisionId, Role, Rules, UserId,
    Visibility, WebhookScope, WebhookSettings, WebhookStore,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::events::WebhookLimitEvents;
use pyn_server::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::cred::{self, Cred, WithCred};

const RULES: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
const REPO: &str = "/v1/repos/alice/game";

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap()
}

struct World {
    app: Router,
    access: Arc<AccessService>,
    repos: Arc<Repositories>,
    clock: Arc<ManualClock>,
    hooks: Arc<MemoryWebhookStore>,
    /// Alice's web session, and one of bob, a maintainer, and root, a server administrator and admin of the repository.
    alice: Cred,
    bob: Cred,
    root: Cred,
}

async fn world() -> World {
    let clock = Arc::new(ManualClock::new(t0()));
    let hooks = Arc::new(MemoryWebhookStore::new());
    let meta = Arc::new(MemoryMetadataStore::new().with_outbox(hooks.clone()));
    let store = Arc::new(
        MemoryAccessStore::new()
            .with_outbox(hooks.clone())
            .with_locks(meta.clone()),
    );
    let audit = Arc::new(MemoryAuditStore::new());
    let objects = Arc::new(MemoryObjectStore::new());
    let access = Arc::new(
        AccessService::new(
            store.clone(),
            clock.clone(),
            Arc::new(WebhookLimitEvents::new(
                hooks.clone(),
                "https://pyn.example".into(),
            )),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone())
        .with_webhooks(hooks.clone(), WebhookSettings::default()),
    );
    for user in ["alice", "bob", "root"] {
        store.ensure_user(&UserId::new(user), t0()).await.unwrap();
    }
    store.set_admin(&UserId::new("root"), true).await.unwrap();
    let repos = Arc::new(Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock.clone(),
        Rules::from_toml(RULES).unwrap(),
    ));
    let alice = UserId::new("alice");
    let record = repos
        .create(
            &Identity {
                user: alice.clone(),
                credential: Credential::Session,
            },
            &alice,
            "game",
            Some(Visibility::Private),
            None,
        )
        .await
        .unwrap();
    for (name, role) in [("bob", Role::Maintainer), ("root", Role::Admin)] {
        store
            .set_role(&record.id, &UserId::new(name), role)
            .await
            .unwrap();
    }
    hooks
        .create_subscription(
            NewSubscription {
                scope: WebhookScope::Repository(record.id),
                name: "all".into(),
                url: "https://example.test/hook".into(),
                event_types: vec![],
                enabled: true,
                created_by: alice,
            },
            t0(),
        )
        .await
        .unwrap();
    let app = router(AppState {
        repos: repos.clone(),
        objects,
        access: access.clone(),
        auth: Arc::new(BearerAuth {
            access: access.clone(),
        }),
        dev_auth: Some(Arc::new(DevHeaderAuth) as Arc<dyn AuthProvider>),
        trusted_proxies: Default::default(),
        updates: None,
        storage: Default::default(),
        certificate: Default::default(),
        ready: Default::default(),
    });
    let mut sessions = Vec::new();
    for name in ["alice", "bob", "root"] {
        let made = access.session_for_tests(&UserId::new(name)).await.unwrap();
        sessions.push(Cred::session(&made.0, &made.1));
    }
    let [alice, bob, root] = sessions.try_into().unwrap();
    World {
        app,
        access,
        repos,
        clock,
        hooks,
        alice,
        bob,
        root,
    }
}

impl World {
    async fn call(
        &self,
        who: &Cred,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let media = match uri.contains("/info/lfs/") {
            true => "application/vnd.git-lfs+json",
            false => "application/json",
        };
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .cred(who)
            .header("content-type", media)
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let r = self.app.clone().oneshot(request).await.unwrap();
        let status = r.status();
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn get(&self, who: &Cred, route: &str) -> Value {
        let (status, body) = self
            .call(who, Method::GET, &format!("{REPO}/{route}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
        body
    }

    async fn post(&self, who: &Cred, route: &str, body: Value) -> (StatusCode, Value) {
        self.call(who, Method::POST, &format!("{REPO}/{route}"), Some(body))
            .await
    }

    async fn agent(&self, name: &str) -> (String, Cred) {
        let body = json!({
            "name": name,
            "agent": true,
            "repository_access": {"mode": "selected", "repos": ["alice/game"]},
            "permissions": [
                {"resource": "contents", "level": "write"},
                {"resource": "locks", "level": "write"},
            ],
        });
        let (status, made) = self
            .call(&self.alice, Method::POST, "/v1/tokens", Some(body))
            .await;
        assert_eq!(status, StatusCode::OK, "{made}");
        let id = made["info"]["id"].as_str().unwrap().to_string();
        (id, Cred::token(made["token"].as_str().unwrap()))
    }

    /// Commits a change of `path` on `branch` as the caller behind `who` (alice's session or an agent token).
    async fn commit(&self, who: &Cred, path: &str, text: &str, base: Option<u64>) {
        let svc = self.repos.open("alice", "game").await.unwrap().service;
        let identity = match who {
            Cred::Token(raw) => self.access.identify(raw).await.unwrap(),
            _ => Identity {
                user: UserId::new("alice"),
                credential: Credential::Session,
            },
        };
        let principal = self
            .access
            .principal_in(svc.repo(), &identity)
            .await
            .unwrap();
        let content = svc.upload_blob(text.as_bytes().to_vec()).await.unwrap();
        svc.checkin(
            &principal,
            &RepoPath::new(path).unwrap(),
            content,
            base.map(RevisionId),
            text.into(),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn only_the_account_is_told_which_agent_holds_a_lock() {
    let w = world().await;
    let (id, one) = w.agent("agent-1").await;
    let (_, two) = w.agent("agent-2").await;
    let path = json!({"path": "Content/a.umap"});
    let (status, lock) = w.post(&one, "checkout", path.clone()).await;
    assert_eq!(status, StatusCode::OK, "{lock}");
    let named = json!({"id": id, "name": "agent-1"});
    assert_eq!((&lock["yours"], &lock["agent"]), (&json!(true), &named));

    for (who, yours, told) in [
        (&w.alice, false, true),
        (&one, true, true),
        (&two, false, true),
        (&w.bob, false, false),
        (&w.root, false, false),
    ] {
        let found = &w.get(who, "locks").await["locks"][0];
        assert_eq!(found["owner"], "alice");
        assert_eq!(found["yours"], yours);
        assert_eq!(found.get("agent"), told.then_some(&named));
    }
    for (who, told) in [(&w.alice, true), (&two, true), (&w.bob, false)] {
        let (status, refusal) = w.post(who, "checkout", path.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refusal["code"], "lock_held");
        assert_eq!(refusal["lock"]["owner"], "alice");
        assert_eq!(refusal["lock"].get("agent"), told.then_some(&named));
        let message = refusal["message"].as_str().unwrap();
        let by = match told {
            true => "Content/a.umap is locked by your agent agent-1 until",
            false => "Content/a.umap is locked by alice until",
        };
        assert!(message.starts_with(by), "{message}");
    }

    // A person's list has their agents' locks, an agent's only its own.
    for (who, held) in [(&w.alice, 1), (&one, 1), (&two, 0)] {
        let (_, mine) = w.call(who, Method::GET, "/v1/me/locks", None).await;
        let locks = mine["locks"].as_array().unwrap();
        assert_eq!(locks.len(), held);
        assert!(locks.iter().all(|l| l["agent"] == named));
        let (_, counts) = w.call(who, Method::GET, "/v1/me/locks/summary", None).await;
        assert_eq!(counts["held"], held);
        let filtered = w.get(who, "locks?filter=mine").await;
        assert_eq!(filtered["locks"].as_array().unwrap().len(), held);
    }

    let take = json!({"path": "Content/a.umap", "take_over": true});
    for who in [&two, &w.bob, &w.root] {
        let (status, refusal) = w.post(who, "checkout", take.clone()).await;
        assert_eq!(
            (status, &refusal["code"]),
            (StatusCode::CONFLICT, &json!("lock_held"))
        );
    }
    let (status, taken) = w.post(&w.alice, "checkout", take).await;
    assert_eq!(status, StatusCode::OK, "{taken}");
    assert_eq!((&taken["yours"], taken.get("agent")), (&json!(true), None));
    let (status, refusal) = w.post(&one, "release", path.clone()).await;
    assert_eq!(
        (status, &refusal["code"]),
        (StatusCode::FORBIDDEN, &json!("not_lock_holder"))
    );
    let (_, refusal) = w.post(&one, "checkout", path).await;
    let message = refusal["message"].as_str().unwrap();
    assert!(message.contains("locked by alice until"), "{message}");
}

/// Every place an administrator acting as the account looks, the account is the holder and its agents are ignored.
#[tokio::test]
async fn an_access_session_is_not_told_of_agents() {
    let w = world().await;
    let (_, one) = w.agent("agent-1").await;
    w.post(&one, "checkout", json!({"path": "Content/a.umap"}))
        .await;
    w.post(&w.alice, "checkout", json!({"path": "Content/b.umap"}))
        .await;
    let (acting, _) = cred::start_acting(&w.app, &w.root, "alice").await;
    let seen = w.get(&acting, "locks").await;
    assert_eq!(seen["locks"].as_array().unwrap().len(), 2);
    for lock in seen["locks"].as_array().unwrap() {
        assert_eq!(
            (lock.get("agent"), lock.get("yours")),
            (None, None),
            "{lock}"
        );
    }
    let (_, sorted) = w.post(&acting, "info/lfs/locks/verify", json!({})).await;
    assert_eq!(sorted["ours"].as_array().unwrap().len(), 2, "{sorted}");
    assert_eq!(sorted["theirs"].as_array().unwrap().len(), 0, "{sorted}");
    assert!(!sorted.to_string().contains("agent"), "{sorted}");

    w.clock.advance(Duration::minutes(10));
    let (status, renewed) = w.post(&acting, "renew", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{renewed}");
    assert_eq!(renewed["renewed"].as_array().unwrap().len(), 2, "{renewed}");
    assert!(!renewed.to_string().contains("agent"), "{renewed}");

    w.clock.advance(Duration::minutes(10));
    let before = w.get(&w.alice, "locks").await;
    for path in ["Content/a.umap", "Content/b.umap"] {
        let (status, taken) = w.post(&acting, "checkout", json!({"path": path})).await;
        assert_eq!(status, StatusCode::OK, "{path}: {taken}");
        assert!(!taken.to_string().contains("agent"), "{taken}");
    }
    let after = w.get(&w.alice, "locks").await;
    for (was, now) in before["locks"]
        .as_array()
        .unwrap()
        .iter()
        .zip(after["locks"].as_array().unwrap())
    {
        assert_eq!(was["agent"], now["agent"], "the holder is unchanged");
        assert_ne!(
            was["expires_at"], now["expires_at"],
            "the lease is extended"
        );
    }
}

#[tokio::test]
async fn lfs_sorts_locks_by_the_calling_credential() {
    let w = world().await;
    let (_, one) = w.agent("agent-1").await;
    let (_, two) = w.agent("agent-2").await;
    let (status, made) = w
        .post(&one, "info/lfs/locks", json!({"path": "Content/a.umap"}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["lock"]["id"].as_str().unwrap();
    for (who, ours, theirs) in [(&one, 1, 0), (&two, 0, 1), (&w.alice, 0, 1), (&w.bob, 0, 1)] {
        let (_, sorted) = w.post(who, "info/lfs/locks/verify", json!({})).await;
        assert_eq!(sorted["ours"].as_array().unwrap().len(), ours, "{sorted}");
        assert_eq!(sorted["theirs"].as_array().unwrap().len(), theirs);
        assert!(!sorted.to_string().contains("agent"), "{sorted}");
    }
    let unlock = format!("info/lfs/locks/{id}/unlock");
    for (who, force) in [(&two, false), (&two, true), (&w.bob, false)] {
        let (status, _) = w.post(who, &unlock, json!({"force": force})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, _) = w.post(&w.alice, &unlock, json!({})).await;
    assert_eq!(status, StatusCode::OK, "their agent's, without force");
}

#[tokio::test]
async fn tokens_are_marked_for_their_account_alone() {
    let w = world().await;
    let (id, one) = w.agent("agent-1").await;
    let (_, own) = w.call(&w.alice, Method::GET, "/v1/tokens", None).await;
    assert_eq!(own[0]["agent"], true);
    for who in [&w.root, &w.bob] {
        let (_, seen) = w
            .call(who, Method::GET, "/v1/tokens?user=alice", None)
            .await;
        assert!(!seen.to_string().contains(&id), "{seen}");
        assert_eq!(seen.as_array().map(Vec::len).unwrap_or(0), 0, "{seen}");
    }

    let (_, me) = w.call(&one, Method::GET, "/v1/me", None).await;
    let me: api::Account = serde_json::from_value(me).unwrap();
    let credential = me.credential.unwrap();
    assert!(!credential.full_scope);
    let agent = credential.agent.unwrap();
    assert_eq!((agent.id, agent.name.as_str()), (id, "agent-1"));
    assert_eq!(agent.repository_access.repos, ["alice/game"]);
    assert_eq!(agent.expires_at, Some(t0() + Duration::days(30)));
    let (_, me) = w.call(&w.alice, Method::GET, "/v1/me", None).await;
    assert_eq!(me["credential"].get("agent"), None);
}

/// `v` with what is random in any two worlds put out: numeric ids by name, and every long run of hex digits (token,
/// account and repository ids, hashes) by its shape.
fn plain(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.retain(|k, _| k != "id" && k != "cursor");
            m.values_mut().for_each(plain);
        }
        Value::Array(items) => items.iter_mut().for_each(plain),
        Value::String(text) => {
            let mut out = String::new();
            let mut run = String::new();
            for c in text.chars().chain(['\0']) {
                if c.is_ascii_hexdigit() || (c == '-' && !run.is_empty()) {
                    run.push(c);
                    continue;
                }
                match run.len() {
                    0..12 => out.push_str(&run),
                    _ => out.push('#'),
                }
                run.clear();
                out.push(c);
            }
            *text = out.trim_end_matches('\0').to_string();
        }
        _ => {}
    }
}

/// What bob, the repository's administrator and its webhooks see while `alice` works, as her session or as her agent.
async fn seen_by_others(as_agent: bool) -> Vec<(String, Value)> {
    let w = world().await;
    let (_, agent) = w.agent("agent-zebra").await;
    let who = match as_agent {
        true => &agent,
        false => &w.alice,
    };
    let start = w.get(&w.bob, "locks/events").await["cursor"].clone();
    let mut seen = Vec::new();
    let path = json!({"path": "Content/a.umap"});
    w.commit(who, "Content/a.umap", "one", None).await;
    let base = json!({"path": "Content/a.umap", "base_revision": 1});
    let (status, body) = w.post(who, "checkout", base.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.clock.advance(Duration::minutes(10));
    w.post(who, "renew", json!({"paths": ["Content/a.umap"]}))
        .await;
    let mut note = |label: &str, (status, mut body): (StatusCode, Value)| {
        plain(&mut body);
        seen.push((format!("{label} {status}"), body));
    };
    for (name, reader) in [("bob", &w.bob), ("root", &w.root)] {
        for route in [
            "locks",
            "locks?filter=mine",
            "files",
            "tree?path=Content",
            "summary",
            "info/lfs/locks",
        ] {
            let found = w.get(reader, route).await;
            note(&format!("{name} {route}"), (StatusCode::OK, found));
        }
        for (route, body) in [
            ("checkout", path.clone()),
            ("release", path.clone()),
            ("renew", json!({"paths": ["Content/a.umap"]})),
            ("info/lfs/locks", path.clone()),
            ("info/lfs/locks/verify", json!({})),
        ] {
            let answer = w.post(reader, route, body).await;
            note(&format!("{name} {route}"), answer);
        }
        for uri in [
            "/v1/owners/alice/locks",
            "/v1/owners/alice/locks?holder=alice",
            "/v1/me/activity",
        ] {
            let answer = w.call(reader, Method::GET, uri, None).await;
            note(&format!("{name} {uri}"), answer);
        }
    }
    w.commit(who, "Content/a.umap", "two", Some(1)).await;
    let base = json!({"path": "Content/a.umap", "base_revision": 2});
    w.post(who, "checkout", base.clone()).await;
    w.post(who, "release", path.clone()).await;
    w.post(who, "checkout", base).await;
    let force = json!({"path": "Content/a.umap", "reason": "stuck"});
    note(
        "root force-unlock",
        w.post(&w.root, "force-unlock", force).await,
    );
    for (name, reader) in [("bob", &w.bob), ("root", &w.root)] {
        for route in [
            format!("locks/events?after={}", start.as_i64().unwrap_or(0)),
            "history".to_string(),
            "commits".to_string(),
            "audit".to_string(),
        ] {
            let uri = format!("{REPO}/{route}");
            let answer = w.call(reader, Method::GET, &uri, None).await;
            note(&format!("{name} {route}"), answer);
        }
    }
    let due = w
        .hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::days(1))
        .await
        .unwrap();
    let mut events: Vec<_> = due.into_iter().map(|d| d.event).collect();
    events.sort_by_key(|e| e.id);
    assert!(events.len() > 6);
    for e in events {
        let body = serde_json::from_str(&e.payload).unwrap();
        note(&format!("webhook {}", e.event_type), (StatusCode::OK, body));
    }
    for (label, body) in &seen {
        let text = body.to_string();
        assert!(!text.contains("agent"), "{label}: {text}");
        assert!(!text.contains("zebra"), "{label}: {text}");
        assert!(!label.contains("500"), "{label}: {text}");
    }
    seen
}

#[tokio::test]
async fn nobody_else_can_tell_an_agents_lock_from_its_persons() {
    let (person, agent) = (seen_by_others(false).await, seen_by_others(true).await);
    assert_eq!(person.len(), agent.len());
    for ((label, a), (other, b)) in person.iter().zip(&agent) {
        assert_eq!(label, other);
        assert_eq!(a, b, "{label}");
    }
}

#[tokio::test]
async fn revoking_an_agent_over_http_frees_its_locks() {
    let w = world().await;
    let (id, one) = w.agent("agent-1").await;
    w.post(&one, "checkout", json!({"path": "Content/a.umap"}))
        .await;
    let (status, _) = w
        .call(&w.alice, Method::DELETE, &format!("/v1/tokens/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(w.get(&w.bob, "locks").await["locks"], json!([]));
    let (status, _) = w
        .post(&one, "checkout", json!({"path": "Content/a.umap"}))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    w.agent("AGENT-1").await;
    let body = json!({
        "name": "agent-1", "agent": true, "full_access": true,
        "repository_access": {"mode": "all"},
    });
    let (status, refusal) = w
        .call(&w.alice, Method::POST, "/v1/tokens", Some(body))
        .await;
    assert_eq!(
        (status, &refusal["code"]),
        (StatusCode::CONFLICT, &json!("agent_token_exists"))
    );
}

#[tokio::test]
async fn nobody_else_can_find_an_agent_token() {
    let w = world().await;
    let (id, _) = w.agent("agent-zebra").await;
    let start = w.get(&w.bob, "locks/events").await["cursor"].clone();
    let quiet = |label: &str, (status, body): (StatusCode, Value)| {
        let text = body.to_string();
        assert!(
            !text.contains("zebra") && !text.contains(&id),
            "{label} {status}: {text}"
        );
        assert!(!text.contains("agent token"), "{label} {status}: {text}");
    };
    for (name, who) in [("bob", &w.bob), ("root", &w.root)] {
        let revoke = format!("/v1/tokens/{id}");
        let (status, refusal) = w.call(who, Method::DELETE, &revoke, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {refusal}");
        let ordinary = w
            .call(who, Method::DELETE, "/v1/tokens/0123456789ab", None)
            .await;
        assert_eq!(
            (status, &refusal["code"]),
            (ordinary.0, &ordinary.1["code"])
        );
        assert!(!refusal.to_string().contains("zebra"), "{refusal}");
    }
    let (status, _) = w
        .call(&w.alice, Method::DELETE, &format!("/v1/tokens/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for (name, who) in [("bob", &w.bob), ("root", &w.root)] {
        for uri in [
            format!("{REPO}/audit"),
            format!("{REPO}/locks/events?after={}", start.as_i64().unwrap_or(0)),
            "/v1/tokens?user=alice".to_string(),
        ] {
            quiet(name, w.call(who, Method::GET, &uri, None).await);
        }
    }
    quiet(
        "root server log",
        w.call(&w.root, Method::GET, "/v1/admin/audit", None).await,
    );
    let due = w
        .hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::days(1))
        .await
        .unwrap();
    for e in due {
        let body: Value = serde_json::from_str(&e.event.payload).unwrap();
        quiet(&e.event.event_type, (StatusCode::OK, body));
    }
}

/// What an agent token may change, by what it was granted: settings with `administration`, never the final or the people.
#[tokio::test]
async fn an_agent_never_does_the_final_things() {
    let w = world().await;
    let mut agents = Vec::new();
    for (name, body) in [
        (
            "agent-full",
            json!({"full_access": true, "repository_access": {"mode": "all"}}),
        ),
        (
            "agent-admin",
            json!({
                "repository_access": {"mode": "selected", "repos": ["alice/game"]},
                "permissions": [{"resource": "administration", "level": "write"}],
            }),
        ),
    ] {
        let mut req = body;
        req["name"] = json!(name);
        req["agent"] = json!(true);
        let (status, made) = w
            .call(&w.alice, Method::POST, "/v1/tokens", Some(req))
            .await;
        assert_eq!(status, StatusCode::OK, "{made}");
        agents.push((name, Cred::token(made["token"].as_str().unwrap())));
    }
    let refused = |(status, body): (StatusCode, Value), what: &str| {
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::FORBIDDEN, &json!("agent_not_allowed")),
            "{what}: {body}"
        );
    };
    for (name, agent) in &agents {
        let patch = |body: Value| w.call(agent, Method::PATCH, REPO, Some(body));
        let (status, set) = patch(json!({"description": "a game", "lease_hours": 4})).await;
        assert_eq!(status, StatusCode::OK, "{name}: {set}");
        refused(
            patch(json!({"description": "x", "name": "renamed"})).await,
            "rename",
        );
        refused(patch(json!({"visibility": "public"})).await, "visibility");
        refused(w.call(agent, Method::DELETE, REPO, None).await, "delete");
        for (method, uri, body) in [
            (
                Method::PUT,
                format!("{REPO}/members/bob"),
                json!({"role": "reader"}),
            ),
            (
                Method::POST,
                format!("{REPO}/invites"),
                json!({"role": "reader"}),
            ),
            (
                Method::PUT,
                "/v1/orgs/studio/settings".to_string(),
                json!({}),
            ),
            (Method::DELETE, "/v1/orgs/studio".to_string(), json!({})),
            (
                Method::POST,
                format!("{REPO}/webhooks/1/secrets"),
                json!({}),
            ),
        ] {
            refused(w.call(agent, method, &uri, Some(body)).await, &uri);
        }
    }
    let repo = w.call(&w.alice, Method::GET, REPO, None).await.1;
    assert_eq!(
        (&repo["name"], &repo["visibility"]),
        (&json!("game"), &json!("private"))
    );
    assert_eq!(repo["description"], "a game");
}

/// An organization that turned agent tokens off: its agents read what anyone reads in a public repository, are refused
/// by name for anything else.
#[tokio::test]
async fn a_blocked_agent_holds_what_anyone_holds() {
    let w = world().await;
    let alice = Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    };
    w.access.create_org(&alice, "acme").await.unwrap();
    let acme = UserId::new("acme");
    for (name, visibility) in [("open", Visibility::Public), ("lab", Visibility::Private)] {
        let made = w
            .repos
            .create(&alice, &acme, name, Some(visibility), None)
            .await
            .unwrap();
        w.hooks
            .create_subscription(
                NewSubscription {
                    scope: WebhookScope::Repository(made.id),
                    name: "all".into(),
                    url: "https://example.test/hook".into(),
                    event_types: vec![],
                    enabled: true,
                    created_by: UserId::new("alice"),
                },
                t0(),
            )
            .await
            .unwrap();
    }
    let body = json!({
        "name": "worker", "agent": true,
        "repository_access": {"mode": "selected", "repos": ["acme/open", "acme/lab"]},
        "permissions": [
            {"resource": "contents", "level": "write"},
            {"resource": "locks", "level": "write"},
        ],
    });
    let (status, made) = w
        .call(&w.alice, Method::POST, "/v1/tokens", Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let agent = Cred::token(made["token"].as_str().unwrap());
    let (status, taken) = w
        .call(
            &agent,
            Method::POST,
            "/v1/repos/acme/lab/checkout",
            Some(json!({"path": "Content/a.umap"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{taken}");
    w.hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::days(1))
        .await
        .unwrap();
    w.clock.advance(Duration::minutes(5));
    let released_at = pyn_core::Clock::now(w.clock.as_ref());
    let (status, set) = w
        .call(
            &w.alice,
            Method::PUT,
            "/v1/orgs/acme/settings",
            Some(json!({"agent_tokens": false})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    let (status, kept) = w
        .call(
            &w.alice,
            Method::PUT,
            "/v1/orgs/acme/settings",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(
        kept["agent_tokens"], false,
        "a change that leaves it out keeps it"
    );
    let due = w
        .hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::days(1))
        .await
        .unwrap();
    let expired: Vec<Value> = due
        .iter()
        .filter(|e| e.event.event_type == "lock.expired")
        .map(|e| serde_json::from_str(&e.event.payload).unwrap())
        .collect();
    assert_eq!(expired.len(), 1, "{due:?}");
    let at = released_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let lapse = taken["expires_at"].as_str().unwrap();
    let text = expired[0].to_string();
    assert!(
        text.contains(&at) && !text.contains(lapse),
        "{text} {lapse}"
    );

    let blocked = json!("agent_tokens_blocked");
    let (status, refusal) = w
        .call(&agent, Method::GET, "/v1/orgs/acme/settings", None)
        .await;
    assert_eq!(
        (status, &refusal["code"]),
        (StatusCode::FORBIDDEN, &blocked),
        "{refusal}"
    );
    assert!(refusal["message"].as_str().unwrap().contains("acme"));
    for uri in ["/v1/repos/acme/open", "/v1/repos/acme/open/locks"] {
        let (status, body) = w.call(&agent, Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    let fetch = w
        .call(
            &agent,
            Method::POST,
            "/v1/repos/acme/open/fetch",
            Some(json!({})),
        )
        .await;
    assert_eq!(fetch.0, StatusCode::OK, "{}", fetch.1);
    for (method, uri, body) in [
        (Method::POST, "/v1/repos/acme/open/push", json!({})),
        (Method::POST, "/v1/repos/acme/open/checkin", json!({})),
        (
            Method::POST,
            "/v1/repos/acme/open/info/lfs/locks",
            json!({"path": "a.bin"}),
        ),
        (
            Method::POST,
            "/v1/repos/acme/open/info/lfs/objects/batch",
            json!({"operation": "upload", "objects": []}),
        ),
    ] {
        let (status, refusal) = w.call(&agent, method, uri, Some(body)).await;
        let named = refusal["code"] == blocked
            || refusal["message"] == "the organization acme does not allow agent tokens";
        assert!(status == StatusCode::FORBIDDEN && named, "{uri}: {refusal}");
    }
    for uri in ["/v1/repos/acme/lab", "/v1/repos/acme/lab/locks"] {
        let (status, refusal) = w.call(&agent, Method::GET, uri, None).await;
        assert_eq!(
            (status, &refusal["code"]),
            (StatusCode::FORBIDDEN, &blocked),
            "{uri}: {refusal}"
        );
    }
}

/// A long poll that began before the organization turned agent tokens off ends with the refusal, not with events.
#[tokio::test]
async fn an_open_long_poll_does_not_outlive_the_setting() {
    let w = world().await;
    let alice = Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    };
    w.access.create_org(&alice, "acme").await.unwrap();
    w.repos
        .create(
            &alice,
            &UserId::new("acme"),
            "lab",
            Some(Visibility::Private),
            None,
        )
        .await
        .unwrap();
    let body = json!({
        "name": "worker", "agent": true,
        "repository_access": {"mode": "selected", "repos": ["acme/lab"]},
        "permissions": [{"resource": "locks", "level": "read"}],
    });
    let (_, made) = w
        .call(&w.alice, Method::POST, "/v1/tokens", Some(body))
        .await;
    let agent = Cred::token(made["token"].as_str().unwrap());
    let (status, head) = w
        .call(&agent, Method::GET, "/v1/repos/acme/lab/locks/events", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{head}");
    let poll = format!(
        "/v1/repos/acme/lab/locks/events?after={}&wait=2",
        head["cursor"].as_str().unwrap()
    );
    let change = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        w.call(
            &w.alice,
            Method::PUT,
            "/v1/orgs/acme/settings",
            Some(json!({"agent_tokens": false})),
        )
        .await
    };
    let ((status, refusal), (set, _)) =
        tokio::join!(w.call(&agent, Method::GET, &poll, None), change);
    assert_eq!(set, StatusCode::OK);
    assert_eq!(
        (status, &refusal["code"]),
        (StatusCode::FORBIDDEN, &json!("agent_tokens_blocked")),
        "{refusal}"
    );
}
