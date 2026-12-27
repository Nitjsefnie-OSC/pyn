//! The verified state of signed commits on the commit, history and tree responses (#1427).
use crate::cred;
use cred::{Cred, WithCred};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use http_body_util::BodyExt;
use pyn_core::commit_record::{TreeChange, tree_of};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AccessStore, AuthProvider, Credential, FileMode, Identity,
    ObjectId, REPO_ALGORITHM, RegistrationMode, RepoPath, Repositories, Rules, SystemClock, UserId,
};
use pyn_object::{Algorithm, Kind, Signature, hash_object};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use serde_json::json;
use ssh_key::private::Ed25519Keypair;
use ssh_key::{HashAlg, LineEnding, PrivateKey};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

struct World {
    app: Router,
    access: Arc<AccessService>,
    store: Arc<MemoryAccessStore>,
    alice: String,
}

async fn world() -> World {
    let clock = Arc::new(SystemClock);
    let objects = Arc::new(pyn_core::ChunkedBackend::new(Arc::new(
        MemoryObjectStore::new(),
    )));
    let audit = Arc::new(MemoryAuditStore::new());
    let meta = Arc::new(MemoryMetadataStore::new());
    let store = Arc::new(MemoryAccessStore::new());
    let access = Arc::new(
        AccessService::new(
            store.clone(),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            access_mode: pyn_core::AccessMode::Public,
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
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    ));
    let app = router(AppState {
        repos,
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
    let body = json!({"username": "alice", "password": PASSWORD});
    let mut alice = String::new();
    for uri in ["/v1/register", "/v1/login"] {
        let req = Request::post(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        if uri == "/v1/login" {
            alice = serde_json::from_slice::<api::CreatedToken>(&bytes)
                .unwrap()
                .token;
        }
    }
    let w = World {
        app,
        access,
        store,
        alice,
    };
    let r = send(
        &w,
        "POST",
        "/v1/repos",
        Some(json!({"starter_policy": false, "name": "game"})),
    )
    .await;
    assert_eq!(r.0, StatusCode::CREATED);
    w
}

async fn send(
    w: &World,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, Vec<u8>) {
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .cred(&Cred::bearer(&w.alice));
    let req = match body {
        Some(j) => b
            .header("content-type", "application/json")
            .body(Body::from(j.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    let status = r.status();
    (
        status,
        r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
}

async fn get<T: serde::de::DeserializeOwned>(w: &World, uri: &str) -> T {
    let (status, body) = send(w, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

fn key() -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))
}

/// Pushes one commit adding `path`, signed by `key()` when `sign`; returns its id.
async fn push(w: &World, path: &str, parent: Option<&str>, sign: bool) -> String {
    let req = Request::put("/v1/repos/alice/game/objects")
        .cred(&Cred::bearer(&w.alice))
        .body(Body::from(path.to_string()))
        .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let content = serde_json::from_slice::<api::PutObjectResponse>(&bytes)
        .unwrap()
        .content;
    let mut files = vec![(path.to_string(), content)];
    if let Some(p) = parent {
        let c: api::Commit = get(w, &format!("/v1/repos/alice/game/commits/{p}")).await;
        let snap: api::SnapshotPage =
            get(w, &format!("/v1/repos/alice/game/snapshot?commit={}", c.id)).await;
        files.extend(snap.entries.into_iter().map(|e| (e.path, e.content)));
    }
    let tree = tree_of(
        files
            .iter()
            .map(|(p, id)| TreeChange {
                path: RepoPath::from_stored(p).unwrap(),
                mode: FileMode::Regular,
                id: ObjectId::from_hex(REPO_ALGORITHM, id).unwrap(),
                removed: false,
            })
            .collect(),
    )
    .unwrap();
    let who = Signature {
        name: b"alice".to_vec(),
        email: b"alice@example.org".to_vec(),
        time: 1_790_000_000 + files.len() as i64,
        offset_minutes: 0,
    };
    let mut commit = pyn_object::Commit {
        tree: tree.root,
        parents: parent
            .map(|p| ObjectId::from_hex(REPO_ALGORITHM, p).unwrap())
            .into_iter()
            .collect(),
        author: who.clone(),
        committer: who,
        extra_headers: vec![],
        message: format!("add {path}\n").into_bytes(),
    };
    if sign {
        let payload = commit.encode(Algorithm::Sha256).unwrap();
        let sig = key().sign("git", HashAlg::Sha512, &payload).unwrap();
        let pem = sig.to_pem(LineEnding::LF).unwrap();
        commit.extra_headers.push((
            b"gpgsig-sha256".to_vec(),
            pem.trim_end().as_bytes().to_vec(),
        ));
    }
    let raw = commit.encode(Algorithm::Sha256).unwrap();
    let id = hash_object(Algorithm::Sha256, Kind::Commit, &raw).unwrap();
    let object =
        |id: &ObjectId, body: &[u8]| json!({"id": id.to_hex(), "data": STANDARD.encode(body)});
    let body = json!({
        "commits": [object(&id, &raw)],
        "trees": tree.trees.iter().map(|(id, body)| object(id, body)).collect::<Vec<_>>(),
    });
    let (status, reply) = send(w, "POST", "/v1/repos/alice/game/push", Some(body)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&reply)
    );
    id.to_hex()
}

fn state(
    v: &Option<api::SignatureVerification>,
) -> (api::VerificationState, Option<api::UnverifiedReason>) {
    let v = v.as_ref().expect("a verification");
    (v.state, v.reason)
}

#[tokio::test]
async fn history_commits_and_the_tree_carry_the_verified_state() {
    let w = world().await;
    let unsigned = push(&w, "a.txt", None, false).await;
    let signed = push(&w, "b.txt", Some(&unsigned), true).await;

    let page: api::CommitPage = get(&w, "/v1/repos/alice/game/commits").await;
    let by_id = |id: &str| page.commits.iter().find(|c| c.id == id).unwrap().clone();
    assert_eq!(
        state(&by_id(&unsigned).verification),
        (api::VerificationState::Unsigned, None)
    );
    assert_eq!(
        state(&by_id(&signed).verification),
        (
            api::VerificationState::Unverified,
            Some(api::UnverifiedReason::UnknownKey)
        ),
        "the key is not registered yet"
    );

    let alice = UserId::new("alice");
    let now = Utc::now();
    w.store
        .add_email(&alice, "alice@example.org", now)
        .await
        .unwrap();
    assert!(
        w.store
            .confirm_added_email(&alice, "alice@example.org", now)
            .await
            .unwrap()
    );
    let session = Identity {
        user: alice.clone(),
        credential: Credential::Session,
    };
    w.access
        .add_ssh_key(&session, None, &key().public_key().to_openssh().unwrap())
        .await
        .unwrap();
    let fingerprint = key().public_key().fingerprint(HashAlg::Sha256).to_string();

    let one: api::Commit = get(&w, &format!("/v1/repos/alice/game/commits/{signed}")).await;
    let v = one.verification.clone().unwrap();
    assert_eq!(
        (v.state, v.signer.as_deref(), v.key_fingerprint.as_deref()),
        (
            api::VerificationState::Verified,
            Some("alice"),
            Some(fingerprint.as_str())
        )
    );
    assert!(
        one.revisions
            .iter()
            .all(|r| r.verification.as_ref() == Some(&v))
    );

    let history: api::HistoryPage = get(&w, "/v1/repos/alice/game/history").await;
    for r in &history.revisions {
        let want = if r.commit == signed {
            api::VerificationState::Verified
        } else {
            api::VerificationState::Unsigned
        };
        assert_eq!(state(&r.verification).0, want, "{}", r.path);
    }
    let file: api::HistoryPage = get(&w, "/v1/repos/alice/game/history?path=b.txt").await;
    assert_eq!(
        state(&file.revisions[0].verification).0,
        api::VerificationState::Verified
    );

    let tree: api::TreeListing = get(&w, "/v1/repos/alice/game/tree").await;
    // Shared files have no revision to carry a state: each row names its commit, whose state is listed above.
    let entry = |name: &str| tree.entries.iter().find(|e| e.name == name).unwrap();
    for (name, commit) in [("a.txt", &unsigned), ("b.txt", &signed)] {
        assert_eq!(entry(name).last_change, None);
        assert_eq!(entry(name).last_commit.as_ref(), Some(commit));
    }
}
