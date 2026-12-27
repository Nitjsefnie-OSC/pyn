//! `pyn-server backup-objects`, `restore-objects` and `check-objects` as the real binary, against the in-process S3
//! server: a backup to a directory and to a second bucket, incremental re-runs, and restores into an empty store.

use std::process::{Command, Output};
use std::sync::Arc;

use pyn_core::{
    AccessStore, AccountId, Area, ChunkedBackend, MetadataStore, ObjectBackend, ObjectId, RepoId,
    RepoScope, Space, UploadReservation,
};
use pyn_fs::FsObjectStore;
use pyn_s3::S3ObjectStore;
use pyn_s3::testing::{ACCESS_KEY, BUCKET, SECRET_KEY, Server};

const BACKUP_BUCKET: &str = "pyn-backup";

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Nothing can listen on port 0; a released port could be taken by a parallel test and answer as a server.
const NO_SERVER: &str = "127.0.0.1:0";

/// `PYN_S3_*` for the live bucket under `prefix`, and `PYN_BACKUP_S3_*` for the second bucket on the same server.
fn env(s3: &Server, prefix: &str) -> Vec<(String, String)> {
    let endpoint = format!("http://{}", s3.addr);
    let mut vars = Vec::new();
    for (family, bucket, prefix) in [
        ("PYN_S3_", BUCKET, prefix),
        ("PYN_BACKUP_S3_", BACKUP_BUCKET, ""),
    ] {
        for (name, value) in [
            ("ENDPOINT", endpoint.as_str()),
            ("BUCKET", bucket),
            ("PATH_STYLE", "true"),
            ("ACCESS_KEY_ID", ACCESS_KEY),
            ("SECRET_ACCESS_KEY", SECRET_KEY),
            ("MAX_RETRIES", "0"),
            ("PREFIX", prefix),
        ] {
            vars.push((format!("{family}{name}"), value.to_string()));
        }
    }
    vars.push(("PYN_ADDR".into(), NO_SERVER.into()));
    vars
}

fn run(args: &[&str], env: &[(String, String)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn count(text: &str, label: &str) -> u64 {
    let line = text
        .lines()
        .find(|l| l.starts_with(label))
        .unwrap_or_else(|| panic!("no {label} line in {text}"));
    line[label.len()..]
        .trim_start_matches(':')
        .trim()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

type Written = (Space, ObjectId, Vec<u8>);

fn space(owner: &str, repo: &str, area: Area) -> Space {
    Space::repo(
        &RepoScope::new(AccountId::new(owner), RepoId::new(repo)),
        area,
    )
}

/// Small objects and a chunked file over 1 MiB in two repositories, LFS and avatars of the live bucket, as the
/// server writes them (layout marker included).
async fn populated(s3: &Server) -> Vec<Written> {
    let raw = S3ObjectStore::open(s3.settings()).await.unwrap();
    pyn_core::ensure_layout(&raw).await.unwrap();
    let backend = ChunkedBackend::new(Arc::new(raw));
    let spaces = [
        space("u1", "game", Area::Content),
        space("u1", "tools", Area::Content),
        space("u2", "game", Area::Lfs),
    ];
    let mut written = Vec::new();
    for (i, sp) in spaces.iter().enumerate() {
        let store = backend.store(sp);
        for n in 0..3 {
            let bytes = noise(300 + n * 50, (i * 10 + n) as u64 + 1);
            written.push((sp.clone(), store.put(bytes.clone()).await.unwrap(), bytes));
        }
    }
    let big = noise(3 << 20, 77);
    let sp = space("u1", "game", Area::Content);
    let id = backend.store(&sp).put(big.clone()).await.unwrap();
    written.push((sp, id, big));
    let avatars = Space::Avatars(AccountId::new("u1"));
    let png = noise(500, 99);
    let id = backend
        .store(&avatars)
        .put_chunk(png.clone())
        .await
        .unwrap();
    written.push((avatars, id, png));
    written
}

async fn bucket_at(s3: &Server, bucket: &str, prefix: &str) -> ChunkedBackend {
    let mut settings = s3.settings();
    settings.bucket = bucket.into();
    settings.prefix = prefix.into();
    ChunkedBackend::new(Arc::new(S3ObjectStore::open(settings).await.unwrap()))
}

async fn holds_all(backend: &ChunkedBackend, written: &[Written]) {
    for (sp, id, bytes) in written {
        let store = backend.store(sp);
        let got = match sp {
            Space::Avatars(_) => {
                let read = store.read(id, None).await.unwrap().expect("stored");
                pyn_core::object::read_limited(read.reader, None)
                    .await
                    .unwrap()
            }
            _ => store.get(id).await.unwrap().expect("stored"),
        };
        assert_eq!(got, *bytes, "{id}");
    }
}

fn restored_settings(s3: &Server) -> pyn_s3::S3Settings {
    let mut settings = s3.settings();
    settings.prefix = "restored".into();
    settings
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_to_a_directory_is_incremental_and_restores_into_an_empty_bucket() {
    let s3 = Server::start();
    let written = populated(&s3).await;
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("objects");
    let copy = copy.to_str().unwrap();
    let live = env(&s3, "");

    let first = run(&["backup-objects", "--to-dir", copy, "--verify"], &live);
    assert!(first.status.success(), "{}", err(&first));
    assert!(count(&out(&first), "copied") > written.len() as u64);
    assert_eq!(count(&out(&first), "failed"), 0);
    let copied = ChunkedBackend::new(Arc::new(FsObjectStore::open_existing(copy).await.unwrap()));
    holds_all(&copied, &written).await;
    assert!(
        std::path::Path::new(copy).join(".pyn-layout").is_file(),
        "the copy is marked with the layout"
    );

    let second = run(&["backup-objects", "--to-dir", copy], &live);
    assert!(second.status.success(), "{}", err(&second));
    assert_eq!(count(&out(&second), "copied"), 0, "{}", out(&second));

    let more = ChunkedBackend::new(Arc::new(S3ObjectStore::open(s3.settings()).await.unwrap()));
    let late = noise(900, 1234);
    let late_space = space("u3", "later", Area::Content);
    let late_id = more.store(&late_space).put(late.clone()).await.unwrap();
    let third = run(&["backup-objects", "--to-dir", copy], &live);
    assert_eq!(count(&out(&third), "copied"), 1, "{}", out(&third));

    let target = env(&s3, "restored");
    let restored = run(
        &["restore-objects", "--from-dir", copy, "--verify"],
        &target,
    );
    assert!(restored.status.success(), "{}", err(&restored));
    assert_eq!(count(&out(&restored), "failed"), 0);
    let back = bucket_at(&s3, BUCKET, "restored").await;
    holds_all(&back, &written).await;
    holds_all(&back, &[(late_space, late_id, late)]).await;
    let restored_store = S3ObjectStore::open(restored_settings(&s3)).await.unwrap();
    pyn_core::require_layout(&restored_store).await.unwrap();
    assert!(restored_store.read_marker().await.unwrap().is_some());

    let again = run(&["restore-objects", "--from-dir", copy], &target);
    assert!(!again.status.success());
    assert!(err(&again).contains("--into-non-empty"), "{}", err(&again));
    let added = run(
        &["restore-objects", "--from-dir", copy, "--into-non-empty"],
        &target,
    );
    assert!(added.status.success(), "{}", err(&added));
    assert_eq!(count(&out(&added), "copied"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_to_a_second_bucket_restores_from_it() {
    let s3 = Server::start();
    std::fs::create_dir_all(s3.root.join(BACKUP_BUCKET)).unwrap();
    let written = populated(&s3).await;
    let live = env(&s3, "");

    let first = run(&["backup-objects", "--to-backup-s3"], &live);
    assert!(first.status.success(), "{}", err(&first));
    holds_all(&bucket_at(&s3, BACKUP_BUCKET, "").await, &written).await;
    let second = run(&["backup-objects", "--to-backup-s3"], &live);
    assert_eq!(count(&out(&second), "copied"), 0, "{}", out(&second));

    let target = env(&s3, "restored");
    let restored = run(&["restore-objects", "--from-backup-s3"], &target);
    assert!(restored.status.success(), "{}", err(&restored));
    holds_all(&bucket_at(&s3, BUCKET, "restored").await, &written).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_copy_must_be_another_place_than_the_live_store() {
    let s3 = Server::start();
    let mut same = env(&s3, "");
    for (name, value) in &mut same {
        if name == "PYN_BACKUP_S3_BUCKET" {
            *value = BUCKET.into();
        }
    }
    let o = run(&["backup-objects", "--to-backup-s3"], &same);
    assert!(!o.status.success());
    assert!(err(&o).contains("same bucket"), "{}", err(&o));

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_str().unwrap();
    let inside = dir.path().join("copy");
    let o = run(
        &["backup-objects", "--to-dir", inside.to_str().unwrap()],
        &[("PYN_DATA_DIR".into(), data.into())],
    );
    assert!(!o.status.success());
    assert!(err(&o).contains("same store"), "{}", err(&o));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flat_layout_store_is_refused_by_every_command() {
    let s3 = Server::start();
    let flat = s3.root.join(BUCKET).join("old/ab");
    std::fs::create_dir_all(&flat).unwrap();
    std::fs::write(flat.join("cdef"), b"flat").unwrap();
    let live = env(&s3, "old");
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy");
    let o = run(
        &["backup-objects", "--to-dir", copy.to_str().unwrap()],
        &live,
    );
    assert!(!o.status.success());
    assert!(
        err(&o).contains("flat-layout store from an earlier release"),
        "{}",
        err(&o)
    );
    std::fs::create_dir(&copy).unwrap();
    let o = run(
        &["restore-objects", "--from-dir", copy.to_str().unwrap()],
        &live,
    );
    assert!(!o.status.success());
    assert!(
        err(&o).contains("flat-layout store from an earlier release"),
        "{}",
        err(&o)
    );
    assert!(!s3.root.join(BUCKET).join("old/.pyn-layout").exists());
}

#[test]
fn without_a_configured_store_or_database_the_commands_refuse() {
    let empty = tempfile::tempdir().unwrap();
    let o = run(
        &["backup-objects", "--to-dir", "/nonexistent/pyn-1550"],
        &[],
    );
    assert!(!o.status.success());
    assert!(
        err(&o).contains("no object store is configured"),
        "{}",
        err(&o)
    );
    let o = run(
        &["backup-objects", "--to-backup-s3"],
        &[("PYN_DATA_DIR".into(), empty.path().to_str().unwrap().into())],
    );
    assert!(!o.status.success());
    assert!(err(&o).contains("PYN_BACKUP_S3_BUCKET"), "{}", err(&o));
    let o = run(&["check-objects"], &[]);
    assert!(!o.status.success());
    assert!(err(&o).contains("PYN_DATABASE_URL"), "{}", err(&o));
    let o = run(&["restore-objects"], &[]);
    assert!(!o.status.success());
    assert!(err(&o).contains("usage:"), "{}", err(&o));
}

fn scoped(url: &str, schema: &str) -> String {
    let joiner = if url.contains('?') { '&' } else { '?' };
    format!("{url}{joiner}options=-csearch_path%3D{schema}")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn check_objects_finds_what_the_database_names_and_the_store_lacks() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let meta = pyn_postgres::PgMetadataStore::connect_in_scratch_schema(&url)
        .await
        .unwrap();
    let db = scoped(&url, meta.scratch_schema().unwrap());
    let alice = pyn_core::UserId::new("alice");
    let now = chrono::Utc::now();
    meta.create_user(&alice, now).await.unwrap();
    let owner = meta.account(&alice).await.unwrap().unwrap().id;
    meta.create_repo(pyn_core::RepoRecord {
        id: RepoId::new("game"),
        owner: alice.clone(),
        name: "game".into(),
        visibility: pyn_core::Visibility::Private,
        settings: pyn_core::RepoSettings::default(),
        storage_cap: None,
        object_format: Default::default(),
        initial_policy: None,
        import_policy: None,
        created_at: now,
        about: Default::default(),
        fork_of: None,
        restriction: None,
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let raw = FsObjectStore::open(dir.path()).await.unwrap();
    pyn_core::ensure_layout(&raw).await.unwrap();
    let backend = ChunkedBackend::new(Arc::new(raw));
    let store = backend.store(&space(owner.as_str(), "game", Area::Content));
    let held = store.put(noise(2 << 20, 5)).await.unwrap();
    let gone = store.put(b"removed later".to_vec()).await.unwrap();
    for id in [held, gone] {
        meta.record_upload(&RepoId::new("game"), &id, 1, u64::MAX, UploadReservation(0))
            .await
            .unwrap();
    }
    let vars: Vec<(String, String)> = vec![
        ("PYN_DATABASE_URL".into(), db),
        ("PYN_DATABASE_ALLOW_UNVERIFIED".into(), "true".into()),
        ("PYN_DATA_DIR".into(), dir.path().to_str().unwrap().into()),
    ];

    // The upload recorded no list for the file the store keeps in pieces.
    let drifted = run(&["check-objects"], &vars);
    assert_eq!(drifted.status.code(), Some(2), "{}", out(&drifted));
    assert_eq!(count(&out(&drifted), "record faults"), 1);
    assert!(
        out(&drifted).contains("differs from its manifest"),
        "{}",
        out(&drifted)
    );
    let pieces = store.pieces_of(&held).await.unwrap();
    meta.record_upload_pieces(
        &RepoId::new("game"),
        &held,
        2 << 20,
        &pieces,
        u64::MAX,
        UploadReservation(0),
    )
    .await
    .unwrap();

    let ok = run(&["check-objects"], &vars);
    assert!(ok.status.success(), "{}", err(&ok));
    assert_eq!(count(&out(&ok), "missing"), 0);

    store.delete(&gone).await.unwrap();
    let bad = run(&["check-objects"], &vars);
    assert!(!bad.status.success());
    assert_eq!(count(&out(&bad), "missing"), 1);
    assert!(out(&bad).contains(&gone.to_hex()), "{}", out(&bad));

    let other = backend.store(&space(owner.as_str(), "elsewhere", Area::Content));
    other.put(b"removed later".to_vec()).await.unwrap();
    let still = run(&["check-objects"], &vars);
    assert!(
        !still.status.success(),
        "another repository's copy does not satisfy this one"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn check_objects_refuses_an_older_schema_and_never_migrates_it() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let meta = pyn_postgres::PgMetadataStore::connect_in_scratch_schema(&url)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let raw = FsObjectStore::open(dir.path()).await.unwrap();
    pyn_core::ensure_layout(&raw).await.unwrap();
    let vars: Vec<(String, String)> = vec![
        (
            "PYN_DATABASE_URL".into(),
            scoped(&url, meta.scratch_schema().unwrap()),
        ),
        ("PYN_DATABASE_ALLOW_UNVERIFIED".into(), "true".into()),
        ("PYN_DATA_DIR".into(), dir.path().to_str().unwrap().into()),
    ];

    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (999999, 'from a newer release', true, '\\x00', 0)",
    )
    .execute(meta.pool())
    .await
    .unwrap();
    let newer = run(&["check-objects"], &vars);
    assert!(newer.status.success(), "{}", err(&newer));

    // An index built IF NOT EXISTS, so a build that migrates applies it again without an error.
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 125")
        .execute(meta.pool())
        .await
        .unwrap();
    let older = run(&["check-objects"], &vars);
    assert_eq!(older.status.code(), Some(1), "{}", err(&older));
    assert!(
        err(&older).contains("migration 125 is not applied"),
        "{}",
        err(&older)
    );
    let applied: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 125)")
            .fetch_one(meta.pool())
            .await
            .unwrap();
    assert!(!applied, "the check applied the migration");
}

#[cfg(unix)]
fn modes(dir: &std::path::Path, seen: &mut (u32, u32)) {
    use std::os::unix::fs::PermissionsExt;

    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(dir), 0o700, "{}", dir.display());
    seen.0 += 1;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            modes(&path, seen);
        } else {
            assert_eq!(mode(&path), 0o600, "{}", path.display());
            seen.1 += 1;
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_copy_is_private_whatever_the_callers_umask() {
    let s3 = Server::start();
    populated(&s3).await;
    // Compressible, so the packed form is written too.
    let backend = bucket_at(&s3, BUCKET, "").await;
    let text = vec![b'a'; 100_000];
    backend
        .store(&space("u1", "game", Area::Content))
        .put(text)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("nested").join("objects");
    let o = Command::new("sh")
        .args(["-c", "umask 022; exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_pyn-server"))
        .args(["backup-objects", "--to-dir", copy.to_str().unwrap()])
        .env_clear()
        .envs(env(&s3, ""))
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let mut seen = (0, 0);
    modes(&dir.path().join("nested"), &mut seen);
    assert!(seen.0 > 5 && seen.1 > 5, "{seen:?}");
}
