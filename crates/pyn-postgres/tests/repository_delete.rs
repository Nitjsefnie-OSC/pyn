//! A deletion of a repository waits only briefly for whoever holds it, changes nothing when it gives up, and never
//! deadlocks with the rename of an account.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use pyn_core::memory::MemoryObjectStore;
use pyn_core::{
    AccessService, AccessStore, AuditAction, AuditQuery, AuditScope, AuditStore, Claimant,
    Credential, Identity, MemoryLimitEvents, MetadataStore, PynError, RenameOutcome, RepoId,
    RepoUpdate, Repositories, Rules, SystemClock,
};
use pyn_postgres::PgMetadataStore;
use sqlx::{PgConnection, Postgres, Transaction};

use crate::lock_order::{behind, finished, lock, path, repo, scratch, user};

async fn pid(conn: &mut PgConnection) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(conn)
        .await
        .unwrap()
}

/// A transaction that holds the repository as a write of it does.
async fn writing(store: &PgMetadataStore, repo: &RepoId) -> Transaction<'static, Postgres> {
    let mut writer = store.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(format!("repo-live:{repo}"))
        .execute(&mut *writer)
        .await
        .unwrap();
    writer
}

/// How many rows each table with a `repo` column holds of the repository.
async fn rows_of(store: &PgMetadataStore, repo: &RepoId) -> Vec<(String, i64)> {
    let mut held = Vec::new();
    for table in pyn_postgres::REPO_KEYED {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} WHERE repo = $1"
        )))
        .bind(repo.as_str())
        .fetch_one(store.pool())
        .await
        .unwrap();
        held.push((table.to_string(), n));
    }
    held
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_deletion_behind_a_long_write_gives_up_and_lets_the_writers_behind_it_go_on() {
    let store = scratch().await;
    let id = repo(&store, "delete-busy", "alice", &["a.png"]).await.id;
    lock(&store, &id, &Claimant::from(&user("alice")), &["a.png"]).await;
    let before = rows_of(&store, &id).await;

    let mut long = writing(&store, &id).await;
    let holder = pid(&mut long).await;
    let started = Instant::now();
    let delete = {
        let (store, id) = (store.clone(), id.clone());
        tokio::spawn(async move { store.delete_repo(&id).await })
    };
    behind(store.pool(), holder, 1, || delete.is_finished()).await;
    // It waits behind the deletion, which wants the repository for itself.
    let next = {
        let (store, id) = (store.clone(), id.clone());
        tokio::spawn(async move { store.delete_tag(&id, "none").await })
    };
    behind(store.pool(), holder, 2, || {
        delete.is_finished() || next.is_finished()
    })
    .await;
    let refused = finished(delete).await;
    assert!(matches!(refused, Err(PynError::ServerBusy)), "{refused:?}");
    assert!(started.elapsed() < Duration::from_secs(30));
    let next = finished(next).await;
    assert!(matches!(next, Err(PynError::TagNotFound(_))), "{next:?}");
    assert!(store.get_repo(&id).await.unwrap().is_some());
    assert_eq!(rows_of(&store, &id).await, before);

    long.rollback().await.unwrap();
    assert!(store.delete_repo(&id).await.unwrap());
    assert!(store.get_repo(&id).await.unwrap().is_none());
    let left = rows_of(&store, &id).await;
    assert!(left.iter().all(|(_, n)| *n == 0), "{left:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_deletion_that_waits_for_a_rename_holds_up_no_writer() {
    let store = scratch().await;
    let id = repo(&store, "delete-renaming", "alice", &["a.png"])
        .await
        .id;
    let bob = user("bob");
    store.create_user(&bob, Utc::now()).await.unwrap();
    let mut held = store.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM users WHERE id = 'bob' FOR UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let holder = pid(&mut held).await;
    let rename = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .rename_account(&bob, &user("robert"), Utc::now(), &[])
                .await
        })
    };
    behind(store.pool(), holder, 1, || rename.is_finished()).await;
    let delete = {
        let (store, id) = (store.clone(), id.clone());
        tokio::spawn(async move { store.delete_repo(&id).await })
    };
    behind(store.pool(), holder, 2, || delete.is_finished()).await;
    let free: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock_shared(hashtextextended('repo-live:delete-renaming', 0))",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(free, "the deletion holds the repository while it waits");
    let refused = finished(delete).await;
    assert!(matches!(refused, Err(PynError::ServerBusy)), "{refused:?}");
    held.rollback().await.unwrap();
    let renamed = finished(rename).await;
    assert!(
        matches!(renamed, Ok(RenameOutcome::Renamed { .. })),
        "{renamed:?}"
    );
    assert!(store.delete_repo(&id).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_refused_deletion_leaves_no_entry_and_no_event_and_the_repository_in_use() {
    let store = scratch().await;
    let clock = Arc::new(SystemClock);
    let events = Arc::new(MemoryLimitEvents::new());
    let access = AccessService::new(store.clone(), clock.clone(), events)
        .with_registry(store.clone())
        .with_audit(store.clone());
    let repos = Arc::new(Repositories::new(
        store.clone(),
        Arc::new(MemoryObjectStore::new()),
        store.clone(),
        Arc::new(access),
        clock,
        Rules::empty(),
    ));
    let alice = Identity {
        user: user("alice"),
        credential: Credential::Session,
    };
    store.create_user(&alice.user, Utc::now()).await.unwrap();
    let game = repos.create(&alice, &alice.user, "game", None, None).await;
    let game = game.unwrap();
    let traces = async || {
        let query = AuditQuery {
            limit: 100,
            ..Default::default()
        };
        let log = AuditStore::list(&*store, &AuditScope::Repo(game.id.clone()), &query).await;
        let actions: Vec<AuditAction> = log
            .unwrap()
            .iter()
            .map(|e| e.action.known().unwrap())
            .collect();
        let events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_events WHERE event_type = 'repository.deleted'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        (actions, events)
    };
    let delete = || {
        let (repos, alice, game) = (repos.clone(), alice.clone(), game.clone());
        finished(tokio::spawn(
            async move { repos.delete(&alice, &game).await },
        ))
    };

    let long = writing(&store, &game.id).await;
    let refused = delete().await;
    assert!(matches!(refused, Err(PynError::ServerBusy)), "{refused:?}");
    let (actions, events) = traces().await;
    assert!(!actions.contains(&AuditAction::RepoDeleted), "{actions:?}");
    assert_eq!(events, 0);
    let open = repos.open("alice", "game").await.unwrap();
    let map = path("Content/a.umap");
    open.service
        .checkout(&map, &alice.user, None)
        .await
        .unwrap();
    let described = RepoUpdate {
        description: Some(Some("still here".into())),
        ..Default::default()
    };
    repos.update(&alice, &game, described).await.unwrap();

    long.rollback().await.unwrap();
    delete().await.unwrap();
    let (actions, events) = traces().await;
    assert_eq!(actions.first(), Some(&AuditAction::RepoDeleted));
    let entries = actions.iter().filter(|a| **a == AuditAction::RepoDeleted);
    assert_eq!((entries.count(), events), (1, 1));
    assert!(store.get_repo(&game.id).await.unwrap().is_none());
}

/// Makes each statement that does `change` to `table` wait until the transaction returned with its backend's id ends.
async fn paused(
    store: &PgMetadataStore,
    change: &str,
    table: &str,
) -> (Transaction<'static, Postgres>, i32) {
    for sql in [
        "CREATE FUNCTION pause() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM pg_advisory_xact_lock(hashtext(TG_TABLE_SCHEMA)); RETURN NULL; END $$"
            .to_string(),
        format!(
            "CREATE TRIGGER pause BEFORE {change} ON {table} FOR EACH STATEMENT EXECUTE FUNCTION pause()"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(store.pool())
            .await
            .unwrap();
    }
    let mut holder = store.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()))")
        .execute(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    (holder, holder_pid)
}

/// The owner's rename and that of an account that only has rows in the repository, each against the deletion, with the
/// first of the two stopped half way until the other waits.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_rename_and_a_deletion_never_deadlock() {
    // The rename stops before it changes the first table, the deletion before it empties the second.
    for (n, (who, updated, deleted)) in [
        ("alice", "locks", "branches"),
        ("bob", "branches", "pull_requests"),
        ("carol", "pull_thread_comments", "pull_threads"),
    ]
    .into_iter()
    .enumerate()
    {
        for deletes_first in [false, true] {
            let case = format!("{who}, the deletion first: {deletes_first}");
            let store = scratch().await;
            let id = repo(
                &store,
                &format!("delete-rename-{n}-{deletes_first}"),
                "alice",
                &["a.png", "b.png"],
            )
            .await
            .id;
            for name in ["alice", "bob", "carol"] {
                store.create_user(&user(name), Utc::now()).await.unwrap();
            }
            lock(&store, &id, &Claimant::from(&user("alice")), &["a.png"]).await;
            lock(&store, &id, &Claimant::from(&user("bob")), &["b.png"]).await;
            let tip = store.get_branch(&id, "main").await.unwrap().unwrap().head;
            store
                .create_branch(&id, "work", &tip.unwrap(), &user("bob"), Utc::now(), None)
                .await
                .unwrap();
            for sql in [
                "INSERT INTO pull_reviews (repo, number, reviewer, state, body, commit_id, submitted_at)
                 VALUES ($1, 1, 'carol', 'comment', '', '', now())",
                "INSERT INTO pull_threads (repo, number, path, side, line, commit_id, content, author, created_at)
                 VALUES ($1, 1, 'a.png', 'right', 1, '', '', 'carol', now())",
                "INSERT INTO pull_thread_comments (repo, thread, author, body, created_at)
                 SELECT repo, id, 'carol', '', now() FROM pull_threads WHERE repo = $1",
            ] {
                sqlx::query(sql)
                    .bind(id.as_str())
                    .execute(store.pool())
                    .await
                    .unwrap();
            }

            let rename = {
                let (store, new) = (store.clone(), user(&format!("{who}-two")));
                async move {
                    store
                        .rename_account(&user(who), &new, Utc::now(), &[])
                        .await
                }
            };
            let delete = {
                let (store, id) = (store.clone(), id.clone());
                async move { store.delete_repo(&id).await }
            };
            let (renamed, gone) = if deletes_first {
                let (holder, holder_pid) = paused(&store, "DELETE", deleted).await;
                let delete = tokio::spawn(delete);
                behind(store.pool(), holder_pid, 1, || delete.is_finished()).await;
                let rename = tokio::spawn(rename);
                behind(store.pool(), holder_pid, 2, || delete.is_finished()).await;
                holder.rollback().await.unwrap();
                (finished(rename).await, finished(delete).await)
            } else {
                let (holder, holder_pid) = paused(&store, "UPDATE", updated).await;
                let rename = tokio::spawn(rename);
                behind(store.pool(), holder_pid, 1, || rename.is_finished()).await;
                let delete = tokio::spawn(delete);
                behind(store.pool(), holder_pid, 2, || delete.is_finished()).await;
                holder.rollback().await.unwrap();
                (finished(rename).await, finished(delete).await)
            };
            assert!(
                matches!(renamed, Ok(RenameOutcome::Renamed { .. })),
                "{case}: {renamed:?}"
            );
            match gone {
                Ok(true) => {}
                Err(PynError::ServerBusy) => {
                    let kept = store.get_repo(&id).await.unwrap().unwrap();
                    let owner = if who == "alice" { "alice-two" } else { "alice" };
                    assert_eq!(kept.owner, user(owner), "{case}");
                    assert!(store.delete_repo(&id).await.unwrap(), "{case}");
                }
                other => panic!("{case}: {other:?}"),
            }
            assert!(store.get_repo(&id).await.unwrap().is_none(), "{case}");
            let left = rows_of(&store, &id).await;
            assert!(left.iter().all(|(_, n)| *n == 0), "{case}: {left:?}");
            assert!(store.account(&user(who)).await.unwrap().is_none(), "{case}");
        }
    }
}
