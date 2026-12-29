//! Uploaded objects are scoped to the repository that uploaded them, while the object store stays shared.

use super::{changeset, checkin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;

use super::push::{Files, build, objects, set};
use super::{RULES, Store, blob, harness, harness_on, other_repo, path, who};
use crate::AuditStore as _;
use crate::ObjectBackend as _;
use crate::memory::MemoryObjectStore;
use crate::merge::{FastForward, MergeRequest, Resolution};
use crate::{
    Area, FileMode, Keying, MetadataStore, ObjectId, PynError, RepoId, RepoPath, RepoRecord,
    RepoService, RepoUpdate, RevisionId, Rules, ServiceConfig, UserId,
};

async fn chunk(svc: &RepoService, bytes: &'static [u8]) -> crate::Result<ObjectId> {
    svc.upload(
        Box::pin(std::io::Cursor::new(bytes)),
        Keying::Raw,
        None,
        bytes.len() as u64,
    )
    .await
}

pub async fn an_object_is_usable_only_by_the_repository_that_uploaded_it(store: Store) {
    let h = harness(store);
    let other = other_repo(&h);
    let a = path("Source/a.cpp");
    let c = blob(&h, "shared bytes").await;

    for err in [
        checkin(&other, &who("alice"), &a, c, None, "x".into())
            .await
            .unwrap_err(),
        changeset(
            &other,
            &who("alice"),
            vec![crate::ChangeEntry {
                path: a.clone(),
                content: c,
                file_mode: FileMode::Regular,
                base: None,
            }],
            "x".into(),
        )
        .await
        .unwrap_err(),
    ] {
        assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
    }
    assert!(other.svc.head(&a).await.unwrap().is_none());

    checkin(&h, &who("alice"), &a, c, None, "x".into())
        .await
        .unwrap();
    let read = other.svc.read_blob(&c, None).await.err().unwrap();
    assert!(matches!(read, PynError::ObjectNotFound(_)), "{read}");
}

pub async fn uploads_are_reported_missing_per_repository_and_dedup_in_the_store(store: Store) {
    let h = harness(store);
    let other = other_repo(&h);
    let c = blob(&h, "same bytes").await;
    let ghost = ObjectId::from_hex(pyn_object::Algorithm::Sha256, &"00".repeat(32)).unwrap();

    assert!(h.svc.missing_objects(&[c]).await.unwrap().is_empty());
    let from_other = other.svc.missing_objects(&[c, ghost]).await.unwrap();
    assert_eq!(from_other, vec![c, ghost]);
    assert_eq!(h.svc.missing_objects(&[ghost]).await.unwrap(), vec![ghost]);

    let again = other.svc.upload_blob(b"same bytes".to_vec()).await.unwrap();
    assert_eq!(again, c);
    assert!(other.svc.missing_objects(&[c]).await.unwrap().is_empty());
    checkin(
        &other,
        &who("alice"),
        &path("Source/a.cpp"),
        c,
        None,
        "x".into(),
    )
    .await
    .unwrap();

    let third = harness_on(
        h.store.clone(),
        h.objects.clone(),
        RepoId::new("third"),
        RULES,
    );
    assert_eq!(third.svc.missing_objects(&[c]).await.unwrap(), vec![c]);
}

pub async fn a_push_needs_its_blobs_uploaded_to_the_repository(store: Store) {
    let h = harness(store);
    let other = other_repo(&h);
    let c = blob(&h, "pushed").await;
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", c);
    let commit = build(&files, None, "one", 1);

    let err = other
        .svc
        .push_commits(&who("alice"), "main", objects(&[&commit]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
    assert!(other.svc.head_of("main").await.unwrap().is_none());

    other.svc.upload_blob(b"pushed".to_vec()).await.unwrap();
    other
        .svc
        .push_commits(&who("alice"), "main", objects(&[&commit]))
        .await
        .unwrap();
}

pub async fn a_merge_resolution_needs_content_the_repository_knows(store: Store) {
    let h = harness(store);
    let other = other_repo(&h);
    let bin = path("Source/img.bin");
    let put = |branch: &'static str, bytes: Vec<u8>, base: Option<u64>| {
        let (h, bin) = (&h, bin.clone());
        async move {
            let c = h.svc.upload_blob(bytes).await.unwrap();
            let base = base.map(crate::RevisionId);
            super::checkin_on(
                h,
                branch,
                &who("alice"),
                &bin,
                c,
                FileMode::Regular,
                base,
                "b".into(),
            )
            .await
            .unwrap()
        }
    };
    put("main", vec![0, 1, 2, 3], None).await;
    h.svc
        .create_branch(&who("alice"), "feature", Some("main"))
        .await
        .unwrap();
    put("feature", vec![0, 1, 2, 9], Some(1)).await;
    put("main", vec![0, 7, 2, 3], Some(1)).await;

    let request = |content| MergeRequest {
        source: "feature".into(),
        target: Some("main".into()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: vec![Resolution {
            path: bin.clone(),
            content,
            file_mode: FileMode::Regular,
        }],
    };
    let foreign = other.svc.upload_blob(vec![5, 5, 5]).await.unwrap();
    let err = h
        .svc
        .merge(&who("alice"), request(foreign))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");

    let own = h.svc.upload_blob(vec![5, 5, 5]).await.unwrap();
    assert_eq!(own, foreign);
    assert!(h.svc.merge(&who("alice"), request(own)).await.is_ok());
}

pub async fn assembling_needs_chunks_the_repository_uploaded(store: Store) {
    let shared: Arc<dyn crate::ObjectBackend> = Arc::new(crate::ChunkedBackend::new(Arc::new(
        MemoryObjectStore::new(),
    )));
    let make = |repo: &str| {
        let h = harness(store.clone());
        RepoService::new(
            RepoId::new(repo),
            Rules::from_toml(RULES).unwrap(),
            store.clone(),
            shared.clone(),
            h.audit.clone(),
            crate::RepoServiceContext {
                owner: crate::UserId::new("owner"),
                owner_id: crate::AccountId::new("uowner"),
                clock: h.clock.clone(),
                limit_events: Arc::new(crate::MemoryLimitEvents::new()),
            },
            ServiceConfig::default(),
        )
    };
    let (mine, theirs) = (make("game"), make("other"));
    let c1 = chunk(&mine, b"first half ").await.unwrap();
    let c2 = chunk(&mine, b"second half").await.unwrap();

    let err = theirs.assemble(&[c1, c2], None).await.unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
    let id = mine.assemble(&[c1, c2], None).await.unwrap();
    assert!(mine.missing_objects(&[id]).await.unwrap().is_empty());
    assert_eq!(
        theirs.missing_objects(&[id, c1]).await.unwrap(),
        vec![id, c1]
    );

    chunk(&theirs, b"first half ").await.unwrap();
    chunk(&theirs, b"second half").await.unwrap();
    assert_eq!(theirs.assemble(&[c1, c2], None).await.unwrap(), id);
}

pub async fn unreferenced_uploads_are_capped_per_repository(store: Store) {
    let h = harness(store.clone());
    let svc = RepoService::new(
        RepoId::new("capped"),
        Rules::from_toml(RULES).unwrap(),
        store.clone(),
        h.objects.clone(),
        h.audit.clone(),
        crate::RepoServiceContext {
            owner: crate::UserId::new("owner"),
            owner_id: crate::AccountId::new("uowner"),
            clock: h.clock.clone(),
            limit_events: Arc::new(crate::MemoryLimitEvents::new()),
        },
        ServiceConfig::default(),
    )
    .with_unreferenced_cap(10);
    let id = RepoId::new("capped");
    let a = svc.upload_blob(b"abcd".to_vec()).await.unwrap();
    assert_eq!(svc.upload_blob(b"abcd".to_vec()).await.unwrap(), a);
    assert_eq!(store.unreferenced_bytes(&id).await.unwrap(), 4);

    let err = svc.upload_blob(b"efghijkl".to_vec()).await.unwrap_err();
    assert!(
        matches!(err, PynError::StorageLimitReached { limit: 10, .. }),
        "{err}"
    );
    svc.upload_blob(b"efghi".to_vec()).await.unwrap();
    assert_eq!(store.unreferenced_bytes(&id).await.unwrap(), 9);

    svc.checkin(&who("alice"), &path("Source/a.cpp"), a, None, "x".into())
        .await
        .unwrap();
    assert_eq!(store.unreferenced_bytes(&id).await.unwrap(), 5);
    svc.upload_blob(b"jklmn".to_vec()).await.unwrap();
}

fn capped_service(h: &super::Harness, store: &Store, repo: &str, cap: u64) -> Arc<RepoService> {
    Arc::new(
        RepoService::new(
            RepoId::new(repo),
            Rules::from_toml(RULES).unwrap(),
            store.clone(),
            h.objects.clone(),
            h.audit.clone(),
            crate::RepoServiceContext {
                owner: crate::UserId::new("owner"),
                owner_id: crate::AccountId::new("uowner"),
                clock: h.clock.clone(),
                limit_events: Arc::new(crate::MemoryLimitEvents::new()),
            },
            ServiceConfig::default(),
        )
        .with_unreferenced_cap(cap),
    )
}

pub async fn upload_reservations_hold_the_budget_until_released_or_expired(store: Store) {
    let repo = RepoId::new("budget");
    let now = chrono::Utc::now();
    let a = store.reserve_upload(&repo, 6, 10, now, 60).await.unwrap();
    let err = store
        .reserve_upload(&repo, 6, 10, now, 60)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PynError::StorageLimitReached {
                limit: 10,
                used: 6,
                ..
            }
        ),
        "{err}"
    );
    store.release_upload(&repo, a).await.unwrap();
    store.release_upload(&repo, a).await.unwrap();
    let b = store.reserve_upload(&repo, 6, 10, now, 60).await.unwrap();
    assert!(store.reserve_upload(&repo, 5, 10, now, 60).await.is_err());
    store.reserve_upload(&repo, 4, 10, now, 60).await.unwrap();

    let later = now + chrono::Duration::seconds(61);
    store
        .reserve_upload(&repo, 10, 10, later, 60)
        .await
        .unwrap();
    store.release_upload(&repo, b).await.unwrap();
    let other = RepoId::new("budget-other");
    store.reserve_upload(&other, 10, 10, now, 60).await.unwrap();
    assert_eq!(store.unreferenced_bytes(&repo).await.unwrap(), 0);
}

pub async fn parallel_uploads_never_pass_the_unreferenced_budget(store: Store) {
    // Seven of the eight uploads wait for the budget gate, which releases them only once the first
    // upload's bytes are recorded, before its separate release call; their single reserve attempts
    // therefore all land inside the window that would double-count an unconsumed reservation.
    let store: Store = BudgetGateStore::new(store, 7);
    let h = harness(store.clone());
    let svc = capped_service(&h, &store, "parallel", 10);
    let tasks: Vec<_> = (0..8u8)
        .map(|n| {
            let svc = svc.clone();
            tokio::spawn(async move { svc.upload_blob(vec![b'a' + n; 4]).await })
        })
        .collect();
    let mut stored = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => stored += 1,
            Err(e) => assert!(matches!(e, PynError::StorageLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(stored, 2);
    let id = RepoId::new("parallel");
    assert_eq!(store.unreferenced_bytes(&id).await.unwrap(), 8);
    svc.upload_blob(b"zz".to_vec()).await.unwrap();
}

pub async fn a_rejected_upload_leaves_its_bytes_unrecorded(store: Store) {
    let h = harness(store.clone());
    let svc = capped_service(&h, &store, "rejected", 1000);
    let reader = |b: &'static [u8]| -> crate::ObjectReader { Box::pin(std::io::Cursor::new(b)) };

    let fresh = svc
        .upload(reader(b"fresh"), Keying::Raw, None, 3)
        .await
        .unwrap_err();
    assert!(
        matches!(
            fresh,
            PynError::LengthMismatch {
                declared: 3,
                actual: 5
            }
        ),
        "{fresh}"
    );
    let key = {
        let mut hasher = crate::KeyHasher::new(Keying::Raw);
        hasher.update(b"fresh").unwrap();
        hasher.finish().unwrap()
    };
    assert!(h.content_of("rejected").exists(&key).await.unwrap());

    let kept = svc
        .upload(reader(b"fresh"), Keying::Raw, None, 5)
        .await
        .unwrap();
    assert_eq!(kept, key);
    svc.upload(reader(b"fresh"), Keying::Raw, None, 3)
        .await
        .unwrap_err();
    assert!(h.content_of("rejected").exists(&key).await.unwrap());
    assert!(svc.missing_objects(&[key]).await.unwrap().is_empty());
}

pub async fn a_failed_upload_leaves_what_it_wrote_unrecorded_and_touches_no_copy(store: Store) {
    let h = harness(store.clone());
    let other = other_repo(&h);
    let id = other
        .svc
        .upload_blob(b"racing bytes".to_vec())
        .await
        .unwrap();
    let failing = capped_service(&h, &store, "failing", 1 << 20);

    let err = failing
        .upload(
            Box::pin(std::io::Cursor::new(b"racing bytes".to_vec())),
            Keying::Blob { len: 12 },
            None,
            3,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LengthMismatch { .. }), "{err}");
    assert!(other.content().exists(&id).await.unwrap());
    assert!(other.svc.missing_objects(&[id]).await.unwrap().is_empty());
    let own = h.objects.store(&crate::Space::repo(
        &crate::RepoScope::new(crate::AccountId::new("uowner"), RepoId::new("failing")),
        crate::Area::Content,
    ));
    assert!(own.exists(&id).await.unwrap());
    assert_eq!(failing.missing_objects(&[id]).await.unwrap(), vec![id]);
}

pub async fn every_referenced_object_is_listed_once(store: Store) {
    use futures_util::TryStreamExt as _;
    use sha2::{Digest, Sha256};
    let h = harness(store.clone());
    store
        .create_repo(super::repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let map = path("Content/Dungeon.umap");
    h.svc
        .checkout(&map, &super::user("alice"), None)
        .await
        .unwrap();
    let checked_in = blob(&h, "v1").await;
    checkin(&h, &who("alice"), &map, checked_in, None, "first".into())
        .await
        .unwrap();
    let pending = blob(&h, "uploaded, not checked in").await;
    let bytes = b"large file content";
    let (lfs, _) = h
        .svc
        .lfs_upload(
            &super::user("alice"),
            &hex::encode(Sha256::digest(bytes)),
            Box::pin(std::io::Cursor::new(bytes.to_vec())),
            bytes.len() as u64,
            None,
        )
        .await
        .unwrap();
    let icon = crate::profile::Avatar {
        content: ObjectId::from_bytes(pyn_object::Algorithm::Sha256, &[7; 32]).unwrap(),
        kind: crate::profile::ImageKind::Png,
        size: 10,
    };
    let art = store
        .create_repo(super::repo_record("r-art", "alice", "art"))
        .await
        .unwrap();
    store
        .update_repo(
            &art.id,
            RepoUpdate {
                icon: Some(Some(icon.clone())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let listed: Vec<crate::Referenced> =
        store.referenced_objects(None).try_collect().await.unwrap();
    let unique: std::collections::HashSet<_> = listed.iter().cloned().collect();
    assert_eq!(unique.len(), listed.len(), "each object once: {listed:?}");
    let seen: std::collections::HashSet<(String, Area, ObjectId)> = unique
        .iter()
        .map(|r| (r.owner.to_string(), r.area, r.id))
        .collect();
    let expected: std::collections::HashSet<(String, Area, ObjectId)> = [
        ("alice".to_string(), Area::Content, checked_in),
        ("alice".to_string(), Area::Content, pending),
        ("alice".to_string(), Area::Lfs, lfs.object),
        ("alice".to_string(), Area::Content, icon.content),
    ]
    .into_iter()
    .collect();
    assert_eq!(seen, expected);
    let by_repo: std::collections::HashSet<_> = listed.iter().map(|r| r.repo.clone()).collect();
    assert!(by_repo.contains(&art.id) && by_repo.len() == 2);
    let only_art: Vec<crate::Referenced> = store
        .referenced_objects(Some(&art.id))
        .try_collect()
        .await
        .unwrap();
    assert_eq!(only_art.len(), 1);
    assert_eq!(only_art[0].id, icon.content);
    let only_game: std::collections::HashSet<_> = store
        .referenced_objects(Some(&RepoId::new("game")))
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.area, r.id))
        .collect();
    let want: std::collections::HashSet<_> = [
        (Area::Content, checked_in),
        (Area::Content, pending),
        (Area::Lfs, lfs.object),
    ]
    .into_iter()
    .collect();
    assert_eq!(only_game, want, "one repository among several");
}

pub async fn an_object_is_recorded_only_for_the_repository_and_area_that_recorded_it(store: Store) {
    let id = ObjectId::from_hex(pyn_object::Algorithm::Sha256, &"11".repeat(32)).unwrap();
    let (here, elsewhere) = (RepoId::new("here"), RepoId::new("elsewhere"));
    assert!(
        !store
            .object_is_recorded(&elsewhere, Area::Content, &id)
            .await
            .unwrap()
    );
    // No reservation backs this synthetic record; 0 is never a live reservation id (both stores
    // number them from 1), so consuming it removes nothing.
    store
        .record_upload(&elsewhere, &id, 1, 100, crate::UploadReservation(0))
        .await
        .unwrap();
    assert!(
        store
            .object_is_recorded(&elsewhere, Area::Content, &id)
            .await
            .unwrap()
    );
    assert!(
        !store
            .object_is_recorded(&elsewhere, Area::Lfs, &id)
            .await
            .unwrap()
    );
    assert!(
        !store
            .object_is_recorded(&here, Area::Content, &id)
            .await
            .unwrap()
    );
}

/// Deletes the repository once the upload's bytes are read, before it records them.
struct DeleteAtEof {
    store: Store,
    repo: RepoId,
    data: std::io::Cursor<Vec<u8>>,
    delete: Option<tokio::task::JoinHandle<()>>,
}

impl tokio::io::AsyncRead for DeleteAtEof {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::future::Future;
        let before = buf.filled().len();
        let read = std::pin::Pin::new(&mut self.data).poll_read(cx, buf);
        if buf.filled().len() > before {
            return read;
        }
        if self.delete.is_none() {
            let (store, repo) = (self.store.clone(), self.repo.clone());
            self.delete = Some(tokio::spawn(async move {
                assert!(super::delete_repo(&store, &repo).await);
            }));
        }
        let delete = self.delete.as_mut().expect("spawned above");
        std::pin::Pin::new(delete).poll(cx).map(|r| {
            r.unwrap();
            Ok(())
        })
    }
}

pub async fn an_upload_in_flight_during_deletion_records_nothing(store: Store) {
    let h = harness(store.clone());
    store
        .create_repo(super::repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let bytes = b"arrives while the repository goes".to_vec();
    let len = bytes.len() as u64;
    let reader = DeleteAtEof {
        store: store.clone(),
        repo: RepoId::new("game"),
        data: std::io::Cursor::new(bytes.clone()),
        delete: None,
    };
    let err = h
        .svc
        .upload(Box::pin(reader), Keying::Blob { len }, None, len)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::RepoNotFound(_)), "{err}");
    let id = ObjectId::sha256(pyn_object::hash_object_sha256(
        pyn_object::Kind::Blob,
        &bytes,
    ));
    assert_eq!(h.content().size(&id).await.unwrap(), Some(len));
    assert!(
        !store
            .object_is_recorded(&RepoId::new("game"), Area::Content, &id)
            .await
            .unwrap()
    );
}

pub async fn a_deleted_repository_takes_no_new_records(store: Store) {
    let repo = RepoId::new("gone");
    store
        .create_repo(super::repo_record("gone", "alice", "gone"))
        .await
        .unwrap();
    let id = ObjectId::from_hex(pyn_object::Algorithm::Sha256, &"22".repeat(32)).unwrap();
    store
        .record_upload(&repo, &id, 1, 100, crate::UploadReservation(0))
        .await
        .unwrap();
    assert!(super::delete_repo(&store, &repo).await);

    let now = Utc::now();
    let lfs = crate::LfsObject {
        oid: "33".repeat(32),
        size: 1,
        object: id,
        created_at: now,
        created_by: UserId::new("alice"),
    };
    let session = crate::TusSession {
        repo: repo.clone(),
        oid: lfs.oid.clone(),
        owner: UserId::new("alice"),
        size: 1,
        offset: 0,
        parts: Vec::new(),
        created: Vec::new(),
        expires: now + chrono::Duration::hours(1),
        busy_until: None,
        upload: None,
    };
    let refusals = [
        store
            .record_upload(&repo, &id, 1, 100, crate::UploadReservation(0))
            .await
            .unwrap_err(),
        store
            .record_assembled(&repo, &id, 1, &[], 100)
            .await
            .unwrap_err(),
        store
            .record_lfs_object(&repo, &lfs, None)
            .await
            .unwrap_err(),
        store
            .reserve_upload(&repo, 1, 100, now, 60)
            .await
            .unwrap_err(),
        store.tus_open(&session, 4).await.unwrap_err(),
    ];
    for err in refusals {
        assert!(matches!(err, PynError::RepoNotFound(_)), "{err}");
    }
    assert!(
        !store
            .object_is_recorded(&repo, Area::Content, &id)
            .await
            .unwrap()
    );
    assert_eq!(store.lfs_object(&repo, &lfs.oid).await.unwrap(), None);
    assert_eq!(store.tus_session(&repo, &lfs.oid).await.unwrap(), None);
}

pub async fn a_deleted_repository_takes_no_lock_or_policy_record(store: Store) {
    let h = harness(store.clone());
    store
        .create_repo(super::repo_record("game", "alice", "game"))
        .await
        .unwrap();
    assert!(super::delete_repo(&store, &RepoId::new("game")).await);
    let lock = h
        .svc
        .lock_path(&path("Content/a"), &who("alice"))
        .await
        .unwrap_err();
    let policy = store
        .set_applied_policy(&RepoId::new("game"), &crate::ObjectId::sha256([1; 32]))
        .await
        .unwrap_err();
    for err in [lock, policy] {
        assert!(matches!(err, PynError::RepoNotFound(_)), "{err}");
    }
}

pub async fn writes_racing_a_delete_leave_nothing_behind(store: Store) {
    let h = harness(store.clone());
    let repo = RepoId::new("game");
    store
        .create_repo(super::repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for i in 0..5 {
        let svc = h.svc.clone();
        let content = blob(&h, &format!("body {i}")).await;
        tasks.push(tokio::spawn(async move {
            svc.lock_path(&path(&format!("Content/{i}")), &who("alice"))
                .await?;
            svc.checkin(
                &who("alice"),
                &path(&format!("Source/{i}")),
                content,
                None,
                "x".into(),
            )
            .await
            .map(|_| ())
        }));
    }
    let deleter = {
        let (store, repo) = (store.clone(), repo.clone());
        tokio::spawn(async move { super::delete_repo(&store, &repo).await })
    };
    for task in tasks {
        let _ = task.await.unwrap();
    }
    assert!(deleter.await.unwrap());
    assert!(store.get_repo(&repo).await.unwrap().is_none());
    assert!(
        store
            .list_locks(&repo, Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(store.list_branches(&repo).await.unwrap().is_empty());
}

pub async fn a_policy_file_over_the_size_bound_is_refused(store: Store) {
    let h = harness(store);
    let policy = path(".pyn/pyn.toml");
    let mut text = String::from("[meta]\ndefault = \"shared\"\n#");
    text.push_str(&"x".repeat(crate::rules::MAX_POLICY_BYTES as usize));
    let big = h.svc.upload_blob(text.into_bytes()).await.unwrap();
    let err = checkin(&h, &who("alice"), &policy, big, None, "big".into())
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::InvalidRules(ref m) if m.contains("larger than")),
        "{err}"
    );
    assert!(
        h.svc
            .preview_policy(
                &who("alice"),
                &"#".repeat(crate::rules::MAX_POLICY_BYTES as usize + 1)
            )
            .await
            .is_err()
    );
}

pub async fn audit_details_carry_a_bounded_message(store: Store) {
    let h = harness(store);
    let message = "m".repeat(60_000);
    let entries: Vec<_> = {
        let mut out = Vec::new();
        for n in 0..5 {
            out.push(crate::ChangeEntry {
                path: path(&format!("Source/f{n}.cpp")),
                content: blob(&h, &format!("body {n}")).await,
                file_mode: FileMode::Regular,
                base: None,
            });
        }
        out
    };
    changeset(&h, &who("alice"), entries, message)
        .await
        .unwrap();
    let events = h
        .audit
        .list(
            &crate::AuditScope::Repo(RepoId::new("game")),
            &crate::AuditQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let checkins: Vec<_> = events
        .iter()
        .filter(|e| e.action == crate::AuditAction::Checkin)
        .collect();
    assert_eq!(checkins.len(), 5);
    assert!(
        checkins.iter().all(|e| e.detail.len() < 400),
        "{checkins:?}"
    );
}

/// Holds the budget race open for `parallel_uploads_never_pass_the_unreferenced_budget`: the first
/// `record_upload` forwards to the inner store, then keeps the upload parked until every
/// competitor's single `reserve_upload` attempt has completed. The park makes the race
/// deterministic: with a budget that counts an upload's bytes in both `unreferenced` and its
/// still-held reservation, every competitor is refused; with a budget that counts each byte once,
/// the first competitor still fits.
struct BudgetGateStore {
    inner: Store,
    /// Set by the first reserve; every later reserve belongs to a competitor and is held until the
    /// first record has landed, so no competitor can reserve before the window opens.
    first_reserve: AtomicBool,
    /// Claimed by the first `record_upload` before it forwards, so exactly one upload gates; the
    /// done flag is set only after the forward, so the held reserves wait for the landing.
    first_record: AtomicBool,
    /// Set once the first `record_upload` has reached the inner store.
    first_record_done: AtomicBool,
    /// Completed competitor reserve attempts (every reserve but the first).
    competitors: AtomicUsize,
    /// How many competitor attempts the gate waits for.
    want: usize,
}

impl BudgetGateStore {
    fn new(inner: Store, want: usize) -> Arc<Self> {
        Arc::new(Self {
            inner,
            first_reserve: AtomicBool::new(false),
            first_record: AtomicBool::new(false),
            first_record_done: AtomicBool::new(false),
            competitors: AtomicUsize::new(0),
            want,
        })
    }

    /// Waits until `ok` holds or 60s pass, then fails loudly instead of hanging. The contract
    /// feature builds without tokio's time driver, so the deadline uses a monotonic clock and the
    /// wait yields instead of sleeping.
    async fn wait_for(&self, ok: impl Fn(&Self) -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ok(self) {
            if Instant::now() >= deadline {
                panic!("budget gate ({what}) never opened within 60s");
            }
            tokio::task::yield_now().await;
        }
    }
}

#[async_trait::async_trait]
impl MetadataStore for BudgetGateStore {
    fn pulls(&self) -> &dyn crate::pull::PullStore {
        self.inner.pulls()
    }

    fn issues(&self) -> &dyn crate::issue::IssueStore {
        self.inner.issues()
    }

    async fn acquire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_locks: u32,
        max_hold: Option<chrono::Duration>,
        base: Option<crate::LockBase<'_>>,
        take_over: bool,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<crate::LockGrant> {
        self.inner
            .acquire_lock_with_events(
                repo, path, who, now, expires_at, max_locks, max_hold, base, take_over, events,
                audit,
            )
            .await
    }

    async fn renew_locks(
        &self,
        repo: &RepoId,
        who: &crate::Claimant,
        paths: Option<&[RepoPath]>,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_hold: Option<chrono::Duration>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<crate::LeaseRenewal> {
        self.inner
            .renew_locks(repo, who, paths, now, expires_at, max_hold, audit)
            .await
    }

    async fn release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<()> {
        self.inner
            .release_lock_with_events(repo, path, who, now, events, audit)
            .await
    }

    async fn force_release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        acquired: Option<chrono::DateTime<Utc>>,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.inner
            .force_release_lock_with_events(repo, path, now, acquired, events, audit)
            .await
    }

    async fn commit_changeset_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<crate::ChangesetItem>,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        events: Option<crate::LockEventBuilder<'_>>,
        guard: &crate::WriteGuard,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .commit_changeset_on_with_events(repo, branch, items, now, cap, events, guard)
            .await
    }

    async fn push_commits_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<crate::PushedCommit>,
        pusher: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        events: Option<crate::LockEventBuilder<'_>>,
        guard: &crate::WriteGuard,
    ) -> crate::Result<crate::PushWritten> {
        self.inner
            .push_commits_on_with_events(repo, branch, commits, pusher, now, cap, events, guard)
            .await
    }

    async fn acquire_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_locks: u32,
    ) -> crate::Result<crate::Lock> {
        self.inner
            .acquire_lock(repo, path, owner, now, expires_at, max_locks)
            .await
    }

    async fn release_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<()> {
        self.inner.release_lock(repo, path, owner, now).await
    }

    async fn force_release_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.inner.force_release_lock(repo, path, now).await
    }

    async fn get_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.inner.get_lock(repo, path, now).await
    }

    async fn list_locks(
        &self,
        repo: &RepoId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<crate::Lock>> {
        self.inner.list_locks(repo, now).await
    }

    async fn lapsed_locks(
        &self,
        now: chrono::DateTime<Utc>,
        limit: u32,
        except: &[RepoId],
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.inner.lapsed_locks(now, limit, except).await
    }

    async fn remove_unregistered_lapsed_locks(
        &self,
        repo: &RepoId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<u64> {
        self.inner.remove_unregistered_lapsed_locks(repo, now).await
    }

    async fn expire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.inner
            .expire_lock_with_events(repo, path, now, events)
            .await
    }

    async fn expiring_locks(
        &self,
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
        limit: u32,
        except: &[RepoId],
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.inner.expiring_locks(now, lead, limit, except).await
    }

    async fn warn_expiring_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.inner
            .warn_expiring_lock_with_events(repo, path, now, lead, events)
            .await
    }

    async fn count_expiring_locks_of(
        &self,
        holder: &crate::Holder,
        repos: &[RepoId],
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
    ) -> crate::Result<u64> {
        self.inner
            .count_expiring_locks_of(holder, repos, now, lead)
            .await
    }

    async fn list_locks_of(
        &self,
        holder: &crate::Holder,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.inner.list_locks_of(holder, now).await
    }

    async fn list_locks_in_namespace(
        &self,
        namespace: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.inner.list_locks_in_namespace(namespace, now).await
    }

    async fn head_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::Revision>> {
        self.inner.head_revision(repo, path).await
    }

    async fn commit_changeset_on(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<crate::ChangesetItem>,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .commit_changeset_on(repo, branch, items, now, cap)
            .await
    }

    async fn push_commits_on(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<crate::PushedCommit>,
        pusher: &UserId,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .push_commits_on(repo, branch, commits, pusher, now, cap)
            .await
    }

    async fn commit_merge_on(
        &self,
        repo: &RepoId,
        branch: &str,
        merge: crate::merge::MergeWrite,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        guard: &crate::WriteGuard,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::merge::MergeWritten> {
        self.inner
            .commit_merge_on(repo, branch, merge, now, cap, guard, events)
            .await
    }

    async fn fast_forward_branch(
        &self,
        repo: &RepoId,
        branch: &str,
        from: Option<&ObjectId>,
        to: &ObjectId,
        now: chrono::DateTime<Utc>,
        guard: &crate::WriteGuard,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<()> {
        self.inner
            .fast_forward_branch(repo, branch, from, to, now, guard, events)
            .await
    }

    async fn queue_detached(&self, events: &[crate::EventDraft]) -> crate::Result<()> {
        self.inner.queue_detached(events).await
    }

    async fn merge_bases(
        &self,
        repo: &RepoId,
        a: &ObjectId,
        b: &ObjectId,
    ) -> crate::Result<Vec<ObjectId>> {
        self.inner.merge_bases(repo, a, b).await
    }

    async fn list_branches(&self, repo: &RepoId) -> crate::Result<Vec<crate::Branch>> {
        self.inner.list_branches(repo).await
    }

    async fn default_branch(&self, repo: &RepoId) -> crate::Result<Option<crate::Branch>> {
        self.inner.default_branch(repo).await
    }

    async fn get_branch(&self, repo: &RepoId, name: &str) -> crate::Result<Option<crate::Branch>> {
        self.inner.get_branch(repo, name).await
    }

    async fn create_branch(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        by: &UserId,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::Branch> {
        self.inner
            .create_branch(repo, name, at, by, now, events)
            .await
    }

    async fn delete_branch(
        &self,
        repo: &RepoId,
        name: &str,
        expected: Option<&ObjectId>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<()> {
        self.inner.delete_branch(repo, name, expected, events).await
    }

    async fn rename_branch(
        &self,
        repo: &RepoId,
        from: &str,
        to: &str,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::Branch> {
        self.inner.rename_branch(repo, from, to, events).await
    }

    async fn list_tags(&self, repo: &RepoId) -> crate::Result<Vec<crate::Tag>> {
        self.inner.list_tags(repo).await
    }

    async fn get_tag(&self, repo: &RepoId, name: &str) -> crate::Result<Option<crate::Tag>> {
        self.inner.get_tag(repo, name).await
    }

    async fn create_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::Tag> {
        self.inner
            .create_tag(repo, name, at, message, by, now)
            .await
    }

    async fn move_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::Result<crate::Tag> {
        self.inner.move_tag(repo, name, at, message, by, now).await
    }

    async fn delete_tag(&self, repo: &RepoId, name: &str) -> crate::Result<()> {
        self.inner.delete_tag(repo, name).await
    }

    async fn get_commit(
        &self,
        repo: &RepoId,
        id: &ObjectId,
    ) -> crate::Result<Option<crate::Commit>> {
        self.inner.get_commit(repo, id).await
    }

    async fn commits_by_id(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<crate::Commit>> {
        self.inner.commits_by_id(repo, ids).await
    }

    async fn commit_subjects(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<crate::CommitSubject>> {
        self.inner.commit_subjects(repo, ids).await
    }

    async fn commit_messages(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<(ObjectId, String)>> {
        self.inner.commit_messages(repo, ids).await
    }

    async fn commits_by_prefix(
        &self,
        repo: &RepoId,
        prefix: &str,
        limit: usize,
    ) -> crate::Result<Vec<ObjectId>> {
        self.inner.commits_by_prefix(repo, prefix, limit).await
    }

    async fn commits(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&ObjectId>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Commit>> {
        self.inner.commits(repo, tip, before, limit).await
    }

    async fn commits_page(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&crate::log_order::CommitCursor>,
        filter: &crate::CommitFilter,
        limit: usize,
    ) -> crate::Result<crate::CommitListing> {
        self.inner
            .commits_page(repo, tip, before, filter, limit)
            .await
    }

    async fn missing_commits(
        &self,
        repo: &RepoId,
        tips: &[ObjectId],
        haves: &[ObjectId],
        after: Option<&ObjectId>,
        limit: usize,
        max_examined: usize,
    ) -> crate::Result<Vec<crate::Commit>> {
        self.inner
            .missing_commits(repo, tips, haves, after, limit, max_examined)
            .await
    }

    async fn is_ancestor(
        &self,
        repo: &RepoId,
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> crate::Result<bool> {
        self.inner.is_ancestor(repo, ancestor, descendant).await
    }

    async fn ancestors_among(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
        descendant: &ObjectId,
    ) -> crate::Result<std::collections::HashSet<ObjectId>> {
        self.inner.ancestors_among(repo, commits, descendant).await
    }

    async fn file_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::FileVersion>> {
        self.inner.file_at(repo, commit, path).await
    }

    async fn last_changes(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        dir: Option<&RepoPath>,
    ) -> crate::Result<std::collections::HashMap<(String, bool), ObjectId>> {
        self.inner.last_changes(repo, commit, dir).await
    }

    async fn removal_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::FileVersion>> {
        self.inner.removal_at(repo, commit, path).await
    }

    async fn revisions_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.revisions_at(repo, commit, paths).await
    }

    async fn path_history(
        &self,
        repo: &RepoId,
        roots: &[ObjectId],
        paths: &[RepoPath],
    ) -> crate::Result<crate::enforce::PathHistory> {
        self.inner.path_history(repo, roots, paths).await
    }

    async fn revision_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::Revision>> {
        self.inner.revision_at(repo, commit, path).await
    }

    async fn line_overrides(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.line_overrides(repo, commit, paths).await
    }

    async fn line_revisions(
        &self,
        repo: &RepoId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<(RepoPath, RevisionId)>> {
        self.inner.line_revisions(repo, paths).await
    }

    async fn pointed_among(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        commits: &[ObjectId],
    ) -> crate::Result<Vec<RevisionId>> {
        self.inner.pointed_among(repo, path, commits).await
    }

    async fn commit_lines(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<(RepoPath, RevisionId)>> {
        self.inner.commit_lines(repo, commit).await
    }

    async fn commit_pointers(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.commit_pointers(repo, commit).await
    }

    async fn has_content(&self, repo: &RepoId, content: &ObjectId) -> crate::Result<bool> {
        self.inner.has_content(repo, content).await
    }

    async fn removed_policies(&self) -> crate::Result<crate::RemovedPolicies> {
        self.inner.removed_policies().await
    }

    async fn removed_policy_settled(&self, repo: &RepoId) -> crate::Result<()> {
        self.inner.removed_policy_settled(repo).await
    }

    async fn policy_claim(&self, repo: &RepoId) -> crate::Result<Box<dyn std::any::Any + Send>> {
        self.inner.policy_claim(repo).await
    }

    async fn commit_seq(
        &self,
        repo: &RepoId,
        commit: &crate::ObjectId,
    ) -> crate::Result<Option<u64>> {
        self.inner.commit_seq(repo, commit).await
    }

    async fn applied_policy(&self, repo: &RepoId) -> crate::Result<Option<crate::ObjectId>> {
        self.inner.applied_policy(repo).await
    }

    async fn set_applied_policy(
        &self,
        repo: &RepoId,
        commit: &crate::ObjectId,
    ) -> crate::Result<()> {
        self.inner.set_applied_policy(repo, commit).await
    }

    async fn pending_policies(
        &self,
        limit: usize,
        except: &[RepoId],
    ) -> crate::Result<Vec<RepoId>> {
        self.inner.pending_policies(limit, except).await
    }

    async fn revision_floor(&self) -> crate::Result<u64> {
        self.inner.revision_floor().await
    }

    async fn uploaded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        self.inner.uploaded_sizes(repo, ids).await
    }

    async fn content_sizes(
        &self,
        repo: &RepoId,
        contents: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        self.inner.content_sizes(repo, contents).await
    }

    async fn record_upload_pieces(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        pieces: &[(ObjectId, u64)],
        cap: u64,
        reservation: crate::UploadReservation,
    ) -> crate::Result<()> {
        if self.first_record.swap(true, Ordering::SeqCst) {
            return self
                .inner
                .record_upload_pieces(repo, id, size, pieces, cap, reservation)
                .await;
        }
        // Forward first: the bytes land in `unreferenced` before the gate opens, so every
        // competitor's single reserve attempt happens between this record and this upload's
        // release — the window a double-counting budget gets wrong.
        let out = self
            .inner
            .record_upload_pieces(repo, id, size, pieces, cap, reservation)
            .await;
        self.first_record_done.store(true, Ordering::SeqCst);
        // Keep the upload parked here until every competitor's single reserve attempt has
        // completed; a budget that counts bytes once admits one of the seven here and refuses
        // the rest for real.
        self.wait_for(
            |g| g.competitors.load(Ordering::SeqCst) >= g.want,
            "record gate",
        )
        .await;
        out
    }

    async fn record_assembled(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        chunks: &[ObjectId],
        cap: u64,
    ) -> crate::Result<()> {
        self.inner
            .record_assembled(repo, id, size, chunks, cap)
            .await
    }

    async fn record_lfs_object_pieces(
        &self,
        repo: &RepoId,
        object: &crate::LfsObject,
        pieces: &[(ObjectId, u64)],
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<bool> {
        self.inner
            .record_lfs_object_pieces(repo, object, pieces, cap)
            .await
    }

    async fn lfs_object(
        &self,
        repo: &RepoId,
        oid: &str,
    ) -> crate::Result<Option<crate::LfsObject>> {
        self.inner.lfs_object(repo, oid).await
    }

    async fn repo_storage(&self, repo: &RepoId) -> crate::Result<crate::RepoStorage> {
        self.inner.repo_storage(repo).await
    }

    async fn lfs_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.inner.lfs_bytes(repo).await
    }

    async fn tus_session(
        &self,
        repo: &RepoId,
        oid: &str,
    ) -> crate::Result<Option<crate::TusSession>> {
        self.inner.tus_session(repo, oid).await
    }

    async fn tus_open(
        &self,
        session: &crate::TusSession,
        max_open: usize,
    ) -> crate::Result<crate::TusSession> {
        self.inner.tus_open(session, max_open).await
    }

    async fn tus_claim(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        range: std::ops::Range<u64>,
        now: chrono::DateTime<Utc>,
        busy_until: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::TusClaim> {
        self.inner
            .tus_claim(repo, oid, owner, range, now, busy_until)
            .await
    }

    async fn tus_commit(
        &self,
        repo: &RepoId,
        oid: &str,
        busy_until: chrono::DateTime<Utc>,
        part: Option<(ObjectId, u64)>,
        created: &[ObjectId],
        expires: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::TusSession>> {
        self.inner
            .tus_commit(repo, oid, busy_until, part, created, expires)
            .await
    }

    async fn tus_cancel(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::TusCancel> {
        self.inner.tus_cancel(repo, oid, owner, now).await
    }

    async fn tus_take_expired(
        &self,
        repo: Option<&RepoId>,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<crate::TusSession>> {
        self.inner.tus_take_expired(repo, now).await
    }

    async fn record_failed_upload(&self, repo: &RepoId, bytes: u64) -> crate::Result<()> {
        self.inner.record_failed_upload(repo, bytes).await
    }

    async fn reclaim_failed_uploads(
        &self,
        repo: Option<&RepoId>,
        older_than: chrono::Duration,
    ) -> crate::Result<u64> {
        self.inner.reclaim_failed_uploads(repo, older_than).await
    }

    async fn tus_held_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.inner.tus_held_bytes(repo).await
    }

    async fn tus_held_bytes_by_owner(&self, owner: &UserId) -> crate::Result<u64> {
        self.inner.tus_held_bytes_by_owner(owner).await
    }

    async fn tus_removals_due(
        &self,
        repo: Option<&RepoId>,
    ) -> crate::Result<Vec<(RepoId, crate::UploadId)>> {
        self.inner.tus_removals_due(repo).await
    }

    async fn tus_removal_hold(
        &self,
        repo: &RepoId,
        upload: &crate::UploadId,
        hold: chrono::Duration,
    ) -> crate::Result<()> {
        self.inner.tus_removal_hold(repo, upload, hold).await
    }

    async fn tus_removal_pending(
        &self,
        repo: &RepoId,
        upload: &crate::UploadId,
    ) -> crate::Result<bool> {
        self.inner.tus_removal_pending(repo, upload).await
    }

    async fn tus_removal_done(&self, repo: &RepoId, upload: &crate::UploadId) -> crate::Result<()> {
        self.inner.tus_removal_done(repo, upload).await
    }

    async fn tus_owned_uploads(&self) -> crate::Result<Vec<(RepoId, crate::UploadId)>> {
        self.inner.tus_owned_uploads().await
    }

    async fn object_is_recorded(
        &self,
        repo: &RepoId,
        area: crate::Area,
        id: &ObjectId,
    ) -> crate::Result<bool> {
        self.inner.object_is_recorded(repo, area, id).await
    }

    fn referenced_objects(
        &self,
        repo: Option<&RepoId>,
    ) -> futures_util::stream::BoxStream<'_, crate::Result<crate::Referenced>> {
        self.inner.referenced_objects(repo)
    }

    async fn recorded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        self.inner.recorded_sizes(repo, ids).await
    }

    async fn unknown_objects(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<ObjectId>> {
        self.inner.unknown_objects(repo, ids).await
    }

    async fn reserve_upload(
        &self,
        repo: &RepoId,
        bytes: u64,
        cap: u64,
        now: chrono::DateTime<chrono::Utc>,
        ttl_secs: i64,
    ) -> crate::Result<crate::UploadReservation> {
        let competitor = self.first_reserve.swap(true, Ordering::SeqCst);
        if competitor && !self.first_record_done.load(Ordering::SeqCst) {
            self.wait_for(
                |g| g.first_record_done.load(Ordering::SeqCst),
                "reserve hold",
            )
            .await;
        }
        let out = self
            .inner
            .reserve_upload(repo, bytes, cap, now, ttl_secs)
            .await;
        if competitor {
            self.competitors.fetch_add(1, Ordering::SeqCst);
        }
        out
    }

    async fn release_upload(
        &self,
        repo: &RepoId,
        reservation: crate::UploadReservation,
    ) -> crate::Result<()> {
        self.inner.release_upload(repo, reservation).await
    }

    async fn unreferenced_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.inner.unreferenced_bytes(repo).await
    }

    async fn get_tree(&self, repo: &RepoId, id: &ObjectId) -> crate::Result<Option<Vec<u8>>> {
        self.inner.get_tree(repo, id).await
    }

    async fn path_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> crate::Result<Vec<crate::tree_index::PathEvent>> {
        self.inner.path_events(repo, path).await
    }

    async fn snapshot(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.snapshot(repo, commit).await
    }

    async fn get_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        id: RevisionId,
    ) -> crate::Result<Option<crate::Revision>> {
        self.inner.get_revision(repo, path, id).await
    }

    async fn snapshot_page(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .snapshot_page(repo, commit, prefix, after, limit)
            .await
    }

    async fn head_counts(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<crate::HeadCounts> {
        self.inner.head_counts(repo, commit).await
    }

    async fn list_head_revisions(
        &self,
        repo: &RepoId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.list_head_revisions(repo, after, limit).await
    }

    async fn history(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.history(repo, path, within).await
    }

    async fn history_page(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
        seek: crate::PathSeek,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .history_page(repo, path, within, seek, limit)
            .await
    }

    async fn history_commits(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        numbers: &[u64],
        window: usize,
    ) -> crate::Result<Vec<crate::HistoryCommit>> {
        self.inner.history_commits(repo, ids, numbers, window).await
    }

    async fn history_rows(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        below: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.history_rows(repo, commit, below, limit).await
    }

    async fn history_path_rows(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: &ObjectId,
        below: Option<u64>,
        limit: usize,
    ) -> crate::Result<Vec<(u64, crate::Revision)>> {
        self.inner
            .history_path_rows(repo, path, within, below, limit)
            .await
    }

    async fn path_last_change(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<ObjectId>> {
        self.inner.path_last_change(repo, commit, path).await
    }

    async fn history_first_parent(
        &self,
        repo: &RepoId,
        from: &ObjectId,
        numbers: &[u64],
    ) -> crate::Result<Option<ObjectId>> {
        self.inner.history_first_parent(repo, from, numbers).await
    }

    async fn author_records(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, Vec<String>>> {
        self.inner.author_records(repo, commits).await
    }

    async fn put_author_record(
        &self,
        repo: &RepoId,
        branch: &str,
        commit: &ObjectId,
        authors: &[String],
    ) -> crate::Result<()> {
        self.inner
            .put_author_record(repo, branch, commit, authors)
            .await
    }

    async fn fork_repo_with_events(
        &self,
        fork: RepoRecord,
        copy: &crate::ForkCopy,
        limits: crate::ForkLimits,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        self.inner
            .fork_repo_with_events(fork, copy, limits, events)
            .await
    }

    async fn fork_contents(
        &self,
        repo: &RepoId,
        head: &ObjectId,
    ) -> crate::Result<Vec<(ObjectId, u64)>> {
        self.inner.fork_contents(repo, head).await
    }

    async fn list_forks(&self, source: &RepoId) -> crate::Result<Vec<RepoRecord>> {
        self.inner.list_forks(source).await
    }

    async fn count_forks(&self, source: &RepoId) -> crate::Result<u64> {
        self.inner.count_forks(source).await
    }

    async fn create_repo_capped_with_events(
        &self,
        repo: RepoRecord,
        default_branch: &str,
        max_repos: Option<u64>,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        self.inner
            .create_repo_capped_with_events(repo, default_branch, max_repos, events)
            .await
    }

    async fn find_repo(&self, owner: &UserId, name: &str) -> crate::Result<Option<RepoRecord>> {
        self.inner.find_repo(owner, name).await
    }

    async fn find_repo_redirect(
        &self,
        owner: &UserId,
        name: &str,
    ) -> crate::Result<Option<RepoRecord>> {
        self.inner.find_repo_redirect(owner, name).await
    }

    async fn rename_owner(
        &self,
        old: &UserId,
        new: &UserId,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::Result<Vec<RepoRecord>> {
        self.inner.rename_owner(old, new, now).await
    }

    async fn get_repo(&self, id: &RepoId) -> crate::Result<Option<RepoRecord>> {
        self.inner.get_repo(id).await
    }

    async fn repos_by_id(&self, ids: &[RepoId]) -> crate::Result<Vec<RepoRecord>> {
        self.inner.repos_by_id(ids).await
    }

    async fn list_repos(&self, owner: Option<&UserId>) -> crate::Result<Vec<RepoRecord>> {
        self.inner.list_repos(owner).await
    }

    async fn list_public_repos(
        &self,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> crate::Result<Vec<RepoRecord>> {
        self.inner.list_public_repos(after, limit).await
    }

    async fn update_repo_with_events(
        &self,
        id: &RepoId,
        update: RepoUpdate,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        self.inner.update_repo_with_events(id, update, events).await
    }

    async fn delete_repo_with_events(
        &self,
        id: &RepoId,
        events: &[crate::EventDraft],
        audit: Option<&crate::NewAuditEvent>,
    ) -> crate::Result<bool> {
        self.inner.delete_repo_with_events(id, events, audit).await
    }

    async fn owner_usage(&self, owner: &UserId) -> crate::Result<crate::Usage> {
        self.inner.owner_usage(owner).await
    }

    async fn repo_usage(&self, repo: &RepoId) -> crate::Result<crate::RepoUsage> {
        self.inner.repo_usage(repo).await
    }

    async fn repo_breakdown(&self, repo: &RepoId) -> crate::Result<crate::RepoBreakdown> {
        self.inner.repo_breakdown(repo).await
    }

    async fn author_appears(&self, author: &UserId) -> crate::Result<bool> {
        self.inner.author_appears(author).await
    }
}
