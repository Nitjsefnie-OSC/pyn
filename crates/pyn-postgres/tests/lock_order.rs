//! Statements that take several rows of `locks` in a repository take them by path bytewise, whatever the collation of the
//! database, so no two transactions hold each other's next row.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{TimeDelta, Utc};
use pyn_core::commit_record::{draft_commit, tree_of};
use pyn_core::{
    AccessStore, AgentAccess, ChangesetItem, Claimant, FileMode, MetadataStore, Mode, NewRevision,
    ObjectId, Person, PushedCommit, PynError, RenameOutcome, RepoId, RepoPath, RepoRecord,
    RepoSettings, Result, RevisionId, TokenRecord, UserId, Visibility, fixtures,
};
use pyn_postgres::PgMetadataStore;
use sqlx::PgPool;

/// Bytewise the first of the two; by language, as `store` sorts them, the second.
const ZETA: &str = "Zeta.png";
const ALPHA: &str = "alpha.png";

pub(crate) async fn scratch() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    )
}

/// A store whose locks sort by language, as in a database made with such a collation.
async fn store() -> Arc<PgMetadataStore> {
    let store = scratch().await;
    sqlx::query("ALTER TABLE locks ALTER COLUMN path TYPE text COLLATE \"en-x-icu\"")
        .execute(store.pool())
        .await
        .unwrap();
    let sorted: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM unnest(ARRAY['Zeta.png', 'alpha.png']) AS t(name) ORDER BY name COLLATE \"en-x-icu\"",
    )
    .fetch_all(store.pool())
    .await
    .unwrap();
    assert_eq!(sorted, [ALPHA, ZETA]);
    store
}

pub(crate) fn user(name: &str) -> UserId {
    UserId::new(name)
}

pub(crate) fn path(p: &str) -> RepoPath {
    RepoPath::new(p).unwrap()
}

/// An exclusive version of a file that `holder` checks in under their lock, or a new one that needs none.
pub(crate) fn item(p: &str, base: Option<u64>, holder: Option<&UserId>) -> ChangesetItem {
    let author = holder.cloned().unwrap_or_else(|| user("alice"));
    let name: u64 = p.bytes().map(u64::from).sum();
    let content = format!("{:064x}", name + base.unwrap_or(0) * 10_000);
    ChangesetItem {
        revision: NewRevision {
            path: path(p),
            content: ObjectId::from_hex(pyn_object::Algorithm::Sha256, &content).unwrap(),
            file_mode: FileMode::Regular,
            person: Person::for_user(&author, None),
            author,
            message: "m".into(),
            created_at: Utc::now(),
            restored_from: None,
            mode: Mode::Exclusive,
            deleted: false,
            size: 1,
            changeset: None,
            from_client: false,
            pieces: Vec::new(),
        },
        expected_head: base.map(RevisionId).into(),
        lock_holder: holder.map(Claimant::from),
    }
}

/// A repository of `owner` with `files` at their first revision. Tests share the database's advisory locks, so each
/// takes an id of its own.
pub(crate) async fn repo(
    store: &PgMetadataStore,
    id: &str,
    owner: &str,
    files: &[&str],
) -> RepoRecord {
    let record = RepoRecord {
        id: RepoId::new(id),
        owner: user(owner),
        name: id.into(),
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
    };
    store.create_repo(record.clone()).await.unwrap();
    let items = files.iter().map(|p| item(p, None, None)).collect();
    store
        .commit_changeset_on(&record.id, "main", items, Utc::now(), None)
        .await
        .unwrap();
    record
}

/// Locks `paths` in the order given, which is also that of the rows in the table.
pub(crate) async fn lock(store: &PgMetadataStore, repo: &RepoId, who: &Claimant, paths: &[&str]) {
    let now = Utc::now();
    for p in paths {
        store
            .acquire_lock_with_events(
                repo,
                &path(p),
                who,
                now,
                now + TimeDelta::hours(1),
                100,
                None,
                None,
                false,
                None,
                None,
            )
            .await
            .unwrap();
    }
}

/// Pushes one commit in which `who` changes `paths`, all the files of the repository.
async fn push(
    store: Arc<PgMetadataStore>,
    repo: RepoId,
    who: UserId,
    paths: [&str; 2],
) -> Result<()> {
    let main = store.get_branch(&repo, "main").await?.unwrap();
    let items: Vec<NewRevision> = paths
        .iter()
        .map(|p| item(p, Some(1), Some(&who)).revision)
        .collect();
    let tree = tree_of(items.iter().map(NewRevision::tree_change).collect())?;
    let author = Person::for_user(&who, None);
    let parents = main.head.into_iter().collect();
    let draft = draft_commit(parents, tree, &author, "m", Utc::now(), None)?;
    let commit = PushedCommit {
        record: draft.record,
        trees: draft.trees,
        items,
        unlocked: Vec::new(),
        adopted: Vec::new(),
        lines: Vec::new(),
        taken: Vec::new(),
        known: false,
        side: false,
    };
    store
        .push_commits_on(&repo, "main", vec![commit], &who, Utc::now(), None)
        .await
        .map(|_| ())
}

async fn renew_all(store: Arc<PgMetadataStore>, repo: RepoId, who: UserId) -> Result<()> {
    let now = Utc::now();
    let until = now + TimeDelta::hours(2);
    store
        .renew_locks(&repo, &Claimant::from(&who), None, now, until, None, None)
        .await
        .map(|_| ())
}

/// Waits until `n` backends wait for `pid`, directly or behind one another, or `ended` says that one no longer does.
/// A concurrent index build waiting out a queued transaction is not one of them.
pub(crate) async fn behind(pool: &PgPool, pid: i32, n: i64, ended: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let found: i64 = sqlx::query_scalar(
            "WITH RECURSIVE waiting(pid) AS (
                 SELECT $1::int4
                 UNION
                 SELECT a.pid FROM pg_stat_activity a JOIN waiting w ON w.pid = ANY(pg_blocking_pids(a.pid))
                 WHERE a.wait_event IS DISTINCT FROM 'virtualxid'
             )
             SELECT count(*) - 1 FROM waiting",
        )
        .bind(pid)
        .fetch_one(pool)
        .await
        .unwrap();
        if found >= n || ended() {
            return;
        }
        assert!(Instant::now() < deadline, "{found} of {n} backends wait");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(crate) async fn finished<T>(task: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), task)
        .await
        .expect("a transaction is stuck")
        .unwrap()
}

/// Holds the lock row of `held` until `first` and then `second` wait for it, lets go and returns how each ended.
async fn crossed<A: Send + 'static, B: Send + 'static>(
    store: &PgMetadataStore,
    held: &str,
    first: impl Future<Output = A> + Send + 'static,
    second: impl Future<Output = B> + Send + 'static,
) -> (A, B) {
    let mut holder = store.pool().begin().await.unwrap();
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM locks WHERE path = $1 FOR UPDATE")
            .bind(held)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
    let first = tokio::spawn(first);
    behind(store.pool(), pid, 1, || first.is_finished()).await;
    let second = tokio::spawn(second);
    behind(store.pool(), pid, 2, || second.is_finished()).await;
    holder.rollback().await.unwrap();
    (finished(first).await, finished(second).await)
}

async fn locks_left(store: &PgMetadataStore) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM locks")
        .fetch_one(store.pool())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_push_and_a_renewal_of_every_lock_do_not_deadlock() {
    // In the second pair the push holds `b.png` itself and `a.png` through the lock on another spelling.
    for (id, files, locked, held) in [
        ("order-push", [ZETA, ALPHA], [ALPHA, ZETA], ZETA),
        (
            "order-spelling",
            ["a.png", "b.png"],
            ["A.png", "b.png"],
            "b.png",
        ),
    ] {
        let store = store().await;
        let repo = repo(&store, id, "alice", &files).await.id;
        let alice = user("alice");
        lock(&store, &repo, &Claimant::from(&alice), &locked).await;
        let (pushed, renewed) = crossed(
            &store,
            held,
            push(store.clone(), repo.clone(), alice.clone(), files),
            renew_all(store.clone(), repo, alice),
        )
        .await;
        pushed.unwrap();
        renewed.unwrap();
        assert_eq!(locks_left(&store).await, 0, "the push used the locks");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_check_in_and_a_renewal_of_every_lock_do_not_deadlock_in_any_order_of_items() {
    for (id, files, renews_first) in [
        ("order-items", [ZETA, ALPHA], false),
        ("order-items-turned", [ALPHA, ZETA], true),
    ] {
        let store = store().await;
        let repo = repo(&store, id, "alice", &files).await.id;
        let alice = user("alice");
        lock(&store, &repo, &Claimant::from(&alice), &[ALPHA, ZETA]).await;
        let check_in = {
            let (store, repo, alice) = (store.clone(), repo.clone(), alice.clone());
            async move {
                let items = files.map(|p| item(p, Some(1), Some(&alice))).into();
                store
                    .commit_changeset_on(&repo, "main", items, Utc::now(), None)
                    .await
                    .map(|_| ())
            }
        };
        let renew = renew_all(store.clone(), repo, alice);
        let (first, second) = match renews_first {
            true => crossed(&store, ZETA, renew, check_in).await,
            false => crossed(&store, ZETA, check_in, renew).await,
        };
        first.unwrap();
        second.unwrap();
        assert_eq!(locks_left(&store).await, 0, "the check-in used the locks");
    }
}

/// An agent token of `alice` for the repository.
async fn agent_token(store: &PgMetadataStore, repo: &RepoId) -> TokenRecord {
    let now = Utc::now();
    let token = TokenRecord {
        agent: Some(AgentAccess::Granted),
        expires_at: Some(now + TimeDelta::days(1)),
        ..fixtures::token_record("aaaaaaaaaaaa", "alice", &[], vec![repo.clone()], now)
    };
    store.create_token(token.clone()).await.unwrap();
    token
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_release_of_an_agents_locks_deadlocks_with_no_push_or_deletion() {
    for (id, deletes) in [("order-agent", false), ("order-agent-gone", true)] {
        let store = store().await;
        let alice = user("alice");
        store.create_user(&alice, Utc::now()).await.unwrap();
        let repo = repo(&store, id, "alice", &[ZETA, ALPHA]).await.id;
        let token = agent_token(&store, &repo).await;
        let agent = Claimant::new(&alice, token.agent_view(), false);
        lock(&store, &repo, &agent, &[ALPHA, ZETA]).await;
        let revoke = {
            let store = store.clone();
            async move { store.revoke_token(&token.id, Utc::now()).await }
        };
        let revoked = if deletes {
            let delete = {
                let (store, repo) = (store.clone(), repo.clone());
                async move { store.delete_repo(&repo).await }
            };
            let (revoked, deleted) = crossed(&store, ZETA, revoke, delete).await;
            assert!(
                matches!(deleted, Ok(true) | Err(PynError::ServerBusy)),
                "{deleted:?}"
            );
            revoked
        } else {
            let push = push(store.clone(), repo, user("bob"), [ZETA, ALPHA]);
            let (pushed, revoked) = crossed(&store, ZETA, push, revoke).await;
            assert!(
                matches!(pushed, Err(PynError::LockHeld { .. })),
                "{pushed:?}"
            );
            revoked
        };
        assert!(revoked.unwrap());
        assert_eq!(locks_left(&store).await, 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_renamed_account_and_the_end_of_its_agent_token_do_not_deadlock() {
    let store = store().await;
    let alice = user("alice");
    store.create_user(&alice, Utc::now()).await.unwrap();
    let repo = repo(&store, "order-token", "carol", &[ZETA]).await.id;
    let token = agent_token(&store, &repo).await;
    let agent = Claimant::new(&alice, token.agent_view(), false);
    lock(&store, &repo, &agent, &[ZETA]).await;
    let rename = {
        let store = store.clone();
        async move {
            store
                .rename_account(&alice, &user("alicia"), Utc::now(), &[])
                .await
        }
    };
    let revoke = {
        let store = store.clone();
        async move { store.revoke_token(&token.id, Utc::now()).await }
    };
    let (renamed, revoked) = crossed(&store, ZETA, rename, revoke).await;
    assert!(
        matches!(renamed, Ok(RenameOutcome::Renamed { .. })),
        "{renamed:?}"
    );
    assert!(revoked.unwrap());
    assert_eq!(locks_left(&store).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_renamed_or_purged_account_and_its_push_do_not_deadlock() {
    for (id, purged) in [("order-renamed", false), ("order-purged", true)] {
        let store = store().await;
        let (alice, now) = (user("alice"), Utc::now());
        store.create_user(&alice, now).await.unwrap();
        sqlx::query(
            "ALTER TABLE locks ADD CONSTRAINT locks_owner_fk FOREIGN KEY (owner) REFERENCES users (id)
                 ON UPDATE CASCADE ON DELETE CASCADE NOT VALID",
        )
        .execute(store.pool())
        .await
        .unwrap();
        let repo = repo(&store, id, "carol", &[ZETA, ALPHA]).await.id;
        lock(&store, &repo, &Claimant::from(&alice), &[ALPHA, ZETA]).await;
        if purged {
            store.disable_account(&alice, now, None).await.unwrap();
        }
        let push = push(store.clone(), repo, alice.clone(), [ZETA, ALPHA]);
        let change = {
            let store = store.clone();
            async move {
                match purged {
                    true => store
                        .purge_account_with_events(&alice, now, now, &[], None)
                        .await
                        .map(|_| ()),
                    false => store
                        .rename_account(&alice, &user("alicia"), now, &[])
                        .await
                        .map(|_| ()),
                }
            }
        };
        let (pushed, changed) = crossed(&store, ZETA, push, change).await;
        pushed.unwrap();
        changed.unwrap();
        let left = store.account(&user("alice")).await.unwrap();
        assert!(left.is_none(), "{left:?}");
    }
}
