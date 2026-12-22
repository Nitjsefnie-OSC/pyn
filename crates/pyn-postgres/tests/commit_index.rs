use std::collections::{BTreeMap, BTreeSet, HashMap};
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

type Entries = BTreeMap<String, (FileMode, ObjectId)>;

/// A history made of whole trees: what each commit holds, with every folder's id, and its parents.
#[derive(Default)]
struct Model {
    files: Vec<BTreeMap<String, u64>>,
    entries: Vec<Entries>,
    ids: Vec<String>,
    parents: Vec<Vec<usize>>,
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
        let id = blob(10_000 + seq as u64).to_hex();
        let named: Vec<String> = parents.iter().map(|p| self.ids[*p].clone()).collect();
        sqlx::query(
            "INSERT INTO commits (repo, seq, id, parent, parents, tree, author_name, author_email, author_offset,
                 committer_name, committer_email, committer_offset, created_at, authored_at, message, raw)
             VALUES ('r', $1, $2, $3, $4, $5, 'a', 'a@a', 0, 'a', 'a@a', 0, now(), now(), 'm', '\\x')",
        )
        .bind(seq)
        .bind(&id)
        .bind(named.first())
        .bind(&named)
        .bind(root.to_hex())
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
    let mut m = Model::default();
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

async fn agrees_with_the_trees(store: &PgMetadataStore, m: &Model) {
    assert_eq!(missing(store).await, 0);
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
