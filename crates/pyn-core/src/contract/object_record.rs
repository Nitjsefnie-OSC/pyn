//! The object record: every stored piece of content once, its totals, and the naming step of a commit.

use chrono::Utc;

use super::{Store, harness, repo_record, user};
use crate::{
    ChangesetItem, FileMode, ForkCopy, ForkLimits, LfsObject, Mode, NewRevision, ObjectId, Person,
    PynError, RepoId, RepoPath, RepoStorage, RevisionId, StorageCap, UploadReservation,
};

const MIB: u64 = 1 << 20;

fn id(n: u8) -> ObjectId {
    ObjectId::from_hex(
        pyn_object::Algorithm::Sha256,
        &format!("{n:02x}").repeat(32),
    )
    .unwrap()
}

async fn repo(store: &Store, name: &str) -> RepoId {
    let record = repo_record(name, "alice", name);
    store.create_repo(record).await.unwrap();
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
            author: user("alice"),
            person: Person::for_user(&user("alice"), None),
            message: "m".into(),
            created_at: Utc::now(),
            restored_from: None,
            mode: Mode::Shared,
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

async fn upload(
    store: &Store,
    repo: &RepoId,
    content: ObjectId,
    size: u64,
    pieces: &[(ObjectId, u64)],
) {
    store
        .record_upload_pieces(repo, &content, size, pieces, u64::MAX, UploadReservation(0))
        .await
        .unwrap();
}

async fn commit(store: &Store, repo: &RepoId, items: Vec<ChangesetItem>) -> crate::Result<()> {
    store
        .commit_changeset_on(repo, "main", items, Utc::now(), None)
        .await
        .map(|_| ())
}

fn bytes(named: u64, unnamed: u64, lfs: u64, leftover: u64) -> RepoStorage {
    RepoStorage {
        named,
        unnamed,
        lfs,
        leftover,
    }
}

pub async fn a_file_in_pieces_counts_its_pieces_once_and_a_version_adds_the_changed_ones(
    store: Store,
) {
    let repo = repo(&store, "pieces").await;
    let (a, b, c, d) = (id(1), id(2), id(3), id(4));
    let (v1, v2) = (id(10), id(11));
    upload(&store, &repo, v1, 3 * MIB, &[(a, MIB), (b, MIB), (c, MIB)]).await;
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(0, 3 * MIB, 0, 0)
    );
    commit(
        &store,
        &repo,
        vec![item("big.bin", v1, 3 * MIB, true, None)],
    )
    .await
    .unwrap();
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(3 * MIB, 0, 0, 0)
    );

    upload(&store, &repo, v2, 3 * MIB, &[(a, MIB), (b, MIB), (d, MIB)]).await;
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(3 * MIB, MIB, 0, 0)
    );
    commit(
        &store,
        &repo,
        vec![item("big.bin", v2, 3 * MIB, true, Some(1))],
    )
    .await
    .unwrap();
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(4 * MIB, 0, 0, 0)
    );
}

pub async fn the_same_content_under_two_paths_counts_once(store: Store) {
    let repo = repo(&store, "twice").await;
    let content = id(20);
    upload(&store, &repo, content, 7, &[]).await;
    commit(
        &store,
        &repo,
        vec![
            item("a.txt", content, 7, true, None),
            item("b.txt", content, 7, true, None),
        ],
    )
    .await
    .unwrap();
    assert_eq!(store.repo_storage(&repo).await.unwrap(), bytes(7, 0, 0, 0));
}

pub async fn content_the_server_made_gets_a_record_and_a_clients_unknown_id_is_refused(
    store: Store,
) {
    let repo = repo(&store, "naming").await;
    let made = id(30);
    commit(&store, &repo, vec![item("made.txt", made, 5, false, None)])
        .await
        .unwrap();
    assert_eq!(store.repo_storage(&repo).await.unwrap(), bytes(5, 0, 0, 0));

    let unknown = id(31);
    let err = commit(
        &store,
        &repo,
        vec![
            item("other.txt", id(32), 3, false, None),
            item("unknown.txt", unknown, 9, true, None),
        ],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
    assert_eq!(store.repo_storage(&repo).await.unwrap(), bytes(5, 0, 0, 0));
    assert_eq!(
        store
            .unknown_objects(&repo, &[unknown, id(32)])
            .await
            .unwrap(),
        vec![unknown, id(32)]
    );
}

pub async fn lfs_pieces_count_once_for_the_repository_and_leftovers_apart(store: Store) {
    let repo = repo(&store, "lfs").await;
    let (a, b, c) = (id(40), id(41), id(42));
    let object = |oid: &str, content: ObjectId, size: u64| LfsObject {
        oid: oid.repeat(64),
        size,
        object: content,
        created_at: Utc::now(),
        created_by: user("alice"),
    };
    assert!(
        store
            .record_lfs_object_pieces(
                &repo,
                &object("a", id(43), 2 * MIB),
                &[(a, MIB), (b, MIB)],
                None
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .record_lfs_object_pieces(
                &repo,
                &object("b", id(44), 2 * MIB),
                &[(a, MIB), (c, MIB)],
                None
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .record_lfs_object(&repo, &object("c", id(45), 5), None)
            .await
            .unwrap()
    );
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(0, 0, 3 * MIB + 5, 0)
    );
    store.record_failed_upload(&repo, 100).await.unwrap();
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(0, 0, 3 * MIB + 5, 100)
    );
    store
        .reclaim_failed_uploads(Some(&repo), chrono::Duration::zero())
        .await
        .unwrap();
    assert_eq!(store.repo_storage(&repo).await.unwrap().leftover, 0);
    assert!(store.delete_repo(&repo).await.unwrap());
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        RepoStorage::default()
    );
}

pub async fn a_full_fork_copies_the_record_as_it_is(store: Store) {
    let source = repo(&store, "source").await;
    let (a, b) = (id(50), id(51));
    let whole = id(52);
    upload(&store, &source, whole, 2 * MIB, &[(a, MIB), (b, MIB)]).await;
    commit(
        &store,
        &source,
        vec![item("w.bin", whole, 2 * MIB, true, None)],
    )
    .await
    .unwrap();
    upload(&store, &source, id(53), 4, &[]).await;
    let mut fork = repo_record("fork", "bob", "source");
    fork.fork_of = Some(source.clone());
    store
        .fork_repo_with_events(fork, &ForkCopy::All, ForkLimits::default(), &[])
        .await
        .unwrap();
    let copied = store.repo_storage(&RepoId::new("fork")).await.unwrap();
    assert_eq!(copied, store.repo_storage(&source).await.unwrap());
    assert_eq!(copied, bytes(2 * MIB, 4, 0, 0));
}

pub async fn a_list_learned_after_the_naming_keeps_the_bytes_named(store: Store) {
    let repo = repo(&store, "late").await;
    let (a, b, c, d) = (id(60), id(61), id(62), id(65));
    let (cut, joined) = (id(63), id(64));
    for (path, content) in [("cut.bin", cut), ("joined.bin", joined)] {
        upload(&store, &repo, content, 2 * MIB, &[]).await;
        commit(
            &store,
            &repo,
            vec![item(path, content, 2 * MIB, true, None)],
        )
        .await
        .unwrap();
    }
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(4 * MIB, 0, 0, 0)
    );
    upload(&store, &repo, cut, 2 * MIB, &[(a, MIB), (b, MIB)]).await;
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(4 * MIB, 0, 0, 0)
    );
    upload(&store, &repo, c, MIB, &[]).await;
    upload(&store, &repo, d, MIB, &[]).await;
    store
        .record_assembled(&repo, &joined, 2 * MIB, &[c, d], u64::MAX)
        .await
        .unwrap();
    assert_eq!(
        store.repo_storage(&repo).await.unwrap(),
        bytes(4 * MIB, 0, 0, 0)
    );
}

pub async fn a_file_whose_only_piece_is_itself_counts_its_size(store: Store) {
    let repo = repo(&store, "single").await;
    let (cut, joined) = (id(70), id(71));
    upload(&store, &repo, cut, 5, &[(cut, 5)]).await;
    upload(&store, &repo, joined, 7, &[]).await;
    store
        .record_assembled(&repo, &joined, 7, &[joined], u64::MAX)
        .await
        .unwrap();
    assert_eq!(store.repo_storage(&repo).await.unwrap(), bytes(0, 12, 0, 0));
}

pub async fn a_cap_counts_the_new_pieces_and_never_leftovers(store: Store) {
    let repo = repo(&store, "capped").await;
    let (a, b, c, d) = (id(80), id(81), id(82), id(83));
    let (v1, v2, v3) = (id(84), id(85), id(86));
    upload(&store, &repo, v1, 2 * MIB, &[(a, MIB), (b, MIB)]).await;
    upload(&store, &repo, v2, 2 * MIB, &[(a, MIB), (c, MIB)]).await;
    upload(&store, &repo, v3, 2 * MIB, &[(a, MIB), (d, MIB)]).await;
    store.record_failed_upload(&repo, 100 * MIB).await.unwrap();
    let cap = StorageCap {
        owner: user("alice"),
        group: None,
        max_bytes: None,
        repo_max_bytes: Some(3 * MIB),
        repository: "alice/capped".into(),
    };
    let write = |path: &'static str, content, base| {
        let (store, repo, cap) = (store.clone(), repo.clone(), cap.clone());
        async move {
            let items = vec![item(path, content, 2 * MIB, true, base)];
            store
                .commit_changeset_on(&repo, "main", items, Utc::now(), Some(cap))
                .await
        }
    };
    write("a.bin", v1, None).await.unwrap();
    write("a.bin", v2, Some(1)).await.unwrap();
    let err = write("a.bin", v3, Some(2)).await.unwrap_err();
    assert!(
        matches!(err, PynError::RepoStorageLimitReached { used, .. } if used == 3 * MIB),
        "{err}"
    );
    assert!(!store.has_content(&repo, &v3).await.unwrap());
    write("copy.bin", v1, None).await.unwrap();
    assert_eq!(store.repo_storage(&repo).await.unwrap().named, 3 * MIB);
}

pub async fn folders_add_up_to_the_named_bytes_here_and_in_a_fork(store: Store) {
    let source = repo(&store, "folders").await;
    let (a, b) = (id(90), id(91));
    let (big, small) = (id(92), id(93));
    upload(&store, &source, big, 2 * MIB, &[(a, MIB), (b, MIB)]).await;
    upload(&store, &source, small, 7, &[]).await;
    assert!(!store.has_content(&source, &big).await.unwrap());
    commit(
        &store,
        &source,
        vec![
            item("art/big.bin", big, 2 * MIB, true, None),
            item("readme", small, 7, true, None),
        ],
    )
    .await
    .unwrap();
    commit(
        &store,
        &source,
        vec![item("moved/big.bin", big, 2 * MIB, true, None)],
    )
    .await
    .unwrap();
    assert!(store.has_content(&source, &big).await.unwrap());
    assert!(!store.has_content(&source, &a).await.unwrap());
    let mut fork = repo_record("folders-fork", "bob", "folders");
    fork.fork_of = Some(source.clone());
    store
        .fork_repo_with_events(fork, &ForkCopy::All, ForkLimits::default(), &[])
        .await
        .unwrap();
    for repo in [source, RepoId::new("folders-fork")] {
        let breakdown = store.repo_breakdown(&repo).await.unwrap();
        let sum: u64 = breakdown.folders.iter().map(|f| f.stored_bytes).sum();
        assert_eq!(sum, store.repo_storage(&repo).await.unwrap().named);
        assert_eq!(sum, 2 * MIB + 7);
    }
}

pub async fn a_default_branch_forks_breakdown_holds_only_what_it_kept(store: Store) {
    let source = repo(&store, "branched").await;
    let (kept, side) = (id(94), id(95));
    upload(&store, &source, kept, 7, &[]).await;
    upload(&store, &source, side, 11, &[]).await;
    commit(&store, &source, vec![item("art/kept", kept, 7, true, None)])
        .await
        .unwrap();
    let main = store.get_branch(&source, "main").await.unwrap().unwrap();
    let head = main.head;
    store
        .create_branch(
            &source,
            "side",
            &head.unwrap(),
            &user("alice"),
            Utc::now(),
            None,
        )
        .await
        .unwrap();
    store
        .commit_changeset_on(
            &source,
            "side",
            vec![item("only/side", side, 11, true, None)],
            Utc::now(),
            None,
        )
        .await
        .unwrap();
    let mut fork = repo_record("branched-fork", "bob", "branched");
    fork.fork_of = Some(source.clone());
    let copy = ForkCopy::DefaultBranch {
        name: "main".into(),
        head,
        lfs: Vec::new(),
    };
    store
        .fork_repo_with_events(fork, &copy, ForkLimits::default(), &[])
        .await
        .unwrap();
    let fork = RepoId::new("branched-fork");
    let breakdown = store.repo_breakdown(&fork).await.unwrap();
    let folders: Vec<_> = breakdown
        .folders
        .iter()
        .map(|f| (f.folder.as_str(), f.stored_bytes, f.files))
        .collect();
    assert_eq!(folders, [("art", 7, 1)]);
    assert_eq!(store.repo_storage(&fork).await.unwrap().named, 7);
    assert!(!store.has_content(&fork, &side).await.unwrap());
}

pub async fn an_unnamed_upload_and_a_piece_cannot_be_read_by_id(store: Store) {
    let h = harness(store.clone());
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let repo = RepoId::new("game");
    let (a, b, whole) = (id(96), id(97), id(98));
    let pieced: &[(ObjectId, u64)] = &[(a, MIB), (b, MIB)];
    upload(&store, &repo, whole, 2 * MIB, pieced).await;
    let refused = async |content| {
        let err = h.svc.read_blob(&content, None).await.err().unwrap();
        assert!(matches!(err, PynError::ObjectNotFound(_)), "{err}");
    };
    refused(whole).await;
    refused(a).await;
    commit(
        &store,
        &repo,
        vec![item("big.bin", whole, 2 * MIB, true, None)],
    )
    .await
    .unwrap();
    refused(a).await;
    assert!(store.has_content(&repo, &whole).await.unwrap());
}
