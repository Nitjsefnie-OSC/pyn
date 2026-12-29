use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use pyn_core::merge::MergeWrite;
use pyn_core::range_walk::{RangeGraph, RangeWalk, judge};
use pyn_core::tree_index::decode;
use pyn_core::{
    ChangesetItem, FileMode, ForkCopy, ForkLimits, MetadataStore, Mode, NewRevision, ObjectId,
    Person, RepoId, RepoPath, RepoRecord, RepoSettings, UserId, Visibility, WriteGuard,
};
use pyn_postgres::PgMetadataStore;

async fn store() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    )
}

fn blob(n: u64) -> ObjectId {
    ObjectId::from_hex(pyn_object::Algorithm::Sha256, &format!("{n:064x}")).unwrap()
}

fn item(path: &str, content: u64, base: Option<u64>) -> ChangesetItem {
    ChangesetItem {
        revision: NewRevision {
            path: RepoPath::new(path).unwrap(),
            content: blob(content),
            file_mode: FileMode::Regular,
            author: UserId::new("alice"),
            person: Person::for_user(&UserId::new("alice"), None),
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
        expected_head: base.map(pyn_core::RevisionId).into(),
        lock_holder: None,
    }
}

async fn repo(store: &PgMetadataStore) -> RepoId {
    store
        .create_repo(RepoRecord {
            id: RepoId::new("r"),
            owner: UserId::new("alice"),
            name: "r".into(),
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
    RepoId::new("r")
}

async fn head(store: &PgMetadataStore, repo: &RepoId, branch: &str) -> ObjectId {
    store
        .get_branch(repo, branch)
        .await
        .unwrap()
        .unwrap()
        .head
        .unwrap()
}

/// Leaves the repository as a release without the mark would.
async fn unmark(store: &PgMetadataStore) {
    sqlx::query("DELETE FROM derived_filled WHERE kind = 'path_versions'")
        .execute(store.pool())
        .await
        .unwrap();
}

/// A history with a folder, a side branch and a merge that takes one side's file.
async fn history(store: &PgMetadataStore, repo: &RepoId) {
    let now = Utc::now();
    let on = |b: &'static str, items| store.commit_changeset_on(repo, b, items, now, None);
    on(
        "main",
        vec![
            item("a/x", 1, None),
            item("a/y", 2, None),
            item("b", 3, None),
        ],
    )
    .await
    .unwrap();
    let base = head(store, repo, "main").await;
    on("main", vec![item("a/x", 4, Some(1))]).await.unwrap();
    store
        .create_branch(repo, "side", &base, &UserId::new("alice"), now, None)
        .await
        .unwrap();
    let side = on(
        "side",
        vec![item("a/y", 5, Some(1)), item("c/d/e", 6, None)],
    )
    .await
    .unwrap();
    let merge = MergeWrite {
        expected_head: head(store, repo, "main").await,
        other: head(store, repo, "side").await,
        adopted: side,
        lines: Vec::new(),
        taken: Vec::new(),
        links: Vec::new(),
        items: Vec::new(),
        author: Person::for_user(&UserId::new("alice"), None),
        message: "merge".into(),
    };
    let guard = WriteGuard::unchecked(&UserId::new("alice"));
    store
        .commit_merge_on(repo, "main", merge, now, None, &guard, None)
        .await
        .unwrap();
    on("main", vec![item("b", 7, Some(1))]).await.unwrap();
}

struct Seen {
    parents: Vec<String>,
    seq: i64,
    tree: String,
}

async fn commits(store: &PgMetadataStore) -> HashMap<String, Seen> {
    let rows: Vec<(String, Vec<String>, i64, String)> =
        sqlx::query_as("SELECT id, parents, seq, tree FROM commits WHERE repo = 'r'")
            .fetch_all(store.pool())
            .await
            .unwrap();
    rows.into_iter()
        .map(|(id, parents, seq, tree)| (id, Seen { parents, seq, tree }))
        .collect()
}

async fn entries(store: &PgMetadataStore, tree: &str) -> Vec<pyn_object::TreeEntry> {
    let body: Vec<u8> = sqlx::query_scalar("SELECT body FROM trees WHERE repo = 'r' AND id = $1")
        .bind(tree)
        .fetch_one(store.pool())
        .await
        .unwrap();
    let id = ObjectId::from_hex(pyn_object::Algorithm::Sha256, tree).unwrap();
    pyn_object::parse_tree(id.algorithm(), &body).unwrap()
}

/// What the path is at a commit: its mode and id, read from the trees.
async fn entry_at(
    store: &PgMetadataStore,
    all: &HashMap<String, Seen>,
    commit: &str,
    path: &str,
) -> Option<(FileMode, ObjectId)> {
    let mut tree = all[commit].tree.clone();
    let names: Vec<&str> = path.split('/').collect();
    for (i, name) in names.iter().enumerate() {
        let found = entries(store, &tree)
            .await
            .into_iter()
            .find(|e| e.name == name.as_bytes())?;
        if i + 1 == names.len() {
            return Some((found.mode, found.id));
        }
        tree = found.id.to_hex();
    }
    None
}

/// Git's answer: the first parent holding the same entry has the answer, else the commit itself.
async fn last_change(
    store: &PgMetadataStore,
    all: &HashMap<String, Seen>,
    commit: &str,
    path: &str,
) -> i64 {
    let mut at = commit.to_string();
    loop {
        let mine = entry_at(store, all, &at, path).await;
        let mut next = None;
        for parent in &all[&at].parents {
            if entry_at(store, all, parent, path).await == mine {
                next = Some(parent.clone());
                break;
            }
        }
        match next {
            Some(parent) => at = parent,
            None => return all[&at].seq,
        }
    }
}

/// The same answer read from the index records.
async fn indexed(
    store: &PgMetadataStore,
    all: &HashMap<String, Seen>,
    commit: &str,
    path: &str,
) -> i64 {
    let mut record: i64 =
        sqlx::query_scalar("SELECT root FROM commit_index WHERE repo = 'r' AND commit_id = $1")
            .bind(commit)
            .fetch_one(store.pool())
            .await
            .unwrap();
    let mut tree = all[commit].tree.clone();
    let names: Vec<&str> = path.split('/').collect();
    for (i, name) in names.iter().enumerate() {
        let list = entries(store, &tree).await;
        let at = list.iter().position(|e| e.name == name.as_bytes()).unwrap();
        let body: Vec<u8> =
            sqlx::query_scalar("SELECT body FROM tree_index WHERE repo = 'r' AND id = $1")
                .bind(record)
                .fetch_one(store.pool())
                .await
                .unwrap();
        let slot = decode(&body, list.len()).unwrap()[at];
        if i + 1 == names.len() {
            return slot.last as i64;
        }
        record = slot.child as i64;
        tree = list[at].id.to_hex();
    }
    unreachable!()
}

const PATHS: [&str; 7] = ["a", "a/x", "a/y", "b", "c", "c/d", "c/d/e"];

async fn agree(store: &PgMetadataStore) {
    agree_on(store, &PATHS).await;
}

async fn agree_on(store: &PgMetadataStore, paths: &[&str]) {
    let all = commits(store).await;
    for id in all.keys() {
        for path in paths {
            if entry_at(store, &all, id, path).await.is_none() {
                continue;
            }
            assert_eq!(
                indexed(store, &all, id, path).await,
                last_change(store, &all, id, path).await,
                "{path} at commit {}",
                all[id].seq
            );
        }
    }
}

async fn missing(store: &PgMetadataStore) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM commits c WHERE NOT EXISTS
         (SELECT 1 FROM commit_index i WHERE i.repo = c.repo AND i.commit_id = c.id)",
    )
    .fetch_one(store.pool())
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_index_names_the_last_change_of_every_entry_as_git_does() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    assert_eq!(missing(&store).await, 0);
    agree(&store).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_folder_listing_reads_the_index_and_nothing_while_unindexed() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    let all = commits(&store).await;
    for (id, dir) in all.keys().flat_map(|id| [(id, ""), (id, "a"), (id, "c/d")]) {
        let commit = ObjectId::from_hex(pyn_object::Algorithm::Sha256, id).unwrap();
        let folder = (!dir.is_empty()).then(|| RepoPath::from_stored(dir).unwrap());
        let found = store.last_changes(&repo, &commit, folder.as_ref()).await;
        for ((name, _), changed) in found.unwrap() {
            let path = pyn_core::tree_index::join(dir, name.as_bytes()).unwrap();
            let expected = last_change(&store, &all, id, &path).await;
            assert_eq!(all[&changed.to_hex()].seq, expected, "{path}");
        }
    }
    let tip = all.iter().max_by_key(|(_, c)| c.seq).unwrap().0;
    let tip = ObjectId::from_hex(pyn_object::Algorithm::Sha256, tip).unwrap();
    let listed = store.last_changes(&repo, &tip, None).await.unwrap();
    assert!(!listed.is_empty());
    sqlx::query("DELETE FROM commit_index")
        .execute(store.pool())
        .await
        .unwrap();
    let listed = store.last_changes(&repo, &tip, None).await.unwrap();
    assert!(listed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_fill_indexes_older_commits_in_steps_and_matches_the_written_index() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    let total = commits(&store).await.len() as u64;
    // What a release without the index leaves behind: commits with no record.
    sqlx::query("DELETE FROM commit_index")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM tree_index")
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(store.fill_commit_index_in(2, 1).await.unwrap(), 2);
    assert_eq!(missing(&store).await as u64, total - 2);
    assert_eq!(store.fill_commit_index().await.unwrap(), total - 2);
    assert_eq!(store.fill_commit_index().await.unwrap(), 0);
    agree(&store).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn path_versions_count_every_revision_and_the_fill_agrees() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    let sums = "SELECT path, count(*) FROM revisions WHERE repo = 'r' GROUP BY path ORDER BY path COLLATE \"C\"";
    let want: Vec<(String, i64)> = sqlx::query_as(sums).fetch_all(store.pool()).await.unwrap();
    let kept =
        "SELECT path, versions FROM path_versions WHERE repo = 'r' ORDER BY path COLLATE \"C\"";
    assert_eq!(
        sqlx::query_as::<_, (String, i64)>(kept)
            .fetch_all(store.pool())
            .await
            .unwrap(),
        want
    );
    assert_eq!(
        store.fill_path_versions().await.unwrap(),
        0,
        "a new repository is marked as counted"
    );
    sqlx::query("DELETE FROM path_versions")
        .execute(store.pool())
        .await
        .unwrap();
    unmark(&store).await;
    assert_eq!(store.fill_path_versions().await.unwrap(), 1);
    assert_eq!(
        sqlx::query_as::<_, (String, i64)>(kept)
            .fetch_all(store.pool())
            .await
            .unwrap(),
        want
    );
    assert_eq!(store.fill_path_versions().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn usage_reads_a_current_count_and_the_revisions_behind_one() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    let counted = || async {
        let one = store.repo_usage(&repo).await.unwrap();
        let many = store
            .repo_usages(std::slice::from_ref(&repo))
            .await
            .unwrap();
        assert_eq!(many[&repo], one);
        (one.files, one.revisions)
    };
    let (files, revisions) = counted().await;
    assert!(files > 0 && revisions > files);
    unmark(&store).await;
    assert_eq!(counted().await, (files, revisions));
    assert_eq!(store.fill_path_versions().await.unwrap(), 1);
    assert_eq!(counted().await, (files, revisions));
    sqlx::query("UPDATE path_versions SET versions = versions + 1 WHERE path = 'b'")
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(
        counted().await,
        (files, revisions + 1),
        "a current count is what is read"
    );
    sqlx::query("UPDATE derived_filled SET at = at - 1 WHERE kind = 'path_versions'")
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(counted().await, (files, revisions));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_fork_of_everything_keeps_the_versions_without_a_revision() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    sqlx::query("UPDATE path_versions SET versions = versions + 5 WHERE path = 'b'")
        .execute(store.pool())
        .await
        .unwrap();
    let source = store.repo_usage(&repo).await.unwrap();
    let mut fork = store.get_repo(&repo).await.unwrap().unwrap();
    fork.id = RepoId::new("f");
    fork.name = "f".into();
    fork.fork_of = Some(repo);
    let fork = store
        .fork_repo_with_events(fork, &ForkCopy::All, ForkLimits::default(), &[])
        .await
        .unwrap();
    let copied = store.repo_usage(&fork.id).await.unwrap();
    assert_eq!(
        (copied.files, copied.revisions),
        (source.files, source.revisions)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_write_before_the_fill_counts_the_older_revisions_first() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    let before = store.repo_usage(&repo).await.unwrap();
    // As an upgraded repository: revisions, but no counts.
    sqlx::query("DELETE FROM path_versions")
        .execute(store.pool())
        .await
        .unwrap();
    unmark(&store).await;
    let shared = |path, content, base| {
        let mut item = item(path, content, base);
        item.revision.mode = Mode::Shared;
        item
    };
    let items = vec![shared("b", 8, Some(2)), shared("new", 9, None)];
    store
        .commit_changeset_on(&repo, "main", items, Utc::now(), None)
        .await
        .unwrap();
    let want = (before.files + 1, before.revisions + 2);
    let usage = store.repo_usage(&repo).await.unwrap();
    assert_eq!((usage.files, usage.revisions), want);
    let mut fork = store.get_repo(&repo).await.unwrap().unwrap();
    fork.id = RepoId::new("f");
    fork.name = "f".into();
    fork.fork_of = Some(repo.clone());
    let fork = store
        .fork_repo_with_events(fork, &ForkCopy::All, ForkLimits::default(), &[])
        .await
        .unwrap();
    store.fill_path_versions().await.unwrap();
    for id in [repo, fork.id] {
        let usage = store.repo_usage(&id).await.unwrap();
        assert_eq!((usage.files, usage.revisions), want, "{id}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_push_during_a_fork_does_not_reach_the_forks_counts() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    let before = store.repo_usage(&repo).await.unwrap();
    let schema = store.scratch_schema().unwrap().to_string();
    // Stops the fork right after its revisions are copied, for as long as `holder` has the lock.
    for sql in [
        "CREATE FUNCTION pause() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM pg_advisory_xact_lock(hashtext(TG_TABLE_SCHEMA)); RETURN NULL; END $$",
        "CREATE TRIGGER pause AFTER INSERT ON revisions FOR EACH ROW WHEN (NEW.repo = 'f')
             EXECUTE FUNCTION pause()",
    ] {
        sqlx::query(sql).execute(store.pool()).await.unwrap();
    }
    let mut holder = store.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(&schema)
        .execute(&mut *holder)
        .await
        .unwrap();
    let waiting = async |n: i64| {
        let found: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE wait_event_type = 'Lock' AND datname = current_database()
                 AND pid IN (SELECT l.pid FROM pg_locks l JOIN pg_class c ON c.oid = l.relation
                     JOIN pg_namespace s ON s.oid = c.relnamespace WHERE s.nspname = $1)",
        )
        .bind(&schema)
        .fetch_one(store.pool())
        .await
        .unwrap();
        found >= n
    };
    let mut record = store.get_repo(&repo).await.unwrap().unwrap();
    record.id = RepoId::new("f");
    record.name = "f".into();
    record.fork_of = Some(repo.clone());
    let forking = tokio::spawn({
        let store = store.clone();
        async move {
            store
                .fork_repo_with_events(record, &ForkCopy::All, ForkLimits::default(), &[])
                .await
        }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    while !waiting(1).await {
        assert!(Instant::now() < deadline, "the fork never paused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pushing = tokio::spawn({
        let (store, repo) = (store.clone(), repo.clone());
        async move {
            let items = vec![item("b", 8, Some(2))];
            store
                .commit_changeset_on(&repo, "main", items, Utc::now(), None)
                .await
        }
    });
    while !pushing.is_finished() && !waiting(2).await {
        assert!(Instant::now() < deadline, "the push neither ran nor waited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    holder.rollback().await.unwrap();
    forking.await.unwrap().unwrap();
    pushing.await.unwrap().unwrap();
    let fork = store.repo_usage(&RepoId::new("f")).await.unwrap();
    assert_eq!(
        (fork.files, fork.revisions),
        (before.files, before.revisions)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_commit_that_cannot_be_indexed_is_skipped_once_and_never_fails_the_fill() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    sqlx::query("DELETE FROM commit_index")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM tree_index")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE trees SET body = '\\x00'::bytea")
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(store.fill_commit_index().await.unwrap(), 0);
    assert_eq!(missing(&store).await, 0, "each commit has an end state");
    let records: i64 = sqlx::query_scalar("SELECT count(*) FROM tree_index")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(records, 0, "a commit that fails leaves no records");
    let skipped: i64 = sqlx::query_scalar("SELECT count(*) FROM commit_index WHERE root = 0")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(skipped > 0);
    // A later release gets the skipped commits tried again, and they end skipped when still unbuildable.
    sqlx::query("UPDATE derived_filled SET at = 0 WHERE kind = 'commit_index'")
        .execute(store.pool())
        .await
        .unwrap();
    store.fill_commit_index().await.unwrap();
    assert_eq!(
        missing(&store).await,
        0,
        "the fill gives the commit its end state"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn versions_an_older_server_writes_after_the_fill_are_counted_by_the_next_one() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    store
        .commit_changeset_on(&repo, "main", vec![item("b", 8, Some(2))], Utc::now(), None)
        .await
        .unwrap();
    assert_eq!(
        store.fill_path_versions().await.unwrap(),
        0,
        "a commit of this release keeps the fill current"
    );
    // As if a release without the counts had written it.
    sqlx::query("UPDATE derived_filled SET at = at - 1")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE path_versions SET versions = versions - 1 WHERE path = 'b'")
        .execute(store.pool())
        .await
        .unwrap();
    // A version with no revision of its own, which the recount must keep.
    sqlx::query("UPDATE path_versions SET versions = versions + 5 WHERE path = 'a/x'")
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(store.fill_path_versions().await.unwrap(), 1);
    let (kept, revisions): (i64, i64) = sqlx::query_as(
        "SELECT v.versions, (SELECT count(*) FROM revisions WHERE repo = 'r' AND path = 'a/x')
         FROM path_versions v WHERE v.path = 'a/x'",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(kept, revisions + 5);
    let (n, want): (i64, i64) = sqlx::query_as(
        "SELECT v.versions, (SELECT count(*) FROM revisions WHERE repo = 'r' AND path = 'b')
         FROM path_versions v WHERE v.path = 'b'",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(n, want);
    assert_eq!(store.fill_path_versions().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_path_log_of_a_partly_indexed_history_is_read_from_the_revisions() {
    let store = store().await;
    let repo = repo(&store).await;
    history(&store, &repo).await;
    let tip = head(&store, &repo, "main").await;
    let log = || {
        let (store, repo) = (store.clone(), repo.clone());
        async move {
            let filter = pyn_core::CommitFilter {
                path: Some(RepoPath::new("a").unwrap()),
                ..Default::default()
            };
            let found = store
                .commits_matching(&repo, Some(&tip), None, &filter, 100)
                .await
                .unwrap();
            found.iter().map(|c| c.id).collect::<Vec<_>>()
        }
    };
    let indexed = log().await;
    sqlx::query(
        "DELETE FROM commit_index WHERE commit_id = (SELECT id FROM commits WHERE repo = $1 ORDER BY seq LIMIT 1)",
    )
    .bind(repo.as_str())
    .execute(store.pool())
    .await
    .unwrap();
    let partly = log().await;
    sqlx::query("DELETE FROM commit_index")
        .execute(store.pool())
        .await
        .unwrap();
    // The revisions answer for both; a merge counts only for the revisions it wrote.
    assert_eq!(partly, log().await);
    assert!(!indexed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn every_commit_is_timed_after_each_of_its_parents() {
    let store = store().await;
    repo(&store).await;
    let mut m = random_history(&store, 11, 200).await;
    // One commit dated far ahead of everything stored after it.
    m.times[50] += 100_000;
    sqlx::query("UPDATE commits SET created_at = to_timestamp($1) WHERE seq = 51")
        .bind(m.times[50] as f64)
        .execute(store.pool())
        .await
        .unwrap();
    store.fill_commit_index_in(7, usize::MAX).await.unwrap();
    let kept: Vec<i64> = sqlx::query_scalar(
        "SELECT i.log_time FROM commits c JOIN commit_index i ON i.repo = c.repo AND i.commit_id = c.id
         ORDER BY c.seq",
    )
    .fetch_all(store.pool())
    .await
    .unwrap();
    let mut want: Vec<i64> = Vec::new();
    for (time, parents) in m.times.iter().zip(&m.parents) {
        let above = parents.iter().map(|p| want[*p] + 1);
        want.push(above.fold(*time, i64::max));
    }
    assert_eq!(kept, want);
    assert_ne!(
        kept, m.times,
        "the history has a parent newer than its child"
    );
}

/// Every commit reachable from `tip`, `limit` a page; `between` runs after each page.
async fn pages(
    store: &PgMetadataStore,
    tip: &ObjectId,
    limit: usize,
    between: &str,
) -> Vec<ObjectId> {
    let (repo, all) = (RepoId::new("r"), pyn_core::CommitFilter::default());
    let (mut out, mut before) = (Vec::new(), None);
    loop {
        let page = store
            .commits_page(&repo, Some(tip), before.as_ref(), &all, limit)
            .await
            .unwrap();
        out.extend(page.commits.iter().map(|c| c.id));
        let Some(next) = page.next else {
            return out;
        };
        before = Some(next);
        sqlx::query(sqlx::AssertSqlSafe(between.to_string()))
            .execute(store.pool())
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn commit_pages_match_one_listing_while_the_index_is_filled() {
    let store = store().await;
    repo(&store).await;
    let m = random_history(&store, 5, 300).await;
    let tip = ObjectId::from_hex(pyn_object::Algorithm::Sha256, m.ids.last().unwrap()).unwrap();
    // Nothing is indexed yet, so the times are worked out on each read.
    let unindexed = pages(&store, &tip, 10_000, "SELECT 1").await;
    store.fill_commit_index().await.unwrap();
    let whole = pages(&store, &tip, 10_000, "SELECT 1").await;
    assert_eq!(whole, unindexed);
    assert_eq!(pages(&store, &tip, 7, "SELECT 1").await, whole);
    let dropped = "DELETE FROM commit_index WHERE commit_id IN
        (SELECT id FROM commits WHERE seq % 90 = 0)";
    assert_eq!(pages(&store, &tip, 7, dropped).await, whole);
}

/// Stores a commit per `(parents, committer time)`, in that order, each indexed at its corrected time.
async fn shaped_history(store: &PgMetadataStore, shape: &[(Vec<usize>, i64)]) -> Vec<ObjectId> {
    let repo = repo(store).await;
    let one = vec![item("a", 1, None)];
    store
        .commit_changeset_on(&repo, "main", one, Utc::now(), None)
        .await
        .unwrap();
    let template = head(store, &repo, "main").await;
    let ids: Vec<ObjectId> = (1..=shape.len() as u64).map(|n| blob(n + 1000)).collect();
    let nodes: Vec<pyn_core::log_order::LogNode> = shape
        .iter()
        .zip(&ids)
        .map(|((parents, time), id)| (*id, *time, parents.iter().map(|p| ids[*p]).collect()))
        .collect();
    let times = pyn_core::log_order::corrected_times(&nodes);
    let hex: Vec<String> = ids.iter().map(ObjectId::to_hex).collect();
    let parents: Vec<String> = nodes
        .iter()
        .map(|n| {
            n.2.iter()
                .map(ObjectId::to_hex)
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect();
    sqlx::query(
        "INSERT INTO commits
         SELECT (jsonb_populate_record(c, jsonb_build_object('seq', c.seq + n.at, 'id', n.id, 'parent',
             (string_to_array(n.parents, ','))[1], 'parents', string_to_array(n.parents, ','),
             'created_at', to_timestamp(n.time)))).*
         FROM commits c, unnest($2::text[], $3::text[], $4::bigint[]) WITH ORDINALITY AS n(id, parents, time, at)
         WHERE c.id = $1",
    )
    .bind(template.to_hex())
    .bind(&hex)
    .bind(parents)
    .bind(nodes.iter().map(|n| n.1).collect::<Vec<_>>())
    .execute(store.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO commit_index (repo, commit_id, root, log_time)
         SELECT 'r', id, 0, time FROM unnest($1::text[], $2::bigint[]) AS n(id, time)",
    )
    .bind(&hex)
    .bind(ids.iter().map(|id| times[id]).collect::<Vec<_>>())
    .execute(store.pool())
    .await
    .unwrap();
    ids
}

async fn page(
    store: &PgMetadataStore,
    tip: &ObjectId,
    before: Option<&pyn_core::log_order::CommitCursor>,
    limit: usize,
) -> pyn_core::CommitListing {
    let all = pyn_core::CommitFilter::default();
    store
        .commits_page(&RepoId::new("r"), Some(tip), before, &all, limit)
        .await
        .unwrap()
}

/// Waiting commits whose parents are stored far apart must not read the same commits again for each parent.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn parents_of_many_branches_are_read_in_a_bounded_number_of_reads() {
    let store = store().await;
    let (line, wide): (usize, usize) = (5_000, 3_000);
    let mut shape: Vec<(Vec<usize>, i64)> = (0..line)
        .map(|i| (i.checked_sub(1).into_iter().collect(), i as i64))
        .collect();
    shape.extend((0..wide).map(|i| (vec![line - 1], 20_000 - i as i64)));
    shape.extend((0..wide).map(|i| (vec![line + i], 40_000 - i as i64)));
    let tops = (line + wide..line + 2 * wide).collect();
    shape.push((tops, 50_000));
    let ids = shaped_history(&store, &shape).await;
    let tip = ids[ids.len() - 1];

    let started = Instant::now();
    let first = page(&store, &tip, None, 200).await;
    assert_eq!(first.commits.len(), 200);
    assert!(started.elapsed() < Duration::from_secs(5), "first page");

    let started = Instant::now();
    let root = pyn_core::log_order::CommitCursor::After(ids[0]);
    assert!(
        page(&store, &tip, Some(&root), 200)
            .await
            .commits
            .is_empty()
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "after the root"
    );
}

/// The commits `to` has are worked out once for a request, and the walk ends when only they are left.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_range_below_a_long_history_is_listed_without_walking_it_again_for_each_read() {
    let store = store().await;
    let line = 50_000usize;
    let mut shape: Vec<(Vec<usize>, i64)> = (0..line)
        .map(|i| (i.checked_sub(1).into_iter().collect(), 10 + i as i64))
        .collect();
    // A commit older than the whole line keeps the walk from the merge going to the root.
    shape.push((vec![0], 1));
    shape.push((vec![line - 1, line], 100_000));
    let ids = shaped_history(&store, &shape).await;
    let filter = pyn_core::CommitFilter {
        exclude: Some(ids[line - 6]),
        ..Default::default()
    };

    for (tip, listed) in [(line - 1, 5), (line + 1, 7)] {
        let started = Instant::now();
        let found = store
            .commits_page(&RepoId::new("r"), Some(&ids[tip]), None, &filter, 100)
            .await
            .unwrap();
        assert_eq!((found.commits.len(), found.next), (listed, None));
        assert!(started.elapsed() < Duration::from_secs(10), "tip {tip}");
    }
}

/// Old side commits merged one by one all wait at once, too many for a cursor to name.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_wide_history_is_paged_to_its_end_with_short_cursors() {
    use pyn_core::log_order::CommitCursor;
    let store = store().await;
    let sides = 12_000;
    let mut shape = vec![(Vec::new(), 0)];
    let mut tip = 0;
    for i in 0..sides {
        shape.push((vec![0], 1 + i as i64));
        shape.push((vec![tip, shape.len() - 1], 100_000 + i as i64));
        tip = shape.len() - 1;
    }
    let ids = shaped_history(&store, &shape).await;
    let tip = ids[tip];
    let whole = page(&store, &tip, None, shape.len()).await;
    assert_eq!(whole.commits.len(), shape.len());

    let (mut listed, mut before) = (Vec::new(), None);
    loop {
        let found = page(&store, &tip, before.as_ref(), 500).await;
        listed.extend(found.commits.iter().map(|c| c.id));
        let Some(next) = found.next else { break };
        let text = next.encode();
        assert!(text.len() <= 4096, "cursor of {} bytes", text.len());
        // As the server reads it back.
        before = Some(match CommitCursor::decode_waiting(&text) {
            Some(cursor) => cursor.unwrap(),
            None => CommitCursor::After(
                ObjectId::from_hex(pyn_object::Algorithm::Sha256, &text).unwrap(),
            ),
        });
    }
    let whole: Vec<ObjectId> = whole.commits.iter().map(|c| c.id).collect();
    assert_eq!(listed, whole);
}

type Entries = BTreeMap<String, (FileMode, ObjectId)>;

/// A history made of whole trees: what each commit holds, with every folder's id, and its parents.
#[derive(Default)]
struct Model {
    files: Vec<BTreeMap<String, u64>>,
    entries: Vec<Entries>,
    ids: Vec<String>,
    parents: Vec<Vec<usize>>,
    times: Vec<i64>,
    /// Dates commits up to 60 seconds off their place, so a parent can be newer than its child.
    skew: bool,
}

fn tree_of(
    prefix: &str,
    files: &BTreeMap<String, u64>,
    out: &mut Vec<(ObjectId, Vec<u8>)>,
    entries: &mut Entries,
) -> ObjectId {
    let mut below: BTreeMap<&str, BTreeMap<String, u64>> = BTreeMap::new();
    let mut list = Vec::new();
    for (path, content) in files {
        match path.split_once('/') {
            None => {
                let full = format!("{prefix}{path}");
                entries.insert(full, (FileMode::Regular, blob(*content)));
                list.push(pyn_object::TreeEntry {
                    mode: FileMode::Regular,
                    name: path.as_bytes().to_vec(),
                    id: blob(*content),
                });
            }
            Some((dir, rest)) => {
                below
                    .entry(dir)
                    .or_default()
                    .insert(rest.to_string(), *content);
            }
        }
    }
    for (dir, inside) in below {
        let id = tree_of(&format!("{prefix}{dir}/"), &inside, out, entries);
        entries.insert(format!("{prefix}{dir}"), (FileMode::Tree, id));
        list.push(pyn_object::TreeEntry {
            mode: FileMode::Tree,
            name: dir.as_bytes().to_vec(),
            id,
        });
    }
    let body = pyn_object::encode_tree(pyn_object::Algorithm::Sha256, &list).unwrap();
    let id = pyn_object::hash_object(pyn_object::Algorithm::Sha256, pyn_object::Kind::Tree, &body)
        .unwrap();
    out.push((id, body));
    id
}

impl Model {
    /// Stores a commit of `files` over `parents`, which are indexes of earlier commits; returns its index.
    async fn add(
        &mut self,
        store: &PgMetadataStore,
        files: BTreeMap<String, u64>,
        parents: Vec<usize>,
    ) -> usize {
        let seq = self.ids.len() as i64 + 1;
        let (mut trees, mut entries) = (Vec::new(), Entries::new());
        let root = tree_of("", &files, &mut trees, &mut entries);
        for (id, body) in trees {
            sqlx::query(
                "INSERT INTO trees (repo, id, body) VALUES ('r', $1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(id.to_hex())
            .bind(body)
            .execute(store.pool())
            .await
            .unwrap();
        }
        let jitter = if self.skew { seq * 7919 % 120 - 60 } else { 0 };
        let time = seq * 10 + jitter;
        let id = blob(10_000 + seq as u64).to_hex();
        let named: Vec<String> = parents.iter().map(|p| self.ids[*p].clone()).collect();
        sqlx::query(
            "INSERT INTO commits (repo, seq, id, parent, parents, tree, author_name, author_email, author_offset,
                 committer_name, committer_email, committer_offset, created_at, authored_at, message, raw)
             VALUES ('r', $1, $2, $3, $4, $5, 'a', 'a@a', 0, 'a', 'a@a', 0, to_timestamp($6), now(), 'm', '\\x')",
        )
        .bind(seq)
        .bind(&id)
        .bind(named.first())
        .bind(&named)
        .bind(root.to_hex())
        .bind(time as f64)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO repo_commits (repo, last) VALUES ('r', $1)
             ON CONFLICT (repo) DO UPDATE SET last = $1",
        )
        .bind(seq)
        .execute(store.pool())
        .await
        .unwrap();
        self.files.push(files);
        self.entries.push(entries);
        self.ids.push(id);
        self.parents.push(parents);
        self.times.push(time);
        self.ids.len() - 1
    }

    /// Git's answer for `path` at commit `at`, by following the first parent that holds the same entry.
    fn last_change(&self, mut at: usize, path: &str) -> u64 {
        loop {
            let mine = self.entries[at].get(path);
            match self.parents[at]
                .iter()
                .find(|p| self.entries[**p].get(path) == mine)
            {
                Some(parent) => at = *parent,
                None => return at as u64 + 1,
            }
        }
    }

    /// The presence events of every commit, worked out from the whole trees against the first parent.
    fn events(&self) -> BTreeSet<(String, i64)> {
        let none = Entries::new();
        let mut out = BTreeSet::new();
        for (at, now) in self.entries.iter().enumerate() {
            let before = self.parents[at]
                .first()
                .map_or(&none, |p| &self.entries[*p]);
            let kind = |e: &Entries, p: &str| e.get(p).map(|(m, _)| m.is_tree());
            let folder = |p: &str| match p.rsplit_once('/') {
                None => true,
                Some((up, _)) => kind(now, up) == Some(true) && kind(before, up) == Some(true),
            };
            for path in now.keys().chain(before.keys()) {
                if kind(now, path) != kind(before, path) && folder(path) {
                    out.insert((path.clone(), at as i64 + 1));
                }
            }
        }
        out
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n
    }
}

const POOL: [&str; 11] = [
    "a",
    "a/b",
    "a/b/c",
    "a/d",
    "b",
    "b/c",
    "c/d/e",
    "c/f",
    "Source/a",
    "Source/b",
    "Source/x/y",
];
const FOLDERS: [&str; 6] = ["a", "b", "c", "Source", "a/b", "c/d"];

/// Adds, deletes, re-adds, folder deletes and file/folder flips.
fn mutate(files: &mut BTreeMap<String, u64>, rng: &mut Rng) {
    match rng.below(4) {
        0 | 1 => {
            let path = POOL[rng.below(POOL.len())];
            files.retain(|k, _| {
                !k.starts_with(&format!("{path}/")) && !path.starts_with(&format!("{k}/"))
            });
            files.insert(path.to_string(), rng.below(2) as u64 + 1);
        }
        2 => {
            files.remove(POOL[rng.below(POOL.len())]);
        }
        _ => {
            let dir = FOLDERS[rng.below(FOLDERS.len())];
            files.retain(|k, _| k != dir && !k.starts_with(&format!("{dir}/")));
        }
    }
}

async fn random_history(store: &PgMetadataStore, seed: u64, commits: usize) -> Model {
    let mut rng = Rng(seed);
    let mut m = Model {
        skew: true,
        ..Model::default()
    };
    for n in 0..commits {
        let mut parents = Vec::new();
        if n > 0 {
            let wanted = match rng.below(20) {
                0 => 3,
                1..=6 => 2,
                _ => 1,
            };
            while parents.len() < wanted.min(n) {
                let p = if rng.below(2) == 0 {
                    n - 1
                } else {
                    rng.below(n)
                };
                if !parents.contains(&p) {
                    parents.push(p);
                }
            }
        }
        let mut files = parents
            .get(rng.below(parents.len().max(1)))
            .map_or_else(BTreeMap::new, |p| m.files[*p].clone());
        if let Some(other) = parents.get(rng.below(parents.len().max(1))) {
            let dir = FOLDERS[rng.below(3)];
            if rng.below(2) == 0 {
                files.retain(|k, _| k != dir && !k.starts_with(&format!("{dir}/")));
                for (k, v) in &m.files[*other] {
                    if k == dir || k.starts_with(&format!("{dir}/")) {
                        files.insert(k.clone(), *v);
                    }
                }
            }
        }
        for _ in 0..rng.below(3) + usize::from(n == 0) * 3 {
            mutate(&mut files, &mut rng);
        }
        m.add(store, files, parents).await;
    }
    m
}

/// What `git log -- path` shows from the last commit: one that differs at the path from every parent, reached by
/// following only the first parent that equals it.
fn git_log(m: &Model, path: &str) -> BTreeSet<usize> {
    let (mut stack, mut seen, mut shown) =
        (vec![m.ids.len() - 1], BTreeSet::new(), BTreeSet::new());
    while let Some(at) = stack.pop() {
        if !seen.insert(at) {
            continue;
        }
        let mine = m.entries[at].get(path);
        match m.parents[at]
            .iter()
            .find(|p| m.entries[**p].get(path) == mine)
        {
            Some(same) => stack.push(*same),
            None => {
                if !(m.parents[at].is_empty() && mine.is_none()) {
                    shown.insert(at);
                }
                stack.extend(&m.parents[at]);
            }
        }
    }
    shown
}

/// `git log to..from -- path` from the trees, walked as git does: see `pyn_core::range_walk`.
fn git_range(m: &Model, (from, to): (usize, usize), path: &str) -> BTreeSet<usize> {
    let graph = RangeGraph {
        time: m.times.clone(),
        up: m.parents.clone(),
    };
    let mut walk = RangeWalk::new(graph, Some(to), &[from]);
    let mut shown = Vec::new();
    while let Some(at) = walk.pop() {
        let parents: Vec<_> = walk
            .parents(at)
            .into_iter()
            .map(|(p, relevant)| (p, relevant, m.entries[p].get(path)))
            .collect();
        let verdict = judge(&m.entries[at].get(path), &parents);
        walk.follow(at, &verdict);
        if verdict.shown {
            shown.push(at);
        }
    }
    shown.into_iter().filter(|c| !walk.is_out(*c)).collect()
}

async fn ranges_agree_with_the_trees(store: &PgMetadataStore, m: &Model, names: &BTreeSet<&str>) {
    let n = m.ids.len();
    let id = |i: usize| ObjectId::from_hex(pyn_object::Algorithm::Sha256, &m.ids[i]).unwrap();
    let repo = RepoId::new("r");
    for from in [n - 1, n / 2, n / 3] {
        for to in [0, n / 5, n / 3, n / 2, 2 * n / 3, n - 2] {
            for path in names {
                let filter = pyn_core::CommitFilter {
                    path: Some(RepoPath::new(*path).unwrap()),
                    exclude: Some(id(to)),
                    ..Default::default()
                };
                let page = |before: Option<ObjectId>, limit| {
                    let (store, repo, filter) = (store, &repo, &filter);
                    async move {
                        store
                            .commits_matching(repo, Some(&id(from)), before.as_ref(), filter, limit)
                            .await
                            .unwrap()
                    }
                };
                let all = page(None, 10_000).await;
                let got: BTreeSet<usize> = all
                    .iter()
                    .filter_map(|c| m.ids.iter().position(|i| *i == c.id.to_hex()))
                    .collect();
                assert_eq!(
                    got,
                    git_range(m, (from, to), path),
                    "{from} excluding {to}: the log of {path}"
                );
                let (mut paged, mut before) = (Vec::new(), None);
                loop {
                    let found = page(before, 3).await;
                    before = found.last().map(|c| c.id);
                    paged.extend(found.iter().map(|c| c.id));
                    if found.len() < 3 {
                        break;
                    }
                }
                assert_eq!(
                    paged,
                    all.iter().map(|c| c.id).collect::<Vec<_>>(),
                    "{from} excluding {to}: {path} three at a time"
                );
            }
        }
    }
}

async fn agrees_with_the_trees(store: &PgMetadataStore, m: &Model) {
    assert_eq!(missing(store).await, 0);
    let tip = ObjectId::from_hex(pyn_object::Algorithm::Sha256, m.ids.last().unwrap()).unwrap();
    let mut names: BTreeSet<&str> = POOL.iter().chain(&FOLDERS).copied().collect();
    names.insert("Nope/x");
    for path in &names {
        let filter = pyn_core::CommitFilter {
            path: Some(RepoPath::new(*path).unwrap()),
            ..Default::default()
        };
        let found = store
            .commits_matching(&RepoId::new("r"), Some(&tip), None, &filter, 10_000)
            .await
            .unwrap();
        let got: BTreeSet<usize> = found
            .iter()
            .filter_map(|c| m.ids.iter().position(|id| *id == c.id.to_hex()))
            .collect();
        assert_eq!(got, git_log(m, path), "the log of {path}");
    }
    ranges_agree_with_the_trees(store, m, &names).await;
    let stored: BTreeSet<(String, i64)> =
        sqlx::query_as("SELECT path, seq FROM path_events WHERE repo = 'r'")
            .fetch_all(store.pool())
            .await
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(stored, m.events(), "presence events");
    let all = commits(store).await;
    for (at, id) in m.ids.iter().enumerate() {
        for path in m.entries[at].keys() {
            assert_eq!(
                indexed(store, &all, id, path).await as u64,
                m.last_change(at, path),
                "{path} at commit {}",
                at + 1
            );
        }
    }
    let repo = RepoId::new("r");
    let every: BTreeSet<&String> = m.entries.iter().flat_map(Entries::keys).collect();
    for path in every {
        let mut want: Vec<(String, u64)> = m
            .events()
            .into_iter()
            .filter(|(p, _)| path == p || path.starts_with(&format!("{p}/")))
            .map(|(p, n)| (p, n as u64))
            .collect();
        want.sort_by_key(|(p, n)| (p.len(), *n));
        let got = store
            .path_events(&repo, &RepoPath::new(path.as_str()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            got.into_iter().map(|e| (e.path, e.seq)).collect::<Vec<_>>(),
            want,
            "events of {path}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn random_merge_graphs_agree_with_a_walk_of_the_trees_and_a_refill_rebuilds_them() {
    for seed in [1, 2, 3, 4] {
        let store = store().await;
        let _ = repo(&store).await;
        let m = random_history(&store, seed, 120).await;
        store.fill_commit_index().await.unwrap();
        agrees_with_the_trees(&store, &m).await;
        // What migration 0121 does to an index built before it.
        let migration = include_str!("../migrations/0121_path_events.sql");
        let clear = migration.split_once("TRUNCATE").unwrap().1;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("TRUNCATE{clear}")))
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query("DELETE FROM path_events")
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(missing(&store).await, m.ids.len() as i64);
        store.fill_commit_index().await.unwrap();
        agrees_with_the_trees(&store, &m).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_folder_equal_to_the_second_parents_takes_each_file_from_the_first_parent_that_has_it() {
    let store = store().await;
    let _ = repo(&store).await;
    let files =
        |a: u64, b: u64| BTreeMap::from([("Source/a".to_string(), a), ("Source/b".to_string(), b)]);
    let mut m = Model::default();
    let base = m.add(&store, files(1, 1), vec![]).await;
    let ours = m.add(&store, files(2, 1), vec![base]).await;
    let side = m.add(&store, files(2, 2), vec![base]).await;
    let merge = m.add(&store, files(2, 2), vec![ours, side]).await;
    store.fill_commit_index().await.unwrap();
    let all = commits(&store).await;
    let at = |path| indexed(&store, &all, &m.ids[merge], path);
    // git log: a is "m base", b is "s base", Source is "s base".
    assert_eq!(at("Source/a").await, 2);
    assert_eq!(at("Source/b").await, 3);
    assert_eq!(at("Source").await, 3);
    agrees_with_the_trees(&store, &m).await;
}

pyn_core::path_events_contract_tests!(meta(), #[ignore = "needs PYN_DATABASE_URL"]);

async fn meta() -> pyn_core::contract::Store {
    store().await
}

/// Counts the statements sqlx logs on this thread, but not the `SET search_path` of the scratch schema's pool: it runs
/// once for each connection the pool opens, and how many it opens depends on timing.
struct Statements(Arc<std::sync::atomic::AtomicUsize>);

impl tracing::Subscriber for Statements {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut opened = false;
        event.record(
            &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                opened |= field.name() == "summary"
                    && format!("{value:?}").starts_with("\"SET search_path TO ");
            },
        );
        if !opened {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

const LATE: &str = "Late/x";
const GONE: &str = "Gone/x";

/// A straight history of `n` commits: `Gone/x` is there from the second to the last but six, `Late/x` from the last
/// but three.
async fn straight(store: &PgMetadataStore, n: usize) -> Model {
    let mut m = Model::default();
    for at in 0..n {
        let mut files = BTreeMap::from([("keep".to_string(), at as u64 + 1)]);
        if (1..n - 6).contains(&at) {
            files.insert(GONE.to_string(), 1);
        }
        if at >= n - 3 {
            files.insert(LATE.to_string(), 1);
        }
        m.add(store, files, at.checked_sub(1).into_iter().collect())
            .await;
    }
    assert!(store.fill_commit_index().await.unwrap() > 0);
    m
}

/// The statements and the commit numbers a page of a path's log takes, newest first.
async fn page_cost(
    store: &PgMetadataStore,
    (tip, before): (&ObjectId, Option<&ObjectId>),
    path: &str,
    limit: usize,
) -> (usize, Vec<i64>, Option<ObjectId>) {
    let filter = pyn_core::CommitFilter {
        path: Some(RepoPath::new(path).unwrap()),
        ..Default::default()
    };
    page_cost_of(store, (tip, before), &filter, limit).await
}

async fn page_cost_of(
    store: &PgMetadataStore,
    (tip, before): (&ObjectId, Option<&ObjectId>),
    filter: &pyn_core::CommitFilter,
    limit: usize,
) -> (usize, Vec<i64>, Option<ObjectId>) {
    let counted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let guard = pyn_testkit::logs::set_default(Statements(counted.clone()));
    let found = store
        .commits_matching(&RepoId::new("r"), Some(tip), before, filter, limit)
        .await
        .unwrap();
    drop(guard);
    let last = found.last().map(|c| c.id);
    let seqs: Vec<i64> = sqlx::query_scalar(
        "SELECT seq FROM commits WHERE repo = 'r' AND id = ANY($1) ORDER BY seq DESC",
    )
    .bind(found.iter().map(|c| c.id.to_hex()).collect::<Vec<_>>())
    .fetch_all(store.pool())
    .await
    .unwrap();
    (
        counted.load(std::sync::atomic::Ordering::Relaxed),
        seqs,
        last,
    )
}

async fn log_cost(store: &PgMetadataStore, tip: &ObjectId, path: &str) -> (usize, Vec<i64>) {
    let (n, seqs, _) = page_cost(store, (tip, None), path, 100).await;
    (n, seqs)
}

#[tokio::test]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_path_log_takes_as_many_statements_in_a_long_history_as_in_a_short_one() {
    let mut seen: Vec<Vec<(usize, Vec<i64>)>> = Vec::new();
    for n in [100usize, 1000] {
        let store = store().await;
        repo(&store).await;
        let m = straight(&store, n).await;
        let tip = ObjectId::from_hex(pyn_object::Algorithm::Sha256, m.ids.last().unwrap()).unwrap();
        let mut costs = Vec::new();
        for path in [LATE, GONE, "Lat/x", "Nope/y", "Gone/y"] {
            costs.push(log_cost(&store, &tip, path).await);
        }
        let n = n as i64;
        assert_eq!(costs[0].1, [n - 2], "late-added");
        assert_eq!(costs[1].1, [n - 5, 2], "deleted");
        assert!(costs[2].1.is_empty() && costs[3].1.is_empty(), "mistyped");
        assert!(costs[4].1.is_empty(), "missing under a folder");
        seen.push(costs);
    }
    let counts = |c: &Vec<(usize, Vec<i64>)>| c.iter().map(|(n, _)| *n).collect::<Vec<_>>();
    assert_eq!(counts(&seen[0]), counts(&seen[1]));
    assert!(
        counts(&seen[1]).iter().all(|n| *n > 0),
        "nothing was counted"
    );
    assert!(counts(&seen[1]).iter().all(|n| *n <= 30), "{seen:?}");
}

#[tokio::test]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_pages_of_a_path_changed_often_take_a_bounded_number_of_statements() {
    let store = store().await;
    repo(&store).await;
    let mut m = Model::default();
    for at in 0..600usize {
        let files = BTreeMap::from([
            ("keep".to_string(), at as u64 + 1),
            ("Dir/hot".to_string(), at as u64 / 5 + 1),
        ]);
        m.add(&store, files, at.checked_sub(1).into_iter().collect())
            .await;
    }
    assert!(store.fill_commit_index().await.unwrap() > 0);
    let tip = ObjectId::from_hex(pyn_object::Algorithm::Sha256, m.ids.last().unwrap()).unwrap();
    let (first, seqs, last) = page_cost(&store, (&tip, None), "Dir/hot", 50).await;
    assert_eq!(seqs.len(), 50);
    let (second, more, _) = page_cost(&store, (&tip, last.as_ref()), "Dir/hot", 50).await;
    assert_eq!(more.len(), 50);
    assert!(more[0] < seqs[49]);
    assert!(first > 0 && second > 0, "nothing was counted");
    assert!(first <= 30 && second <= 30, "{first} {second}");
}

#[tokio::test]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_pages_of_a_path_changed_rarely_take_a_read_for_each_change_shown() {
    let store = store().await;
    repo(&store).await;
    let (commits, every, depth) = (3600usize, 600usize, 2usize);
    let mut m = Model::default();
    for at in 0..commits {
        let files = BTreeMap::from([
            ("keep".to_string(), at as u64 + 1),
            ("Dir/rare".to_string(), (at / every) as u64 + 1),
        ]);
        m.add(&store, files, at.checked_sub(1).into_iter().collect())
            .await;
    }
    assert!(store.fill_commit_index().await.unwrap() > 0);
    let tip = ObjectId::from_hex(pyn_object::Algorithm::Sha256, m.ids.last().unwrap()).unwrap();
    let (cost, seqs, _) = page_cost(&store, (&tip, None), "Dir/rare", 100).await;
    let changes = commits / every;
    assert_eq!(seqs.len(), changes);
    // Each change shown costs one read of 2 statements a level, plus a fixed part.
    assert!(cost > 0, "nothing was counted");
    assert!(cost <= 2 * depth * (changes + 1) + 30, "{cost}");
}

#[tokio::test]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_path_log_of_a_long_straight_range_reads_it_in_windows() {
    let store = store().await;
    repo(&store).await;
    let (commits, depth) = (3600usize, 2usize);
    let mut m = Model::default();
    for at in 0..commits {
        let files = BTreeMap::from([
            ("keep".to_string(), at as u64 + 1),
            ("Dir/rare".to_string(), (at / 600) as u64 + 1),
        ]);
        m.add(&store, files, at.checked_sub(1).into_iter().collect())
            .await;
    }
    assert!(store.fill_commit_index().await.unwrap() > 0);
    let id = |i: usize| ObjectId::from_hex(pyn_object::Algorithm::Sha256, &m.ids[i]).unwrap();
    let filter = pyn_core::CommitFilter {
        path: Some(RepoPath::new("Dir/rare").unwrap()),
        exclude: Some(id(0)),
        ..Default::default()
    };
    let (cost, seqs, _) = page_cost_of(&store, (&id(commits - 1), None), &filter, 100).await;
    assert_eq!(seqs.len(), commits / 600 - 1);
    // One read of 2 statements a level for each window of the range, plus a fixed part.
    assert!(cost > 0, "nothing was counted");
    assert!(cost <= 2 * depth * (commits / 512 + 2) + 30, "{cost}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_file_reads_the_same_without_the_index_or_the_recorded_pusher() {
    let store = store().await;
    let (repo, commits) =
        pyn_core::contract::a_file_at_a_commit_reads_from_trees(store.clone()).await;
    // The upgrade fills the column from the revisions.
    sqlx::query("ALTER TABLE commits DROP COLUMN pushed_by")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../migrations/0133_commit_pusher.sql"))
        .execute(store.pool())
        .await
        .unwrap();
    pyn_core::contract::file_at_matches_revisions(&*store, &repo, &commits).await;
    // A merge that only adopts revisions made none, so no row names who pushed it.
    let unfilled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM commits c WHERE c.pushed_by IS NULL
             AND EXISTS (SELECT 1 FROM revisions r WHERE r.repo = c.repo AND r.commit_id = c.id)",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(unfilled, 0);
    // What an earlier release writes: no pusher, and commits the index has yet to reach.
    for sql in [
        "UPDATE commits SET pushed_by = NULL",
        "DELETE FROM commit_index",
        "DELETE FROM path_events",
    ] {
        sqlx::query(sql).execute(store.pool()).await.unwrap();
    }
    pyn_core::contract::file_at_matches_revisions(&*store, &repo, &commits).await;
    // The upgrade's rebuild.
    assert!(store.fill_commit_index().await.unwrap() > 0);
    pyn_core::contract::file_at_matches_revisions(&*store, &repo, &commits).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn shared_files_read_the_same_without_revisions() {
    let store = store().await;
    let held = store.clone();
    pyn_core::contract::shared_files_read_the_same_without_revisions(
        store.clone(),
        |repo, paths| async move {
            let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
            for sql in [
                "DELETE FROM commit_pointers WHERE repo = $1 AND path = ANY($2)",
                "DELETE FROM revisions WHERE repo = $1 AND path = ANY($2)",
            ] {
                sqlx::query(sql)
                    .bind(repo.as_str())
                    .bind(&paths)
                    .execute(held.pool())
                    .await
                    .unwrap();
            }
            // Counted from the trees, not from what was stored while the revisions existed.
            sqlx::query("UPDATE commits SET file_count = NULL WHERE repo = $1")
                .bind(repo.as_str())
                .execute(held.pool())
                .await
                .unwrap();
        },
    )
    .await;
}

/// The statements one `file_at` takes, with what it found.
async fn file_cost(
    store: &PgMetadataStore,
    tip: ObjectId,
    path: &str,
) -> (usize, Option<ObjectId>) {
    let counted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let guard = pyn_testkit::logs::set_default(Statements(counted.clone()));
    let path = RepoPath::new(path).unwrap();
    let found = store.file_at(&RepoId::new("r"), &tip, &path).await.unwrap();
    drop(guard);
    let cost = counted.load(std::sync::atomic::Ordering::Relaxed);
    assert!(cost > 0, "nothing was counted");
    (cost, found.map(|f| f.commit))
}

#[tokio::test]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_live_file_reads_at_the_same_cost_however_long_ago_it_changed() {
    for exclusive in [false, true] {
        let mut costs = Vec::new();
        for later in [5usize, 300] {
            let store = store().await;
            repo(&store).await;
            let mut m = Model::default();
            let files =
                |at: u64| BTreeMap::from([("keep".to_string(), at), ("kept/file".to_string(), 1)]);
            m.add(&store, files(1), vec![]).await;
            m.add(&store, files(2), vec![0]).await;
            if exclusive {
                // A new revision of the same content, as a conversion makes.
                sqlx::query(
                    "INSERT INTO revisions (repo, path, id, content, author, message, created_at,
                                            commit_no, commit_id, mode, hash_version)
                     SELECT repo, 'kept/file', 1, id, 'alice', 'converted', created_at, seq, id,
                            'exclusive', 1 FROM commits WHERE repo = 'r' AND id = $1",
                )
                .bind(&m.ids[1])
                .execute(store.pool())
                .await
                .unwrap();
                sqlx::query("INSERT INTO commit_pointers VALUES ('r', $1, 'kept/file', 1)")
                    .bind(&m.ids[1])
                    .execute(store.pool())
                    .await
                    .unwrap();
            }
            for at in 2..later + 2 {
                m.add(&store, files(at as u64 + 1), vec![at - 1]).await;
            }
            assert!(store.fill_commit_index().await.unwrap() > 0);
            let id =
                |at: usize| ObjectId::from_hex(pyn_object::Algorithm::Sha256, &m.ids[at]).unwrap();
            let (cost, maker) = file_cost(&store, id(later + 1), "kept/file").await;
            assert_eq!(maker, Some(id(usize::from(exclusive))));
            costs.push(cost);
        }
        assert_eq!(costs[0], costs[1], "exclusive: {exclusive}");
    }
}

#[tokio::test]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_removed_path_reads_at_the_same_cost_however_long_ago_it_went() {
    let mut costs = Vec::new();
    for later in [5usize, 300] {
        let store = store().await;
        repo(&store).await;
        let mut m = Model::default();
        for at in 0..later + 2 {
            let mut files = BTreeMap::from([("keep".to_string(), at as u64 + 1)]);
            if at == 0 {
                files.insert(GONE.to_string(), 1);
            }
            m.add(&store, files, at.checked_sub(1).into_iter().collect())
                .await;
        }
        assert!(store.fill_commit_index().await.unwrap() > 0);
        let tip = ObjectId::from_hex(pyn_object::Algorithm::Sha256, m.ids.last().unwrap()).unwrap();
        let counted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let guard = pyn_testkit::logs::set_default(Statements(counted.clone()));
        let path = RepoPath::new(GONE).unwrap();
        let found = store.file_at(&RepoId::new("r"), &tip, &path).await.unwrap();
        drop(guard);
        assert_eq!(found, None);
        costs.push(counted.load(std::sync::atomic::Ordering::Relaxed));
    }
    assert!(costs[0] > 0, "nothing was counted");
    assert_eq!(costs[0], costs[1]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn shared_files_write_without_revisions() {
    let store = store().await;
    let held = store.clone();
    pyn_core::contract::shared_files_write_without_revisions(
        store.clone(),
        |repo, paths| async move {
            let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
            for sql in [
                "DELETE FROM commit_pointers WHERE repo = $1 AND path = ANY($2)",
                "DELETE FROM revisions WHERE repo = $1 AND path = ANY($2)",
            ] {
                sqlx::query(sql)
                    .bind(repo.as_str())
                    .bind(&paths)
                    .execute(held.pool())
                    .await
                    .unwrap();
            }
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_pushed_merge_takes_shared_files_without_revisions() {
    let store = store().await;
    let held = store.clone();
    pyn_core::contract::a_pushed_merge_takes_shared_files_without_revisions(
        store.clone(),
        |repo, paths| async move {
            let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
            for sql in [
                "DELETE FROM commit_pointers WHERE repo = $1 AND path = ANY($2)",
                "DELETE FROM revisions WHERE repo = $1 AND path = ANY($2)",
            ] {
                sqlx::query(sql)
                    .bind(repo.as_str())
                    .bind(&paths)
                    .execute(held.pool())
                    .await
                    .unwrap();
            }
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_stale_write_never_replaces_an_unnumbered_exclusive_file() {
    let store = store().await;
    let held = store.clone();
    pyn_core::contract::a_stale_write_never_replaces_an_unnumbered_exclusive_file(
        store.clone(),
        |repo, paths| {
            let held = held.clone();
            async move { forget(&held, repo, paths).await }
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn resolving_to_an_unnumbered_version_records_a_revision() {
    let store = store().await;
    let held = store.clone();
    pyn_core::contract::resolving_to_an_unnumbered_version_records_a_revision(
        store.clone(),
        |repo, paths| {
            let held = held.clone();
            async move { forget(&held, repo, paths).await }
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_recorded_removal_stays_and_an_arrival_is_numbered() {
    let store = store().await;
    let held = store.clone();
    pyn_core::contract::a_recorded_removal_stays_and_an_arrival_is_numbered(
        store.clone(),
        |repo, paths| {
            let held = held.clone();
            async move { forget(&held, repo, paths).await }
        },
    )
    .await;
}

async fn forget(store: &PgMetadataStore, repo: RepoId, paths: Vec<RepoPath>) {
    let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
    for sql in [
        "DELETE FROM commit_pointers WHERE repo = $1 AND path = ANY($2)",
        "DELETE FROM revisions WHERE repo = $1 AND path = ANY($2)",
    ] {
        sqlx::query(sql)
            .bind(repo.as_str())
            .bind(&paths)
            .execute(store.pool())
            .await
            .unwrap();
    }
}
