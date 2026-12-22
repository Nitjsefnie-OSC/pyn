use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use pyn_core::merge::MergeWrite;
use pyn_core::tree_index::decode;
use pyn_core::{
    ChangesetItem, FileMode, MetadataStore, Mode, NewRevision, ObjectId, Person, RepoId, RepoPath,
    RepoRecord, RepoSettings, UserId, Visibility, WriteGuard,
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
            mode: Mode::Shared,
            deleted: false,
            size: 1,
            changeset: None,
            from_client: false,
            pieces: Vec::new(),
        },
        expected_head: base.map(pyn_core::RevisionId),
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
    let all = commits(store).await;
    for id in all.keys() {
        for path in PATHS {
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
    sqlx::query("DELETE FROM path_versions")
        .execute(store.pool())
        .await
        .unwrap();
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
    assert_eq!(store.fill_path_versions().await.unwrap(), 1);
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
    assert_eq!(store.fill_path_versions().await.unwrap(), 1);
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
