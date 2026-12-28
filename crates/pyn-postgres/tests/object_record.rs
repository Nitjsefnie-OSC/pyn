use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use pyn_core::{
    ChangesetItem, Commit, FileMode, LfsObject, MetadataStore, Mode, NewRevision, ObjectId, Person,
    Principal, PushedCommit, PynError, RepoId, RepoPath, RepoRecord, RepoSettings, RevisionId,
    StorageCap, TusSession, UploadReservation, UserId, Visibility,
};
use pyn_postgres::PgMetadataStore;

const MIB: u64 = 1 << 20;

async fn store() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    )
}

fn id(n: u64) -> ObjectId {
    ObjectId::from_hex(pyn_object::Algorithm::Sha256, &format!("{n:064x}")).unwrap()
}

async fn repo(store: &PgMetadataStore, name: &str) -> RepoId {
    store
        .create_repo(RepoRecord {
            id: RepoId::new(name),
            owner: UserId::new("alice"),
            name: name.into(),
            visibility: Visibility::Private,
            settings: RepoSettings::default(),
            storage_cap: None,
            object_format: Default::default(),
            initial_policy: None,
            import_policy: None,
            created_at: Utc::now(),
            about: Default::default(),
            fork_of: None,
            restriction: None,
        })
        .await
        .unwrap();
    RepoId::new(name)
}

fn item(
    path: &str,
    content: ObjectId,
    size: u64,
    from_client: bool,
    base: Option<u64>,
) -> ChangesetItem {
    ChangesetItem {
        revision: NewRevision {
            path: RepoPath::new(path).unwrap(),
            content,
            file_mode: FileMode::Regular,
            author: UserId::new("alice"),
            person: Person::for_user(&UserId::new("alice"), None),
            message: "m".into(),
            created_at: Utc::now(),
            restored_from: None,
            mode: Mode::Exclusive,
            deleted: false,
            size,
            changeset: None,
            from_client,
            pieces: Vec::new(),
        },
        expected_head: base.map(RevisionId).into(),
        lock_holder: None,
    }
}

async fn commit(
    store: &PgMetadataStore,
    repo: &RepoId,
    items: Vec<ChangesetItem>,
) -> pyn_core::Result<()> {
    store
        .commit_changeset_on(repo, "main", items, Utc::now(), None)
        .await
        .map(|_| ())
}

/// The totals as a full sum over the stored rows.
async fn full_sum(store: &PgMetadataStore, repo: &str) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT
           COALESCE((SELECT SUM(size) FROM repo_objects WHERE repo = $1 AND chunks IS NULL AND first_path IS NOT NULL), 0)::bigint,
           COALESCE((SELECT SUM(size) FROM repo_objects WHERE repo = $1 AND chunks IS NULL AND first_path IS NULL), 0)::bigint,
           (COALESCE((SELECT SUM(size) FROM lfs_objects WHERE repo = $1 AND chunks IS NULL), 0)
            + COALESCE((SELECT SUM(size) FROM lfs_chunks WHERE repo = $1), 0))::bigint,
           COALESCE((SELECT SUM(bytes) FROM failed_uploads WHERE repo = $1), 0)::bigint",
    )
    .bind(repo)
    .fetch_one(store.pool())
    .await
    .unwrap()
}

async fn recorded(store: &PgMetadataStore, repo: &str) -> (i64, i64, i64, i64) {
    let t = store.repo_storage(&RepoId::new(repo)).await.unwrap();
    (
        t.named as i64,
        t.unnamed as i64,
        t.lfs as i64,
        t.leftover as i64,
    )
}

async fn agree(store: &PgMetadataStore, repo: &str) {
    assert_eq!(
        recorded(store, repo).await,
        full_sum(store, repo).await,
        "{repo}"
    );
}

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn totals_equal_a_full_sum_after_a_random_mix_of_operations() {
    let store = store().await;
    let repos: Vec<RepoId> = vec![repo(&store, "r0").await, repo(&store, "r1").await];
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut next = 1_000u64;
    let mut heads: std::collections::HashMap<(usize, String), u64> = Default::default();
    for step in 0..400 {
        let r = rng.next(2) as usize;
        let repo = &repos[r];
        match rng.next(7) {
            0 | 1 => {
                let n = rng.next(6);
                let pieces: Vec<(ObjectId, u64)> = (0..n)
                    .map(|_| (id(rng.next(40) + 1), (rng.next(4) + 1) * MIB))
                    .collect();
                next += 1;
                let total: u64 = pieces.iter().map(|(_, l)| l).sum::<u64>().max(1);
                store
                    .record_upload_pieces(
                        repo,
                        &id(next),
                        total,
                        &pieces,
                        u64::MAX,
                        UploadReservation(0),
                    )
                    .await
                    .unwrap();
                let path = format!("f{}", rng.next(8));
                let base = heads.get(&(r, path.clone())).copied();
                if commit(&store, repo, vec![item(&path, id(next), total, true, base)])
                    .await
                    .is_ok()
                {
                    *heads.entry((r, path)).or_default() += 1;
                }
            }
            2 => {
                next += 1;
                let path = format!("g{}", rng.next(8));
                let base = heads.get(&(r, path.clone())).copied();
                if commit(
                    &store,
                    repo,
                    vec![item(&path, id(next), rng.next(900) + 1, false, base)],
                )
                .await
                .is_ok()
                {
                    *heads.entry((r, path)).or_default() += 1;
                }
            }
            3 => {
                next += 1;
                let object = LfsObject {
                    oid: format!("{next:064x}"),
                    size: 2 * MIB,
                    object: id(next),
                    created_at: Utc::now(),
                    created_by: UserId::new("alice"),
                };
                let pieces = [(id(rng.next(30) + 100), MIB), (id(rng.next(30) + 100), MIB)];
                let pieces = if pieces[0].0 == pieces[1].0 {
                    &pieces[..1]
                } else {
                    &pieces[..]
                };
                store
                    .record_lfs_object_pieces(repo, &object, pieces, None)
                    .await
                    .unwrap();
            }
            4 => store
                .record_failed_upload(repo, rng.next(500) + 1)
                .await
                .unwrap(),
            5 => {
                store
                    .reclaim_failed_uploads(Some(repo), chrono::Duration::zero())
                    .await
                    .unwrap();
            }
            _ => {
                let _ = store.unreferenced_bytes(repo).await.unwrap();
            }
        }
        if step % 25 == 0 {
            for name in ["r0", "r1"] {
                agree(&store, name).await;
            }
        }
    }
    let mut fork = RepoRecord {
        id: RepoId::new("fork"),
        owner: UserId::new("bob"),
        name: "r0".into(),
        visibility: Visibility::Private,
        settings: RepoSettings::default(),
        storage_cap: None,
        object_format: Default::default(),
        initial_policy: None,
        import_policy: None,
        created_at: Utc::now(),
        about: Default::default(),
        fork_of: Some(repos[0].clone()),
        restriction: None,
    };
    fork.fork_of = Some(repos[0].clone());
    store
        .fork_repo_with_events(
            fork,
            &pyn_core::ForkCopy::All,
            pyn_core::ForkLimits::default(),
            &[],
        )
        .await
        .unwrap();
    for name in ["r0", "r1", "fork"] {
        agree(&store, name).await;
    }
    let (fork_named, fork_unnamed, fork_lfs, fork_leftover) = recorded(&store, "fork").await;
    let (named, unnamed, lfs, _) = recorded(&store, "r0").await;
    assert_eq!(
        (fork_named, fork_unnamed, fork_lfs, fork_leftover),
        (named, unnamed, lfs, 0)
    );
    assert!(store.delete_repo(&repos[0]).await.unwrap());
    assert_eq!(full_sum(&store, "r0").await, (0, 0, 0, 0));
    assert_eq!(recorded(&store, "r0").await, (0, 0, 0, 0));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM repo_storage WHERE repo = 'r0'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_push_naming_an_unknown_id_is_refused_and_inserts_nothing() {
    let store = store().await;
    let repo = repo(&store, "refuse").await;
    let before = recorded(&store, "refuse").await;
    let err = commit(&store, &repo, vec![item("a", id(5), 4, true, None)])
        .await
        .unwrap_err();
    assert!(matches!(err, pyn_core::PynError::ObjectMissing(_)), "{err}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM repo_objects WHERE repo = 'refuse'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    let revisions: i64 = sqlx::query_scalar("SELECT count(*) FROM revisions WHERE repo = 'refuse'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!((rows, revisions), (0, 0));
    assert_eq!(recorded(&store, "refuse").await, before);
}

/// Puts the repository back to what it was before the record: revisions only.
async fn forget(store: &PgMetadataStore, repo: &str) {
    sqlx::query("DELETE FROM repo_objects WHERE repo = $1")
        .bind(repo)
        .execute(store.pool())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_backfill_names_what_the_revisions_name_and_runs_again_without_change() {
    let store = store().await;
    let repo = repo(&store, "old").await;
    for n in 0..30u64 {
        let content = id(n + 1);
        let path = format!("p{}", n % 7);
        commit(
            &store,
            &repo,
            vec![item(
                &path,
                content,
                n + 1,
                false,
                (n >= 7).then_some(n / 7),
            )],
        )
        .await
        .unwrap();
    }
    let expected = recorded(&store, "old").await;
    assert_eq!(expected.0, (1..=30).sum::<i64>());
    forget(&store, "old").await;
    assert_eq!(recorded(&store, "old").await, (0, 0, 0, 0));
    let pool = store.pool().clone();
    assert_eq!(store.backfill_object_record().await.unwrap(), 30);
    assert_eq!(recorded(&store, "old").await, expected);
    agree(&store, "old").await;
    let first: (Option<String>, bool) = sqlx::query_as(
        "SELECT first_path, named_at IS NOT NULL FROM repo_objects WHERE repo = 'old' AND id = $1",
    )
    .bind(id(1).to_hex())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(first, (Some("p0".into()), true));
    assert_eq!(store.backfill_object_record().await.unwrap(), 0);
    assert_eq!(recorded(&store, "old").await, expected);
}

fn capped(repo: &RepoId) -> Option<StorageCap> {
    Some(StorageCap {
        owner: UserId::new("alice"),
        group: None,
        max_bytes: Some(1 << 50),
        repo_max_bytes: None,
        repository: format!("alice/{repo}"),
    })
}

/// One upload, commit, LFS object, leftover and lapsed session of a writer under a storage cap.
async fn write_round(
    store: &PgMetadataStore,
    repo: &RepoId,
    w: u64,
    n: u64,
) -> pyn_core::Result<()> {
    let key = 10_000 * (w + 1) + n;
    let pieces = [(id(1), MIB), (id(2 + n % 5), MIB)];
    let none = UploadReservation(0);
    store
        .record_upload_pieces(repo, &id(key), 2 * MIB, &pieces, u64::MAX, none)
        .await?;
    let file = item(&format!("w{w}/f{n}"), id(key), 2 * MIB, true, None);
    store
        .commit_changeset_on(repo, "main", vec![file], Utc::now(), capped(repo))
        .await?;
    let object = LfsObject {
        oid: format!("{key:064x}"),
        size: 2 * MIB,
        object: id(key + 500_000),
        created_at: Utc::now(),
        created_by: UserId::new("alice"),
    };
    let pieces = [(id(900 + n % 4), MIB), (id(950), MIB)];
    store
        .record_lfs_object_pieces(repo, &object, &pieces, capped(repo))
        .await?;
    store.record_failed_upload(repo, 7).await?;
    let lapsed = TusSession {
        repo: repo.clone(),
        oid: format!("{:064x}", key + 900_000),
        owner: UserId::new(format!("w{w}")),
        size: 10,
        offset: 0,
        parts: Vec::new(),
        created: Vec::new(),
        expires: Utc::now(),
        busy_until: None,
        upload: None,
    };
    store.tus_open(&lapsed, usize::MAX).await?;
    sqlx::query("UPDATE tus_sessions SET received = 5 WHERE repo = $1 AND oid = $2")
        .bind(repo.as_str())
        .bind(&lapsed.oid)
        .execute(store.pool())
        .await
        .unwrap();
    Ok(())
}

/// Waits until a write holds `repo` (or for ten seconds), so what follows meets it half way.
async fn until_held(store: &PgMetadataStore, repo: &RepoId) {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks, hashtextextended('repo-live:' || $1, 0) AS key
                 WHERE locktype = 'advisory' AND granted AND objsubid = 1
                   AND classid::bigint = (key >> 32) & 4294967295 AND objid::bigint = key & 4294967295)",
        )
        .bind(repo.as_str())
        .fetch_one(store.pool())
        .await
        .unwrap();
        if held {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn finished<T>(what: &str, task: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(Duration::from_secs(300), task)
        .await
        .unwrap_or_else(|_| panic!("{what} is stuck"))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn capped_writers_an_import_deletes_and_the_backfill_neither_deadlock_nor_drift() {
    let store = store().await;
    let kept = [repo(&store, "c0").await, repo(&store, "c1").await];
    let doomed: Vec<RepoId> = {
        let mut made = Vec::new();
        for n in 0..8 {
            made.push(repo(&store, &format!("b{n}")).await);
        }
        made
    };
    let (svc, objects) =
        pyn_core::contract::a_capped_import(store.clone(), store.clone(), "game").await;
    let game = RepoId::new("game");

    let mut tasks = Vec::new();
    for w in 0..6u64 {
        let (store, repo) = (store.clone(), kept[w as usize / 3].clone());
        tasks.push(tokio::spawn(async move {
            for n in 0..25 {
                write_round(&store, &repo, w, n).await.unwrap();
            }
        }));
    }
    for w in 0..2u64 {
        let (store, doomed) = (store.clone(), doomed.clone());
        tasks.push(tokio::spawn(async move {
            for repo in &doomed {
                for n in 0.. {
                    match write_round(&store, repo, w, n).await {
                        Ok(()) => {}
                        Err(PynError::RepoNotFound(_)) => break,
                        Err(e) => panic!("{repo}: {e}"),
                    }
                }
            }
        }));
    }
    let import = tokio::spawn(async move {
        let alice = Principal::unrestricted(UserId::new("alice"));
        svc.push_commits_recorded(&alice, "main", objects).await
    });
    let edits: Vec<_> = (0..4u64)
        .map(|e| {
            let (store, game) = (store.clone(), game.clone());
            tokio::spawn(async move {
                until_held(&store, &game).await;
                for n in 0..5 {
                    let path = format!("web/e{e}-{n}");
                    let edit = item(&path, id(700_000 + 10 * e + n), 9, false, None);
                    store
                        .commit_changeset_on(&game, "main", vec![edit], Utc::now(), capped(&game))
                        .await
                        .unwrap();
                }
            })
        })
        .collect();
    let deletes = {
        let (store, doomed): (pyn_core::contract::Store, _) = (store.clone(), doomed.clone());
        tokio::spawn(async move {
            for repo in &doomed {
                tokio::time::sleep(Duration::from_millis(400)).await;
                // Leftovers for the sweeps to take while the delete runs.
                for _ in 0..5 {
                    store.record_failed_upload(repo, 1).await.unwrap();
                }
                assert!(pyn_core::contract::delete_repo(&store, repo).await);
            }
        })
    };
    let done = Arc::new(AtomicBool::new(false));
    let mut background = Vec::new();
    {
        let (store, done) = (store.clone(), done.clone());
        background.push(tokio::spawn(async move {
            while !done.load(Ordering::Relaxed) {
                // The totals first, as every writer.
                let mut tx = store.pool().begin().await.unwrap();
                for stmt in [
                    "SELECT 1 FROM repo_storage ORDER BY repo FOR UPDATE",
                    "UPDATE repo_objects SET named_at = NULL WHERE first_path IS NOT NULL AND chunks IS NOT NULL",
                ] {
                    sqlx::query(stmt).execute(&mut *tx).await.unwrap();
                }
                tx.commit().await.unwrap();
                store.backfill_objects_in(50, usize::MAX).await.unwrap();
            }
        }));
    }
    for _ in 0..2 {
        let (store, done) = (store.clone(), done.clone());
        background.push(tokio::spawn(async move {
            while !done.load(Ordering::Relaxed) {
                store.tus_take_expired(None, Utc::now()).await.unwrap();
                store
                    .reclaim_failed_uploads(None, chrono::Duration::zero())
                    .await
                    .unwrap();
            }
        }));
    }
    finished("the deletes", deletes).await;
    for edit in edits {
        finished("an edit", edit).await;
    }
    match finished("the import", import).await {
        // An edit that came first leaves nothing to import into.
        Ok(_) | Err(PynError::NotFastForward(_)) => {}
        Err(e) => panic!("the import failed: {e}"),
    }
    for task in tasks {
        finished("a writer", task).await;
    }
    done.store(true, Ordering::Relaxed);
    for task in background {
        finished("the background work", task).await;
    }
    for repo in kept.iter().chain(&doomed).chain([&game]) {
        agree(&store, repo.as_str()).await;
    }
    let left: Vec<String> = sqlx::query_scalar("SELECT repo FROM repo_storage ORDER BY repo")
        .fetch_all(store.pool())
        .await
        .unwrap();
    assert_eq!(
        left,
        ["c0", "c1", "game"],
        "a deleted repository keeps totals"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_reclaim_waits_for_the_totals_before_it_takes_a_leftover() {
    let store = store().await;
    let repo = repo(&store, "left").await;
    store.record_failed_upload(&repo, 7).await.unwrap();
    let mut writer = store.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM repo_storage WHERE repo = 'left' FOR UPDATE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let reclaim = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .reclaim_failed_uploads(None, chrono::Duration::zero())
                .await
        })
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!reclaim.is_finished());
    sqlx::query("SELECT 1 FROM failed_uploads WHERE repo = 'left' FOR UPDATE NOWAIT")
        .execute(&mut *writer)
        .await
        .expect("the reclaim holds the leftover while it waits for the totals");
    writer.commit().await.unwrap();
    assert_eq!(finished("the reclaim", reclaim).await.unwrap(), 7);
    agree(&store, "left").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_size_the_store_cannot_tell_stays_unknown_and_the_rest_are_filled() {
    let store = store().await;
    let repo = repo(&store, "sizes").await;
    for n in 1..=3u64 {
        commit(
            &store,
            &repo,
            vec![item(&format!("p{n}"), id(n), 0, false, None)],
        )
        .await
        .unwrap();
    }
    let lookup = |_, _, object: ObjectId| async move {
        if object == id(2) {
            return Err(PynError::Storage("the store is away".into()));
        }
        Ok(Some(10))
    };
    assert_eq!(store.fill_unknown_sizes(lookup).await.unwrap(), 2);
    assert_eq!(recorded(&store, "sizes").await.0, 20);
    let found = |_, _, _| async { Ok(Some(10)) };
    assert_eq!(store.fill_unknown_sizes(found).await.unwrap(), 1);
    agree(&store, "sizes").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_backfill_stopped_part_way_resumes_to_the_same_totals() {
    let store = store().await;
    let repo = repo(&store, "killed").await;
    for n in 0..30u64 {
        commit(
            &store,
            &repo,
            vec![item(&format!("p{n}"), id(n + 1), n + 1, false, None)],
        )
        .await
        .unwrap();
    }
    let expected = recorded(&store, "killed").await;
    forget(&store, "killed").await;
    assert_eq!(store.backfill_objects_in(7, 2).await.unwrap(), 14);
    let part = recorded(&store, "killed").await;
    assert!(part.0 > 0 && part.0 < expected.0);
    agree(&store, "killed").await;
    assert_eq!(store.backfill_objects_in(7, usize::MAX).await.unwrap(), 16);
    assert_eq!(recorded(&store, "killed").await, expected);
    agree(&store, "killed").await;
}

/// The measurements take minutes, so they run only on request (`docs/ci.md`).
fn measuring() -> bool {
    std::env::var_os("PYN_MEASURE").is_some_and(|v| v == "1")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: needs PYN_DATABASE_URL and PYN_MEASURE=1"]
async fn measure_a_thousand_versions_of_a_one_gigabyte_file() {
    if !measuring() {
        return;
    }
    let store = store().await;
    let repo = repo(&store, "big").await;
    let started = Instant::now();
    let mut next = 1_000_000u64;
    let mut pieces: Vec<(ObjectId, u64)> = (0..1024).map(|i| (id(i + 1), MIB)).collect();
    let mut worst = std::time::Duration::ZERO;
    for round in 0..1000u64 {
        for k in 0..10 {
            next += 1;
            let at = ((round * 37 + k * 101) % 1024) as usize;
            pieces[at] = (id(next), MIB);
        }
        next += 1;
        let one = Instant::now();
        store
            .record_upload_pieces(
                &repo,
                &id(next),
                1024 * MIB,
                &pieces,
                u64::MAX,
                UploadReservation(0),
            )
            .await
            .unwrap();
        commit(
            &store,
            &repo,
            vec![item(
                "big.bin",
                id(next),
                1024 * MIB,
                true,
                (round > 0).then_some(round),
            )],
        )
        .await
        .unwrap();
        worst = worst.max(one.elapsed());
    }
    let took = started.elapsed();
    let t = store.repo_storage(&repo).await.unwrap();
    agree(&store, "big").await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM repo_objects WHERE repo = 'big'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    println!(
        "MEASURE versions: {took:?} total, {worst:?} slowest version, named {} MiB, {rows} rows",
        t.named / MIB
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: needs PYN_DATABASE_URL and PYN_MEASURE=1"]
async fn measure_an_import_with_a_million_pieces() {
    if !measuring() {
        return;
    }
    let store = store().await;
    let repo = repo(&store, "million").await;
    let pieces: Vec<(ObjectId, u64)> = (0..1_000_000u64).map(|i| (id(i + 1), 4096)).collect();
    let started = Instant::now();
    store
        .record_upload_pieces(
            &repo,
            &id(5_000_000),
            1_000_000 * 4096,
            &pieces,
            u64::MAX,
            UploadReservation(0),
        )
        .await
        .unwrap();
    let recorded_in = started.elapsed();
    let named = Instant::now();
    commit(
        &store,
        &repo,
        vec![item(
            "huge.bin",
            id(5_000_000),
            1_000_000 * 4096,
            true,
            None,
        )],
    )
    .await
    .unwrap();
    let named_in = named.elapsed();
    agree(&store, "million").await;
    println!(
        "MEASURE import: record {recorded_in:?}, naming {named_in:?}, named {}",
        recorded(&store, "million").await.0
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: needs PYN_DATABASE_URL and PYN_MEASURE=1"]
async fn measure_ten_million_rows() {
    if !measuring() {
        return;
    }
    let store = store().await;
    let repo = repo(&store, "ten").await;
    let pool = store.pool();
    let t = Instant::now();
    sqlx::query(
        "INSERT INTO repo_objects (repo, id, size, named_at, first_path)
         SELECT 'ten', lpad(to_hex(g), 64, '0'), 1000 + g % 5000, now(), 'p' || (g % 1000)
         FROM generate_series(1, 10000000) g",
    )
    .execute(pool)
    .await
    .unwrap();
    println!(
        "MEASURE ten million: insert with triggers {:?}",
        t.elapsed()
    );
    let t = Instant::now();
    let totals = recorded(&store, "ten").await;
    println!("MEASURE ten million: read the totals {:?}", t.elapsed());
    let t = Instant::now();
    let sum = full_sum(&store, "ten").await;
    println!("MEASURE ten million: a full sum {:?}", t.elapsed());
    assert_eq!(totals, sum);
    let t = Instant::now();
    store
        .record_upload_pieces(
            &repo,
            &id(20_000_000),
            3,
            &[],
            u64::MAX,
            UploadReservation(0),
        )
        .await
        .unwrap();
    commit(
        &store,
        &repo,
        vec![item("one.txt", id(20_000_000), 3, true, None)],
    )
    .await
    .unwrap();
    println!(
        "MEASURE ten million: one upload and commit {:?}",
        t.elapsed()
    );
    let t = Instant::now();
    sqlx::query("DELETE FROM repo_objects WHERE repo = 'ten' AND size < 1100")
        .execute(pool)
        .await
        .unwrap();
    println!(
        "MEASURE ten million: delete about 2% with triggers {:?}",
        t.elapsed()
    );
    agree(&store, "ten").await;
}

/// The lock step of migration 0117, taken while an old server's fork or delete holds one of the tables.
async fn migration_lock_step(store: &PgMetadataStore) -> Result<(), sqlx::Error> {
    let sql = include_str!("../migrations/0117_object_record.sql");
    let start = sql.find("DO $$").unwrap();
    let end = sql[start..].find("END $$;").unwrap() + start + "END $$;".len();
    let mut tx = store.pool().begin().await?;
    sqlx::raw_sql(&sql[start..end]).execute(&mut *tx).await?;
    tx.commit().await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_migration_takes_its_tables_without_deadlocking_with_a_fork_or_a_delete() {
    let store = store().await;
    repo(&store, "src").await;
    for order in [
        [
            "DELETE FROM lfs_objects WHERE repo = 'src'",
            "DELETE FROM repo_objects WHERE repo = 'src'",
        ],
        [
            "DELETE FROM repo_objects WHERE repo = 'src'",
            "DELETE FROM lfs_objects WHERE repo = 'src'",
        ],
    ] {
        let old = {
            let store = store.clone();
            tokio::spawn(async move {
                let mut tx = store.pool().begin().await.unwrap();
                for statement in order {
                    sqlx::query(statement).execute(&mut *tx).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
                tx.commit().await
            })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        migration_lock_step(&store)
            .await
            .expect("the migration waits its turn");
        finished("the old server's writer", old)
            .await
            .expect("the old server's writer is not the victim");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_backfill_leaves_a_repository_being_deleted_instead_of_deadlocking_with_it() {
    let store = store().await;
    let gone = repo(&store, "gone").await;
    let kept = repo(&store, "kept").await;
    for (repo, base) in [(&gone, 0u64), (&kept, 100)] {
        for n in 1..=5u64 {
            commit(
                &store,
                repo,
                vec![item(&format!("p{n}"), id(base + n), n, false, None)],
            )
            .await
            .unwrap();
        }
    }
    sqlx::query("UPDATE repo_objects SET named_at = NULL, first_path = NULL")
        .execute(store.pool())
        .await
        .unwrap();
    // The old server's delete: the repository's exclusive hold first, then its object rows.
    let mut delete = store.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('repo-live:gone', 0))")
        .execute(&mut *delete)
        .await
        .unwrap();
    sqlx::query("DELETE FROM repo_objects WHERE repo = 'gone' AND id = $1")
        .bind(id(1).to_hex())
        .execute(&mut *delete)
        .await
        .unwrap();
    let backfill = {
        let store = store.clone();
        tokio::spawn(async move { store.backfill_objects_in(10, usize::MAX).await })
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        backfill.is_finished(),
        "the backfill waits for the delete instead of passing it by"
    );
    backfill.await.unwrap().unwrap();
    sqlx::query("DELETE FROM repo_objects WHERE repo = 'gone'")
        .execute(&mut *delete)
        .await
        .unwrap();
    delete.commit().await.unwrap();
    agree(&store, "kept").await;
    assert_eq!(recorded(&store, "kept").await.0, 15);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn damaged_objects_do_not_hold_back_the_sizes_after_them_at_the_next_start() {
    let store = store().await;
    let repo = repo(&store, "damaged").await;
    for n in 1..=12u64 {
        commit(
            &store,
            &repo,
            vec![item(&format!("p{n}"), id(n), 0, false, None)],
        )
        .await
        .unwrap();
    }
    let damaged = |_, _, object: ObjectId| async move {
        let hex = object.to_hex();
        if hex >= id(2).to_hex() && hex <= id(11).to_hex() {
            return Err(PynError::Storage("unreadable".into()));
        }
        Ok(Some(10))
    };
    assert_eq!(store.fill_unknown_sizes(damaged).await.unwrap(), 1);
    let all = |_, _, _| async { Ok(Some(10)) };
    assert_eq!(store.fill_unknown_sizes(all).await.unwrap(), 1);
    assert_eq!(store.fill_unknown_sizes(all).await.unwrap(), 10);
    agree(&store, "damaged").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_push_naming_a_server_made_object_before_the_backfill_keeps_its_first_path() {
    let store = store().await;
    let repo = repo(&store, "window").await;
    commit(&store, &repo, vec![item("first", id(7), 7, false, None)])
        .await
        .unwrap();
    forget(&store, "window").await;
    commit(&store, &repo, vec![item("second", id(7), 7, true, None)])
        .await
        .unwrap();
    store.backfill_object_record().await.unwrap();
    let first: Option<String> =
        sqlx::query_scalar("SELECT first_path FROM repo_objects WHERE repo = 'window' AND id = $1")
            .bind(id(7).to_hex())
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(first.as_deref(), Some("first"));
    agree(&store, "window").await;
}

/// A push of one commit on `parent` that names `items`, through the store's push path.
async fn push(
    store: &PgMetadataStore,
    repo: &RepoId,
    parent: ObjectId,
    n: u64,
    items: Vec<ChangesetItem>,
) -> pyn_core::Result<()> {
    let who = Person::for_user(&UserId::new("alice"), None);
    let record = Commit {
        id: id(9_000 + n),
        parents: vec![parent],
        tree: id(9_500 + n),
        author: who.clone(),
        committer: who,
        authored_at: Utc::now(),
        created_at: Utc::now(),
        message: "m".into(),
        signature: None,
        changeset: None,
        raw: Vec::new(),
        revisions: Vec::new(),
    };
    let commit = PushedCommit {
        record,
        trees: Vec::new(),
        items: items.into_iter().map(|i| i.revision).collect(),
        unlocked: Vec::new(),
        adopted: Vec::new(),
        lines: Vec::new(),
        taken: Vec::new(),
        known: false,
        side: false,
    };
    store
        .push_commits_on(
            repo,
            "main",
            vec![commit],
            &UserId::new("alice"),
            Utc::now(),
            None,
        )
        .await
        .map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_pushed_commit_naming_a_client_id_nobody_uploaded_is_refused_and_inserts_nothing() {
    let store = store().await;
    let repo = repo(&store, "pushed").await;
    let tip = store
        .commit_changeset_on(
            &repo,
            "main",
            vec![item("a", id(1), 1, false, None)],
            Utc::now(),
            None,
        )
        .await
        .unwrap()[0]
        .commit;
    let before = recorded(&store, "pushed").await;
    let err = push(&store, &repo, tip, 1, vec![item("b", id(2), 4, true, None)])
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM repo_objects WHERE repo = 'pushed'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(recorded(&store, "pushed").await, before);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_pushed_commit_naming_a_server_made_object_before_the_backfill_keeps_its_record() {
    let store = store().await;
    let repo = repo(&store, "pushwindow").await;
    let tip = store
        .commit_changeset_on(
            &repo,
            "main",
            vec![item("first", id(7), 7, false, None)],
            Utc::now(),
            None,
        )
        .await
        .unwrap()[0]
        .commit;
    forget(&store, "pushwindow").await;
    push(
        &store,
        &repo,
        tip,
        1,
        vec![item("second", id(7), 7, true, None)],
    )
    .await
    .unwrap();
    let row: (Option<String>, bool) = sqlx::query_as(
        "SELECT first_path, named_at < (SELECT created_at FROM commits WHERE repo = 'pushwindow' AND id = $2)
         FROM repo_objects WHERE repo = 'pushwindow' AND id = $1",
    )
    .bind(id(7).to_hex())
    .bind(id(9_001).to_hex())
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(row, (Some("first".to_string()), true));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn damaged_objects_at_the_start_do_not_stall_the_scan() {
    let store = store().await;
    let repo = repo(&store, "stalled").await;
    for n in 1..=12u64 {
        commit(
            &store,
            &repo,
            vec![item(&format!("p{n}"), id(n), 0, false, None)],
        )
        .await
        .unwrap();
    }
    let damaged = |_, _, object: ObjectId| async move {
        if object.to_hex() <= id(10).to_hex() {
            return Err(PynError::Storage("unreadable".into()));
        }
        Ok(Some(10))
    };
    assert_eq!(store.fill_unknown_sizes(damaged).await.unwrap(), 0);
    let all = |_, _, _| async { Ok(Some(10)) };
    assert_eq!(store.fill_unknown_sizes(all).await.unwrap(), 2);
    agree(&store, "stalled").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn content_the_backfill_has_not_named_still_reads_and_takes_no_upload_room() {
    let store = store().await;
    let repo = repo(&store, "unfilled").await;
    for (path, n) in [("a", 5), ("b", 6)] {
        commit(&store, &repo, vec![item(path, id(n), n, false, None)])
            .await
            .unwrap();
    }
    sqlx::query("UPDATE repo_objects SET named_at = NULL, first_path = NULL")
        .execute(store.pool())
        .await
        .unwrap();
    // One content has its old row, the other none at all.
    sqlx::query("DELETE FROM repo_objects WHERE id = $1")
        .bind(id(6).to_hex())
        .execute(store.pool())
        .await
        .unwrap();
    for n in [5, 6] {
        assert!(store.has_content(&repo, &id(n)).await.unwrap(), "{n}");
    }
    let sizes = store.content_sizes(&repo, &[id(5), id(6)]).await.unwrap();
    assert_eq!((sizes.get(&id(5)), sizes.get(&id(6))), (Some(&5), Some(&6)));
    assert_eq!(
        store.unknown_objects(&repo, &[id(5), id(6)]).await.unwrap(),
        []
    );
    assert_eq!(store.unreferenced_bytes(&repo).await.unwrap(), 0);
    store
        .record_upload_pieces(&repo, &id(8), 3, &[], 3, UploadReservation(0))
        .await
        .unwrap();
    store
        .record_assembled(&repo, &id(9), 0, &[id(6)], 3)
        .await
        .unwrap();
    // A row from before sizes were kept says 0: it is left out unless another of the same content knows.
    sqlx::query("UPDATE revisions SET size = 0 WHERE content = $1")
        .bind(id(6).to_hex())
        .execute(store.pool())
        .await
        .unwrap();
    let sizes = store.content_sizes(&repo, &[id(6)]).await.unwrap();
    assert_eq!(sizes.get(&id(6)), None);
    commit(&store, &repo, vec![item("c", id(6), 6, false, None)])
        .await
        .unwrap();
    sqlx::query("UPDATE repo_objects SET named_at = NULL WHERE id = $1")
        .bind(id(6).to_hex())
        .execute(store.pool())
        .await
        .unwrap();
    let sizes = store.content_sizes(&repo, &[id(6)]).await.unwrap();
    assert_eq!(sizes.get(&id(6)), Some(&6));
}

/// A file of `n` MiB in the store, recorded and committed without its list, as before the upgrade.
async fn stored_large(
    store: &PgMetadataStore,
    content: &dyn pyn_core::ObjectStore,
    repo: &RepoId,
    path: &str,
    seed: u64,
) -> (ObjectId, u64) {
    let mut rng = Rng(seed);
    let bytes: Vec<u8> = (0..3 * MIB).map(|_| rng.next(256) as u8).collect();
    let file = content.put(bytes).await.unwrap();
    store
        .record_upload(repo, &file, 3 * MIB, u64::MAX, UploadReservation(0))
        .await
        .unwrap();
    commit(store, repo, vec![item(path, file, 3 * MIB, true, None)])
        .await
        .unwrap();
    (file, 3 * MIB)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn lists_are_read_from_the_store_and_an_unreadable_manifest_leaves_only_its_repository_unread()
 {
    use pyn_core::{Area, ObjectBackend, RepoScope, Space};

    let store = store().await;
    let alice = UserId::new("alice");
    pyn_core::AccessStore::create_user(store.as_ref(), &alice, Utc::now())
        .await
        .unwrap();
    let account = pyn_core::AccessStore::account(store.as_ref(), &alice)
        .await
        .unwrap()
        .unwrap()
        .id;
    let raw: Arc<dyn ObjectBackend> = Arc::new(pyn_core::memory::MemoryObjectStore::default());
    let backend = pyn_core::ChunkedBackend::new(raw.clone());
    let space = |repo: &str| {
        Space::repo(
            &RepoScope::new(account.clone(), RepoId::new(repo)),
            Area::Content,
        )
    };
    let (good, bad) = (repo(&store, "good").await, repo(&store, "bad").await);
    let content = backend.store(&space("good"));
    let (file, size) = stored_large(&store, content.as_ref(), &good, "big.bin", 7).await;
    stored_large(&store, backend.store(&space("bad")).as_ref(), &bad, "ok", 8).await;
    for n in 77..90 {
        let broken = id(n);
        raw.store(&space("bad"))
            .put_manifest(&broken, b"junk".to_vec())
            .await
            .unwrap();
        store
            .record_upload(&bad, &broken, 2 * MIB, u64::MAX, UploadReservation(0))
            .await
            .unwrap();
    }
    sqlx::query("UPDATE repo_storage SET pieces_read_at = NULL")
        .execute(store.pool())
        .await
        .unwrap();
    let counting = |repo: RepoId| {
        let store = store.clone();
        async move { store.repo_usage(&repo).await.unwrap().still_counting }
    };
    assert!(counting(good.clone()).await);

    let account_of = |_| {
        let account = account.clone();
        async move { Ok(Some(account)) }
    };
    let read = store.read_piece_lists(&backend, account_of).await.unwrap();
    assert_eq!(read, 2, "the readable files of both repositories");
    assert!(!counting(good.clone()).await);
    assert!(counting(bad.clone()).await);
    let pieces = content.pieces_of(&file).await.unwrap();
    assert!(pieces.len() > 1);
    assert_eq!(
        store
            .recorded_pieces(&good, Area::Content, &file)
            .await
            .unwrap(),
        Some(pieces.iter().map(|(p, _)| *p).collect())
    );
    assert_eq!(recorded(&store, "good").await, (size as i64, 0, 0, 0));
    agree(&store, "good").await;
    agree(&store, "bad").await;
    assert_eq!(
        store.read_piece_lists(&backend, account_of).await.unwrap(),
        0,
        "a second run has nothing left to record"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn each_planted_record_fault_is_reported() {
    let store = store().await;
    let name = repo(&store, "r").await;
    commit(&store, &name, vec![item("a", id(1), 10, false, None)])
        .await
        .unwrap();
    commit(&store, &name, vec![item("b", id(2), 20, false, None)])
        .await
        .unwrap();
    assert_eq!(store.record_faults().await.unwrap(), (Vec::new(), 0));

    for sql in [
        "DELETE FROM repo_objects WHERE id = $1",
        "UPDATE repo_objects SET size = 0 WHERE id = $2",
        "UPDATE repo_storage SET named_bytes = named_bytes + 1 WHERE repo = 'r'",
    ] {
        sqlx::query(sql)
            .bind(id(1).to_hex())
            .bind(id(2).to_hex())
            .execute(store.pool())
            .await
            .unwrap();
    }
    let (faults, _) = store.record_faults().await.unwrap();
    let found = |part: &str| faults.iter().filter(|f| f.contains(part)).count();
    assert_eq!(
        (
            found("no named row"),
            found("size is unknown"),
            found("totals differ")
        ),
        (1, 1, 1),
        "{faults:?}"
    );
}
