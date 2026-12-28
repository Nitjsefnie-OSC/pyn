use std::sync::Arc;

use crate::cred;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cred::{Cred, WithCred};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuthProvider, MetadataStore, RegistrationMode, RepoId, RepoRecord,
    RepoSettings, Repositories, Rules, SystemClock, UserId, Visibility,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use tower::ServiceExt;

const RULES: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";

/// The repository every test works in, registered as `owner/game`.
const REPO_ID: &str = "t";
const REPO: &str = "owner/game";

async fn state(dev: bool) -> AppState {
    state_with(dev, RegistrationMode::InviteOnly).await
}

async fn state_with(dev: bool, mode: RegistrationMode) -> AppState {
    state_at(dev, mode, None).await
}

async fn state_at(dev: bool, mode: RegistrationMode, public_url: Option<&str>) -> AppState {
    state_full(dev, mode, public_url, Vec::new()).await
}

async fn state_full(
    dev: bool,
    mode: RegistrationMode,
    public_url: Option<&str>,
    allowed_origins: Vec<String>,
) -> AppState {
    let clock = Arc::new(SystemClock);
    let objects = Arc::new(pyn_core::ChunkedBackend::new(Arc::new(
        MemoryObjectStore::new(),
    )));
    let audit = Arc::new(MemoryAuditStore::new());
    let meta = Arc::new(MemoryMetadataStore::new());
    meta.create_repo(RepoRecord {
        id: RepoId::new(REPO_ID),
        owner: UserId::new("owner"),
        name: "game".into(),
        visibility: Visibility::Private,
        settings: RepoSettings::default(),
        storage_cap: None,
        object_format: Default::default(),
        initial_policy: None,
        import_policy: None,
        created_at: chrono::Utc::now(),
        about: Default::default(),
        fork_of: None,
        restriction: None,
    })
    .await
    .unwrap();
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: mode,
            access_mode: pyn_core::AccessMode::Public,
            require_email_verification: false,
            public_url: public_url.map_or_else(|| AccessConfig::default().public_url, Into::into),
            allowed_origins,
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
        Rules::from_toml(RULES).unwrap(),
    ));
    AppState {
        repos,
        objects,
        access: access.clone(),
        auth: Arc::new(BearerAuth { access }),
        dev_auth: dev.then(|| Arc::new(DevHeaderAuth) as Arc<dyn AuthProvider>),
        trusted_proxies: pyn_server::TrustedProxies::parse("10.0.0.1").unwrap(),
        updates: None,
        storage: Default::default(),
        certificate: Default::default(),
        ready: Default::default(),
    }
}

/// An app with development auth on, as `make run` uses it.
async fn app() -> axum::Router {
    router(state(true).await)
}

fn json_post(uri: &str, user: &str, body: serde_json::Value) -> Request<Body> {
    Request::post(uri)
        .header("content-type", "application/json")
        .cred(&Cred::dev(user))
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn lock_conflict_is_a_409_with_a_stable_code() {
    let app = app().await;
    let body = serde_json::json!({"path": "Content/a.umap", "base_revision": null});

    let r = app
        .clone()
        .oneshot(json_post(
            "/v1/repos/owner/game/checkout",
            "alice",
            body.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let r = app
        .oneshot(json_post("/v1/repos/owner/game/checkout", "bob", body))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let err: api::ErrorBody =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(err.code, "lock_held");
    assert!(err.message.contains("locked by alice until"));
    assert!(err.message.contains("Ask alice to unlock it"));
}

#[tokio::test]
async fn a_lock_names_the_commit_its_copy_is_based_on() {
    let app = app().await;
    let lock = |body: serde_json::Value| {
        let app = app.clone();
        async move {
            let r = app
                .oneshot(json_post("/v1/repos/owner/game/checkout", "alice", body))
                .await
                .unwrap();
            let status = r.status();
            let bytes = r.into_body().collect().await.unwrap().to_bytes();
            let code = serde_json::from_slice::<api::ErrorBody>(&bytes).map(|e| e.code);
            (status, code.unwrap_or_default())
        }
    };
    let put = |path: &'static str, text: &'static str, base: Option<u64>, branch: &'static str| {
        let app = app.clone();
        async move {
            let r = app
                .clone()
                .oneshot(
                    Request::put("/v1/repos/owner/game/objects")
                        .cred(&Cred::dev("alice"))
                        .body(Body::from(text))
                        .unwrap(),
                )
                .await
                .unwrap();
            let obj: api::PutObjectResponse = body_json(r).await;
            let body = serde_json::json!({"path": path, "content": obj.content, "base_revision": base, "message": text, "branch": branch});
            let r = app
                .oneshot(json_post("/v1/repos/owner/game/checkin", "alice", body))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            body_json::<api::Revision>(r).await.commit
        }
    };
    let map = "Content/m.umap";
    assert_eq!(
        lock(serde_json::json!({"path": map})).await.0,
        StatusCode::OK
    );
    let c1 = put(map, "one", None, "main").await;
    assert_eq!(
        lock(serde_json::json!({"path": map, "base_commit": c1}))
            .await
            .0,
        StatusCode::OK
    );
    let c2 = put(map, "two", Some(1), "main").await;

    assert_eq!(
        lock(serde_json::json!({"path": map, "base_commit": c1})).await,
        (StatusCode::CONFLICT, "stale_base".to_string())
    );
    // A matching base_revision does not override the commit's older revision.
    assert_eq!(
        lock(serde_json::json!({"path": map, "base_commit": c1, "base_revision": 2})).await,
        (StatusCode::CONFLICT, "stale_base".to_string())
    );
    assert_eq!(
        lock(serde_json::json!({"path": map, "base_commit": "0".repeat(64)})).await,
        (StatusCode::NOT_FOUND, "commit_not_found".to_string())
    );
    for bad in ["", "not hex"] {
        assert_eq!(
            lock(serde_json::json!({"path": map, "base_commit": bad})).await,
            (StatusCode::BAD_REQUEST, "invalid_request".to_string()),
            "{bad:?}"
        );
    }
    assert_eq!(
        lock(serde_json::json!({"path": "Content"})).await,
        (StatusCode::BAD_REQUEST, "not_exclusive".to_string())
    );
    // The path and branch answer before the base commit is read.
    assert_eq!(
        lock(serde_json::json!({"path": "Source/a.cpp", "base_commit": "zz"})).await,
        (StatusCode::BAD_REQUEST, "not_exclusive".to_string())
    );
    assert_eq!(
        lock(serde_json::json!({"path": map, "base_commit": "zz", "branch": "nope"})).await,
        (StatusCode::NOT_FOUND, "branch_not_found".to_string())
    );
    assert_eq!(
        lock(serde_json::json!({"path": map, "base_commit": c2.to_ascii_uppercase()}))
            .await
            .0,
        StatusCode::OK
    );

    let r = app
        .clone()
        .oneshot(json_post(
            "/v1/repos/owner/game/branches",
            "alice",
            serde_json::json!({"name": "feat", "start": c2}),
        ))
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    // A commit only feat has, holding main's current revision of the path.
    let on_feat = put("Source/a.cpp", "a", None, "feat").await;
    assert_eq!(
        lock(serde_json::json!({"path": map, "base_commit": on_feat}))
            .await
            .0,
        StatusCode::OK
    );

    assert_eq!(
        lock(serde_json::json!({"path": map, "base_commit": c2}))
            .await
            .0,
        StatusCode::OK
    );
    // The request shape without base_commit keeps working.
    assert_eq!(
        lock(serde_json::json!({"path": map, "base_revision": 1})).await,
        (StatusCode::CONFLICT, "stale_base".to_string())
    );
    assert_eq!(
        lock(serde_json::json!({"path": map, "base_revision": 2}))
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_lock_warns_of_an_unmerged_change_on_another_branch() {
    let app = app().await;
    let map = "Content/m.umap";
    let post = |who: &'static str, route: &'static str, body: serde_json::Value| {
        let app = app.clone();
        async move {
            let r = app
                .oneshot(json_post(
                    &format!("/v1/repos/owner/game/{route}"),
                    who,
                    body,
                ))
                .await
                .unwrap();
            assert!(r.status().is_success(), "{route}: {}", r.status());
            r
        }
    };
    let put = |text: &'static str, base: Option<u64>, branch: &'static str| {
        let app = app.clone();
        async move {
            let r = app
                .clone()
                .oneshot(
                    Request::put("/v1/repos/owner/game/objects")
                        .cred(&Cred::dev("alice"))
                        .body(Body::from(text))
                        .unwrap(),
                )
                .await
                .unwrap();
            let obj: api::PutObjectResponse = body_json(r).await;
            let body = serde_json::json!({"path": map, "content": obj.content, "base_revision": base, "message": text, "branch": branch});
            let r = post("alice", "checkin", body).await;
            body_json::<api::Revision>(r).await.commit
        }
    };
    post("alice", "checkout", serde_json::json!({"path": map})).await;
    let c1 = put("one", None, "main").await;
    post(
        "alice",
        "branches",
        serde_json::json!({"name": "feat", "start": c1}),
    )
    .await;
    post(
        "alice",
        "checkout",
        serde_json::json!({"path": map, "branch": "feat", "base_revision": 1}),
    )
    .await;
    put("feat", Some(1), "feat").await;

    let r = post(
        "bob",
        "checkout",
        serde_json::json!({"path": map, "base_revision": 1}),
    )
    .await;
    let lock: api::Lock = body_json(r).await;
    let found = lock
        .unmerged_changes
        .iter()
        .map(|c| (&*c.branch, c.revision.unwrap(), &*c.author))
        .collect::<Vec<_>>();
    assert_eq!(found, vec![("feat", 2, "alice")]);
    let r = post(
        "bob",
        "checkout",
        serde_json::json!({"path": map, "branch": "feat", "base_revision": 2}),
    )
    .await;
    let lock: api::Lock = body_json(r).await;
    assert!(lock.unmerged_changes.is_empty());
}

#[tokio::test]
async fn unauthenticated_requests_are_rejected() {
    let r = app()
        .await
        .oneshot(
            Request::post("/v1/repos/owner/game/checkout")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"path":"Content/a.umap","base_revision":null}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(r.status().is_client_error());
}

#[tokio::test]
async fn openapi_document_lists_the_lock_routes() {
    let r = app()
        .await
        .oneshot(Request::get("/openapi.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let doc: serde_json::Value =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(doc["paths"]["/v1/repos/{owner}/{name}/checkout"].is_object());
    assert!(doc["components"]["schemas"]["ErrorBody"].is_object());
}

#[tokio::test]
async fn files_listing_shows_mode_and_lock() {
    let app = app().await;
    let body = serde_json::json!({"path": "Content/a.umap", "base_revision": null});
    app.clone()
        .oneshot(json_post("/v1/repos/owner/game/checkout", "alice", body))
        .await
        .unwrap();

    let r = app
        .oneshot(
            Request::get("/v1/repos/owner/game/files")
                .cred(&Cred::dev("alice"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let page: api::FilePage =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(page.entries.len(), 1);
    let entry = &page.entries[0];
    assert_eq!(
        (entry.path.as_str(), entry.mode, entry.revision),
        ("Content/a.umap", api::Mode::Exclusive, None)
    );
    assert_eq!(entry.lock.as_ref().unwrap().owner.as_deref(), Some("alice"));
    assert!(page.next_after.is_none());
}

async fn get_as(app: &axum::Router, uri: &str, user: &str) -> (StatusCode, Vec<u8>) {
    let r = app
        .clone()
        .oneshot(
            Request::get(uri)
                .cred(&Cred::dev(user))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = r.status();
    (
        status,
        r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
}

#[tokio::test]
async fn history_without_a_path_is_repository_wide_and_validates_its_parameters() {
    let app = app().await;
    let (status, body) = get_as(&app, "/v1/repos/owner/game/history", "alice").await;
    assert_eq!(status, StatusCode::OK);
    let page: api::HistoryPage = serde_json::from_slice(&body).unwrap();
    assert!(page.revisions.is_empty() && page.next_cursor.is_none());

    let (status, body) = get_as(&app, "/v1/repos/owner/game/history?path=a.txt", "alice").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        serde_json::from_slice::<api::HistoryPage>(&body)
            .unwrap()
            .revisions
            .is_empty()
    );

    for uri in [
        "/v1/repos/owner/game/history?filter=%5B",
        "/v1/repos/owner/game/history?before=garbage",
        "/v1/repos/owner/game/history?path=a.txt&filter=*.ts",
        "/v1/repos/owner/game/history?path=a.txt&before=garbage",
        "/v1/repos/owner/game/history?path=a.txt&before=0",
    ] {
        let (status, body) = get_as(&app, uri, "alice").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        let err: api::ErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "invalid_request", "{uri}");
    }
}

async fn put_text(app: &axum::Router, text: &str) -> String {
    let put = Request::put("/v1/repos/owner/game/objects")
        .cred(&Cred::dev("bob"))
        .body(Body::from(text.to_string()))
        .unwrap();
    let r = app.clone().oneshot(put).await.unwrap();
    let obj: api::PutObjectResponse =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    obj.content
}

#[tokio::test]
async fn history_filters_by_author_and_time_and_lists_its_authors() {
    let app = app().await;
    for (user, path) in [("bob", "a.txt"), ("alice", "b.txt")] {
        let content = put_text(&app, path).await;
        let body = serde_json::json!({"path": path, "content": content, "base_revision": null, "message": path});
        let r = app
            .clone()
            .oneshot(json_post("/v1/repos/owner/game/checkin", user, body))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{user}");
    }
    let paths = |query: &'static str| {
        let app = app.clone();
        async move {
            let uri = format!("/v1/repos/owner/game/history{query}");
            let (status, body) = get_as(&app, &uri, "alice").await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let page: api::HistoryPage = serde_json::from_slice(&body).unwrap();
            page.revisions
                .into_iter()
                .map(|r| r.path)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(paths("?author=bob").await, ["a.txt"]);
    assert_eq!(paths("?author=bob&author=alice").await.len(), 2);
    assert!(paths("?author=carol").await.is_empty());
    assert_eq!(paths("?since=2000-01-01T00:00:00Z").await.len(), 2);
    assert!(paths("?since=2999-01-01T00:00:00Z").await.is_empty());
    assert!(paths("?until=2000-01-01T00:00:00Z").await.is_empty());
    assert_eq!(
        paths("?author=bob&filter=*.txt&until=2999-01-01T00:00:00Z").await,
        ["a.txt"]
    );

    for uri in [
        "/v1/repos/owner/game/history?since=yesterday",
        "/v1/repos/owner/game/history?until=2020-01-01",
        "/v1/repos/owner/game/history?path=a.txt&author=bob",
    ] {
        let (status, body) = get_as(&app, uri, "alice").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        let err: api::ErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.code, "invalid_request", "{uri}");
    }

    let (status, body) = get_as(&app, "/v1/repos/owner/game/history/authors", "alice").await;
    assert_eq!(status, StatusCode::OK);
    let list: api::HistoryAuthors = serde_json::from_slice(&body).unwrap();
    assert_eq!(list.authors, ["alice", "bob"]);
    let (status, _) = get_as(
        &app,
        "/v1/repos/owner/game/history/authors?branch=nope",
        "alice",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_path_history_is_paged_newest_first_by_a_cursor() {
    let app = app().await;
    let mut base = serde_json::Value::Null;
    for i in 1..=3u64 {
        let content = put_text(&app, &format!("v{i}")).await;
        let body = serde_json::json!({"path": "Source/a.cpp", "content": content, "base_commit": base, "message": format!("v{i}")});
        let r = app
            .clone()
            .oneshot(json_post("/v1/repos/owner/game/checkin", "bob", body))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let made: api::Revision =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        base = serde_json::json!(made.commit);
    }
    let page = |query: String| {
        let app = app.clone();
        async move {
            let (status, body) = get_as(
                &app,
                &format!("/v1/repos/owner/game/history?path=Source/a.cpp{query}"),
                "alice",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{query}");
            serde_json::from_slice::<api::HistoryPage>(&body).unwrap()
        }
    };
    let commits = |p: &api::HistoryPage| {
        p.revisions
            .iter()
            .map(|r| r.commit.clone())
            .collect::<Vec<_>>()
    };

    let all = page(String::new()).await;
    assert!(all.next_cursor.is_none());
    let newest = commits(&all);
    let subjects: Vec<_> = newest
        .iter()
        .map(|id| all.commits.iter().find(|c| &c.id == id).unwrap())
        .map(|c| c.subject.as_str())
        .collect();
    assert_eq!(subjects, ["v3", "v2", "v1"]);
    let exact = page("&limit=3".into()).await;
    assert_eq!((commits(&exact), exact.next_cursor), (newest.clone(), None));
    let latest = page("&order=newest&limit=2".into()).await;
    assert_eq!(commits(&latest), newest[..2]);
    let cursor = latest.next_cursor.expect("the first version remains");
    let older = page(format!("&limit=2&before={cursor}")).await;
    assert_eq!(
        (commits(&older), older.next_cursor),
        (newest[2..].to_vec(), None)
    );
    let capped = page("&limit=100000".into()).await;
    assert_eq!(commits(&capped), newest);

    for query in [
        "path=Source/a.cpp&order=sideways",
        "path=Source/a.cpp&order=oldest",
        "order=newest",
    ] {
        let url = format!("/v1/repos/owner/game/history?{query}");
        let (status, _) = get_as(&app, &url, "alice").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
}

#[tokio::test]
async fn whole_messages_are_read_in_one_request_of_at_most_100() {
    let app = app().await;
    let mut ids = Vec::new();
    for (n, message) in ["one\n\nbody of one", "two"].into_iter().enumerate() {
        let put = Request::put("/v1/repos/owner/game/objects")
            .cred(&Cred::dev("bob"))
            .body(Body::from(format!("x{n}")))
            .unwrap();
        let r = app.clone().oneshot(put).await.unwrap();
        let obj: api::PutObjectResponse =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let body = serde_json::json!({"path": format!("Source/{n}.cpp"), "content": obj.content, "base_revision": null, "message": message});
        let r = app
            .clone()
            .oneshot(json_post("/v1/repos/owner/game/checkin", "bob", body))
            .await
            .unwrap();
        let rev: api::Revision =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        ids.push(rev.commit);
    }
    let absent = "f".repeat(ids[0].len());
    let uri = format!(
        "/v1/repos/owner/game/commits/messages?ids={},{absent},{},{}",
        ids[1], ids[0], ids[1]
    );
    let (status, bytes) = get_as(&app, &uri, "alice").await;
    assert_eq!(status, StatusCode::OK);
    let found: Vec<api::CommitMessage> = serde_json::from_slice(&bytes).unwrap();
    let found: Vec<_> = found
        .iter()
        .map(|m| (m.id.as_str(), m.message.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            (ids[1].as_str(), "two"),
            (ids[0].as_str(), "one\n\nbody of one")
        ]
    );

    let many = vec![ids[0].as_str(); 101].join(",");
    let uri = format!("/v1/repos/owner/game/commits/messages?ids={many}");
    let (status, bytes) = get_as(&app, &uri, "alice").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err: api::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err.code, "invalid_request");
    let (status, _) = get_as(
        &app,
        "/v1/repos/owner/game/commits/messages?ids=xyz",
        "alice",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn tree_and_summary_describe_the_landing_page() {
    let app = app().await;
    let body = serde_json::json!({"path": "Content/a.umap", "base_revision": null});
    app.clone()
        .oneshot(json_post("/v1/repos/owner/game/checkout", "alice", body))
        .await
        .unwrap();
    let put = Request::put("/v1/repos/owner/game/objects")
        .cred(&Cred::dev("bob"))
        .body(Body::from("x"))
        .unwrap();
    let r = app.clone().oneshot(put).await.unwrap();
    let obj: api::PutObjectResponse =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let body = serde_json::json!({"path": "Source/a.cpp", "content": obj.content, "base_revision": null, "message": "add a"});
    app.clone()
        .oneshot(json_post("/v1/repos/owner/game/checkin", "bob", body))
        .await
        .unwrap();

    let (status, bytes) = get_as(&app, "/v1/repos/owner/game/tree", "alice").await;
    assert_eq!(status, StatusCode::OK);
    let root: api::TreeListing = serde_json::from_slice(&bytes).unwrap();
    let shape: Vec<_> = root
        .entries
        .iter()
        .map(|e| (e.name.as_str(), e.kind, e.mode))
        .collect();
    assert_eq!(
        shape,
        [
            (
                "Content",
                api::TreeEntryKind::Folder,
                api::TreeMode::Exclusive
            ),
            ("Source", api::TreeEntryKind::Folder, api::TreeMode::Shared),
        ]
    );
    let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["entries"][0]["locked_count"], 1);
    assert_eq!(wire["entries"][1]["locked_count"], 0);
    // A shared file has no revision number: the folder names its commit.
    assert_eq!(root.entries[1].last_change, None);
    let last = root.entries[1].last_commit.as_deref().unwrap();
    let said = root.commits.iter().find(|c| c.id == last).unwrap();
    assert_eq!(
        (
            said.author.name.as_str(),
            said.subject.as_str(),
            said.subject_truncated,
            said.has_body
        ),
        ("bob", "add a", false, false)
    );
    assert_eq!(wire["entries"][1]["last_commit"], last);
    assert_eq!(wire["entries"][1]["file_mode"], serde_json::Value::Null);
    let uri = "/v1/repos/owner/game/tree?path=Source";
    let (_, bytes) = get_as(&app, uri, "alice").await;
    let listed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(listed["entries"][0]["file_mode"], "100644");

    let (status, bytes) = get_as(&app, "/v1/repos/owner/game/tree?path=Content/", "alice").await;
    assert_eq!(status, StatusCode::OK);
    let content: api::TreeListing = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(content.path, "Content");
    assert_eq!(
        content.entries[0].lock.as_ref().unwrap().owner.as_deref(),
        Some("alice")
    );
    assert_eq!(content.entries[0].locked_count, None, "files carry `lock`");

    let (status, bytes) = get_as(&app, "/v1/repos/owner/game/tree?path=Nope", "alice").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let err: api::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err.code, "path_not_found");
    let (status, _) = get_as(&app, "/v1/repos/owner/game/tree?path=Source/a.cpp", "alice").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = get_as(&app, "/v1/repos/owner/game/tree?path=../x", "alice").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, bytes) = get_as(&app, "/v1/repos/owner/game/summary?activity=2", "alice").await;
    assert_eq!(status, StatusCode::OK);
    let sum: api::RepoSummary = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        (sum.default_branch.as_str(), sum.branch_count, sum.files),
        ("main", 1, 1)
    );
    assert_eq!(sum.locks.len(), 1);
    let acts: Vec<_> = sum
        .activity
        .iter()
        .map(|a| (a.actor.as_deref().unwrap_or_default(), a.action.as_str()))
        .collect();
    assert_eq!(acts, [("bob", "checkin"), ("alice", "checkout")]);

    let anon = app
        .oneshot(
            Request::get("/v1/repos/owner/game/tree")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        anon.status(),
        StatusCode::NOT_FOUND,
        "a private repository does not exist to the anonymous"
    );
}

#[tokio::test]
async fn any_revision_can_be_fetched() {
    let app = app().await;
    let mut base = serde_json::Value::Null;
    for text in ["v1", "v2"] {
        let put = Request::put("/v1/repos/owner/game/objects")
            .cred(&Cred::dev("bob"))
            .body(Body::from(text))
            .unwrap();
        let r = app.clone().oneshot(put).await.unwrap();
        let obj: api::PutObjectResponse =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let lock = serde_json::json!({"path": "Content/a.umap", "base_revision": base});
        let r = app
            .clone()
            .oneshot(json_post("/v1/repos/owner/game/checkout", "bob", lock))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = serde_json::json!({"path": "Content/a.umap", "content": obj.content, "base_revision": base, "message": text});
        let r = app
            .clone()
            .oneshot(json_post("/v1/repos/owner/game/checkin", "bob", body))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        base = serde_json::json!(base.as_u64().unwrap_or(0) + 1);
    }

    let fetch = |query: &'static str| {
        let app = app.clone();
        async move {
            app.oneshot(
                Request::get(format!("/v1/repos/owner/game/content?{query}"))
                    .cred(&Cred::dev("alice"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };
    let r = fetch("path=Content/a.umap&revision=1").await;
    assert_eq!(r.headers()[api::REVISION_HEADER], "1");
    assert_eq!(
        r.into_body().collect().await.unwrap().to_bytes().as_ref(),
        b"v1"
    );

    let r = fetch("path=Content/a.umap").await;
    assert_eq!(r.headers()[api::REVISION_HEADER], "2");
    assert_eq!(
        r.into_body().collect().await.unwrap().to_bytes().as_ref(),
        b"v2"
    );

    let r = fetch("path=Content/a.umap&revision=9").await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let err: api::ErrorBody =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(err.code, "revision_not_found");
}

async fn body_json<T: serde::de::DeserializeOwned>(r: axum::response::Response) -> T {
    serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

fn with_token(
    method: &str,
    uri: &str,
    token: &str,
    body: Option<serde_json::Value>,
) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .cred(&Cred::bearer(token));
    match body {
        Some(b) => builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

async fn status(app: &axum::Router, req: Request<Body>) -> StatusCode {
    app.clone().oneshot(req).await.unwrap().status()
}

/// A full-scope token of the account that owns the test repository.
async fn owner_token(state: &AppState) -> String {
    let owner = UserId::new("owner");
    let token = state.access.admin_for_tests(&owner).await.unwrap();
    state
        .access
        .add_creator(&RepoId::new(REPO_ID), &owner)
        .await
        .unwrap();
    token
}

async fn admin_token(state: &AppState) -> String {
    let root = UserId::new("root");
    let token = state.access.admin_for_tests(&root).await.unwrap();
    state
        .access
        .add_creator(&RepoId::new(REPO_ID), &root)
        .await
        .unwrap();
    token
}

#[tokio::test]
async fn the_dev_header_is_ignored_unless_dev_auth_is_on() {
    let app = router(state(false).await);
    let req = Request::get("/v1/repos/owner/game/files")
        .cred(&Cred::dev("alice"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, req).await, StatusCode::NOT_FOUND);
    let bare = Request::get("/v1/repos/owner/game/files")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, bare).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn health_and_openapi_need_no_credentials() {
    let app = router(state(false).await);
    for uri in ["/healthz", "/openapi.json"] {
        assert_eq!(
            status(&app, Request::get(uri).body(Body::empty()).unwrap()).await,
            StatusCode::OK,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn a_read_only_token_can_read_but_not_lock_or_check_in() {
    let st = state(false).await;
    let owner = owner_token(&st).await;
    let app = router(st);

    let made: api::CreatedToken = body_json(
        app.clone()
            .oneshot(with_token(
                "POST",
                "/v1/tokens",
                &owner,
                Some(cred::token_body("ci", [REPO], ["read"])),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert!(made.token.starts_with("pyn_"));
    assert_eq!(
        made.info.permissions,
        [
            api::TokenPermission {
                resource: "metadata".into(),
                level: "read".into(),
            },
            api::TokenPermission {
                resource: "contents".into(),
                level: "read".into(),
            }
        ]
    );

    assert_eq!(
        status(
            &app,
            with_token("GET", "/v1/repos/owner/game/files", &made.token, None)
        )
        .await,
        StatusCode::OK
    );
    let checkout = serde_json::json!({"path": "Content/a.umap", "base_revision": null});
    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/repos/owner/game/checkout",
            &made.token,
            Some(checkout),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "forbidden");
}

#[tokio::test]
async fn a_token_cannot_ask_for_more_than_its_owner_holds() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    st.access
        .account_for_tests(&UserId::new("wendy"))
        .await
        .unwrap();
    st.access
        .set_user_role(
            &st.access
                .principal(&RepoId::new(REPO_ID), &UserId::new("root"))
                .await
                .unwrap(),
            &RepoId::new(REPO_ID),
            &UserId::new("wendy"),
            pyn_core::Role::Writer,
        )
        .await
        .unwrap();
    let wendy = st
        .access
        .principal(&RepoId::new(REPO_ID), &UserId::new("wendy"))
        .await
        .unwrap();
    let wendy_token = st
        .access
        .token_for_tests(
            &UserId::new("wendy"),
            &UserId::new("owner"),
            wendy.permissions.clone(),
            vec![RepoId::new(REPO_ID)],
        )
        .await
        .unwrap();
    let app = router(st);

    let body = cred::token_body("sneaky", [REPO], ["read", "restore"]);
    assert_eq!(
        status(
            &app,
            with_token("POST", "/v1/tokens", &wendy_token, Some(body))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let body = cred::token_body("nope", [REPO], ["flying"]);
    assert_eq!(
        status(&app, with_token("POST", "/v1/tokens", &admin, Some(body))).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn a_revoked_token_stops_working_and_whoami_reports_the_caller() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    let owner = owner_token(&st).await;
    let app = router(st);

    let account: api::Account = body_json(
        app.clone()
            .oneshot(with_token("GET", "/v1/me", &admin, None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(account.user, "root");
    let me: api::Me = body_json(
        app.clone()
            .oneshot(with_token("GET", "/v1/repos/owner/game/me", &admin, None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((me.user.as_str(), me.permissions.len()), ("root", 9));

    let made: api::CreatedToken = body_json(
        app.clone()
            .oneshot(with_token(
                "POST",
                "/v1/tokens",
                &owner,
                Some(cred::token_body("tmp", [REPO], ["read"])),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        status(&app, with_token("GET", "/v1/me", &made.token, None)).await,
        StatusCode::OK
    );
    let uri = format!("/v1/tokens/{}", made.info.id);
    assert_eq!(
        status(&app, with_token("DELETE", &uri, &admin, None)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(&app, with_token("GET", "/v1/me", &made.token, None)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(
            &app,
            with_token("DELETE", "/v1/tokens/ffffffffffff", &admin, None)
        )
        .await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn admins_manage_members_and_roles_and_others_cannot() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    st.access
        .account_for_tests(&UserId::new("wendy"))
        .await
        .unwrap();
    let app = router(st);

    let add = serde_json::json!({"role": "writer"});
    assert_eq!(
        status_and_code(
            &app,
            with_token(
                "PUT",
                "/v1/repos/owner/game/members/ghost",
                &admin,
                Some(add.clone())
            )
        )
        .await,
        (StatusCode::NOT_FOUND, "user_not_found".to_string())
    );
    assert_eq!(
        status(
            &app,
            with_token(
                "PUT",
                "/v1/repos/owner/game/members/wendy",
                &admin,
                Some(add)
            )
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let members = body_json::<api::MemberPage>(
        app.clone()
            .oneshot(with_token(
                "GET",
                "/v1/repos/owner/game/members",
                &admin,
                None,
            ))
            .await
            .unwrap(),
    )
    .await
    .members;
    assert!(
        members
            .iter()
            .any(|m| m.user == "wendy" && m.role == "writer")
    );

    let grants: Vec<api::RoleGrant> = body_json(
        app.clone()
            .oneshot(with_token(
                "GET",
                "/v1/repos/owner/game/roles",
                &admin,
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(grants.len(), 4);

    let narrow = serde_json::json!({"permissions": ["read"]});
    assert_eq!(
        status(
            &app,
            with_token(
                "PUT",
                "/v1/repos/owner/game/roles/writer",
                &admin,
                Some(narrow)
            )
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let lock_out = serde_json::json!({"permissions": ["read"]});
    assert_eq!(
        status(
            &app,
            with_token(
                "PUT",
                "/v1/repos/owner/game/roles/admin",
                &admin,
                Some(lock_out)
            )
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn restore_needs_the_permission_the_lock_and_the_confirmation() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    let root = st
        .access
        .principal(&RepoId::new(REPO_ID), &UserId::new("root"))
        .await
        .unwrap();
    st.access
        .account_for_tests(&UserId::new("wendy"))
        .await
        .unwrap();
    st.access
        .set_user_role(
            &root,
            &RepoId::new(REPO_ID),
            &UserId::new("wendy"),
            pyn_core::Role::Writer,
        )
        .await
        .unwrap();
    let wendy = st
        .access
        .principal(&RepoId::new(REPO_ID), &UserId::new("wendy"))
        .await
        .unwrap();
    let writer = st
        .access
        .token_for_tests(
            &UserId::new("wendy"),
            &UserId::new("owner"),
            wendy.permissions.clone(),
            vec![RepoId::new(REPO_ID)],
        )
        .await
        .unwrap();
    let app = router(st);

    for (i, text) in ["one", "two"].into_iter().enumerate() {
        let base = if i == 0 {
            serde_json::Value::Null
        } else {
            serde_json::json!(i)
        };
        let r = app
            .clone()
            .oneshot(with_token(
                "POST",
                "/v1/repos/owner/game/checkout",
                &admin,
                Some(serde_json::json!({"path": "Content/m.umap", "base_revision": base})),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let put = Request::put("/v1/repos/owner/game/objects")
            .cred(&Cred::bearer(&admin))
            .body(Body::from(text))
            .unwrap();
        let obj: api::PutObjectResponse = body_json(app.clone().oneshot(put).await.unwrap()).await;
        let checkin = serde_json::json!({"path": "Content/m.umap", "content": obj.content, "base_revision": base, "message": text});
        assert_eq!(
            status(
                &app,
                with_token(
                    "POST",
                    "/v1/repos/owner/game/checkin",
                    &admin,
                    Some(checkin)
                )
            )
            .await,
            StatusCode::OK
        );
    }

    let restore = |confirm: &str| serde_json::json!({"path": "Content/m.umap", "revision": 1, "base_revision": 2, "confirm": confirm});
    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/repos/owner/game/restore",
            &writer,
            Some(restore("Content/m.umap@r2")),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "forbidden");

    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/repos/owner/game/restore",
            &admin,
            Some(restore("Content/m.umap@r2")),
        ))
        .await
        .unwrap();
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "lock_required");

    let lock = serde_json::json!({"path": "Content/m.umap", "base_revision": 2});
    assert_eq!(
        status(
            &app,
            with_token("POST", "/v1/repos/owner/game/checkout", &admin, Some(lock))
        )
        .await,
        StatusCode::OK
    );
    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/repos/owner/game/restore",
            &admin,
            Some(restore("yes")),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "confirmation_required");
    assert!(err.message.contains("Content/m.umap@r2"));

    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/repos/owner/game/restore",
            &admin,
            Some(restore("Content/m.umap@r2")),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let rev: api::Revision = body_json(r).await;
    assert_eq!((rev.id.unwrap(), rev.restored_from), (3, Some(1)));
}

async fn member_token(st: &AppState, name: &str, role: pyn_core::Role) -> String {
    let root = st
        .access
        .principal(&RepoId::new(REPO_ID), &UserId::new("root"))
        .await
        .unwrap();
    st.access
        .account_for_tests(&UserId::new(name))
        .await
        .unwrap();
    st.access
        .set_user_role(&root, &RepoId::new(REPO_ID), &UserId::new(name), role)
        .await
        .unwrap();
    let who = st
        .access
        .principal(&RepoId::new(REPO_ID), &UserId::new(name))
        .await
        .unwrap();
    st.access
        .token_for_tests(
            &UserId::new(name),
            &UserId::new("owner"),
            who.permissions.clone(),
            vec![RepoId::new(REPO_ID)],
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn force_unlock_needs_the_permission_and_a_reason_and_is_audited() {
    let st = state(false).await;
    admin_token(&st).await;
    let wendy = member_token(&st, "wendy", pyn_core::Role::Writer).await;
    let maya = member_token(&st, "maya", pyn_core::Role::Maintainer).await;
    let app = router(st);

    let lock = serde_json::json!({"path": "Content/a.umap", "base_revision": null});
    assert_eq!(
        status(
            &app,
            with_token("POST", "/v1/repos/owner/game/checkout", &wendy, Some(lock))
        )
        .await,
        StatusCode::OK
    );

    let unlock = |reason: &str| serde_json::json!({"path": "Content/a.umap", "reason": reason});
    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/repos/owner/game/force-unlock",
            &wendy,
            Some(unlock("mine")),
        ))
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::FORBIDDEN,
        "a writer cannot force an unlock"
    );
    assert_eq!(
        status(
            &app,
            with_token(
                "POST",
                "/v1/repos/owner/game/force-unlock",
                &maya,
                Some(unlock("  "))
            )
        )
        .await,
        StatusCode::BAD_REQUEST
    );

    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/repos/owner/game/force-unlock",
            &maya,
            Some(unlock("wendy is away")),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let removed: api::Lock = body_json(r).await;
    assert_eq!(removed.owner.as_deref(), Some("wendy"));
    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/repos/owner/game/force-unlock",
            &maya,
            Some(unlock("again")),
        ))
        .await
        .unwrap();
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "not_locked");

    assert_eq!(
        status(
            &app,
            with_token("GET", "/v1/repos/owner/game/audit", &wendy, None)
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let page: api::AuditPage = body_json(
        app.clone()
            .oneshot(with_token("GET", "/v1/repos/owner/game/audit", &maya, None))
            .await
            .unwrap(),
    )
    .await;
    let actions: Vec<_> = page
        .entries
        .iter()
        .filter(|e| matches!(e.action.as_str(), "force_unlock" | "checkout"))
        .map(|e| (e.action.as_str(), e.actor.as_str()))
        .collect();
    assert_eq!(actions, [("force_unlock", "maya"), ("checkout", "wendy")]);
    assert!(page.entries[0].detail.contains("wendy is away"));

    let only: api::AuditPage = body_json(
        app.clone()
            .oneshot(with_token(
                "GET",
                "/v1/repos/owner/game/audit?action=checkout&limit=1",
                &maya,
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(only.entries.len(), 1);
    let checkout = &only.entries[0];
    assert!(checkout.times.contains_key("expires_at"), "{checkout:?}");
    assert!(
        !checkout
            .detail
            .contains(&checkout.at.format("%Y").to_string()),
        "the time stays out of the text: {}",
        checkout.detail
    );
    let wire = serde_json::to_value(checkout).unwrap();
    let expires = wire["times"]["expires_at"].as_str().unwrap();
    assert!(
        chrono::DateTime::parse_from_rfc3339(expires).is_ok(),
        "{expires}"
    );
    assert!(
        serde_json::to_value(&page.entries[0])
            .unwrap()
            .get("times")
            .is_none()
    );
    assert_eq!(
        status(
            &app,
            with_token(
                "GET",
                "/v1/repos/owner/game/audit?action=bogus",
                &maya,
                None
            )
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

fn anon(method: &str, uri: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

const PASSWORD: &str = "correct horse battery";

#[tokio::test]
async fn registration_follows_the_servers_mode() {
    let closed = router(state_with(false, RegistrationMode::Closed).await);
    let r = closed
        .clone()
        .oneshot(
            Request::get("/v1/registration")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        body_json::<api::RegistrationInfo>(r).await.registration,
        "closed"
    );
    let r = closed
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json::<api::ErrorBody>(r).await.code,
        "registration_closed"
    );

    let open = router(state_with(false, RegistrationMode::Open).await);
    let join = serde_json::json!({"username": "alice", "password": PASSWORD});
    assert_eq!(
        status(&open, anon("POST", "/v1/register", join.clone())).await,
        StatusCode::CREATED
    );
    let r = open
        .clone()
        .oneshot(anon("POST", "/v1/register", join))
        .await
        .unwrap();
    assert_eq!(
        (
            r.status(),
            body_json::<api::ErrorBody>(r).await.code.as_str()
        ),
        (StatusCode::CONFLICT, "user_exists")
    );
    let weak = serde_json::json!({"username": "bob", "password": "short"});
    assert_eq!(
        status(&open, anon("POST", "/v1/register", weak)).await,
        StatusCode::BAD_REQUEST
    );

    let r = open
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let session: api::CreatedToken = body_json(r).await;
    let me: api::Account = body_json(
        open.clone()
            .oneshot(with_token("GET", "/v1/me", &session.token, None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(me.user, "alice");
    assert_eq!(
        status(
            &open,
            with_token("GET", "/v1/repos/owner/game/me", &session.token, None)
        )
        .await,
        StatusCode::NOT_FOUND,
        "registering gives no access to any repository"
    );
}

#[tokio::test]
async fn an_invite_only_server_admits_people_with_a_one_time_invitation() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    let app = router(st);
    let join = |code: Option<&str>| serde_json::json!({"username": "wendy", "password": PASSWORD, "invite": code});

    let r = app
        .clone()
        .oneshot(anon("POST", "/v1/register", join(None)))
        .await
        .unwrap();
    assert_eq!(
        (
            r.status(),
            body_json::<api::ErrorBody>(r).await.code.as_str()
        ),
        (StatusCode::BAD_REQUEST, "invalid_invite")
    );

    let make = serde_json::json!({"role": "writer", "hours": 24});
    let invite: api::CreatedInvite = body_json(
        app.clone()
            .oneshot(with_token(
                "POST",
                "/v1/repos/owner/game/invites",
                &admin,
                Some(make),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert!(invite.code.starts_with("pyni_"));
    assert_eq!(
        status(&app, anon("POST", "/v1/register", join(Some(&invite.code)))).await,
        StatusCode::CREATED
    );

    let again =
        serde_json::json!({"username": "xavier", "password": PASSWORD, "invite": invite.code});
    assert_eq!(
        status(&app, anon("POST", "/v1/register", again)).await,
        StatusCode::BAD_REQUEST
    );

    let listed: Vec<api::InviteInfo> = body_json(
        app.clone()
            .oneshot(with_token(
                "GET",
                "/v1/repos/owner/game/invites",
                &admin,
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        (listed.len(), listed[0].used_by.as_deref()),
        (1, Some("wendy"))
    );
    let r = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": "wendy", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    let wendy: api::CreatedToken = body_json(r).await;
    assert_eq!(
        status(
            &app,
            with_token(
                "POST",
                "/v1/repos/owner/game/invites",
                &wendy.token,
                Some(serde_json::json!({"role": "reader", "hours": 1}))
            )
        )
        .await,
        StatusCode::FORBIDDEN
    );

    let uri = format!("/v1/repos/owner/game/invites/{}", listed[0].id);
    assert_eq!(
        status(&app, with_token("DELETE", &uri, &admin, None)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(
            &app,
            with_token(
                "DELETE",
                "/v1/repos/owner/game/invites/ffffffffffff",
                &admin,
                None
            )
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn sign_in_is_throttled_and_never_says_which_part_was_wrong() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    let app = router(st);
    let add = serde_json::json!({"username": "alice", "password": PASSWORD, "role": "writer"});
    assert_eq!(
        status(
            &app,
            with_token(
                "POST",
                "/v1/repos/owner/game/users",
                &admin,
                Some(add.clone())
            )
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        status(
            &app,
            with_token("POST", "/v1/repos/owner/game/users", &admin, Some(add))
        )
        .await,
        StatusCode::CONFLICT
    );

    let wrong = |user: &str| {
        anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": user, "password": "not the password"}),
        )
    };
    let a = app.clone().oneshot(wrong("alice")).await.unwrap();
    let b = app.clone().oneshot(wrong("nobody")).await.unwrap();
    assert_eq!(
        (a.status(), b.status()),
        (StatusCode::UNAUTHORIZED, StatusCode::UNAUTHORIZED)
    );
    assert_eq!(
        body_json::<api::ErrorBody>(a).await.message,
        body_json::<api::ErrorBody>(b).await.message
    );

    for _ in 0..4 {
        app.clone().oneshot(wrong("alice")).await.unwrap();
    }
    let r = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body_json::<api::ErrorBody>(r).await.code,
        "too_many_attempts"
    );
}

#[tokio::test]
async fn people_can_change_their_own_password() {
    let st = state_with(false, RegistrationMode::Open).await;
    let app = router(st);
    app.clone()
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    let login = |pw: &str| {
        anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": "alice", "password": pw}),
        )
    };
    let session: api::CreatedToken =
        body_json(app.clone().oneshot(login(PASSWORD)).await.unwrap()).await;

    let wrong = serde_json::json!({"current": "not the password", "new": "a brand new password"});
    assert_eq!(
        status(
            &app,
            with_token("PUT", "/v1/me/password", &session.token, Some(wrong))
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    let right = serde_json::json!({"current": PASSWORD, "new": "a brand new password"});
    assert_eq!(
        status(
            &app,
            with_token("PUT", "/v1/me/password", &session.token, Some(right))
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(&app, login("a brand new password")).await,
        StatusCode::OK
    );
    assert_eq!(
        status(&app, login(PASSWORD)).await,
        StatusCode::UNAUTHORIZED
    );
}

const ED1: &str = include_str!("../../pyn-core/tests/fixtures/keys/ed1.pub");
const ED2: &str = include_str!("../../pyn-core/tests/fixtures/keys/ed2.pub");
const DSA: &str = include_str!("../../pyn-core/tests/fixtures/keys/dsa.pub");

#[tokio::test]
async fn people_link_ssh_keys_to_their_accounts_like_on_github() {
    let st = state_with(false, RegistrationMode::Open).await;
    let app = router(st);
    for name in ["alice", "bob"] {
        app.clone()
            .oneshot(anon(
                "POST",
                "/v1/register",
                serde_json::json!({"username": name, "password": PASSWORD}),
            ))
            .await
            .unwrap();
    }
    let session = |name: &str| {
        let app = app.clone();
        let name = name.to_string();
        async move {
            let r = app
                .oneshot(anon(
                    "POST",
                    "/v1/login",
                    serde_json::json!({"username": name, "password": PASSWORD}),
                ))
                .await
                .unwrap();
            body_json::<api::CreatedToken>(r).await.token
        }
    };
    let (alice, bob) = (session("alice").await, session("bob").await);

    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/keys",
            &alice,
            Some(serde_json::json!({"key": ED1})),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let key: api::SshKeyInfo = body_json(r).await;
    assert_eq!(
        (
            key.user.as_str(),
            key.title.as_str(),
            key.algorithm.as_str()
        ),
        ("alice", "alice@laptop", "ssh-ed25519")
    );
    assert!(key.fingerprint.starts_with("SHA256:"));

    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/keys",
            &bob,
            Some(serde_json::json!({"key": ED1})),
        ))
        .await
        .unwrap();
    assert_eq!(
        (
            r.status(),
            body_json::<api::ErrorBody>(r).await.code.as_str()
        ),
        (StatusCode::CONFLICT, "key_in_use")
    );
    let r = app
        .clone()
        .oneshot(with_token(
            "POST",
            "/v1/keys",
            &bob,
            Some(serde_json::json!({"key": DSA})),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        status(
            &app,
            with_token(
                "POST",
                "/v1/keys",
                &bob,
                Some(serde_json::json!({"key": ED2, "title": "desk"}))
            )
        )
        .await,
        StatusCode::OK
    );

    let listed: Vec<api::SshKeyInfo> = body_json(
        app.clone()
            .oneshot(with_token("GET", "/v1/keys", &alice, None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(listed.len(), 1, "only your own keys");
    assert_eq!(
        status(&app, with_token("GET", "/v1/keys?user=bob", &alice, None)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(
            &app,
            with_token(
                "DELETE",
                &format!("/v1/keys/{}?user=alice", key.id),
                &bob,
                None
            )
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(
            &app,
            with_token("DELETE", &format!("/v1/keys/{}", key.id), &alice, None)
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(
            &app,
            with_token("DELETE", &format!("/v1/keys/{}", key.id), &alice, None)
        )
        .await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        status(&app, Request::get("/v1/keys").body(Body::empty()).unwrap()).await,
        StatusCode::UNAUTHORIZED
    );
}

fn with_cookie(
    method: &str,
    uri: &str,
    cookie: &str,
    csrf: Option<&str>,
    body: Option<serde_json::Value>,
) -> Request<Body> {
    let session = Cred::Session {
        cookie: cookie.into(),
        csrf: csrf.map(Into::into),
    };
    let builder = Request::builder().method(method).uri(uri).cred(&session);
    match body {
        Some(b) => builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

async fn web_sign_in(
    app: &axum::Router,
    forwarded_proto: Option<&str>,
) -> (String, String, api::SessionInfo) {
    let mut req = anon(
        "POST",
        "/v1/session",
        serde_json::json!({"username": "alice", "password": PASSWORD}),
    );
    if let Some(proto) = forwarded_proto {
        req.headers_mut()
            .insert("x-forwarded-proto", proto.parse().unwrap());
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [10, 0, 0, 1],
                4000,
            ))));
    }
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let set = res.headers()["set-cookie"].to_str().unwrap().to_string();
    let info: api::SessionInfo = body_json(res).await;
    (set, info.csrf_token.clone(), info)
}

#[tokio::test]
async fn a_web_session_is_an_httponly_cookie_that_signs_out_and_follows_the_role() {
    let st = state_with(false, RegistrationMode::Open).await;
    let app = router(st.clone());
    app.clone()
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();

    let (set, csrf, info) = web_sign_in(&app, None).await;
    assert_eq!(info.user, "alice");
    for part in ["HttpOnly", "SameSite=Lax", "Path=/"] {
        assert!(set.contains(part), "{set}");
    }
    assert!(!set.contains("Secure"), "plain HTTP: {set}");
    let cookie = set
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("pyn_session=")
        .unwrap()
        .to_string();
    assert!(!cookie.is_empty() && !set.contains(&csrf));

    let (set_https, _, _) = web_sign_in(&app, Some("https")).await;
    assert!(set_https.contains("; Secure"), "{set_https}");

    let me = |c: &str| with_cookie("GET", "/v1/repos/owner/game/me", c, None, None);
    let account = |c: &str| with_cookie("GET", "/v1/me", c, None, None);
    assert_eq!(status(&app, account(&cookie)).await, StatusCode::OK);
    assert_eq!(status(&app, me(&cookie)).await, StatusCode::NOT_FOUND);
    assert_eq!(
        status(&app, with_cookie("GET", "/v1/session", &cookie, None, None)).await,
        StatusCode::OK
    );
    assert_eq!(
        status(&app, account("forged")).await,
        StatusCode::UNAUTHORIZED
    );

    let root = admin_token(&st).await;
    let promote = |role: &str| {
        with_token(
            "PUT",
            "/v1/repos/owner/game/members/alice",
            &root,
            Some(serde_json::json!({"role": role})),
        )
    };
    assert_eq!(
        status(&app, promote("writer")).await,
        StatusCode::NO_CONTENT
    );
    let after: api::Me = body_json(app.clone().oneshot(me(&cookie)).await.unwrap()).await;
    assert!(after.permissions.contains(&"checkin".to_string()));

    let out = app
        .clone()
        .oneshot(with_cookie(
            "DELETE",
            "/v1/session",
            &cookie,
            Some(&csrf),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(out.status(), StatusCode::NO_CONTENT);
    assert!(
        out.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    assert_eq!(status(&app, me(&cookie)).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn state_changing_requests_with_a_cookie_need_the_csrf_token() {
    let st = state_with(false, RegistrationMode::Open).await;
    let app = router(st);
    app.clone()
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    let (set, csrf, _) = web_sign_in(&app, None).await;
    let cookie = set
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("pyn_session=")
        .unwrap()
        .to_string();

    let body = || Some(serde_json::json!({"title": "laptop", "key": "ssh-ed25519 bad"}));
    for token in [None, Some("wrong")] {
        let res = app
            .clone()
            .oneshot(with_cookie("POST", "/v1/keys", &cookie, token, body()))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let err: api::ErrorBody = body_json(res).await;
        assert_eq!(err.code, "csrf_failed");
    }
    let pw = serde_json::json!({"current": PASSWORD, "new": "a brand new password"});
    assert_eq!(
        status(
            &app,
            with_cookie("PUT", "/v1/me/password", &cookie, None, Some(pw.clone()))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(
            &app,
            with_cookie("PUT", "/v1/me/password", &cookie, Some(&csrf), Some(pw))
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(
            &app,
            with_cookie("DELETE", "/v1/session", &cookie, None, None)
        )
        .await,
        StatusCode::FORBIDDEN,
        "signing out needs the token too"
    );
}

#[tokio::test]
async fn bearer_requests_need_no_csrf_token_even_beside_a_session_cookie() {
    let st = state_with(false, RegistrationMode::Open).await;
    let app = router(st.clone());
    app.clone()
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    let (set, _, _) = web_sign_in(&app, None).await;
    let cookie = set.split(';').next().unwrap().to_string();
    let root = owner_token(&st).await;
    let mut req = with_token(
        "POST",
        "/v1/tokens",
        &root,
        Some(cred::token_body("ci", [REPO], ["read"])),
    );
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    assert_eq!(status(&app, req).await, StatusCode::OK);
}

#[tokio::test]
async fn member_role_and_token_changes_are_audited_without_secrets() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    let owner = owner_token(&st).await;
    let wendy = member_token(&st, "wendy", pyn_core::Role::Writer).await;
    let app = router(st);
    let send = |method, uri: &str, tok: &str, body| {
        app.clone().oneshot(with_token(method, uri, tok, body))
    };

    send(
        "PUT",
        "/v1/repos/owner/game/members/wendy",
        &admin,
        Some(serde_json::json!({"role": "maintainer"})),
    )
    .await
    .unwrap();
    send(
        "PUT",
        "/v1/repos/owner/game/roles/reader",
        &admin,
        Some(serde_json::json!({"permissions": ["read", "view_audit"]})),
    )
    .await
    .unwrap();
    let made: api::CreatedToken = body_json(
        send(
            "POST",
            "/v1/tokens",
            &owner,
            Some(cred::token_body("ci", [REPO], ["read"])),
        )
        .await
        .unwrap(),
    )
    .await;
    send(
        "DELETE",
        &format!("/v1/tokens/{}", made.info.id),
        &admin,
        None,
    )
    .await
    .unwrap();

    assert_eq!(
        status(
            &app,
            with_token("GET", "/v1/repos/owner/game/audit", &wendy, None)
        )
        .await,
        StatusCode::FORBIDDEN,
        "a writer cannot read the audit log"
    );
    let page: api::AuditPage = body_json(
        send("GET", "/v1/repos/owner/game/audit", &admin, None)
            .await
            .unwrap(),
    )
    .await;
    let seen: Vec<_> = page
        .entries
        .iter()
        .map(|e| (e.action.as_str(), e.actor.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            ("token_revoked", "root"),
            ("token_created", "owner"),
            ("role_permissions_changed", "root"),
            ("role_changed", "root"),
            ("member_added", "root"),
            ("member_added", "owner"),
            ("member_added", "root"),
        ]
    );
    assert!(
        page.entries[3]
            .detail
            .contains("wendy: writer -> maintainer")
    );
    assert!(page.entries[2].detail.contains("added [view_audit]"));
    let everything = serde_json::to_string(&page).unwrap();
    for secret in [&made.token, &admin, &wendy] {
        assert!(!everything.contains(secret.as_str()), "token secret leaked");
    }
}

#[tokio::test]
async fn a_direct_role_is_removed_and_the_persons_locks_stay() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    let carol = register_and_sign_in(&app, "carol").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    let member = |who: &str| format!("{base}/members/{who}");
    let refusal = async |uri: &str, tok: &str| {
        let r = send(&app, "DELETE", uri, tok, None).await;
        let status = r.status().as_u16();
        (status, body_json::<api::ErrorBody>(r).await.code)
    };
    for (who, role) in [("bob", "writer"), ("carol", "maintainer")] {
        let body = Some(serde_json::json!({"role": role}));
        let r = send(&app, "PUT", &member(who), &alice, body).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
    let lock = || Some(serde_json::json!({"path": "Content/b.bin"}));
    let r = send(&app, "POST", &format!("{base}/checkout"), &bob, lock()).await;
    assert_eq!(r.status(), StatusCode::OK);

    assert_eq!(refusal(&member("bob"), &carol).await.0, 403);
    let body = Some(serde_json::json!({"permissions": ["read", "manage_users"]}));
    let r = send(
        &app,
        "PUT",
        &format!("{base}/roles/maintainer"),
        &alice,
        body,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    for who in ["bob", "alice"] {
        assert_eq!(
            refusal(&member(who), &carol).await,
            (403, "forbidden".into()),
            "{who} holds more than carol or owns the repository"
        );
    }
    assert_eq!(
        refusal(&member("alice"), &alice).await,
        (409, "last_admin".into())
    );
    assert_eq!(
        refusal(&member("ghost"), &alice).await,
        (404, "user_not_found".into())
    );

    for _ in 0..2 {
        let r = send(&app, "DELETE", &member("bob"), &alice, None).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
    for (uri, body) in [
        ("renew", Some(serde_json::json!({"paths": []}))),
        ("release", lock()),
    ] {
        let r = send(&app, "POST", &format!("{base}/{uri}"), &bob, body).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{uri}");
    }
    let r = send(&app, "GET", &format!("{base}/locks"), &alice, None).await;
    let locks = body_json::<api::LockPage>(r).await.locks;
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].owner.as_deref(), Some("bob"));
    let r = send(
        &app,
        "POST",
        &format!("{base}/force-unlock"),
        &alice,
        Some(serde_json::json!({"path": "Content/b.bin", "reason": "bob left"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let r = send(&app, "DELETE", &member("carol"), &carol, None).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "leaving is allowed");
    let uri = format!("{base}/audit?action=member_removed");
    let r = send(&app, "GET", &uri, &alice, None).await;
    let seen: Vec<_> = body_json::<api::AuditPage>(r)
        .await
        .entries
        .into_iter()
        .map(|e| (e.actor, e.detail))
        .collect();
    assert_eq!(
        seen,
        [
            ("carol".into(), "carol removed (was maintainer)".into()),
            ("alice".into(), "bob removed (was writer)".to_string()),
        ]
    );
}

async fn register_and_sign_in(app: &axum::Router, name: &str) -> String {
    let r = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": name, "password": PASSWORD}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let r = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": name, "password": PASSWORD}),
        ))
        .await
        .unwrap();
    body_json::<api::CreatedToken>(r).await.token
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<serde_json::Value>,
) -> axum::response::Response {
    app.clone()
        .oneshot(with_token(method, uri, token, body))
        .await
        .unwrap()
}

async fn create_repo(app: &axum::Router, token: &str, name: &str) -> api::RepoInfo {
    let r = send(
        app,
        "POST",
        "/v1/repos",
        token,
        Some(serde_json::json!({"starter_policy": false, "name": name})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CREATED);
    body_json(r).await
}

#[tokio::test]
async fn creation_commits_the_starter_policy_unless_turned_off() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let cases = [
        (
            "on",
            serde_json::json!({}),
            api::PolicySource::File,
            api::PolicyMode::Shared,
        ),
        (
            "off",
            serde_json::json!({"starter_policy": false}),
            api::PolicySource::Initial,
            api::PolicyMode::Shared,
        ),
        (
            "locked",
            serde_json::json!({"starter_policy": true, "starter_default": "exclusive"}),
            api::PolicySource::File,
            api::PolicyMode::Exclusive,
        ),
    ];
    for (name, extra, source, default_mode) in cases {
        let mut body = extra;
        body["name"] = name.into();
        let r = send(&app, "POST", "/v1/repos", &alice, Some(body)).await;
        assert_eq!(r.status(), StatusCode::CREATED, "{name}");
        let r = send(
            &app,
            "GET",
            &format!("/v1/repos/alice/{name}/policy"),
            &alice,
            None,
        )
        .await;
        let policy: api::ActivePolicy = body_json(r).await;
        assert_eq!(policy.source, source, "{name}");
        assert_eq!(policy.default_mode, default_mode, "{name}");
        assert_eq!(
            policy.commit.is_some(),
            source == api::PolicySource::File,
            "{name}"
        );
    }
}

#[tokio::test]
async fn repository_names_are_url_forms_in_bodies_and_paths() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let made = create_repo(&app, &alice, "My Game").await;
    assert_eq!(made.name, "my-game");

    for path in [
        "/v1/repos/alice/my-game",
        "/v1/repos/alice/MY-GAME",
        "/v1/repos/Alice/My%20Game",
        "/v1/repos/alice/my%20game",
    ] {
        let r = send(&app, "GET", path, &alice, None).await;
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        assert_eq!(body_json::<api::RepoInfo>(r).await.name, "my-game");
    }
    let r = send(&app, "GET", "/v1/repos/alice/MY%20GAME/me", &alice, None).await;
    assert_eq!(r.status(), StatusCode::OK);

    for typed in ["my game", "MY-GAME", " my  game "] {
        let dup = send(
            &app,
            "POST",
            "/v1/repos",
            &alice,
            Some(serde_json::json!({"starter_policy": false, "name": typed})),
        )
        .await;
        assert_eq!(dup.status(), StatusCode::CONFLICT, "{typed:?}");
        assert_eq!(body_json::<api::ErrorBody>(dup).await.code, "repo_exists");
    }
    let bad = send(
        &app,
        "POST",
        "/v1/repos",
        &alice,
        Some(serde_json::json!({"starter_policy": false, "name": "no/slash"})),
    )
    .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json::<api::ErrorBody>(bad).await.code,
        "invalid_repo_name"
    );
}

#[tokio::test]
async fn anyone_can_create_repositories_in_their_own_namespace() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;

    let made = create_repo(&app, &alice, "game").await;
    assert_eq!(
        (
            made.owner.as_str(),
            made.name.as_str(),
            made.role.as_deref()
        ),
        ("alice", "game", Some("admin"))
    );
    assert_eq!(made.visibility, api::Visibility::Private);
    assert_eq!(made.lease_hours, 8);

    let r = send(&app, "GET", "/v1/repos/alice/game", &alice, None).await;
    assert_eq!(body_json::<api::RepoInfo>(r).await, made);
    let me: api::Me =
        body_json(send(&app, "GET", "/v1/repos/alice/game/me", &alice, None).await).await;
    assert_eq!(me.permissions.len(), 9);

    let dup = send(
        &app,
        "POST",
        "/v1/repos",
        &alice,
        Some(serde_json::json!({"starter_policy": false, "name": "game"})),
    )
    .await;
    assert_eq!(dup.status(), StatusCode::CONFLICT);
    assert_eq!(body_json::<api::ErrorBody>(dup).await.code, "repo_exists");

    let bad = send(
        &app,
        "POST",
        "/v1/repos",
        &alice,
        Some(serde_json::json!({"starter_policy": false, "name": "Not!Ok"})),
    )
    .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json::<api::ErrorBody>(bad).await.code,
        "invalid_repo_name"
    );

    let elsewhere = send(
        &app,
        "POST",
        "/v1/repos",
        &alice,
        Some(serde_json::json!({"starter_policy": false, "owner": "bob", "name": "game"})),
    )
    .await;
    assert_eq!(elsewhere.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json::<api::ErrorBody>(elsewhere).await.code,
        "not_namespace_owner"
    );

    let anon_create = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/repos",
            serde_json::json!({"starter_policy": false, "name": "x"}),
        ))
        .await
        .unwrap();
    assert_eq!(anon_create.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn listing_shows_only_repositories_you_belong_to() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    create_repo(&app, &alice, "one").await;
    create_repo(&app, &alice, "two").await;
    create_repo(&app, &bob, "three").await;

    let list = |token: String, query: &'static str| {
        let app = app.clone();
        async move {
            let r = send(&app, "GET", &format!("/v1/repos{query}"), &token, None).await;
            let repos: Vec<api::RepoInfo> = body_json::<api::RepoPage>(r).await.repos;
            repos
                .into_iter()
                .map(|r| format!("{}/{}", r.owner, r.name))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(list(alice.clone(), "").await, ["alice/one", "alice/two"]);
    assert_eq!(list(bob.clone(), "").await, ["bob/three"]);
    assert!(list(bob, "?owner=alice").await.is_empty());
}

#[tokio::test]
async fn repositories_keep_files_locks_roles_and_audit_apart() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "one").await;
    create_repo(&app, &alice, "two").await;

    let checkout = serde_json::json!({"path": "Content/a.bin", "base_revision": null});
    assert_eq!(
        send(
            &app,
            "POST",
            "/v1/repos/alice/one/checkout",
            &alice,
            Some(checkout.clone())
        )
        .await
        .status(),
        StatusCode::OK
    );
    let locks = |repo: &'static str| {
        let (app, alice) = (app.clone(), alice.clone());
        async move {
            let r = send(
                &app,
                "GET",
                &format!("/v1/repos/alice/{repo}/locks"),
                &alice,
                None,
            )
            .await;
            body_json::<api::LockPage>(r).await.locks.len()
        }
    };
    assert_eq!((locks("one").await, locks("two").await), (1, 0));
    assert_eq!(
        send(
            &app,
            "POST",
            "/v1/repos/alice/two/checkout",
            &alice,
            Some(checkout)
        )
        .await
        .status(),
        StatusCode::OK,
        "the same path is free in another repository"
    );

    let audit = |repo: &'static str| {
        let (app, alice) = (app.clone(), alice.clone());
        async move {
            let r = send(
                &app,
                "GET",
                &format!("/v1/repos/alice/{repo}/audit?action=checkout"),
                &alice,
                None,
            )
            .await;
            body_json::<api::AuditPage>(r).await.entries.len()
        }
    };
    assert_eq!((audit("one").await, audit("two").await), (1, 1));

    register_and_sign_in(&app, "carol").await;
    send(
        &app,
        "PUT",
        "/v1/repos/alice/one/members/carol",
        &alice,
        Some(serde_json::json!({"role": "reader"})),
    )
    .await;
    let members = |repo: &'static str| {
        let (app, alice) = (app.clone(), alice.clone());
        async move {
            let r = send(
                &app,
                "GET",
                &format!("/v1/repos/alice/{repo}/members"),
                &alice,
                None,
            )
            .await;
            body_json::<api::MemberPage>(r).await.members.len()
        }
    };
    assert_eq!((members("one").await, members("two").await), (2, 1));
}

#[tokio::test]
async fn my_locks_span_the_repositories_the_caller_can_read() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    create_repo(&app, &alice, "one").await;
    create_repo(&app, &alice, "two").await;
    for repo in ["one", "two"] {
        send(
            &app,
            "PUT",
            &format!("/v1/repos/alice/{repo}/members/bob"),
            &alice,
            Some(serde_json::json!({"role": "writer"})),
        )
        .await;
    }
    let lock = |repo: &'static str, who: &String, path: &'static str| {
        let (app, who) = (app.clone(), who.clone());
        async move {
            send(
                &app,
                "POST",
                &format!("/v1/repos/alice/{repo}/checkout"),
                &who,
                Some(serde_json::json!({"path": path, "base_revision": null})),
            )
            .await
        }
    };
    assert_eq!(
        lock("two", &bob, "Content/b.bin").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        lock("one", &bob, "Content/a.bin").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        lock("one", &alice, "Content/z.bin").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        lock("two", &alice, "Content/y.bin").await.status(),
        StatusCode::OK
    );

    let mine = |token: String| {
        let app = app.clone();
        async move {
            let r = send(&app, "GET", "/v1/me/locks", &token, None).await;
            assert_eq!(r.status(), StatusCode::OK);
            body_json::<api::MyLockPage>(r).await.locks
        }
    };
    let listed: Vec<_> = mine(bob.clone())
        .await
        .into_iter()
        .map(|l| (l.owner, l.name, l.path))
        .collect();
    assert_eq!(
        listed,
        [
            ("alice".into(), "one".into(), "Content/a.bin".into()),
            ("alice".into(), "two".into(), "Content/b.bin".into())
        ]
    );

    let r = send(
        &app,
        "POST",
        "/v1/tokens",
        &alice,
        Some(cred::token_body("ci", ["alice/one"], ["read", "lock"])),
    )
    .await;
    let scoped = body_json::<api::CreatedToken>(r).await.token;
    let seen = mine(scoped).await;
    assert_eq!(
        seen.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
        ["one"],
        "a token sees only the repositories it carries"
    );

    let release = send(
        &app,
        "POST",
        "/v1/repos/alice/one/release",
        &bob,
        Some(serde_json::json!({"path": "Content/a.bin"})),
    )
    .await;
    assert_eq!(release.status(), StatusCode::NO_CONTENT);
    assert_eq!(mine(bob).await.len(), 1);
    assert_eq!(mine(alice).await.len(), 2);

    let anon_status = app
        .clone()
        .oneshot(anon("GET", "/v1/me/locks", serde_json::json!(null)))
        .await
        .unwrap()
        .status();
    assert_eq!(anon_status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn outsiders_cannot_tell_a_private_repository_exists() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    create_repo(&app, &alice, "secret").await;

    for uri in [
        "/v1/repos/alice/secret",
        "/v1/repos/alice/secret/files",
        "/v1/repos/alice/secret/locks",
        "/v1/repos/alice/nothing/files",
    ] {
        let r = send(&app, "GET", uri, &bob, None).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{uri}");
        let body: api::ErrorBody = body_json(r).await;
        assert_eq!(body.code, "repo_not_found", "{uri}");
        assert!(!body.message.contains("permission"), "{uri}");
    }
    assert_eq!(
        send(&app, "DELETE", "/v1/repos/alice/secret", &bob, None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    send(
        &app,
        "PUT",
        "/v1/repos/alice/secret/members/bob",
        &alice,
        Some(serde_json::json!({"role": "reader"})),
    )
    .await;
    assert_eq!(
        send(&app, "GET", "/v1/repos/alice/secret/files", &bob, None)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        send(&app, "DELETE", "/v1/repos/alice/secret", &bob, None)
            .await
            .status(),
        StatusCode::FORBIDDEN,
        "a member who is not the owner cannot delete"
    );
}

#[tokio::test]
async fn a_token_works_only_in_the_repositories_it_was_made_for() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "one").await;
    create_repo(&app, &alice, "two").await;

    let r = send(
        &app,
        "POST",
        "/v1/tokens",
        &alice,
        Some(cred::token_body("ci", ["alice/one"], ["read"])),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let made: api::CreatedToken = body_json(r).await;
    assert_eq!(made.info.repository_access.repos, ["alice/one"]);

    for (repo, expected) in [("one", StatusCode::OK), ("two", StatusCode::NOT_FOUND)] {
        let uri = format!("/v1/repos/alice/{repo}/files");
        assert_eq!(
            status(&app, with_token("GET", &uri, &made.token, None)).await,
            expected
        );
    }
    let none = send(
        &app,
        "POST",
        "/v1/tokens",
        &alice,
        Some(cred::token_body("ci", Vec::<&str>::new(), ["read"])),
    )
    .await;
    assert_eq!(none.status(), StatusCode::BAD_REQUEST);
    let other = send(
        &app,
        "POST",
        "/v1/tokens",
        &alice,
        Some(cred::token_body("ci", ["bob/nope"], ["read"])),
    )
    .await;
    assert_eq!(other.status(), StatusCode::NOT_FOUND);

    let denied = send(
        &app,
        "POST",
        "/v1/repos",
        &made.token,
        Some(serde_json::json!({"starter_policy": false, "name": "three"})),
    )
    .await;
    assert_eq!(
        denied.status(),
        StatusCode::FORBIDDEN,
        "a limited token cannot create repositories"
    );

    let signed_in = send(&app, "GET", "/v1/tokens", &alice, None).await;
    let tokens: Vec<api::TokenInfo> = body_json(signed_in).await;
    assert!(
        tokens
            .iter()
            .any(|t| t.name == "sign-in" && t.sign_in && t.repository_access.mode == "all")
    );
}

#[tokio::test]
async fn the_owner_renames_reconfigures_and_deletes_a_repository() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let put = Request::put("/v1/repos/alice/game/objects")
        .cred(&Cred::bearer(&alice))
        .body(Body::from("data"))
        .unwrap();
    assert_eq!(status(&app, put).await, StatusCode::OK);
    send(
        &app,
        "POST",
        "/v1/repos/alice/game/checkout",
        &alice,
        Some(serde_json::json!({"path": "Content/a.bin", "base_revision": null})),
    )
    .await;

    let r = send(
        &app,
        "PATCH",
        "/v1/repos/alice/game",
        &alice,
        Some(serde_json::json!({"name": "engine", "visibility": "public", "lease_hours": 2})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let info: api::RepoInfo = body_json(r).await;
    assert_eq!(
        (info.name.as_str(), info.visibility, info.lease_hours),
        ("engine", api::Visibility::Public, 2)
    );
    assert_eq!(
        send(&app, "GET", "/v1/repos/alice/game", &alice, None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let locks = body_json::<api::LockPage>(
        send(&app, "GET", "/v1/repos/alice/engine/locks", &alice, None).await,
    )
    .await
    .locks;
    assert_eq!(locks.len(), 1, "a rename keeps the repository's data");

    let weird = send(
        &app,
        "PATCH",
        "/v1/repos/alice/engine",
        &alice,
        Some(serde_json::json!({"lease_hours": 0})),
    )
    .await;
    assert_eq!(weird.status(), StatusCode::BAD_REQUEST);

    assert_eq!(
        send(&app, "DELETE", "/v1/repos/alice/engine", &alice, None)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&app, "GET", "/v1/repos/alice/engine/files", &alice, None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let again = create_repo(&app, &alice, "engine").await;
    let locks = body_json::<api::LockPage>(
        send(&app, "GET", "/v1/repos/alice/engine/locks", &alice, None).await,
    )
    .await
    .locks;
    assert!(locks.is_empty() && again.role.as_deref() == Some("admin"));
}

#[tokio::test]
async fn the_single_repository_routes_are_gone() {
    let app = app().await;
    for uri in ["/v1/files", "/v1/locks", "/v1/roles", "/v1/members"] {
        let r = app
            .clone()
            .oneshot(
                Request::get(uri)
                    .cred(&Cred::dev("alice"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn an_invitation_admits_a_new_account_to_its_repository_only() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    let app = router(st);
    let made: api::CreatedInvite = body_json(
        send(
            &app,
            "POST",
            "/v1/repos/owner/game/invites",
            &admin,
            Some(serde_json::json!({"role": "writer", "hours": 24})),
        )
        .await,
    )
    .await;
    let r = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": "newbie", "password": PASSWORD, "invite": made.code}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let r = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": "newbie", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    let token = body_json::<api::CreatedToken>(r).await.token;
    let me: api::Me =
        body_json(send(&app, "GET", "/v1/repos/owner/game/me", &token, None).await).await;
    assert!(me.permissions.contains(&"checkin".to_string()));
}

async fn put_blob(app: &axum::Router, repo: &str, token: &str, text: &str) -> String {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/repos/alice/{repo}/objects"))
        .cred(&Cred::bearer(token))
        .body(Body::from(text.to_string()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    body_json::<api::PutObjectResponse>(r).await.content
}

#[tokio::test]
async fn the_policy_file_in_the_repository_governs_that_repository() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let carol = register_and_sign_in(&app, "carol").await;
    create_repo(&app, &alice, "game").await;
    create_repo(&app, &alice, "other").await;
    send(
        &app,
        "PUT",
        "/v1/repos/alice/game/members/carol",
        &alice,
        Some(serde_json::json!({"role": "writer"})),
    )
    .await;
    let checkin = |token: String, path: &'static str, content: String, repo: &'static str| {
        let app = app.clone();
        async move {
            send(
                &app,
                "POST",
                &format!("/v1/repos/alice/{repo}/checkin"),
                &token,
                Some(serde_json::json!({
                    "path": path, "content": content, "base_revision": null, "message": "m"
                })),
            )
            .await
        }
    };
    let policy = "[exclusive]\npaths = [\"Source/\"]\n";

    for text in ["[exlusive]\n", "[shared]\npaths = [\".pyn/pyn.toml\"]\n"] {
        let bad = put_blob(&app, "game", &alice, text).await;
        let r = checkin(alice.clone(), ".pyn/pyn.toml", bad, "game").await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json::<api::ErrorBody>(r).await.code, "invalid_rules");
    }

    let good = put_blob(&app, "game", &carol, policy).await;
    let r = checkin(carol.clone(), ".pyn/pyn.toml", good.clone(), "game").await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "forbidden");

    let r = checkin(alice.clone(), ".pyn/pyn.toml", good.clone(), "game").await;
    assert_eq!(r.status(), StatusCode::OK);
    let rev: api::Revision = body_json(r).await;
    assert_eq!((rev.id.unwrap(), rev.mode), (1, Some(api::Mode::Exclusive)));

    let src = put_blob(&app, "game", &carol, "int main();").await;
    let r = checkin(carol.clone(), "Source/a.cpp", src.clone(), "game").await;
    assert_eq!(r.status(), StatusCode::OK, "a new file needs no lock");
    let rev: api::Revision = body_json(r).await;
    assert_eq!(rev.mode, Some(api::Mode::Exclusive));
    let r = checkin(carol.clone(), "Source/A.cpp", src.clone(), "game").await;
    assert_eq!(
        r.status(),
        StatusCode::CONFLICT,
        "exclusive by the repository's policy"
    );
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "lock_required");
    let src = put_blob(&app, "other", &alice, "int main();").await;
    let r = checkin(alice.clone(), "Source/a.cpp", src, "other").await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "another repository has its own policy"
    );

    let r = send(&app, "GET", "/v1/repos/alice/game/files", &alice, None).await;
    let files: api::FilePage = body_json(r).await;
    let modes: Vec<_> = files
        .entries
        .iter()
        .map(|f| (f.path.as_str(), f.mode))
        .collect();
    assert_eq!(
        modes,
        [
            (".pyn/pyn.toml", api::Mode::Exclusive),
            ("Source/a.cpp", api::Mode::Exclusive)
        ]
    );
}

async fn read_policy(app: &axum::Router, token: &str, query: &str) -> axum::response::Response {
    send(
        app,
        "GET",
        &format!("/v1/repos/alice/game/policy{query}"),
        token,
        None,
    )
    .await
}

#[tokio::test]
async fn the_active_policy_is_the_initial_one_until_a_file_exists_and_names_the_deciding_rule() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    create_repo(&app, &alice, "game").await;

    let r = read_policy(&app, &alice, "?path=Content/a.umap&path=Source/b.cpp").await;
    assert_eq!(r.status(), StatusCode::OK);
    let initial: api::ActivePolicy = body_json(r).await;
    assert_eq!(initial.source, api::PolicySource::Initial);
    assert_eq!(initial.commit, None);
    assert_eq!(initial.warning, None);
    assert_eq!(initial.default_mode, api::PolicyMode::Shared);
    assert_eq!(initial.rules.len(), 1);
    assert_eq!(initial.paths.len(), 2);
    assert_eq!(initial.paths[0].mode, api::PolicyMode::Exclusive);
    assert_eq!(initial.paths[1].rule, None);

    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Source/\", \"*.psd\"]\n[shared]\npaths = [\"Source/ok.txt\"]\n";
    let content = put_blob(&app, "game", &alice, policy).await;
    let r = send(
        &app,
        "POST",
        "/v1/repos/alice/game/checkin",
        &alice,
        Some(serde_json::json!({
            "path": ".pyn/pyn.toml", "content": content, "base_revision": null, "message": "policy"
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let r = read_policy(
        &app,
        &alice,
        "?path=Source/a.cpp&path=Source/ok.txt&path=a.psd&path=readme.md",
    )
    .await;
    let active: api::ActivePolicy = body_json(r).await;
    assert_eq!(active.source, api::PolicySource::File);
    assert!(active.commit.is_some());
    let listed: Vec<_> = active
        .rules
        .iter()
        .map(|r| (r.pattern.as_str(), r.mode))
        .collect();
    assert_eq!(
        listed,
        [
            ("Source/", api::PolicyMode::Exclusive),
            ("*.psd", api::PolicyMode::Exclusive),
            ("Source/ok.txt", api::PolicyMode::Shared)
        ]
    );
    let decided: Vec<_> = active
        .paths
        .iter()
        .map(|p| {
            (
                p.mode,
                p.rule.as_ref().map(|r| (r.index, r.pattern.as_str())),
            )
        })
        .collect();
    assert_eq!(
        decided,
        [
            (api::PolicyMode::Exclusive, Some((0, "Source/"))),
            (api::PolicyMode::Shared, Some((2, "Source/ok.txt"))),
            (api::PolicyMode::Exclusive, Some((1, "*.psd"))),
            (api::PolicyMode::Shared, None),
        ]
    );

    let r = read_policy(&app, &bob, "").await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "repo_not_found");
}

#[tokio::test]
async fn a_policy_read_answers_for_at_most_twenty_paths_and_refuses_a_bad_one() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let many = |n: usize| (0..n).map(|i| format!("&path=f{i}")).collect::<String>();
    let r = read_policy(&app, &alice, &format!("?{}", many(20))).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body_json::<api::ActivePolicy>(r).await.paths.len(), 20);
    let r = read_policy(&app, &alice, &format!("?{}", many(21))).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "invalid_request");
    let r = read_policy(&app, &alice, "?path=../x").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "invalid_path");
}

#[tokio::test]
async fn the_lock_limit_is_set_at_creation_overridden_by_the_policy_file_and_enforced() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let made = create_repo(&app, &alice, "plain").await;
    assert_eq!(
        (
            made.max_locks_per_user,
            made.max_locks_per_user_setting,
            made.max_locks_set_by_policy
        ),
        (5, None, false),
        "the server default"
    );

    let r = send(
        &app,
        "POST",
        "/v1/repos",
        &alice,
        Some(serde_json::json!({"starter_policy": false, "name": "game", "max_locks_per_user": 2})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let info: api::RepoInfo = body_json(r).await;
    assert_eq!(
        (info.max_locks_per_user, info.max_locks_per_user_setting),
        (2, Some(2))
    );
    let zero = send(
        &app,
        "POST",
        "/v1/repos",
        &alice,
        Some(serde_json::json!({"starter_policy": false, "name": "bad", "max_locks_per_user": 0})),
    )
    .await;
    assert_eq!(zero.status(), StatusCode::BAD_REQUEST);

    let checkout = |name: &'static str| {
        let app = app.clone();
        let alice = alice.clone();
        async move {
            send(
                &app,
                "POST",
                "/v1/repos/alice/game/checkout",
                &alice,
                Some(serde_json::json!({"path": format!("Content/{name}"), "base_revision": null})),
            )
            .await
        }
    };
    assert_eq!(checkout("a").await.status(), StatusCode::OK);
    assert_eq!(checkout("b").await.status(), StatusCode::OK);
    let r = checkout("c").await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "lock_limit_reached");
    assert!(err.message.contains("hold 2 lock"), "{}", err.message);

    let r = send(
        &app,
        "POST",
        "/v1/repos/alice/game/release",
        &alice,
        Some(serde_json::json!({"path": "Content/a"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(checkout("c").await.status(), StatusCode::OK);

    let patch = |body: serde_json::Value| {
        let app = app.clone();
        let alice = alice.clone();
        async move { send(&app, "PATCH", "/v1/repos/alice/game", &alice, Some(body)).await }
    };
    let r = patch(serde_json::json!({"max_locks_per_user": 3})).await;
    assert_eq!(body_json::<api::RepoInfo>(r).await.max_locks_per_user, 3);
    let r = patch(serde_json::json!({"lease_hours": 4})).await;
    let info: api::RepoInfo = body_json(r).await;
    assert_eq!(
        info.max_locks_per_user_setting,
        Some(3),
        "an absent field is left alone"
    );
    let r = patch(serde_json::json!({"max_locks_per_user": null})).await;
    let info: api::RepoInfo = body_json(r).await;
    assert_eq!(
        (info.max_locks_per_user, info.max_locks_per_user_setting),
        (5, None),
        "null returns to the server default"
    );
    let r = patch(serde_json::json!({"max_locks_per_user": 0})).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let policy = put_blob(
        &app,
        "game",
        &alice,
        "[meta]\ndefault = \"shared\"\nmax_locks_per_user = 1\n[exclusive]\npaths = [\"Content/\"]\n",
    )
    .await;
    let r = send(
        &app,
        "POST",
        "/v1/repos/alice/game/checkin",
        &alice,
        Some(serde_json::json!({
            "path": ".pyn/pyn.toml", "content": policy, "base_revision": null, "message": "limit"
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let info: api::RepoInfo =
        body_json(send(&app, "GET", "/v1/repos/alice/game", &alice, None).await).await;
    assert_eq!(
        (info.max_locks_per_user, info.max_locks_set_by_policy),
        (1, true)
    );
    let r = patch(serde_json::json!({"max_locks_per_user": 4})).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "invalid_request");
    let listed = body_json::<api::RepoPage>(send(&app, "GET", "/v1/repos", &alice, None).await)
        .await
        .repos;
    let game = listed.iter().find(|r| r.name == "game").unwrap();
    assert!(game.max_locks_set_by_policy);
    assert!(
        !listed
            .iter()
            .find(|r| r.name == "plain")
            .unwrap()
            .max_locks_set_by_policy
    );
}

#[tokio::test]
async fn the_read_only_default_follows_the_policy_file_and_is_validated() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let made = create_repo(&app, &alice, "game").await;
    assert_eq!(
        (made.exclusive_read_only, made.exclusive_read_only_source),
        (true, api::ReadOnlySource::Default)
    );
    let put_policy = |text: &'static str| {
        let (app, alice) = (app.clone(), alice.clone());
        async move {
            let content = put_blob(&app, "game", &alice, text).await;
            send(
                &app,
                "POST",
                "/v1/repos/alice/game/checkin",
                &alice,
                Some(serde_json::json!({
                    "path": ".pyn/pyn.toml", "content": content, "base_revision": null, "message": "m"
                })),
            )
            .await
        }
    };
    let r = put_policy("[meta]\nexclusive_read_only = \"off\"\n").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "invalid_rules");

    let r = put_policy("[meta]\nexclusive_read_only = false\n").await;
    assert_eq!(r.status(), StatusCode::OK);
    let info: api::RepoInfo =
        body_json(send(&app, "GET", "/v1/repos/alice/game", &alice, None).await).await;
    assert_eq!(
        (info.exclusive_read_only, info.exclusive_read_only_source),
        (false, api::ReadOnlySource::Repository)
    );
}

fn anonymous_get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

async fn checkin_text(app: &axum::Router, repo: &str, token: &str, path: &str) {
    let content = put_blob(app, repo, token, "hello").await;
    let r = send(
        app,
        "POST",
        &format!("/v1/repos/alice/{repo}/checkin"),
        token,
        Some(serde_json::json!({
            "path": path, "content": content, "base_revision": null, "message": "seed"
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
}

const READ_ROUTES: [&str; 11] = [
    "pulls",
    "policy",
    "compare?head=main",
    "diff?head=main",
    "lines?path=readme.txt",
    "tree",
    "files",
    "summary",
    "locks",
    "history",
    "content?path=readme.txt",
];

struct Visible {
    app: axum::Router,
    alice: String,
    bob: String,
}

async fn visible_world() -> Visible {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    for (name, visibility) in [("open", "public"), ("closed", "private")] {
        let r = send(
            &app,
            "POST",
            "/v1/repos",
            &alice,
            Some(serde_json::json!({"starter_policy": false, "name": name, "visibility": visibility})),
        )
        .await;
        assert_eq!(r.status(), StatusCode::CREATED);
        checkin_text(&app, name, &alice, "readme.txt").await;
    }
    Visible { app, alice, bob }
}

#[tokio::test]
async fn content_is_served_with_a_safe_type_from_its_path() {
    let v = visible_world().await;
    let cases = [
        ("readme.txt", "text/plain; charset=utf-8"),
        ("docs/Guide.md", "text/plain; charset=utf-8"),
        ("src/main.rs", "text/plain; charset=utf-8"),
        ("web/index.html", "text/plain; charset=utf-8"),
        ("art/logo.svg", "text/plain; charset=utf-8"),
        ("feed.xml", "text/plain; charset=utf-8"),
        ("Makefile", "text/plain; charset=utf-8"),
        ("art/rock.PNG", "image/png"),
        ("sfx/hit.wav", "audio/wav"),
        ("intro.webm", "video/webm"),
        ("spec.pdf", "application/pdf"),
        ("Source/Map.umap", "application/octet-stream"),
    ];
    for (path, _) in &cases[1..] {
        checkin_text(&v.app, "open", &v.alice, path).await;
    }
    for (path, want) in cases {
        let uri = format!("/v1/repos/alice/open/content?path={path}");
        let r = v.app.clone().oneshot(anonymous_get(&uri)).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        let h = r.headers();
        assert_eq!(h["content-type"], want, "{path}");
        let t = h["content-type"].to_str().unwrap();
        assert!(
            !t.contains("html")
                && !t.contains("xml")
                && !t.contains("svg")
                && !t.contains("script"),
            "{path}: {t}"
        );
        assert_eq!(h["x-content-type-options"], "nosniff", "{path}");
        assert!(
            h["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("sandbox"),
            "{path}"
        );
        assert!(h.get("content-disposition").is_none(), "{path}");
    }

    let r = v
        .app
        .clone()
        .oneshot(anonymous_get(
            "/v1/repos/alice/open/content?path=web/index.html&download=1",
        ))
        .await
        .unwrap();
    assert_eq!(r.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(
        r.headers()["content-disposition"],
        "attachment; filename=\"index.html\"; filename*=UTF-8''index.html"
    );
    let ranged = Request::get("/v1/repos/alice/open/content?path=art/rock.PNG")
        .header("range", "bytes=0-1")
        .body(Body::empty())
        .unwrap();
    let r = v.app.clone().oneshot(ranged).await.unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.headers()["content-type"], "image/png");
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn a_public_repository_is_readable_by_anyone_and_a_private_one_does_not_exist_to_them() {
    let v = visible_world().await;
    for route in READ_ROUTES {
        let uri = format!("/v1/repos/alice/open/{route}");
        let anonymous = v.app.clone().oneshot(anonymous_get(&uri)).await.unwrap();
        assert_eq!(anonymous.status(), StatusCode::OK, "anonymous {route}");
        let signed_in = send(&v.app, "GET", &uri, &v.bob, None).await;
        assert_eq!(signed_in.status(), StatusCode::OK, "no-role {route}");

        let hidden = format!("/v1/repos/alice/closed/{route}");
        let missing = format!("/v1/repos/alice/nothing/{route}");
        let (a, b) = (
            v.app.clone().oneshot(anonymous_get(&hidden)).await.unwrap(),
            send(&v.app, "GET", &hidden, &v.bob, None).await,
        );
        let gone = send(&v.app, "GET", &missing, &v.bob, None).await;
        assert_eq!(a.status(), StatusCode::NOT_FOUND, "{route}");
        assert_eq!(b.status(), StatusCode::NOT_FOUND, "{route}");
        let (hidden_body, gone_body) = (
            body_json::<api::ErrorBody>(b).await,
            body_json::<api::ErrorBody>(gone).await,
        );
        assert_eq!(hidden_body.code, "repo_not_found");
        assert_eq!(
            hidden_body.message.replace("closed", "nothing"),
            gone_body.message
        );
    }
    let r = v
        .app
        .clone()
        .oneshot(anonymous_get(
            "/v1/repos/alice/open/content?path=readme.txt",
        ))
        .await
        .unwrap();
    assert_eq!(
        &r.into_body().collect().await.unwrap().to_bytes()[..],
        b"hello"
    );

    let info = v
        .app
        .clone()
        .oneshot(anonymous_get("/v1/repos/alice/open"))
        .await
        .unwrap();
    let info: api::RepoInfo = body_json(info).await;
    assert_eq!(
        (info.visibility, info.role),
        (api::Visibility::Public, None)
    );
    let r = v
        .app
        .clone()
        .oneshot(anonymous_get("/v1/repos/alice/closed"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn role_definitions_are_for_members_not_for_readers_of_a_public_repository() {
    let v = visible_world().await;
    let uri = "/v1/repos/alice/open/roles";
    let r = send(&v.app, "GET", uri, &v.bob, None).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let body: api::ErrorBody = body_json(r).await;
    assert_eq!(body.code, "not_repo_member");
    let anonymous = v.app.clone().oneshot(anonymous_get(uri)).await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    let r = send(&v.app, "GET", "/v1/repos/alice/closed/roles", &v.bob, None).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = send(
        &v.app,
        "PUT",
        "/v1/repos/alice/open/members/bob",
        &v.alice,
        Some(serde_json::json!({"role": "reader"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = send(&v.app, "GET", uri, &v.bob, None).await;
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn reading_a_public_repository_does_not_extend_to_writes_or_management() {
    let v = visible_world().await;
    let base = "/v1/repos/alice/open";
    let lock = serde_json::json!({"path": "Content/a.umap", "base_revision": null});
    for route in ["checkout", "release", "force-unlock"] {
        let body = serde_json::json!({"path": "Content/a.umap", "reason": "x"});
        let r = send(
            &v.app,
            "POST",
            &format!("{base}/{route}"),
            &v.bob,
            Some(body),
        )
        .await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{route}");
    }
    let content = put_blob(&v.app, "open", &v.alice, "x").await;
    let checkin = serde_json::json!({
        "path": "readme.txt", "content": content, "base_revision": 1, "message": "m"
    });
    let r = send(
        &v.app,
        "POST",
        &format!("{base}/checkin"),
        &v.bob,
        Some(checkin),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let put = Request::put(format!("{base}/objects"))
        .cred(&Cred::bearer(&v.bob))
        .body(Body::from("x"))
        .unwrap();
    assert_eq!(status(&v.app, put).await, StatusCode::FORBIDDEN);
    for route in ["audit", "members", "invites"] {
        let r = send(&v.app, "GET", &format!("{base}/{route}"), &v.bob, None).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{route}");
    }
    let r = send(
        &v.app,
        "PATCH",
        base,
        &v.bob,
        Some(serde_json::json!({"visibility": "private"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = send(&v.app, "DELETE", base, &v.bob, None).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    let anonymous = |method: &str, uri: String| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(lock.to_string()))
            .unwrap()
    };
    for (method, route) in [
        ("POST", "checkout"),
        ("PUT", "objects"),
        ("GET", "audit"),
        ("GET", "me"),
    ] {
        let r = v
            .app
            .clone()
            .oneshot(anonymous(method, format!("{base}/{route}")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{route}");
    }

    let me: api::Me =
        body_json(send(&v.app, "GET", &format!("{base}/me"), &v.bob, None).await).await;
    assert_eq!(me.permissions, ["read"]);
    let r = send(&v.app, "GET", "/v1/repos/alice/closed/me", &v.bob, None).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_bad_credential_is_refused_even_on_a_public_repository() {
    let v = visible_world().await;
    let r = send(
        &v.app,
        "GET",
        "/v1/repos/alice/open/tree",
        "pyn_bogus",
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn explore_lists_public_repositories_to_anyone_and_never_a_private_one() {
    let v = visible_world().await;
    let uri = "/v1/explore/repos";
    let anonymous: api::RepoPage =
        body_json(v.app.clone().oneshot(anonymous_get(uri)).await.unwrap()).await;
    let signed_in: api::RepoPage = body_json(send(&v.app, "GET", uri, &v.bob, None).await).await;
    let owner: api::RepoPage = body_json(send(&v.app, "GET", uri, &v.alice, None).await).await;
    for page in [&anonymous, &signed_in, &owner] {
        let names: Vec<_> = page.repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["open"]);
        assert!(page.next_after.is_none());
    }
    assert_eq!(anonymous.repos[0].role, None);
    assert_eq!(signed_in.repos[0].role, None);
    assert_eq!(owner.repos[0].role.as_deref(), Some("admin"));
}

#[tokio::test]
async fn explore_pages_in_address_order_and_refuses_a_bad_cursor() {
    let v = visible_world().await;
    for name in ["beta", "alpha", "gamma"] {
        let r = send(
            &v.app,
            "POST",
            "/v1/repos",
            &v.bob,
            Some(
                serde_json::json!({"starter_policy": false, "name": name, "visibility": "public"}),
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::CREATED);
    }
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let uri = match &after {
            Some(a) => format!("/v1/explore/repos?limit=2&after={a}"),
            None => "/v1/explore/repos?limit=2".to_string(),
        };
        let page: api::RepoPage =
            body_json(v.app.clone().oneshot(anonymous_get(&uri)).await.unwrap()).await;
        assert!(page.repos.len() <= 2);
        seen.extend(page.repos.iter().map(|r| format!("{}/{}", r.owner, r.name)));
        match page.next_after {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(seen, ["alice/open", "bob/alpha", "bob/beta", "bob/gamma"]);

    let r = v
        .app
        .clone()
        .oneshot(anonymous_get("/v1/explore/repos?after=nonsense"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = send(&v.app, "GET", "/v1/explore/repos", "pyn_bogus", None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_limited_to_another_repository_still_reads_a_public_one_and_nothing_more() {
    let v = visible_world().await;
    let made = send(
        &v.app,
        "POST",
        "/v1/tokens",
        &v.alice,
        Some(cred::token_body(
            "closed only",
            ["alice/closed"],
            ["read", "lock"],
        )),
    )
    .await;
    let scoped = body_json::<api::CreatedToken>(made).await.token;
    let r = send(&v.app, "GET", "/v1/repos/alice/open/tree", &scoped, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let lock = serde_json::json!({"path": "Content/a.umap", "base_revision": null});
    let r = send(
        &v.app,
        "POST",
        "/v1/repos/alice/open/checkout",
        &scoped,
        Some(lock),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn listings_name_only_what_the_caller_belongs_to_and_never_a_private_repository() {
    let v = visible_world().await;
    let list = |token: String| {
        let app = v.app.clone();
        async move {
            let r = send(&app, "GET", "/v1/repos", &token, None).await;
            let repos: Vec<api::RepoInfo> = body_json::<api::RepoPage>(r).await.repos;
            repos.into_iter().map(|r| r.name).collect::<Vec<_>>()
        }
    };
    assert_eq!(list(v.bob.clone()).await, Vec::<String>::new());
    assert_eq!(list(v.alice.clone()).await, ["closed", "open"]);
    let r = v
        .app
        .clone()
        .oneshot(anonymous_get("/v1/repos"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = send(&v.app, "GET", "/v1/me/locks", &v.bob, None).await;
    assert_eq!(body_json::<api::MyLockPage>(r).await.locks.len(), 0);
}

#[tokio::test]
async fn only_the_owner_changes_visibility_and_the_change_takes_effect_at_once_and_is_audited() {
    let v = visible_world().await;
    let patch = |token: String, uri: &'static str, visibility: &'static str| {
        let app = v.app.clone();
        async move {
            send(
                &app,
                "PATCH",
                uri,
                &token,
                Some(serde_json::json!({"visibility": visibility})),
            )
            .await
        }
    };
    let r = patch(v.bob.clone(), "/v1/repos/alice/closed", "public").await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "a stranger learns nothing"
    );

    let tree = || anonymous_get("/v1/repos/alice/closed/tree");
    let r = patch(v.alice.clone(), "/v1/repos/alice/closed", "public").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        body_json::<api::RepoInfo>(r).await.visibility,
        api::Visibility::Public
    );
    assert_eq!(status(&v.app, tree()).await, StatusCode::OK);

    let r = patch(v.alice.clone(), "/v1/repos/alice/closed", "private").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(status(&v.app, tree()).await, StatusCode::NOT_FOUND);

    let page: api::AuditPage = body_json(
        send(
            &v.app,
            "GET",
            "/v1/repos/alice/closed/audit?action=repo_updated",
            &v.alice,
            None,
        )
        .await,
    )
    .await;
    let details: Vec<_> = page.entries.iter().map(|e| e.detail.as_str()).collect();
    assert!(
        details[0].contains("visibility public -> private"),
        "{details:?}"
    );
    assert!(
        details[1].contains("visibility private -> public"),
        "{details:?}"
    );
    assert!(page.entries.iter().all(|e| e.actor == "alice"));
}

#[tokio::test]
async fn an_account_with_no_role_can_still_use_its_own_settings() {
    let v = visible_world().await;
    let r = send(
        &v.app,
        "POST",
        "/v1/keys",
        &v.bob,
        Some(serde_json::json!({"title": "laptop", "key": ED1})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(&v.app, "GET", "/v1/keys", &v.bob, None).await;
    assert_eq!(body_json::<Vec<api::SshKeyInfo>>(r).await.len(), 1);
    let r = send(&v.app, "GET", "/v1/tokens", &v.bob, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(&v.app, "GET", "/v1/me", &v.bob, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &v.app,
        "PUT",
        "/v1/me/password",
        &v.bob,
        Some(serde_json::json!({"current": PASSWORD, "new": "another long passphrase"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = send(&v.app, "GET", "/v1/repos", &v.bob, None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "sign-in tokens end");
    let bob = sign_in_token(&v.app, "bob", "another long passphrase").await;
    let r = send(&v.app, "GET", "/v1/repos", &bob, None).await;
    assert!(body_json::<api::RepoPage>(r).await.repos.is_empty());
}

async fn sign_in_token(app: &axum::Router, name: &str, password: &str) -> String {
    let r = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": name, "password": password}),
        ))
        .await
        .unwrap();
    body_json::<api::CreatedToken>(r).await.token
}

#[tokio::test]
async fn large_uploads_stream_and_content_serves_byte_ranges() {
    let app = app().await;
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let put = Request::put("/v1/repos/owner/game/objects")
        .cred(&Cred::dev("bob"))
        .body(Body::from(data.clone()))
        .unwrap();
    let r = app.clone().oneshot(put).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK, "no 2 MB cap on uploads");
    let obj: api::PutObjectResponse =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let body = serde_json::json!({"path": "Source/big.bin", "content": obj.content, "base_revision": null, "message": "big"});
    let r = app
        .clone()
        .oneshot(json_post("/v1/repos/owner/game/checkin", "bob", body))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let fetch = |range: Option<&'static str>| {
        let app = app.clone();
        async move {
            let mut req = Request::get("/v1/repos/owner/game/content?path=Source/big.bin")
                .cred(&Cred::dev("alice"));
            if let Some(range) = range {
                req = req.header("range", range);
            }
            app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
        }
    };
    let whole = fetch(None).await;
    assert_eq!(whole.status(), StatusCode::OK);
    assert_eq!(whole.headers()["accept-ranges"], "bytes");
    assert_eq!(
        whole
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        data.as_slice()
    );

    let part = fetch(Some("bytes=1000-1999")).await;
    assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.headers()["content-range"], "bytes 1000-1999/3000000");
    assert_eq!(
        part.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        &data[1000..2000]
    );

    let tail = fetch(Some("bytes=-10")).await;
    assert_eq!(
        tail.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        &data[data.len() - 10..]
    );

    let bad = fetch(Some("bytes=9000000-")).await;
    assert_eq!(bad.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(bad.headers()["content-range"], "bytes */3000000");
}

#[tokio::test]
async fn chunks_are_checked_for_and_assembled_into_one_object() {
    let app = app().await;
    let part = |bytes: Vec<u8>| {
        Request::put("/v1/repos/owner/game/objects/chunk")
            .cred(&Cred::dev("bob"))
            .body(Body::from(bytes))
            .unwrap()
    };
    let mut hashes = Vec::new();
    for bytes in [b"first ".to_vec(), b"second".to_vec()] {
        let r = app.clone().oneshot(part(bytes)).await.unwrap();
        let obj: api::PutObjectResponse =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(obj.content.len(), 64);
        hashes.push(obj.content);
    }
    assert_eq!(
        hashes[0], "1f9ee9ef8f51c403d969eec342a084bbbd126dfe6915c9594b83873ca0c1699f",
        "a chunk is keyed by the raw SHA-256 of its bytes"
    );

    let ask = serde_json::json!({"hashes": [hashes[0], "0".repeat(64)]});
    let r = app
        .clone()
        .oneshot(json_post(
            "/v1/repos/owner/game/objects/missing",
            "bob",
            ask,
        ))
        .await
        .unwrap();
    let found: api::MissingObjectsResponse =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(found.missing, ["0".repeat(64)]);

    let bad = serde_json::json!({"hashes": ["not-a-hash"]});
    let r = app
        .clone()
        .oneshot(json_post(
            "/v1/repos/owner/game/objects/missing",
            "bob",
            bad,
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let join = serde_json::json!({"chunks": hashes});
    let r = app
        .clone()
        .oneshot(json_post(
            "/v1/repos/owner/game/objects/assemble",
            "bob",
            join,
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let whole: api::PutObjectResponse =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        whole.content, "d54acd202cf7ffaff07159a5c03bde95b4f491d43297c3decc6e043a9138a198",
        "the assembled object has the blob id of the whole content"
    );
    let body = serde_json::json!({"path": "Source/joined.txt", "content": whole.content, "base_revision": null, "message": "join"});
    let r = app
        .clone()
        .oneshot(json_post("/v1/repos/owner/game/checkin", "bob", body))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let (_, bytes) = get_as(
        &app,
        "/v1/repos/owner/game/content?path=Source/joined.txt",
        "alice",
    )
    .await;
    assert_eq!(bytes.as_slice(), b"first second");

    let missing = serde_json::json!({"chunks": ["1".repeat(64)]});
    let r = app
        .clone()
        .oneshot(json_post(
            "/v1/repos/owner/game/objects/assemble",
            "bob",
            missing,
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_changeset_checks_in_every_path_or_none() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let uri = "/v1/repos/alice/game/changesets";
    let (one, two) = (
        put_blob(&app, "game", &alice, "one").await,
        put_blob(&app, "game", &alice, "two").await,
    );
    let entry = |path: &str, content: &str, base: Option<u64>| serde_json::json!({"path": path, "content": content, "base_revision": base});

    let r = send(
        &app,
        "POST",
        uri,
        &alice,
        Some(serde_json::json!({
            "entries": [entry("a.txt", &one, None), entry("b.txt", &two, None)],
            "message": "both",
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let done: api::ChangesetResponse = body_json(r).await;
    assert_eq!(done.revisions.len(), 2);
    assert!(
        done.revisions
            .iter()
            .all(|r| r.changeset.as_deref() == Some(done.changeset.as_str()) && r.message.is_none())
    );

    let r = send(
        &app,
        "POST",
        uri,
        &alice,
        Some(serde_json::json!({
            "entries": [entry("c.txt", &one, None), entry("b.txt", &one, None)],
            "message": "stale",
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "stale_base");
    let r = send(
        &app,
        "GET",
        "/v1/repos/alice/game/history?path=c.txt",
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let history: api::HistoryPage = body_json(r).await;
    assert!(
        history.revisions.is_empty(),
        "a refused changeset leaves nothing"
    );

    let r = send(
        &app,
        "POST",
        uri,
        &alice,
        Some(serde_json::json!({"entries": [], "message": "none"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_changeset_removes_paths_and_keeps_them_in_history() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let uri = "/v1/repos/alice/game/changesets";
    let one = put_blob(&app, "game", &alice, "one").await;
    let entry =
        |path: &str| serde_json::json!({"path": path, "content": one, "base_revision": null});
    let r = send(
        &app,
        "POST",
        uri,
        &alice,
        Some(serde_json::json!({"entries": [entry("a.txt"), entry("b.txt")], "message": "two"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let r = send(
        &app,
        "POST",
        uri,
        &alice,
        Some(
            on_tip(
                &app,
                &alice,
                serde_json::json!({
                    "entries": [],
                    "deletions": [{"path": "a.txt", "base_revision": 1}],
                    "message": "drop a",
                }),
            )
            .await,
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let done: api::ChangesetResponse = body_json(r).await;
    assert_eq!(done.revisions.len(), 1);
    let gone = &done.revisions[0];
    assert!(
        (gone.deleted, gone.id, gone.hash_version) == (true, None, None),
        "{gone:?}"
    );

    let r = send(&app, "GET", "/v1/repos/alice/game/snapshot", &alice, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let snap: api::SnapshotPage = body_json(r).await;
    let paths: Vec<&str> = snap.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["b.txt"]);
    let r = send(
        &app,
        "GET",
        "/v1/repos/alice/game/history?path=a.txt",
        &alice,
        None,
    )
    .await;
    let history: api::HistoryPage = body_json(r).await;
    assert_eq!(
        history
            .revisions
            .iter()
            .map(|r| r.deleted)
            .collect::<Vec<_>>(),
        [true, false]
    );
    let r = send(
        &app,
        "GET",
        "/v1/repos/alice/game/content?path=a.txt",
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    for (path, base, status, code) in [
        ("a.txt", Some(2), StatusCode::NOT_FOUND, "path_not_found"),
        ("nope.txt", None, StatusCode::NOT_FOUND, "path_not_found"),
        ("b.txt", Some(5), StatusCode::CONFLICT, "stale_base"),
    ] {
        let r = send(
            &app,
            "POST",
            uri,
            &alice,
            Some(serde_json::json!({
                "entries": [],
                "deletions": [{"path": path, "base_revision": base}],
                "message": "refused",
            })),
        )
        .await;
        assert_eq!(r.status(), status, "{path}");
        let err: api::ErrorBody = body_json(r).await;
        assert_eq!(err.code, code, "{path}");
    }
}

#[tokio::test]
async fn commits_and_snapshots_are_served_per_commit() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let (one, two) = (
        put_blob(&app, "game", &alice, "one").await,
        put_blob(&app, "game", &alice, "two").await,
    );
    let entry = |path: &str, content: &str, base: Option<u64>| serde_json::json!({"path": path, "content": content, "base_revision": base});
    let script = serde_json::json!({"path": "run.sh", "content": one, "file_mode": "100755"});
    for (entries, message) in [
        (vec![entry("a.txt", &one, None)], "first"),
        (
            vec![
                entry("a.txt", &two, Some(1)),
                entry("b.txt", &one, None),
                script,
            ],
            "second",
        ),
    ] {
        let r = send(
            &app,
            "POST",
            "/v1/repos/alice/game/changesets",
            &alice,
            Some(
                on_tip(
                    &app,
                    &alice,
                    serde_json::json!({"entries": entries, "message": message}),
                )
                .await,
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
    }

    let r = send(&app, "GET", "/v1/repos/alice/game/commits", &alice, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let page: api::CommitPage = body_json(r).await;
    let ids: Vec<&str> = page.commits.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids.len(), 2);
    let (second, first_id) = (ids[0].to_string(), ids[1].to_string());
    assert_eq!(second.len(), 64);
    assert_eq!(page.commits[0].parents, vec![first_id.clone()]);
    assert!(page.commits[1].parents.is_empty());
    assert_eq!(page.commits[0].author.name, "alice");
    assert_eq!(page.commits[0].revisions.len(), 3);
    assert!(page.commits[0].revisions.iter().all(|r| r.commit == second));
    assert!(
        page.commits[0]
            .revisions
            .iter()
            .all(|r| (&r.author_identity, &r.message, &r.created_at) == (&None, &None, &None)),
        "the author, message and time are the commit's"
    );
    let modes: Vec<_> = page.commits[0]
        .revisions
        .iter()
        .map(|r| (r.path.as_str(), r.file_mode))
        .collect();
    assert_eq!(
        modes,
        vec![
            ("a.txt", api::FileMode::Regular),
            ("b.txt", api::FileMode::Regular),
            ("run.sh", api::FileMode::Executable)
        ]
    );
    let changed: Vec<_> = page.commits[0]
        .revisions
        .iter()
        .map(|r| (r.path.as_str(), r.id, r.mode))
        .collect();
    let shared = Some(api::Mode::Shared);
    assert_eq!(
        changed,
        vec![
            ("a.txt", None, shared),
            ("b.txt", None, shared),
            ("run.sh", None, shared)
        ]
    );

    let r = send(
        &app,
        "GET",
        "/v1/repos/alice/game/history?path=a.txt",
        &alice,
        None,
    )
    .await;
    let history: api::HistoryPage = body_json(r).await;
    let by_commit: Vec<_> = history
        .revisions
        .iter()
        .map(|r| (r.id, r.commit.as_str()))
        .collect();
    assert_eq!(
        by_commit,
        vec![(None, second.as_str()), (None, first_id.as_str())]
    );

    let r = send(
        &app,
        "GET",
        &format!(
            "/v1/repos/alice/game/commits?before={}&limit=1",
            &second[..8]
        ),
        &alice,
        None,
    )
    .await;
    let older: api::CommitPage = body_json(r).await;
    assert_eq!(older.commits[0].message, "first");
    assert_eq!(older.next_before, None);

    let uri = format!("/v1/repos/alice/game/commits/{}", &first_id[..10]);
    let r = send(&app, "GET", &uri, &alice, None).await;
    let first: api::Commit = body_json(r).await;
    assert_eq!(
        (first.id.as_str(), first.revisions.len()),
        (first_id.as_str(), 1)
    );

    let uri = format!("/v1/repos/alice/game/snapshot?commit={first_id}");
    let r = send(&app, "GET", &uri, &alice, None).await;
    let at_one: api::SnapshotPage = body_json(r).await;
    assert_eq!(at_one.commit.as_deref(), Some(first_id.as_str()));
    let shape: Vec<(&str, Option<u64>, &str)> = at_one
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.revision, e.content.as_str()))
        .collect();
    assert_eq!(shape, vec![("a.txt", None, one.as_str())]);

    let r = send(&app, "GET", "/v1/repos/alice/game/snapshot", &alice, None).await;
    let head: api::SnapshotPage = body_json(r).await;
    assert_eq!(head.commit.as_deref(), Some(second.as_str()));
    assert_eq!(head.entries.len(), 3);
    assert_eq!(head.entries[2].file_mode, api::FileMode::Executable);
    assert_eq!(head.entries[0].content, two);

    let r = send(
        &app,
        "GET",
        "/v1/repos/alice/game/snapshot?limit=1",
        &alice,
        None,
    )
    .await;
    let paged: api::SnapshotPage = body_json(r).await;
    assert_eq!(paged.next_after.as_deref(), Some("a.txt"));

    for uri in [
        "/v1/repos/alice/game/commits/9",
        "/v1/repos/alice/game/commits/deadbeef",
        "/v1/repos/alice/game/snapshot?commit=deadbeef",
        "/v1/repos/alice/game/commits?before=deadbeef",
    ] {
        let r = send(&app, "GET", uri, &alice, None).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{uri}");
        let err: api::ErrorBody = body_json(r).await;
        assert_eq!(err.code, "commit_not_found");
    }
}

#[tokio::test]
async fn commits_filter_by_author_time_message_path_and_range() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    checkin_json(&app, &alice, "main", "a.txt", "one", None).await;
    checkin_json(&app, &alice, "main", "dir/b.txt", "two", None).await;
    checkin_json(&app, &alice, "main", "a.txt", "three", Some(1)).await;
    let list = |query: &str| {
        let uri = format!("/v1/repos/alice/game/commits{query}");
        let app = app.clone();
        let alice = alice.clone();
        async move { send(&app, "GET", &uri, &alice, None).await }
    };
    let page = |r| async move { body_json::<api::CommitPage>(r).await };
    let all = page(list("").await).await;
    let ids: Vec<String> = all.commits.iter().map(|c| c.id.clone()).collect();
    assert_eq!(ids.len(), 3);

    let got = |p: api::CommitPage| p.commits.into_iter().map(|c| c.id).collect::<Vec<_>>();
    assert_eq!(got(page(list("?author=ALI").await).await), ids);
    assert!(got(page(list("?author=nobody").await).await).is_empty());
    assert_eq!(
        got(page(list("?path=a.txt").await).await),
        vec![ids[0].clone(), ids[2].clone()]
    );
    assert_eq!(
        got(page(list("?path=dir").await).await),
        vec![ids[1].clone()]
    );
    assert_eq!(got(page(list("?grep=M").await).await), ids);
    assert!(got(page(list("?grep=three").await).await).is_empty());
    assert_eq!(
        got(
            page(list("?since=2000-01-01T00:00:00Z&until=2999-01-01T00:00:00%2B02:00").await).await
        ),
        ids
    );
    assert!(got(page(list("?until=2000-01-01T00:00:00Z").await).await).is_empty());

    let range = format!("?from={}&to={}", &ids[0][..10], ids[2]);
    assert_eq!(
        got(page(list(&range).await).await),
        vec![ids[0].clone(), ids[1].clone()]
    );
    let paged = page(list("?path=a.txt&limit=1").await).await;
    assert_eq!(paged.next_before.as_deref(), Some(ids[0].as_str()));

    for query in [
        "?since=yesterday",
        "?until=2026-01-01",
        "?from=deadbeef",
        "?to=deadbeef",
        &format!("?from={}&branch=main", ids[0]),
    ] {
        let r = list(query).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{query}");
        let err: api::ErrorBody = body_json(r).await;
        assert_eq!(err.code, "invalid_request", "{query}");
    }
    let r = list("?path=../x").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "invalid_path");
}

#[tokio::test]
async fn an_object_is_keyed_by_its_blob_id_and_must_match_its_declared_length() {
    let app = app().await;
    let put = |declared: &str| {
        Request::put("/v1/repos/owner/game/objects")
            .cred(&Cred::dev("bob"))
            .header("content-length", declared)
            .body(Body::from("hello"))
            .unwrap()
    };
    let r = app.clone().oneshot(put("5")).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let obj: api::PutObjectResponse =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        obj.content,
        "8aec4e4876f854f688d0ebfc8f37598f38e5fd6903cccc850ca36591175aeb60"
    );

    for declared in ["4", "6"] {
        let r = app.clone().oneshot(put(declared)).await.unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "declared {declared}");
        let err: api::ErrorBody =
            serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(err.code, "length_mismatch");
    }
}

async fn error_code(r: axum::response::Response) -> String {
    body_json::<api::ErrorBody>(r).await.code
}

#[tokio::test]
async fn branches_are_created_committed_on_read_and_deleted() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    let (one, two) = (
        put_blob(&app, "game", &alice, "one").await,
        put_blob(&app, "game", &alice, "two").await,
    );
    let checkin = |branch: Option<&str>, path: &str, content: &str, base_rev: Option<u64>| {
        serde_json::json!({"path": path, "content": content, "base_revision": base_rev,
                           "message": "m", "branch": branch})
    };

    let r = send(&app, "GET", &format!("{base}/branches"), &alice, None).await;
    let branches: Vec<api::Branch> = body_json::<api::BranchPage>(r).await.branches;
    assert_eq!(
        branches
            .iter()
            .map(|b| (&*b.name, b.default, b.commit.is_some()))
            .collect::<Vec<_>>(),
        vec![("main", true, false)]
    );
    let made = |name: &str| serde_json::json!({"name": name});
    let r = send(
        &app,
        "POST",
        &format!("{base}/branches"),
        &alice,
        Some(made("early")),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "no commit to branch from yet"
    );

    let r = send(
        &app,
        "POST",
        &format!("{base}/checkin"),
        &alice,
        Some(checkin(None, "a.txt", &one, None)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &app,
        "POST",
        &format!("{base}/branches"),
        &alice,
        Some(made("topic/one")),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let topic: api::Branch = body_json(r).await;
    assert!(!topic.default && topic.created_by == "alice");
    for (name, status, code) in [
        ("topic/one", StatusCode::CONFLICT, "branch_exists"),
        ("topic", StatusCode::CONFLICT, "branch_exists"),
        ("bad name", StatusCode::BAD_REQUEST, "invalid_branch_name"),
    ] {
        let r = send(
            &app,
            "POST",
            &format!("{base}/branches"),
            &alice,
            Some(made(name)),
        )
        .await;
        assert_eq!(r.status(), status, "{name}");
        assert_eq!(error_code(r).await, code);
    }

    let r = send(
        &app,
        "POST",
        &format!("{base}/checkin"),
        &alice,
        Some(checkin(Some("topic/one"), "b.txt", &two, None)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &app,
        "POST",
        &format!("{base}/checkin"),
        &alice,
        Some(checkin(Some("nope"), "c.txt", &two, None)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_code(r).await, "branch_not_found");
    let r = send(
        &app,
        "POST",
        &format!("{base}/checkin"),
        &alice,
        Some(on_tip(&app, &alice, checkin(None, "a.txt", &two, Some(1))).await),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let r = send(
        &app,
        "GET",
        &format!("{base}/branches/topic/one"),
        &alice,
        None,
    )
    .await;
    let got: api::Branch = body_json(r).await;
    assert_eq!(got.name, "topic/one");
    let r = send(
        &app,
        "GET",
        &format!("{base}/branches/topic%2Fone"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let paths = |page: api::SnapshotPage| {
        page.entries
            .into_iter()
            .map(|e| (e.path, e.revision))
            .collect::<Vec<_>>()
    };
    let r = send(
        &app,
        "GET",
        &format!("{base}/snapshot?branch=topic/one"),
        &alice,
        None,
    )
    .await;
    assert_eq!(
        paths(body_json(r).await),
        vec![("a.txt".to_string(), None), ("b.txt".to_string(), None)]
    );
    let r = send(&app, "GET", &format!("{base}/snapshot"), &alice, None).await;
    assert_eq!(paths(body_json(r).await), vec![("a.txt".to_string(), None)]);
    let r = send(
        &app,
        "GET",
        &format!(
            "{base}/snapshot?branch=main&commit={}",
            topic.commit.clone().unwrap()
        ),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = send(
        &app,
        "GET",
        &format!("{base}/commits?branch=topic/one"),
        &alice,
        None,
    )
    .await;
    let log: api::CommitPage = body_json(r).await;
    assert_eq!(log.commits.len(), 2);
    let r = send(&app, "GET", &format!("{base}/commits"), &alice, None).await;
    let log: api::CommitPage = body_json(r).await;
    assert_eq!(log.commits.len(), 2);
    assert_eq!(log.commits[0].parents, vec![topic.commit.clone().unwrap()]);
    let r = send(
        &app,
        "GET",
        &format!("{base}/tree?branch=topic/one"),
        &alice,
        None,
    )
    .await;
    let listing: api::TreeListing = body_json(r).await;
    assert_eq!(listing.entries.len(), 2);
    let r = send(
        &app,
        "GET",
        &format!("{base}/files?branch=topic/one"),
        &alice,
        None,
    )
    .await;
    let files: api::FilePage = body_json(r).await;
    assert_eq!(files.entries.len(), 2);
    let r = send(
        &app,
        "GET",
        &format!("{base}/history?branch=topic/one"),
        &alice,
        None,
    )
    .await;
    let history: api::HistoryPage = body_json(r).await;
    assert_eq!(history.revisions.len(), 2);
    let r = send(
        &app,
        "GET",
        &format!("{base}/content?path=a.txt&branch=topic/one"),
        &alice,
        None,
    )
    .await;
    assert!(!r.headers().contains_key(api::REVISION_HEADER));
    let r = send(
        &app,
        "GET",
        &format!("{base}/content?path=a.txt"),
        &alice,
        None,
    )
    .await;
    assert!(!r.headers().contains_key(api::REVISION_HEADER));
    let r = send(&app, "GET", &format!("{base}/summary"), &alice, None).await;
    let summary: api::RepoSummary = body_json(r).await;
    assert_eq!(
        (summary.default_branch.as_str(), summary.branch_count),
        ("main", 2)
    );

    let r = send(
        &app,
        "PATCH",
        &format!("{base}/branches/topic/one"),
        &alice,
        Some(made("topic/two")),
    )
    .await;
    assert_eq!(body_json::<api::Branch>(r).await.name, "topic/two");
    let r = send(
        &app,
        "DELETE",
        &format!("{base}/branches/topic/two"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(error_code(r).await, "branch_not_merged");
    let r = send(
        &app,
        "DELETE",
        &format!("{base}/branches/topic/two?force=true"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = send(
        &app,
        "DELETE",
        &format!("{base}/branches/main"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = send(
        &app,
        "GET",
        &format!("{base}/branches/topic/two"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_diff_returns_hunks_with_mode_lock_and_expandable_lines() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    let numbered = |n: usize, edit: bool| -> String {
        (1..=n)
            .map(|i| {
                if edit && i == 10 {
                    "ten\n".to_string()
                } else {
                    format!("l{i}\n")
                }
            })
            .collect()
    };
    let (old, new) = (
        put_blob(&app, "game", &alice, &numbered(20, false)).await,
        put_blob(&app, "game", &alice, &numbered(20, true)).await,
    );
    let r = send(
        &app,
        "POST",
        &format!("{base}/checkin"),
        &alice,
        Some(serde_json::json!({"path": "a.txt", "content": old, "base_revision": null, "message": "m"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &app,
        "POST",
        &format!("{base}/branches"),
        &alice,
        Some(serde_json::json!({"name": "topic"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &app,
        "POST",
        &format!("{base}/checkin"),
        &alice,
        Some(on_tip(&app, &alice, serde_json::json!({"path": "a.txt", "content": new, "base_revision": 1, "message": "m", "branch": "topic"})).await),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let r = send(
        &app,
        "GET",
        &format!("{base}/diff?head=topic&context=2"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let d: api::RepoDiff = body_json(r).await;
    assert_eq!((d.base.as_str(), d.head.as_str()), ("main", "topic"));
    assert_eq!(d.files.len(), 1);
    let f = &d.files[0];
    assert_eq!(
        (f.path.as_str(), f.status, f.additions, f.deletions),
        ("a.txt", api::DiffFileStatus::Modified, 1, 1)
    );
    assert!(f.lock.is_none() && !f.binary && !f.too_large);
    let h = &f.hunks[0];
    assert_eq!(
        (h.header.as_str(), h.hidden_before, h.hidden_after),
        ("@@ -8,5 +8,5 @@ l7", 7, 8)
    );
    assert_eq!(h.lines[2].kind, api::DiffLineKind::Delete);
    assert_eq!((h.lines[2].old_no, h.lines[2].new_no), (Some(10), None));

    let r = send(
        &app,
        "GET",
        &format!("{base}/lines?path=a.txt&rev=topic&start=3&end=4"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let l: api::FileLines = body_json(r).await;
    assert_eq!(
        (l.total, l.start, l.lines),
        (20, 3, vec!["l3".to_string(), "l4".to_string()])
    );
    for url in [
        "lines?path=a.txt&start=0",
        "diff?head=topic&context=500",
        "lines?path=missing.txt",
    ] {
        let r = send(&app, "GET", &format!("{base}/{url}"), &alice, None).await;
        assert!(r.status().is_client_error(), "{url}");
    }
}

#[tokio::test]
async fn a_commit_diff_is_against_the_first_parent_and_a_root_is_all_added() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    for (text, rev) in [("one\n", None), ("two\n", Some(1))] {
        let content = put_blob(&app, "game", &alice, text).await;
        let r = send(
            &app,
            "POST",
            &format!("{base}/checkin"),
            &alice,
            Some(on_tip(&app, &alice, serde_json::json!({"path": "a.txt", "content": content, "base_revision": rev, "message": "m"})).await),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    let r = send(&app, "GET", &format!("{base}/commits"), &alice, None).await;
    let page: api::CommitPage = body_json(r).await;
    let (head, root) = (&page.commits[0], page.commits.last().unwrap());
    assert!(root.parents.is_empty());

    let r = send(
        &app,
        "GET",
        &format!("{base}/commits/{}/diff?context=0", &head.id[..12]),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let d: api::CommitDiff = body_json(r).await;
    assert_eq!(d.commit, head.id);
    assert_eq!(d.parent.as_ref(), head.parents.first());
    let f = d.files.iter().find(|f| f.path == "a.txt").unwrap();
    assert_eq!(
        (f.status, f.additions, f.deletions),
        (api::DiffFileStatus::Modified, 1, 1)
    );

    let r = send(
        &app,
        "GET",
        &format!("{base}/commits/{}/diff", root.id),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let d: api::CommitDiff = body_json(r).await;
    assert!(d.parent.is_none() && !d.files.is_empty());
    assert!(
        d.files
            .iter()
            .all(|f| f.status == api::DiffFileStatus::Added)
    );

    let r = send(
        &app,
        "GET",
        &format!("{base}/commits/{}/diff?context=500", head.id),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = send(
        &app,
        "GET",
        &format!("{base}/commits/{}/diff", "f".repeat(64)),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_code(r).await, "commit_not_found");
}

#[tokio::test]
async fn a_pull_request_is_opened_discussed_and_merged_through_the_api() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    let one = put_blob(&app, "game", &alice, "one\n").await;
    let two = put_blob(&app, "game", &alice, "two\n").await;
    let post = |uri: String, body: serde_json::Value| {
        let (app, alice) = (app.clone(), alice.clone());
        async move { send(&app, "POST", &uri, &alice, Some(body)).await }
    };
    let r = post(
        format!("{base}/checkin"),
        serde_json::json!({"path": "a.txt", "content": one, "base_revision": null, "message": "m"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = post(
        format!("{base}/branches"),
        serde_json::json!({"name": "topic"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = post(
        format!("{base}/checkin"),
        on_tip(&app, &alice, serde_json::json!({"path": "a.txt", "content": two, "base_revision": 1, "message": "edit a", "branch": "topic"})).await,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let r = post(
        format!("{base}/pulls"),
        serde_json::json!({"title": "Edit a", "body": "because", "head": "topic"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let p: api::PullRequest = body_json(r).await;
    assert_eq!(
        (p.summary.number, p.summary.state),
        (1, api::PullRequestState::Open)
    );
    assert_eq!(
        (p.summary.base.as_str(), p.summary.head.as_str()),
        ("main", "topic")
    );
    assert_eq!(p.summary.author.user, "alice");
    assert_eq!(
        (p.commits, p.changed_files, p.additions, p.deletions),
        (1, 1, 1, 1)
    );
    assert_eq!(p.outcome, Some(api::MergeOutcome::FastForward));
    assert!(p.locks.is_empty() && p.conflicts.is_empty());
    assert!(p.head_commit.is_some() && p.base_commit.is_some());

    let r = post(
        format!("{base}/pulls"),
        serde_json::json!({"title": "Again", "head": "topic"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let e: api::ErrorBody = body_json(r).await;
    assert_eq!(
        (e.code.as_str(), e.pull_request),
        ("pull_request_exists", Some(1))
    );
    let r = post(
        format!("{base}/pulls"),
        serde_json::json!({"title": "", "head": "topic"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let r = send(
        &app,
        "GET",
        &format!("{base}/pulls?state=open"),
        &alice,
        None,
    )
    .await;
    let page: api::PullRequestPage = body_json(r).await;
    assert_eq!(page.pulls.len(), 1);
    assert_eq!((page.pulls[0].comments, page.next_before), (0, None));
    assert_eq!(page.total, 1);
    let r = send(
        &app,
        "GET",
        &format!("{base}/pulls?state=merged"),
        &alice,
        None,
    )
    .await;
    let page: api::PullRequestPage = body_json(r).await;
    assert_eq!((page.pulls.len(), page.total), (0, 0));
    let r = send(
        &app,
        "GET",
        &format!("{base}/pulls?state=weird"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = send(&app, "GET", &format!("{base}/pulls/9"), &alice, None).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = send(
        &app,
        "GET",
        &format!("{base}/pulls/1/commits"),
        &alice,
        None,
    )
    .await;
    let commits: Vec<api::PullCommit> = body_json(r).await;
    assert_eq!((commits.len(), commits[0].message.as_str()), (1, "edit a"));
    let r = send(
        &app,
        "GET",
        &format!("{base}/pulls/1/diff?context=1"),
        &alice,
        None,
    )
    .await;
    let d: api::RepoDiff = body_json(r).await;
    assert_eq!(
        (
            d.files[0].path.as_str(),
            d.files[0].additions,
            d.files[0].deletions
        ),
        ("a.txt", 1, 1)
    );

    let r = post(
        format!("{base}/pulls/1/comments"),
        serde_json::json!({"body": "nice"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let c: api::PullEvent = body_json(r).await;
    assert_eq!(
        (c.kind, c.body.as_deref()),
        (api::PullEventKind::Comment, Some("nice"))
    );
    let r = send(
        &app,
        "GET",
        &format!("{base}/pulls/1/events?after={}", c.id),
        &alice,
        None,
    )
    .await;
    let later: Vec<api::PullEvent> = body_json(r).await;
    assert!(later.is_empty());
    let r = send(
        &app,
        "PATCH",
        &format!("{base}/pulls/1"),
        &alice,
        Some(serde_json::json!({"draft": true})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = post(format!("{base}/pulls/1/merge"), serde_json::json!({})).await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "pull_request_draft");
    let r = send(
        &app,
        "PATCH",
        &format!("{base}/pulls/1"),
        &alice,
        Some(serde_json::json!({"draft": false})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let r = post(format!("{base}/pulls/1/close"), serde_json::json!({})).await;
    let closed: api::PullRequest = body_json(r).await;
    assert_eq!(closed.summary.state, api::PullRequestState::Closed);
    let r = post(format!("{base}/pulls/1/reopen"), serde_json::json!({})).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = post(
        format!("{base}/pulls/1/merge"),
        serde_json::json!({"message": "ignored"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let merged: api::PullRequest = body_json(r).await;
    assert_eq!(merged.summary.state, api::PullRequestState::Merged);
    assert!(merged.merge_commit.is_some() && merged.summary.merged_by.is_some());
    assert_eq!(merged.summary.comments, 1);
    let r = post(format!("{base}/pulls/1/merge"), serde_json::json!({})).await;
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "pull_request_not_open");

    let r = send(&app, "GET", &format!("{base}/pulls/1/events"), &alice, None).await;
    let events: Vec<api::PullEvent> = body_json(r).await;
    let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            api::PullEventKind::Comment,
            api::PullEventKind::Closed,
            api::PullEventKind::Reopened,
            api::PullEventKind::Merged
        ]
    );
}

#[tokio::test]
async fn a_pull_request_is_reviewed_and_the_review_rule_gates_its_merge() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    let rita = register_and_sign_in(&app, "rita").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    for (who, role) in [("bob", "writer"), ("rita", "reader")] {
        let r = send(
            &app,
            "PUT",
            &format!("{base}/members/{who}"),
            &alice,
            Some(serde_json::json!({"role": role})),
        )
        .await;
        assert!(r.status().is_success(), "{who}");
    }
    let one = put_blob(&app, "game", &alice, "1\n2\n3\n").await;
    let two = put_blob(&app, "game", &alice, "1\ntwo\n3\n").await;
    let call = |method: &'static str, uri: String, token: &String, body: serde_json::Value| {
        let (app, token) = (app.clone(), token.clone());
        async move { send(&app, method, &uri, &token, Some(body)).await }
    };
    for body in [
        serde_json::json!({"path": "a.txt", "content": one, "base_revision": null, "message": "m"}),
        serde_json::json!({"name": "topic"}),
        serde_json::json!({"path": "a.txt", "content": two, "base_revision": 1, "message": "edit", "branch": "topic"}),
        serde_json::json!({"title": "Edit a", "head": "topic"}),
    ] {
        let uri = if body.get("name").is_some() {
            format!("{base}/branches")
        } else if body.get("title").is_some() {
            format!("{base}/pulls")
        } else {
            format!("{base}/checkin")
        };
        let body = on_tip(&app, &alice, body).await;
        let r = call("POST", uri, &alice, body).await;
        assert_eq!(r.status(), StatusCode::OK);
    }

    let r = call(
        "PUT",
        format!("{base}/review-rule"),
        &bob,
        serde_json::json!({"required_approvals": 1, "dismiss_stale_approvals": true, "block_on_requested_changes": true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = call(
        "PUT",
        format!("{base}/review-rule"),
        &alice,
        serde_json::json!({"required_approvals": 1, "dismiss_stale_approvals": true, "block_on_requested_changes": true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(&app, "GET", &format!("{base}/review-rule"), &rita, None).await;
    let rule: api::PullReviewRule = body_json(r).await;
    assert_eq!(rule.required_approvals, 1);

    let r = call(
        "POST",
        format!("{base}/pulls/1/reviewers"),
        &alice,
        serde_json::json!({"reviewers": ["rita"]}),
    )
    .await;
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "invalid_request", "a reader cannot be asked");
    let r = call(
        "POST",
        format!("{base}/pulls/1/reviewers"),
        &alice,
        serde_json::json!({"reviewers": ["bob"]}),
    )
    .await;
    let requested: Vec<api::PullReviewRequest> = body_json(r).await;
    assert_eq!(requested[0].reviewer.user, "bob");

    let r = call(
        "POST",
        format!("{base}/pulls/1/merge"),
        &alice,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "pull_approvals_required");
    let r = send(&app, "GET", &format!("{base}/pulls/1"), &rita, None).await;
    let p: api::PullRequest = body_json(r).await;
    assert_eq!(
        p.review.blocked_by,
        Some(api::PullReviewBlock::ApprovalsRequired)
    );
    assert_eq!(p.review.requested_reviewers[0].reviewer.user, "bob");

    let r = call(
        "POST",
        format!("{base}/pulls/1/threads"),
        &rita,
        serde_json::json!({"path": "a.txt", "side": "right", "line": 2, "body": "why two?"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let thread: api::PullThread = body_json(r).await;
    assert_eq!(
        (thread.line, thread.original_line, thread.outdated),
        (Some(2), 2, false)
    );
    let r = call(
        "POST",
        format!("{base}/pulls/1/threads"),
        &rita,
        serde_json::json!({"path": "a.txt", "side": "right", "line": 9, "body": "x"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = call(
        "POST",
        format!("{base}/pulls/1/threads/{}/replies", thread.id),
        &alice,
        serde_json::json!({"body": "it reads better"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = call(
        "POST",
        format!("{base}/pulls/1/threads/{}/resolve", thread.id),
        &alice,
        serde_json::json!({}),
    )
    .await;
    let resolved: api::PullThread = body_json(r).await;
    assert!(resolved.resolved && resolved.comments.len() == 2);
    assert_eq!(
        resolved.resolved_by.map(|u| u.user).as_deref(),
        Some("alice")
    );

    let r = call(
        "POST",
        format!("{base}/pulls/1/reviews"),
        &rita,
        serde_json::json!({"state": "approve"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = call(
        "POST",
        format!("{base}/pulls/1/reviews"),
        &bob,
        serde_json::json!({"state": "request_changes", "body": "rename it", "commit": "00"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = call(
        "POST",
        format!("{base}/pulls/1/reviews"),
        &bob,
        serde_json::json!({"state": "request_changes", "body": "rename it", "commit": p.head_commit,
                           "comments": [{"path": "a.txt", "side": "left", "line": 2, "body": "keep 2"}]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let changes: api::PullReview = body_json(r).await;
    assert_eq!(
        (changes.state, changes.stale),
        (api::PullReviewState::RequestChanges, false)
    );
    let r = call(
        "POST",
        format!("{base}/pulls/1/merge"),
        &alice,
        serde_json::json!({}),
    )
    .await;
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "pull_changes_requested");

    let r = call(
        "POST",
        format!("{base}/pulls/1/reviews/{}/dismiss", changes.id),
        &bob,
        serde_json::json!({"message": "mine"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = call(
        "POST",
        format!("{base}/pulls/1/reviews/{}/dismiss", changes.id),
        &alice,
        serde_json::json!({"message": "handled in a follow-up"}),
    )
    .await;
    let dismissed: api::PullReview = body_json(r).await;
    assert_eq!(dismissed.dismissed.unwrap().by.user, "alice");
    let r = call(
        "POST",
        format!("{base}/pulls/1/reviews"),
        &bob,
        serde_json::json!({"state": "approve"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let r = send(&app, "GET", &format!("{base}/pulls/1"), &rita, None).await;
    let p: api::PullRequest = body_json(r).await;
    assert_eq!((p.review.approvals, p.review.blocked_by), (1, None));
    assert!(
        p.review.requested_reviewers.is_empty(),
        "reviewing answers the request"
    );
    assert_eq!(
        p.review
            .reviewers
            .iter()
            .map(|v| (v.reviewer.user.as_str(), v.state))
            .collect::<Vec<_>>(),
        [("bob", api::PullReviewState::Approve)]
    );
    assert_eq!(p.review.unresolved_threads, 1);
    let r = send(&app, "GET", &format!("{base}/pulls/1/reviews"), &rita, None).await;
    let reviews: Vec<api::PullReview> = body_json(r).await;
    assert_eq!(reviews.len(), 2);
    let r = send(&app, "GET", &format!("{base}/pulls/1/threads"), &rita, None).await;
    let threads: Vec<api::PullThread> = body_json(r).await;
    assert_eq!(
        threads
            .iter()
            .map(|t| (t.side, t.line, t.comments[0].review.is_some()))
            .collect::<Vec<_>>(),
        [
            (api::DiffSide::Right, Some(2), false),
            (api::DiffSide::Left, Some(2), true)
        ]
    );
    let r = send(&app, "GET", &format!("{base}/pulls/1/events"), &rita, None).await;
    let events: Vec<api::PullEvent> = body_json(r).await;
    let kinds: Vec<_> = events
        .iter()
        .map(|e| (e.kind, e.subject.as_ref().map(|s| s.user.as_str())))
        .collect();
    assert_eq!(
        kinds,
        [
            (api::PullEventKind::ReviewRequested, Some("bob")),
            (api::PullEventKind::Reviewed, None),
            (api::PullEventKind::ReviewDismissed, Some("bob")),
            (api::PullEventKind::Reviewed, None),
        ]
    );
    assert_eq!(
        events[1].review_state,
        Some(api::PullReviewState::RequestChanges)
    );

    let r = call(
        "POST",
        format!("{base}/pulls/1/merge"),
        &alice,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(&app, "GET", &format!("{base}/audit?limit=50"), &alice, None).await;
    let page: serde_json::Value = body_json(r).await;
    let actions: Vec<&str> = page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action"].as_str())
        .filter(|a| a.contains("review"))
        .collect();
    assert_eq!(
        actions,
        [
            "pull_review_submitted",
            "pull_review_dismissed",
            "pull_review_submitted",
            "review_rule_changed"
        ]
    );
}

#[tokio::test]
async fn a_branch_is_compared_summarised_and_dated() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    let checkin = |branch: Option<&str>, path: &str, content: &str, rev: Option<u64>| {
        serde_json::json!({"path": path, "content": content, "base_revision": rev,
                           "message": "m", "branch": branch})
    };
    let (one, two) = (
        put_blob(&app, "game", &alice, "one").await,
        put_blob(&app, "game", &alice, "two").await,
    );
    for (branch, path, content, rev) in [
        (None, "a.txt", &one, None),
        (Some("topic"), "a.txt", &two, Some(1)),
        (Some("topic"), "b.txt", &one, None),
    ] {
        if branch.is_some() && rev == Some(1) {
            let made = serde_json::json!({"name": "topic"});
            let r = send(
                &app,
                "POST",
                &format!("{base}/branches"),
                &alice,
                Some(made),
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK);
        }
        let body = on_tip(&app, &alice, checkin(branch, path, content, rev)).await;
        let r = send(&app, "POST", &format!("{base}/checkin"), &alice, Some(body)).await;
        assert_eq!(r.status(), StatusCode::OK);
    }

    let r = send(
        &app,
        "GET",
        &format!("{base}/compare?head=topic"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let c: api::BranchComparison = body_json(r).await;
    assert_eq!((c.base.as_str(), c.head.as_str()), ("main", "topic"));
    assert_eq!(
        (c.ahead, c.behind, c.status),
        (2, 0, api::CompareStatus::Ahead)
    );
    assert_eq!(c.merge_base.as_deref(), Some(c.base_commit.as_str()));
    assert_eq!(
        (c.max_commits, c.max_changes, c.counts_capped, c.truncated),
        (1000, 1000, false, false)
    );
    assert_eq!(
        c.changes
            .iter()
            .map(|c| (c.path.as_str(), c.kind))
            .collect::<Vec<_>>(),
        [
            ("a.txt", api::CompareChangeKind::Modified),
            ("b.txt", api::CompareChangeKind::Added)
        ]
    );
    let r = send(
        &app,
        "GET",
        &format!("{base}/compare?base=topic&head=main"),
        &alice,
        None,
    )
    .await;
    let c: api::BranchComparison = body_json(r).await;
    assert_eq!(
        (c.ahead, c.behind, c.status),
        (0, 2, api::CompareStatus::Behind)
    );
    let r = send(
        &app,
        "GET",
        &format!("{base}/compare?head=nope"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = send(&app, "GET", &format!("{base}/compare"), &alice, None).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let r = send(
        &app,
        "GET",
        &format!("{base}/summary?branch=topic"),
        &alice,
        None,
    )
    .await;
    let topic: api::RepoSummary = body_json(r).await;
    let r = send(&app, "GET", &format!("{base}/summary"), &alice, None).await;
    let main: api::RepoSummary = body_json(r).await;
    assert_eq!((main.files, topic.files), (1, 2));
    assert_eq!(topic.default_branch, "main");
    let r = send(
        &app,
        "GET",
        &format!("{base}/summary?branch=nope"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = send(&app, "GET", &format!("{base}/branches"), &alice, None).await;
    let listed: Vec<api::Branch> = body_json::<api::BranchPage>(r).await.branches;
    assert!(listed.iter().all(|b| b.updated_at.is_some()));
    let r = send(&app, "GET", &format!("{base}/branches/topic"), &alice, None).await;
    let one_branch: api::Branch = body_json(r).await;
    assert_eq!(one_branch.updated_at, listed[1].updated_at);
}

#[tokio::test]
async fn the_branch_list_reports_author_distance_and_age_and_filters() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    let (one, two) = (
        put_blob(&app, "game", &alice, "one").await,
        put_blob(&app, "game", &alice, "two").await,
    );
    let checkin = |path: &str, content: &str, base_rev: Option<u64>, branch: Option<&str>| {
        serde_json::json!({"path": path, "content": content, "base_revision": base_rev,
                           "message": "m", "branch": branch})
    };
    for body in [checkin("a.txt", &one, None, None)] {
        let r = send(&app, "POST", &format!("{base}/checkin"), &alice, Some(body)).await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    let r = send(
        &app,
        "POST",
        &format!("{base}/branches"),
        &alice,
        Some(serde_json::json!({"name": "topic"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &app,
        "POST",
        &format!("{base}/checkin"),
        &alice,
        Some(checkin("b.txt", &two, None, None)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let list = |query: &'static str| {
        let (app, alice) = (app.clone(), alice.clone());
        async move {
            let r = send(
                &app,
                "GET",
                &format!("{base}/branches{query}"),
                &alice,
                None,
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK, "{query}");
            body_json::<api::BranchPage>(r).await.branches
        }
    };
    let all = list("").await;
    let main = &all[0];
    assert_eq!(
        (
            main.updated_by.as_deref(),
            main.ahead,
            main.behind,
            main.yours,
            main.active,
            main.stale
        ),
        (Some("alice"), 0, 0, true, true, false)
    );
    let topic = &all[1];
    assert_eq!(
        (
            topic.name.as_str(),
            topic.ahead,
            topic.behind,
            topic.counts_capped,
            topic.yours,
            topic.active,
            topic.stale
        ),
        ("topic", 0, 1, false, true, true, false)
    );
    assert_eq!(list("?filter=yours").await.len(), 2);
    assert_eq!(list("?filter=active").await.len(), 2);
    assert!(list("?filter=stale").await.is_empty());
    let r = send(
        &app,
        "GET",
        &format!("{base}/branches?filter=nope"),
        &alice,
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_code(r).await, "invalid_request");
}

#[tokio::test]
async fn a_reader_may_list_branches_but_not_create_them() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    let one = put_blob(&app, "game", &alice, "one").await;
    send(&app, "POST", &format!("{base}/checkin"), &alice, Some(serde_json::json!({"path": "a.txt", "content": one, "base_revision": null, "message": "m"}))).await;
    send(
        &app,
        "PUT",
        &format!("{base}/members/bob"),
        &alice,
        Some(serde_json::json!({"role": "reader"})),
    )
    .await;
    let r = send(&app, "GET", &format!("{base}/branches"), &bob, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &app,
        "POST",
        &format!("{base}/branches"),
        &bob,
        Some(serde_json::json!({"name": "x"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = send(&app, "DELETE", &format!("{base}/branches/x"), &bob, None).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

/// A shared path has no revision numbers, so a write to one names the commit its copy is at.
async fn on_tip(app: &axum::Router, token: &str, mut body: serde_json::Value) -> serde_json::Value {
    let branch = body["branch"].as_str().map(str::to_string);
    if body["base_revision"].is_null() && body["entries"].is_null() {
        return body;
    }
    let at = tip_or_none(app, token, branch.as_deref()).await;
    let rebase = |v: &mut serde_json::Value| {
        let shared = v["path"]
            .as_str()
            .is_some_and(|p| !p.starts_with("Content/"));
        if shared && !v["base_revision"].is_null() {
            v["base_revision"] = serde_json::Value::Null;
            v["base_commit"] = serde_json::json!(at);
        }
    };
    rebase(&mut body);
    for list in ["entries", "deletions"] {
        if let Some(items) = body.get_mut(list).and_then(serde_json::Value::as_array_mut) {
            items.iter_mut().for_each(rebase);
        }
    }
    body
}

async fn tip_or_none(app: &axum::Router, token: &str, branch: Option<&str>) -> Option<String> {
    let branch = branch.map_or_else(String::new, |b| format!("&branch={b}"));
    let uri = format!("/v1/repos/alice/game/commits?limit=1{branch}");
    let page: api::CommitPage = body_json(send(app, "GET", &uri, token, None).await).await;
    page.commits.first().map(|c| c.id.clone())
}

async fn checkin_json(
    app: &axum::Router,
    token: &str,
    branch: &str,
    path: &str,
    text: &str,
    base_rev: Option<u64>,
) {
    let content = put_blob(app, "game", token, text).await;
    let body = serde_json::json!({"path": path, "content": content, "base_revision": base_rev,
                                  "message": "m", "branch": branch});
    let body = on_tip(app, token, body).await;
    let r = send(
        app,
        "POST",
        "/v1/repos/alice/game/checkin",
        token,
        Some(body),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{path} on {branch}");
}

async fn preview_disagreements(
    app: &axum::Router,
    token: &str,
    policy: &str,
) -> Vec<(String, api::LockableDisagreementKind)> {
    let r = send(
        app,
        "POST",
        "/v1/repos/alice/game/policy/preview",
        token,
        Some(serde_json::json!({"content": policy})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let preview: api::PolicyPreview = body_json(r).await;
    preview
        .disagreements
        .into_iter()
        .map(|d| (d.path, d.kind))
        .collect()
}

#[tokio::test]
async fn a_policy_preview_lists_lockable_disagreements_of_both_kinds() {
    use api::LockableDisagreementKind::*;
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    checkin_json(
        &app,
        &alice,
        "main",
        ".gitattributes",
        "*.psd lockable\n",
        None,
    )
    .await;
    checkin_json(&app, &alice, "main", "a.psd", "x\n", None).await;
    checkin_json(&app, &alice, "main", "b.map", "x\n", None).await;
    checkin_json(&app, &alice, "main", "c.txt", "x\n", None).await;
    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"*.map\"]\n";
    assert_eq!(
        preview_disagreements(&app, &alice, policy).await,
        [
            ("a.psd".to_string(), LockableShared),
            ("b.map".to_string(), ExclusiveNotLockable)
        ]
    );
}

#[tokio::test]
async fn a_policy_preview_without_disagreements_or_gitattributes_lists_none() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"*.psd\"]\n";
    assert!(preview_disagreements(&app, &alice, policy).await.is_empty());
    checkin_json(&app, &alice, "main", "a.psd", "x\n", None).await;
    let found = preview_disagreements(&app, &alice, policy).await;
    assert_eq!(
        found,
        [(
            "a.psd".to_string(),
            api::LockableDisagreementKind::ExclusiveNotLockable
        )]
    );
    checkin_json(
        &app,
        &alice,
        "main",
        ".gitattributes",
        "*.psd lockable\n",
        None,
    )
    .await;
    assert!(preview_disagreements(&app, &alice, policy).await.is_empty());
}

#[tokio::test]
async fn a_policy_preview_reads_nested_gitattributes() {
    use api::LockableDisagreementKind::*;
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    checkin_json(
        &app,
        &alice,
        "main",
        ".gitattributes",
        "*.psd lockable\n",
        None,
    )
    .await;
    checkin_json(
        &app,
        &alice,
        "main",
        "art/.gitattributes",
        "*.psd -lockable\n*.png lockable\n",
        None,
    )
    .await;
    for p in ["top.psd", "art/a.psd", "art/b.png", "other/c.png"] {
        checkin_json(&app, &alice, "main", p, "x\n", None).await;
    }
    let policy = "[meta]\ndefault = \"shared\"\n";
    assert_eq!(
        preview_disagreements(&app, &alice, policy).await,
        [
            ("art/b.png".to_string(), LockableShared),
            ("top.psd".to_string(), LockableShared)
        ]
    );
}

#[tokio::test]
async fn a_merge_is_previewed_written_and_refused_with_stable_codes() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    checkin_json(&app, &alice, "main", "a.txt", "1\n2\n3\n", None).await;
    checkin_json(&app, &alice, "main", "b.txt", "b\n", None).await;
    let r = send(
        &app,
        "POST",
        &format!("{base}/branches"),
        &alice,
        Some(serde_json::json!({"name": "topic"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    checkin_json(&app, &alice, "topic", "a.txt", "1\n2\ntopic\n", Some(1)).await;
    checkin_json(&app, &alice, "topic", "c.txt", "c\n", None).await;
    checkin_json(&app, &alice, "main", "a.txt", "main\n2\n3\n", Some(1)).await;

    let merge = |extra: serde_json::Value| {
        let mut body = serde_json::json!({"source": "topic", "target": "main"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let r = send(
        &app,
        "POST",
        &format!("{base}/merge/preview"),
        &alice,
        Some(merge(serde_json::json!({}))),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let preview: api::MergeReport = body_json(r).await;
    assert_eq!(preview.outcome, api::MergeOutcome::Merge);
    assert!(preview.conflicts.is_empty() && preview.commit.is_none());
    let paths: Vec<_> = preview.changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["a.txt", "c.txt"]);
    assert_eq!(preview.removed, Some(Vec::new()));
    let merged = &preview.changes[0];
    assert!(merged.revision.is_none());
    let inputs = merged.inputs.as_ref().unwrap();
    assert_eq!(inputs.base.as_ref().unwrap().revision, None);
    // A side's file taken whole has nothing to merge.
    assert_eq!(
        (
            preview.changes[1].revision,
            preview.changes[1].inputs.is_none()
        ),
        (None, true)
    );

    let r = send(
        &app,
        "GET",
        &format!("{base}/commits?branch=main"),
        &alice,
        None,
    )
    .await;
    let before: api::CommitPage = body_json(r).await;

    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &alice,
        Some(merge(serde_json::json!({"expect_target": "0".repeat(64)}))),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(error_code(r).await, "merge_stale");
    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &alice,
        Some(merge(serde_json::json!({"fast_forward": "only"}))),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(error_code(r).await, "not_fast_forward");

    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &alice,
        Some(merge(serde_json::json!({"message": "bring in topic",
                                      "expect_target": preview.target_commit}))),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let done: api::MergeReport = body_json(r).await;
    assert_eq!(done.outcome, api::MergeOutcome::Merge);
    let commit = done.commit.unwrap();
    let r = send(
        &app,
        "GET",
        &format!("{base}/commits/{commit}"),
        &alice,
        None,
    )
    .await;
    let made: api::Commit = body_json(r).await;
    assert_eq!(made.parents.len(), 2);
    assert_eq!(made.parents[0], before.commits[0].id);
    assert_eq!(made.message, "bring in topic");
    let r = send(
        &app,
        "GET",
        &format!("{base}/content?path=a.txt&branch=main"),
        &alice,
        None,
    )
    .await;
    assert_eq!(
        r.into_body().collect().await.unwrap().to_bytes().as_ref(),
        b"main\n2\ntopic\n"
    );
    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &alice,
        Some(merge(serde_json::json!({}))),
    )
    .await;
    let again: api::MergeReport = body_json(r).await;
    assert_eq!(again.outcome, api::MergeOutcome::UpToDate);

    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &alice,
        Some(serde_json::json!({"source": "nope"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_code(r).await, "commit_not_found");
    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &alice,
        Some(serde_json::json!({"source": "main", "target": "nope"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    send(
        &app,
        "PUT",
        &format!("{base}/members/bob"),
        &alice,
        Some(serde_json::json!({"role": "reader"})),
    )
    .await;
    let r = send(
        &app,
        "POST",
        &format!("{base}/merge/preview"),
        &bob,
        Some(merge(serde_json::json!({}))),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &bob,
        Some(merge(serde_json::json!({}))),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_conflicted_merge_writes_nothing_until_every_conflict_is_resolved() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    checkin_json(&app, &alice, "main", "a.txt", "1\n2\n3\n", None).await;
    send(
        &app,
        "POST",
        &format!("{base}/branches"),
        &alice,
        Some(serde_json::json!({"name": "topic"})),
    )
    .await;
    checkin_json(&app, &alice, "topic", "a.txt", "1\ntopic\n3\n", Some(1)).await;
    checkin_json(&app, &alice, "main", "a.txt", "1\nmain\n3\n", Some(1)).await;
    let body = serde_json::json!({"source": "topic"});

    let r = send(
        &app,
        "POST",
        &format!("{base}/merge/preview"),
        &alice,
        Some(body.clone()),
    )
    .await;
    let preview: api::MergeReport = body_json(r).await;
    assert_eq!(preview.outcome, api::MergeOutcome::Conflicted);
    let conflict = &preview.conflicts[0];
    assert_eq!(
        (conflict.path.as_str(), conflict.kind),
        ("a.txt", api::MergeConflictKind::Content)
    );
    // Shared versions have no number: the sides are told apart by content.
    let sides = [&conflict.inputs.ours, &conflict.inputs.theirs].map(|s| s.as_ref().unwrap());
    assert_eq!([sides[0].revision, sides[1].revision], [None, None]);
    assert_ne!(sides[0].content, sides[1].content);

    let pull = serde_json::json!({"title": "Topic", "head": "topic"});
    let r = send(&app, "POST", &format!("{base}/pulls"), &alice, Some(pull)).await;
    let pull: serde_json::Value = body_json(r).await;
    assert_eq!(
        pull["conflicts"],
        serde_json::json!([{"path": "a.txt", "kind": "content", "mode": "shared"}])
    );

    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &alice,
        Some(body.clone()),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let err: api::ErrorBody = body_json(r).await;
    assert_eq!(err.code, "merge_conflict");
    assert!(err.message.contains("a.txt"), "{}", err.message);
    let r = send(&app, "GET", &format!("{base}/commits"), &alice, None).await;
    assert_eq!(body_json::<api::CommitPage>(r).await.commits.len(), 2);

    let resolved = put_blob(&app, "game", &alice, "1\nboth\n3\n").await;
    let r = send(
        &app,
        "POST",
        &format!("{base}/merge"),
        &alice,
        Some(serde_json::json!({"source": "topic",
            "resolutions": [{"path": "a.txt", "content": resolved}]})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let done: api::MergeReport = body_json(r).await;
    assert_eq!(done.outcome, api::MergeOutcome::Merge);
    let r = send(&app, "GET", &format!("{base}/verify"), &alice, None).await;
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_policy_change_returns_the_stranded_versions_and_a_merge_conflict_carries_the_conversion()
{
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    checkin_json(&app, &alice, "main", "Source/a.cpp", "base\n", None).await;
    let r = send(
        &app,
        "POST",
        &format!("{base}/branches"),
        &alice,
        Some(serde_json::json!({"name": "topic"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    checkin_json(&app, &alice, "topic", "Source/a.cpp", "topic\n", Some(1)).await;

    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Source/a.cpp\"]\n";
    let r = send(
        &app,
        "POST",
        &format!("{base}/policy/preview"),
        &alice,
        Some(serde_json::json!({"content": policy})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let preview: api::PolicyPreview = body_json(r).await;
    assert_eq!(preview.to_exclusive, ["Source/a.cpp"]);
    assert_eq!(preview.stranded.len(), 1);
    assert_eq!(
        (
            preview.stranded[0].branch.as_str(),
            preview.stranded[0].revision,
            preview.stranded[0].conversion
        ),
        ("topic", None, None)
    );

    let content = put_blob(&app, "game", &alice, policy).await;
    let r = send(
        &app,
        "POST",
        &format!("{base}/checkin"),
        &alice,
        Some(
            serde_json::json!({"path": ".pyn/pyn.toml", "content": content,
                                "message": "a.cpp is exclusive"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let rev: api::Revision = body_json(r).await;
    assert_eq!(rev.stranded.len(), 1);
    assert_eq!(rev.stranded[0].conversion, Some(1));
    assert_eq!(rev.stranded[0].branch_owner, "alice");

    let r = send(
        &app,
        "POST",
        &format!("{base}/merge/preview"),
        &alice,
        Some(serde_json::json!({"source": "topic", "target": "main"})),
    )
    .await;
    let report: api::MergeReport = body_json(r).await;
    assert_eq!(report.outcome, api::MergeOutcome::Conflicted);
    let note = report.conflicts[0].conversion.as_ref().unwrap();
    assert_eq!(
        (note.revision, note.policy_revision, note.diverged_revision),
        (1, Some(1), None)
    );

    let r = send(
        &app,
        "POST",
        &format!("{base}/checkout"),
        &alice,
        Some(serde_json::json!({"path": "Source/b.cpp", "branch": "topic"})),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "shared on the branch and on main"
    );
    let r = send(
        &app,
        "POST",
        &format!("{base}/checkout"),
        &alice,
        Some(serde_json::json!({"path": "Source/a.cpp", "branch": "nope", "base_revision": 3})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

async fn alice_with_a_ci_token() -> (AppState, axum::Router, String) {
    let st = state_with(false, RegistrationMode::Open).await;
    let app = router(st.clone());
    let sign_in = register_and_sign_in(&app, "alice").await;
    st.access
        .add_creator(&RepoId::new(REPO_ID), &UserId::new("alice"))
        .await
        .unwrap();
    let ci = st
        .access
        .token_for_tests(
            &UserId::new("alice"),
            &UserId::new("owner"),
            [
                pyn_core::Permission::Read,
                pyn_core::Permission::ManageUsers,
            ],
            vec![RepoId::new(REPO_ID)],
        )
        .await
        .unwrap();
    let _ = sign_in;
    (st, app, ci)
}

#[tokio::test]
async fn account_routes_refuse_a_token_narrower_than_the_owner() {
    let (_, app, ci) = alice_with_a_ci_token().await;
    let key =
        serde_json::json!({"key": include_str!("../../pyn-core/tests/fixtures/keys/ed1.pub")});
    let new_token = cred::token_body("more", [REPO], ["read"]);
    let password = serde_json::json!({"current": PASSWORD, "new": "another long password"});
    let calls = [
        ("POST", "/v1/keys", Some(key)),
        ("GET", "/v1/keys", None),
        ("DELETE", "/v1/keys/x", None),
        ("POST", "/v1/tokens", Some(new_token)),
        ("GET", "/v1/tokens", None),
        ("DELETE", "/v1/tokens/x", None),
        ("PUT", "/v1/me/password", Some(password)),
        ("GET", "/v1/me/identities", None),
        ("DELETE", "/v1/me/identities/x", None),
    ];
    for (method, uri, body) in calls {
        let r = app
            .clone()
            .oneshot(with_token(method, uri, &ci, body))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method} {uri}");
        let err: api::ErrorBody = body_json(r).await;
        assert_eq!(err.code, "forbidden", "{method} {uri}");
    }
    let r = app
        .clone()
        .oneshot(with_token("GET", "/v1/me", &ci, None))
        .await
        .unwrap();
    assert!(!body_json::<api::Account>(r).await.admin);
}

#[tokio::test]
async fn a_session_and_a_sign_in_token_still_manage_the_account() {
    let st = state_with(false, RegistrationMode::Open).await;
    let app = router(st.clone());
    let sign_in = register_and_sign_in(&app, "alice").await;
    st.access
        .add_creator(&RepoId::new(REPO_ID), &UserId::new("alice"))
        .await
        .unwrap();
    let (set, csrf, _) = web_sign_in(&app, None).await;
    let cookie = set
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("pyn_session=")
        .unwrap()
        .to_string();
    create_repo(&app, &sign_in, "one").await;
    let body = cred::token_body("ci", ["alice/one"], ["read"]);
    let r = app
        .clone()
        .oneshot(with_cookie(
            "POST",
            "/v1/tokens",
            &cookie,
            Some(&csrf),
            Some(body.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let made: api::CreatedToken = body_json(r).await;
    assert_eq!(
        status(
            &app,
            with_token(
                "POST",
                "/v1/keys",
                &sign_in,
                Some(serde_json::json!({
                    "key": include_str!("../../pyn-core/tests/fixtures/keys/ed1.pub")
                }))
            )
        )
        .await,
        StatusCode::OK
    );
    let r = app
        .clone()
        .oneshot(with_token("POST", "/v1/tokens", &made.token, Some(body)))
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::FORBIDDEN,
        "a narrow token mints nothing"
    );
}

#[tokio::test]
async fn a_password_change_ends_sign_in_tokens_and_keeps_created_ones() {
    let (_, app, ci) = alice_with_a_ci_token().await;
    let r = app
        .clone()
        .oneshot(anon(
            "POST",
            "/v1/login",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    let sign_in = body_json::<api::CreatedToken>(r).await.token;
    let change = serde_json::json!({"current": PASSWORD, "new": "another long password"});
    assert_eq!(
        status(
            &app,
            with_token("PUT", "/v1/me/password", &sign_in, Some(change))
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(&app, with_token("GET", "/v1/me", &sign_in, None)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&app, with_token("GET", "/v1/me", &ci, None)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn only_a_full_scope_credential_acts_as_a_server_admin() {
    let st = state(false).await;
    let admin = admin_token(&st).await;
    let limited = st
        .access
        .token_for_tests(
            &UserId::new("root"),
            &UserId::new("owner"),
            [pyn_core::Permission::ManageUsers],
            vec![RepoId::new(REPO_ID)],
        )
        .await
        .unwrap();
    let app = router(st);
    let is_admin = |token: String| {
        let app = app.clone();
        async move {
            let r = app
                .oneshot(with_token("GET", "/v1/me", &token, None))
                .await
                .unwrap();
            body_json::<api::Account>(r).await.admin
        }
    };
    assert!(is_admin(admin).await);
    assert!(!is_admin(limited).await);
}

async fn registered_alice(app: &axum::Router) {
    app.clone()
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
}

async fn as_browser(app: &axum::Router, uri: &str, cookies: &[&str]) -> StatusCode {
    let mut req = Request::get(uri);
    for cookie in cookies {
        req = req.header("cookie", *cookie);
    }
    status(app, req.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn the_session_cookie_is_secure_and_host_bound_when_the_public_url_is_https() {
    let app = router(state_at(false, RegistrationMode::Open, Some("https://pyn.example")).await);
    registered_alice(&app).await;
    let (set, _, _) = web_sign_in(&app, None).await;
    for part in ["; Secure", "; Path=/;"] {
        assert!(set.contains(part), "{set}");
    }
    assert!(!set.contains("Domain"), "{set}");
    let pair = set.split(';').next().unwrap();
    let value = pair.strip_prefix("__Host-pyn_session=").unwrap();
    assert_eq!(as_browser(&app, "/v1/me", &[pair]).await, StatusCode::OK);

    // A plain cookie, which another host can set, is not a session, and does not displace the real one.
    let plain = format!("pyn_session={value}");
    assert_eq!(
        as_browser(&app, "/v1/me", &[&plain]).await,
        StatusCode::UNAUTHORIZED
    );
    let planted = format!("pyn_session=planted; {pair}");
    assert_eq!(
        as_browser(&app, "/v1/me", &[&planted]).await,
        StatusCode::OK
    );
    for twice in [
        format!("{pair}; {pair}"),
        format!("__Host-pyn_access_session=a; {pair}; __Host-pyn_access_session=b"),
    ] {
        assert_eq!(
            as_browser(&app, "/v1/me", &[&twice]).await,
            StatusCode::UNAUTHORIZED,
            "{twice}"
        );
    }
}

#[tokio::test]
async fn a_request_with_two_session_cookies_is_refused() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let (cookie, _) = cookie_of(&app).await;
    let own = format!("pyn_session={cookie}");
    assert_eq!(as_browser(&app, "/v1/me", &[&own]).await, StatusCode::OK);
    let both = format!("pyn_session=planted; {own}");
    for cookies in [&[both.as_str()][..], &["pyn_session=planted", own.as_str()]] {
        for uri in ["/v1/me", "/v1/session"] {
            assert_eq!(
                as_browser(&app, uri, cookies).await,
                StatusCode::UNAUTHORIZED,
                "{uri} {cookies:?}"
            );
        }
    }
}

#[tokio::test]
async fn the_session_cookie_is_not_secure_for_an_http_public_url_without_a_forwarded_scheme() {
    let app = router(state_at(false, RegistrationMode::Open, Some("http://127.0.0.1:7878")).await);
    registered_alice(&app).await;
    let (set, _, _) = web_sign_in(&app, None).await;
    assert!(!set.contains("Secure"), "{set}");
    let (set, _, _) = web_sign_in(&app, Some("https")).await;
    assert!(set.contains("; Secure"), "{set}");
}

#[tokio::test]
async fn a_forwarded_scheme_from_an_untrusted_peer_is_ignored() {
    let app = router(state_at(false, RegistrationMode::Open, Some("http://127.0.0.1:7878")).await);
    registered_alice(&app).await;
    let mut req = anon(
        "POST",
        "/v1/session",
        serde_json::json!({"username": "alice", "password": PASSWORD}),
    );
    req.headers_mut()
        .insert("x-forwarded-proto", "https".parse().unwrap());
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [192, 0, 2, 1],
            4000,
        ))));
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let set = res.headers()["set-cookie"].to_str().unwrap();
    assert!(!set.contains("Secure"), "{set}");
}

#[tokio::test]
async fn a_non_bearer_authorization_header_does_not_skip_the_csrf_check() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    registered_alice(&app).await;
    let (set, csrf, _) = web_sign_in(&app, None).await;
    let cookie = set
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("pyn_session=")
        .unwrap()
        .to_string();
    let body = || Some(serde_json::json!({"title": "laptop", "key": "ssh-ed25519 bad"}));
    for value in ["Basic YTpi", "Digest x"] {
        let mut req = with_cookie("POST", "/v1/keys", &cookie, None, body());
        req.headers_mut()
            .insert("authorization", value.parse().unwrap());
        assert_eq!(status(&app, req).await, StatusCode::FORBIDDEN, "{value}");
    }
    let mut req = with_cookie("POST", "/v1/keys", &cookie, Some(&csrf), body());
    req.headers_mut()
        .insert("authorization", "Basic YTpi".parse().unwrap());
    assert_ne!(status(&app, req).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_dev_header_skips_the_csrf_check_only_when_dev_auth_is_on() {
    let off = router(state_with(false, RegistrationMode::Open).await);
    registered_alice(&off).await;
    let (set, _, _) = web_sign_in(&off, None).await;
    let cookie = set
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("pyn_session=")
        .unwrap()
        .to_string();
    let body = || Some(serde_json::json!({"title": "laptop", "key": "ssh-ed25519 bad"}));
    let mut req = with_cookie("POST", "/v1/keys", &cookie, None, body());
    req.headers_mut()
        .insert(api::DEV_USER_HEADER, "alice".parse().unwrap());
    assert_eq!(status(&off, req).await, StatusCode::FORBIDDEN);

    let on = router(state_with(true, RegistrationMode::Open).await);
    let mut req = with_cookie("POST", "/v1/keys", &cookie, None, body());
    req.headers_mut()
        .insert(api::DEV_USER_HEADER, "alice".parse().unwrap());
    assert_ne!(status(&on, req).await, StatusCode::FORBIDDEN);
}

async fn cookie_of(app: &axum::Router) -> (String, String) {
    registered_alice(app).await;
    let (set, csrf, _) = web_sign_in(app, None).await;
    let cookie = set
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("pyn_session=")
        .unwrap()
        .to_string();
    (cookie, csrf)
}

async fn status_and_code(app: &axum::Router, req: Request<Body>) -> (StatusCode, String) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let err: api::ErrorBody = body_json(res).await;
    (status, err.code)
}

fn sign_in_with(origin: Option<(&str, &str)>) -> Request<Body> {
    let mut req = anon(
        "POST",
        "/v1/session",
        serde_json::json!({"username": "alice", "password": PASSWORD}),
    );
    if let Some((name, value)) = origin {
        req.headers_mut().insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    req
}

#[tokio::test]
async fn a_cookie_write_needs_an_allowed_origin() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let (cookie, csrf) = cookie_of(&app).await;
    let pw = || {
        Some(
            serde_json::json!({"current_password": PASSWORD, "new_password": "another-password-1"}),
        )
    };
    let write = |origin: Option<(&str, &str)>| {
        let mut req = with_cookie("PUT", "/v1/me/password", &cookie, Some(&csrf), pw());
        req.headers_mut().remove("origin");
        if let Some((name, value)) = origin {
            req.headers_mut().insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        req
    };
    for foreign in [
        Some(("origin", "https://evil.example")),
        Some(("origin", "http://localhost:5174")),
        Some(("origin", "null")),
        Some(("referer", "https://evil.example/page")),
        None,
    ] {
        let (status, code) = status_and_code(&app, write(foreign)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{foreign:?}");
        assert_eq!(code, "origin_not_allowed", "{foreign:?}");
    }
    let same_origin = [
        ("origin", "http://localhost:5173"),
        ("origin", "HTTP://LOCALHOST:5173"),
        ("referer", "http://localhost:5173/settings?x=1"),
    ];
    for ok in same_origin {
        assert_ne!(
            status(&app, write(Some(ok))).await,
            StatusCode::FORBIDDEN,
            "{ok:?}"
        );
    }
}

#[tokio::test]
async fn the_origin_check_comes_before_the_csrf_check_and_spares_reads() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let (cookie, _) = cookie_of(&app).await;
    let mut req = with_cookie("POST", "/v1/keys", &cookie, None, None);
    req.headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    assert_eq!(status_and_code(&app, req).await.1, "origin_not_allowed");
    let mut req = with_cookie("GET", "/v1/me", &cookie, None, None);
    req.headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    assert_eq!(status(&app, req).await, StatusCode::OK);
}

#[tokio::test]
async fn bearer_and_headerless_non_cookie_writes_skip_the_origin_check() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let (cookie, _) = cookie_of(&app).await;
    let body = Some(serde_json::json!({"title": "laptop", "key": "ssh-ed25519 bad"}));
    let mut req = with_cookie("POST", "/v1/keys", &cookie, None, body);
    req.headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    req.headers_mut()
        .insert("authorization", "Bearer not-a-real-token".parse().unwrap());
    assert_eq!(status(&app, req).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn sign_in_refuses_a_foreign_origin_and_accepts_the_allowed_or_a_headerless_one() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    registered_alice(&app).await;
    for foreign in [
        ("origin", "https://evil.example"),
        ("origin", "null"),
        ("referer", "https://evil.example/login"),
    ] {
        let (status, code) = status_and_code(&app, sign_in_with(Some(foreign))).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::FORBIDDEN, "origin_not_allowed"),
            "{foreign:?}"
        );
    }
    for ok in [
        Some(("origin", "http://localhost:5173")),
        Some(("referer", "http://localhost:5173/login")),
        None,
    ] {
        assert_eq!(
            status(&app, sign_in_with(ok)).await,
            StatusCode::OK,
            "{ok:?}"
        );
    }
}

#[tokio::test]
async fn configured_allowed_origins_and_the_recorded_public_url_are_accepted() {
    let st = state_full(
        false,
        RegistrationMode::Open,
        Some("https://pyn.example"),
        vec!["http://127.0.0.1:5173".into()],
    )
    .await;
    let app = router(st);
    registered_alice(&app).await;
    for ok in [
        "https://pyn.example",
        "https://PYN.example:443",
        "http://127.0.0.1:5173",
    ] {
        let res = app
            .clone()
            .oneshot(sign_in_with(Some(("origin", ok))))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{ok}");
    }
    for bad in [
        "http://pyn.example",
        "http://localhost:5173",
        "https://pyn.example:8443",
    ] {
        let res = app
            .clone()
            .oneshot(sign_in_with(Some(("origin", bad))))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{bad}");
    }
}

#[test]
fn a_non_https_public_url_on_a_reachable_address_warns_about_cookies() {
    let warns = |addr, url| pyn_server::insecure_cookie_warning(addr, url).is_some();
    assert!(warns("0.0.0.0:7878", "http://pyn.example"));
    assert!(warns("192.0.2.5:7878", "http://192.0.2.5:7878"));
    assert!(!warns("127.0.0.1:7878", "http://127.0.0.1:7878"));
    assert!(!warns("[::1]:7878", "http://[::1]:7878"));
    assert!(!warns("localhost:7878", "http://localhost:7878"));
    assert!(!warns("0.0.0.0:7878", "https://pyn.example"));
}

#[test]
fn the_setup_hint_points_at_the_public_url_and_the_cli() {
    assert_eq!(
        pyn_server::setup_hint(Some("https://pyn.example.com/")),
        "finish setup in the browser at https://pyn.example.com, or run: pyn setup <username>"
    );
    assert_eq!(
        pyn_server::setup_hint(None),
        "finish setup with the CLI: pyn setup <username>"
    );
}

async fn put_chunk_in(app: &axum::Router, repo: &str, token: &str, bytes: &[u8]) -> String {
    let req = Request::put(format!("/v1/repos/alice/{repo}/objects/chunk"))
        .cred(&Cred::bearer(token))
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    body_json::<api::PutObjectResponse>(r).await.content
}

async fn missing_in(app: &axum::Router, repo: &str, token: &str, ids: &[&str]) -> Vec<String> {
    let r = send(
        app,
        "POST",
        &format!("/v1/repos/alice/{repo}/objects/missing"),
        token,
        Some(serde_json::json!({"hashes": ids})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    body_json::<api::MissingObjectsResponse>(r).await.missing
}

#[tokio::test]
async fn uploads_are_scoped_to_the_repository_that_received_them() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    create_repo(&app, &alice, "other").await;
    let checkin = |repo: &'static str, content: String| {
        let app = app.clone();
        let alice = alice.clone();
        async move {
            send(
                &app,
                "POST",
                &format!("/v1/repos/alice/{repo}/checkin"),
                &alice,
                Some(serde_json::json!({
                    "path": "Source/a.txt", "content": content, "base_revision": null, "message": "m"
                })),
            )
            .await
        }
    };
    let id = put_blob(&app, "game", &alice, "same bytes").await;
    let ghost = "0".repeat(64);

    assert!(missing_in(&app, "game", &alice, &[&id]).await.is_empty());
    assert_eq!(
        missing_in(&app, "other", &alice, &[&id, &ghost]).await,
        [id.clone(), ghost],
        "an id the store holds is reported like one it does not"
    );
    let r = checkin("other", id.clone()).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "object_missing");

    assert_eq!(put_blob(&app, "other", &alice, "same bytes").await, id);
    assert!(missing_in(&app, "other", &alice, &[&id]).await.is_empty());
    assert_eq!(checkin("other", id.clone()).await.status(), StatusCode::OK);
    assert_eq!(checkin("game", id).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn assembling_needs_chunks_uploaded_to_the_same_repository() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    create_repo(&app, &alice, "other").await;
    let parts = [
        put_chunk_in(&app, "game", &alice, b"first ").await,
        put_chunk_in(&app, "game", &alice, b"second").await,
    ];
    let assemble = |repo: &'static str| {
        let (app, alice, parts) = (app.clone(), alice.clone(), parts.clone());
        async move {
            send(
                &app,
                "POST",
                &format!("/v1/repos/alice/{repo}/objects/assemble"),
                &alice,
                Some(serde_json::json!({"chunks": parts})),
            )
            .await
        }
    };
    let r = assemble("other").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "object_missing");

    let again = [
        put_chunk_in(&app, "other", &alice, b"first ").await,
        put_chunk_in(&app, "other", &alice, b"second").await,
    ];
    assert_eq!(again, parts);
    assert_eq!(assemble("other").await.status(), StatusCode::OK);
    assert_eq!(assemble("game").await.status(), StatusCode::OK);
}

#[tokio::test]
async fn assembling_an_empty_chunk_list_is_refused() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    create_repo(&app, &alice, "game").await;
    let r = send(
        &app,
        "POST",
        "/v1/repos/alice/game/objects/assemble",
        &alice,
        Some(serde_json::json!({"chunks": []})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json::<api::ErrorBody>(r).await.code, "invalid_request");
}

#[tokio::test]
async fn capabilities_say_the_server_takes_pushed_commits() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let r = app
        .oneshot(
            Request::get("/v1/capabilities")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(body_json::<api::ServerCapabilities>(r).await.local_commits);
}

#[tokio::test]
async fn capabilities_report_the_server_version_and_revision() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let r = app
        .oneshot(
            Request::get("/v1/capabilities")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let c = body_json::<api::ServerCapabilities>(r).await;
    assert_eq!(c.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        c.revision.as_deref(),
        option_env!("PYN_REVISION").filter(|r| !r.is_empty())
    );
}

#[tokio::test]
async fn staying_signed_in_lengthens_the_session_and_its_cookie() {
    let st = state_with(false, RegistrationMode::Open).await;
    let app = router(st);
    app.clone()
        .oneshot(anon(
            "POST",
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
        ))
        .await
        .unwrap();
    let sign_in = |extra: serde_json::Value| {
        let mut body = serde_json::json!({"username": "alice", "password": PASSWORD});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let app = app.clone();
        async move {
            let res = app
                .oneshot(anon("POST", "/v1/session", body))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let set = res.headers()["set-cookie"].to_str().unwrap().to_string();
            let info: api::SessionInfo = body_json(res).await;
            (set, info)
        }
    };
    let days = |secs: i64| secs / 86_400;
    let max_age = |set: &str| -> i64 {
        set.split("Max-Age=")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    let left =
        |info: &api::SessionInfo| days((info.expires_at - chrono::Utc::now()).num_seconds() + 60);

    for extra in [
        serde_json::json!({}),
        serde_json::json!({"remember": false}),
    ] {
        let (set, info) = sign_in(extra).await;
        assert_eq!(max_age(&set), 30 * 86_400, "{set}");
        assert_eq!(left(&info), 30);
    }
    let (set, info) = sign_in(serde_json::json!({"remember": true})).await;
    assert_eq!(max_age(&set), 90 * 86_400, "{set}");
    assert_eq!(left(&info), 90);
}

/// Follows `next_after` or `next_before` from `uri` in pages of `limit`, returning each page's `key` values.
async fn pages(
    app: &axum::Router,
    token: &str,
    uri: &str,
    limit: usize,
    items: &str,
    key: impl Fn(&serde_json::Value) -> String,
) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut cursor: Option<(String, String)> = None;
    let sep = if uri.contains('?') { '&' } else { '?' };
    loop {
        let mut at = format!("{uri}{sep}limit={limit}");
        if let Some((name, value)) = &cursor {
            at.push_str(&format!("&{name}={value}"));
        }
        let r = send(app, "GET", &at, token, None).await;
        assert_eq!(r.status(), StatusCode::OK, "{at}");
        let page: serde_json::Value = body_json(r).await;
        out.push(page[items].as_array().unwrap().iter().map(&key).collect());
        cursor = ["next_after", "next_before"].into_iter().find_map(|k| {
            let next = page.get(k)?.as_str()?;
            Some((k.trim_start_matches("next_").to_string(), next.to_string()))
        });
        if cursor.is_none() {
            return out;
        }
    }
}

#[tokio::test]
async fn paged_lists_follow_their_cursor_to_the_end_and_filter_before_the_cut() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    for name in ["game", "art", "tools"] {
        let body =
            serde_json::json!({"name": name, "visibility": "public", "starter_policy": false});
        let r = send(&app, "POST", "/v1/repos", &alice, Some(body)).await;
        assert_eq!(r.status(), StatusCode::CREATED);
    }
    let base = "/v1/repos/alice/game";
    let one = put_blob(&app, "game", &alice, "one").await;
    let body = serde_json::json!({"path": "a.txt", "content": one, "message": "m"});
    assert_eq!(
        send(&app, "POST", &format!("{base}/checkin"), &alice, Some(body))
            .await
            .status(),
        StatusCode::OK
    );
    for name in ["topic", "Zed", "fix"] {
        let r = send(
            &app,
            "POST",
            &format!("{base}/branches"),
            &alice,
            Some(serde_json::json!({"name": name})),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    send(
        &app,
        "PUT",
        &format!("{base}/members/bob"),
        &alice,
        Some(serde_json::json!({"role": "writer"})),
    )
    .await;
    for (who, path) in [
        (&bob, "Content/b.bin"),
        (&alice, "Content/a.bin"),
        (&alice, "Content/c.bin"),
    ] {
        let r = send(
            &app,
            "POST",
            &format!("{base}/checkout"),
            who,
            Some(serde_json::json!({"path": path})),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK, "{path}");
    }
    for repo in ["tools", "game", "art"] {
        for (what, body) in [
            ("star", None),
            ("watch", Some(serde_json::json!({"level": "all"}))),
        ] {
            let r = send(
                &app,
                "PUT",
                &format!("/v1/repos/alice/{repo}/{what}"),
                &alice,
                body,
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK, "{what} {repo}");
        }
    }
    for name in ["fork-b", "fork-a"] {
        let r = send(
            &app,
            "POST",
            &format!("{base}/forks"),
            &bob,
            Some(serde_json::json!({"name": name})),
        )
        .await;
        assert_eq!(r.status(), StatusCode::CREATED, "{name}");
    }

    let name = |v: &serde_json::Value| v["name"].as_str().unwrap().to_string();
    let path = |v: &serde_json::Value| v["path"].as_str().unwrap().to_string();
    let address = |v: &serde_json::Value| format!("{}/{}", v["owner"].as_str().unwrap(), name(v));
    let nested = |v: &serde_json::Value| address(&v["repo"]);
    assert_eq!(
        pages(
            &app,
            &alice,
            &format!("{base}/branches"),
            2,
            "branches",
            name
        )
        .await,
        [vec!["main", "Zed"], vec!["fix", "topic"]]
    );
    assert_eq!(
        pages(
            &app,
            &bob,
            &format!("{base}/branches?filter=yours"),
            1,
            "branches",
            name
        )
        .await,
        [Vec::<String>::new()],
        "a filter applies before the cut, so an empty view is one empty page"
    );
    assert_eq!(
        pages(&app, &alice, &format!("{base}/locks"), 2, "locks", path).await,
        [
            vec!["Content/a.bin", "Content/b.bin"],
            vec!["Content/c.bin"]
        ]
    );
    assert_eq!(
        pages(
            &app,
            &alice,
            &format!("{base}/locks?filter=mine"),
            1,
            "locks",
            path
        )
        .await,
        [vec!["Content/a.bin"], vec!["Content/c.bin"]]
    );
    let r = app
        .clone()
        .oneshot(anonymous_get(&format!("{base}/locks?filter=mine")))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(
        body_json::<api::LockPage>(r).await.locks.is_empty(),
        "nothing is mine without a sign-in"
    );
    assert_eq!(
        pages(
            &app,
            &alice,
            &format!("{base}/locks?filter=expiring"),
            5,
            "locks",
            path
        )
        .await,
        [Vec::<String>::new()],
        "a fresh lease is not expiring"
    );
    assert_eq!(
        pages(&app, &alice, "/v1/me/locks", 1, "locks", |v| format!(
            "{}/{}",
            address(v),
            path(v)
        ))
        .await,
        [
            vec!["alice/game/Content/a.bin"],
            vec!["alice/game/Content/c.bin"]
        ]
    );
    assert_eq!(
        pages(&app, &alice, "/v1/repos", 2, "repos", address).await,
        [vec!["alice/art", "alice/game"], vec!["alice/tools"]]
    );
    assert_eq!(
        pages(&app, &bob, "/v1/repos", 1, "repos", address).await,
        [vec!["alice/game"], vec!["bob/fork-a"], vec!["bob/fork-b"]]
    );
    assert_eq!(
        pages(&app, &alice, &format!("{base}/forks"), 1, "repos", address).await,
        [vec!["bob/fork-a"], vec!["bob/fork-b"]]
    );
    assert_eq!(
        pages(
            &app,
            &alice,
            &format!("{base}/members"),
            1,
            "members",
            |v| v["user"].as_str().unwrap().to_string()
        )
        .await,
        [vec!["alice"], vec!["bob"]]
    );
    assert_eq!(
        pages(&app, &alice, "/v1/users/alice/starred", 2, "repos", nested).await,
        [vec!["alice/art", "alice/game"], vec!["alice/tools"]],
        "newest star first"
    );
    assert_eq!(
        pages(&app, &alice, "/v1/me/watching", 2, "repos", nested).await,
        [vec!["alice/art", "alice/game"], vec!["alice/tools"]],
        "newest change first"
    );

    for bad in [
        "/v1/repos?after=noslash",
        "/v1/me/locks?after=alice/game",
        "/v1/users/alice/starred?before=yesterday",
        "/v1/me/watching?before=2026-11-30T00:00:00Z",
        "/v1/repos/alice/game/forks?after=noslash",
        "/v1/repos/alice/game/locks?filter=old",
        "/v1/repos/alice/game/locks?path=/abs",
    ] {
        let r = send(&app, "GET", bad, &alice, None).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn a_repository_list_filters_by_q_and_pages_through_the_filter() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    for name in ["game", "gamekit", "art"] {
        create_repo(&app, &alice, name).await;
    }
    let key = |v: &serde_json::Value| v["name"].as_str().unwrap().to_string();
    assert_eq!(
        pages(&app, &alice, "/v1/repos?q=GAME", 1, "repos", key).await,
        [vec!["game"], vec!["gamekit"]],
        "case-insensitive filter, second page by `after`"
    );
    let r = send(&app, "GET", "/v1/repos?q=zzz", &alice, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let page: serde_json::Value = body_json(r).await;
    assert!(page["repos"].as_array().unwrap().is_empty());
    let cases = [
        (
            "/v1/repos?owner=alice&include=public&q=game".to_string(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/repos?owner=alice&include=public&q=".to_string(),
            StatusCode::OK,
        ),
        (
            "/v1/repos?owner=alice&include=public&q=%20".to_string(),
            StatusCode::OK,
        ),
        (
            format!("/v1/repos?q={}", "a".repeat(65)),
            StatusCode::BAD_REQUEST,
        ),
        (format!("/v1/repos?q={}", "a".repeat(64)), StatusCode::OK),
    ];
    for (uri, want) in cases {
        let r = send(&app, "GET", &uri, &alice, None).await;
        assert_eq!(r.status(), want, "{uri}");
    }
}

#[tokio::test]
async fn a_lock_list_narrows_to_one_path_and_summaries_count_without_the_list() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    let alice = register_and_sign_in(&app, "alice").await;
    let bob = register_and_sign_in(&app, "bob").await;
    create_repo(&app, &alice, "game").await;
    let base = "/v1/repos/alice/game";
    let r = send(
        &app,
        "PUT",
        &format!("{base}/members/bob"),
        &alice,
        Some(serde_json::json!({"role": "writer"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    for (who, path) in [
        (&bob, "Content/b.bin"),
        (&alice, "Content/a.bin"),
        (&alice, "Content/c.bin"),
    ] {
        let r = send(
            &app,
            "POST",
            &format!("{base}/checkout"),
            who,
            Some(serde_json::json!({"path": path})),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK, "{path}");
    }
    let page = |uri: String, who: String| {
        let app = app.clone();
        async move {
            let r = send(&app, "GET", &uri, &who, None).await;
            assert_eq!(r.status(), StatusCode::OK, "{uri}");
            body_json::<api::LockPage>(r).await
        }
    };

    let one = page(format!("{base}/locks?path=Content/b.bin"), alice.clone()).await;
    assert_eq!(one.next_after, None);
    assert_eq!(
        one.locks
            .iter()
            .map(|l| (l.path.as_str(), l.owner.as_deref()))
            .collect::<Vec<_>>(),
        [("Content/b.bin", Some("bob"))]
    );
    for uri in [
        format!("{base}/locks?path=Content/none.bin"),
        format!("{base}/locks?path=Content/b.bin&filter=mine"),
        format!("{base}/locks?filter=stale"),
    ] {
        assert!(
            page(uri.clone(), alice.clone()).await.locks.is_empty(),
            "{uri}"
        );
    }

    let r = send(&app, "GET", &format!("{base}/locks/summary"), &bob, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body_json::<api::RepoLockSummary>(r).await.live, 3);
    let r = send(&app, "GET", "/v1/me/locks/summary", &alice, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let mine: api::MyLockSummary = body_json(r).await;
    assert_eq!(
        mine,
        api::MyLockSummary {
            held: 2,
            expiring_within_hour: 0,
            expiring_soon: 0,
            expiring_lead_minutes: 30,
        }
    );
    let r = app
        .clone()
        .oneshot(anonymous_get("/v1/me/locks/summary"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn writes_name_a_base_commit_and_files_list_their_content() {
    let app = app().await;
    let one = put_text(&app, "one").await;
    let two = put_text(&app, "two").await;
    let post = async |route: &str, body: serde_json::Value| {
        let uri = format!("/v1/repos/owner/game/{route}");
        let r = app.clone().oneshot(json_post(&uri, "bob", body)).await;
        let r = r.unwrap();
        let status = r.status();
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        )
    };
    let checkin = |content: &str, base: serde_json::Value| serde_json::json!({"path": "a.txt", "content": content, "base_commit": base, "message": "m"});
    let (status, first) = post("checkin", checkin(&one, serde_json::Value::Null)).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let base = first["commit"].clone();
    let (status, second) = post("checkin", checkin(&two, base.clone())).await;
    assert_eq!(status, StatusCode::OK, "{second}");

    let entry = serde_json::json!({"path": "a.txt", "content": one, "base_commit": base});
    let stale = serde_json::json!({"entries": [entry], "message": "m"});
    let (status, err) = post("changesets", stale).await;
    assert_eq!(
        (status, &err["code"]),
        (StatusCode::CONFLICT, &"stale_base".into())
    );

    let (_, listed) = get_as(&app, "/v1/repos/owner/game/files", "bob").await;
    let listed: api::FilePage = serde_json::from_slice(&listed).unwrap();
    assert_eq!(listed.entries[0].content.as_deref(), Some(two.as_str()));

    let deletion = serde_json::json!({"path": "a.txt", "base_commit": second["commit"]});
    let gone = serde_json::json!({"entries": [], "deletions": [deletion], "message": "m"});
    let (status, body) = post("changesets", gone).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn every_response_is_closed_to_other_sites_errors_included() {
    let app = router(state_with(false, RegistrationMode::Open).await);
    for uri in [
        "/healthz",
        "/v1/me",
        "/v1/repos/nobody/nothing/content?path=a",
        "/v1/users/nobody/avatar",
        "/no/such/route",
    ] {
        let r = app.clone().oneshot(anonymous_get(uri)).await.unwrap();
        let h = r.headers();
        assert_eq!(h["cross-origin-resource-policy"], "same-origin", "{uri}");
        assert_eq!(h["x-content-type-options"], "nosniff", "{uri}");
        assert_eq!(
            h["content-security-policy"], "frame-ancestors 'none'",
            "{uri}"
        );
    }
}
