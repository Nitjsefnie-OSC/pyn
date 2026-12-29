//! Starts a real server in this process and runs the real `pyn` binary against it.
#![allow(dead_code)]

pub mod gitfix;
pub mod real;
#[cfg(unix)]
pub mod twin;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuthProvider, Clock, ManualClock, MetadataStore, Registration,
    RegistrationMode, RepoId, RepoRecord, RepoSettings, Repositories, Rules, SystemClock, UserId,
    Visibility,
};
use pyn_pack::{FrameKind, PackReader, PackWriter};
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::update_check::UpdateChecker;
use pyn_server::{AppState, router};

/// Makes a file the CLI left read-only writable again (`0644` on Unix), as a person would before editing it.
pub fn make_writable(path: &Path) {
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    #[cfg(unix)]
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o644);
    #[cfg(not(unix))]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "Windows has no world-writable bits"
    )]
    perms.set_readonly(false);
    std::fs::set_permissions(path, perms).unwrap();
}

/// The repository `start` registers and the commands default to.
pub const REPO: &str = "alice/game";

pub struct Env {
    pub url: String,
    /// `METHOD /path` of every request the server received, oldest first.
    pub requests: Arc<Mutex<Vec<String>>>,
    /// A proxy stand-in before the server: request sizes, a body cap and injected failures.
    pub front: Arc<pyn_testkit::front::Front>,
    pub meta: Arc<MemoryMetadataStore>,
    pub audit: Arc<MemoryAuditStore>,
    pub access: Arc<AccessService>,
    default_repo: Option<&'static str>,
    _runtime: tokio::runtime::Runtime,
    config: tempfile::TempDir,
    work: tempfile::TempDir,
}

/// A server with `alice/game` registered, and `PYN_REPO` pointing at it.
pub fn start() -> Env {
    start_with(true)
}

/// A server with no repositories.
pub fn start_empty() -> Env {
    start_with(false)
}

/// A server with no repositories and these accounts already registered.
pub fn start_with_accounts(names: &[&str]) -> Env {
    build(false, names, None)
}

/// A server with `alice/game` registered and these accounts already registered.
pub fn start_with_repo_and_accounts(names: &[&str]) -> Env {
    build(true, names, None)
}

/// A server that has not been set up and expects this setup token.
pub fn start_uninitialised(token: &str) -> Env {
    build(false, &[], Some(token))
}

/// A server with `alice/game` registered whose lease clock only moves when `clock` is advanced.
pub fn start_with_clock(clock: Arc<ManualClock>) -> Env {
    build_with(true, &[], None, clock)
}

/// A server with these accounts registered whose clock only moves when `clock` is advanced.
pub fn start_with_accounts_and_clock(names: &[&str], clock: Arc<ManualClock>) -> Env {
    build_with(false, names, None, clock)
}

/// A server with no repositories whose lease clock only moves when `clock` is advanced.
pub fn start_empty_with_clock(clock: Arc<ManualClock>) -> Env {
    build_with(false, &[], None, clock)
}

/// A server that has not been set up and expects this setup token, with the release lookup `updates` (or none).
pub fn start_uninitialised_with_updates(token: &str, updates: Option<Arc<UpdateChecker>>) -> Env {
    build_full(
        false,
        &[],
        Some(token),
        Arc::new(SystemClock),
        false,
        updates,
        Flavor::All,
    )
}

/// A server with `alice/game` registered that answers like one from before packed transfer: its capabilities do
/// not offer it and its packed routes are not found.
pub fn start_without_packed() -> Env {
    build_full(
        true,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::None,
    )
}

/// A server with `alice/game` registered that offers packed transfer but predates `POST .../objects/packed`.
pub fn start_without_packed_objects() -> Env {
    build_full(
        true,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::NoObjects,
    )
}

/// A server with `alice/game` registered whose merge reports predate the `removed` list.
pub fn start_without_merge_removals() -> Env {
    build_full(
        true,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::NoMergeRemovals,
    )
}

/// A server with no repositories that does not say it takes commits changing no file.
pub fn start_without_empty_commits() -> Env {
    build_full(
        false,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::NoEmptyCommits,
    )
}

/// A server with `alice/game` registered that gives shared versions no revision number.
pub fn start_without_shared_numbers() -> Env {
    build_full(
        true,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::NoSharedNumbers,
    )
}

/// A server with `alice/game` registered that predates issues: it has no issue or label routes.
pub fn start_without_issues() -> Env {
    build_full(
        true,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::NoIssues,
    )
}

/// A server with `alice/game` registered that has issues but predates milestones.
pub fn start_without_milestones() -> Env {
    build_full(
        true,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::NoMilestones,
    )
}

/// Takes the numbers out of everything that says it is of a shared path.
fn hide_shared_numbers(value: &mut serde_json::Value, shared: bool) {
    match value {
        serde_json::Value::Array(all) => {
            all.iter_mut().for_each(|v| hide_shared_numbers(v, shared))
        }
        serde_json::Value::Object(fields) => {
            let shared = fields
                .get("mode")
                .and_then(|m| m.as_str())
                .map_or(shared, |m| m == "shared");
            if shared {
                let revision = fields.contains_key("hash_version").then_some("id");
                for key in ["revision"].into_iter().chain(revision) {
                    if let Some(number) = fields.get_mut(key).filter(|v| v.is_u64()) {
                        *number = serde_json::Value::Null;
                    }
                }
            }
            fields
                .values_mut()
                .for_each(|v| hide_shared_numbers(v, shared));
        }
        _ => {}
    }
}

/// [`hide_shared_numbers`] for the JSON frames of a pack, such as a packed fetch's list of files.
fn hide_in_pack(bytes: &[u8]) -> Vec<u8> {
    let mut read = PackReader::new(bytes, u64::from(u32::MAX)).unwrap();
    let mut out = PackWriter::new(Vec::new()).unwrap();
    while let Some(frame) = read.next_frame().unwrap() {
        if frame.kind == FrameKind::Meta {
            let mut meta: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
            hide_shared_numbers(&mut meta, false);
            out.object(frame.kind, &serde_json::to_vec(&meta).unwrap())
                .unwrap();
        } else {
            out.object(frame.kind, &frame.body).unwrap();
        }
    }
    out.finish().unwrap()
}

/// How a test server differs from the current one: how much of packed transfer it has, a cap on unreferenced
/// uploads per repository, merge reports without removals, or an initial policy that
/// makes everything exclusive.
#[derive(Clone, Copy, PartialEq)]
enum Flavor {
    All,
    NoObjects,
    None,
    UploadCap(u64),
    NoMergeRemovals,
    Exclusive,
    NoSharedNumbers,
    NoEmptyCommits,
    NoIssues,
    NoMilestones,
}

/// A server with `alice/game` registered that holds at most `bytes` of unreferenced uploads per repository.
pub fn start_with_upload_cap(bytes: u64) -> Env {
    build_full(
        true,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::UploadCap(bytes),
    )
}

/// A server with no repositories whose initial policy makes every path exclusive.
pub fn start_exclusive_server() -> Env {
    build_full(
        false,
        &[],
        None,
        Arc::new(SystemClock),
        false,
        None,
        Flavor::Exclusive,
    )
}

fn start_with(with_repo: bool) -> Env {
    build(with_repo, &[], None)
}

fn build(with_repo: bool, accounts: &[&str], setup_token: Option<&str>) -> Env {
    build_with(with_repo, accounts, setup_token, Arc::new(SystemClock))
}

/// A server with no repositories and no `PYN_CONFIG`: the all-exclusive fallback and the starter policy for new repositories.
pub fn start_default_server() -> Env {
    build_full(
        false,
        &[],
        None,
        Arc::new(SystemClock),
        true,
        None,
        Flavor::All,
    )
}

fn build_with(
    with_repo: bool,
    accounts: &[&str],
    setup_token: Option<&str>,
    clock: Arc<dyn Clock>,
) -> Env {
    build_full(
        with_repo,
        accounts,
        setup_token,
        clock,
        false,
        None,
        Flavor::All,
    )
}

fn build_full(
    with_repo: bool,
    accounts: &[&str],
    setup_token: Option<&str>,
    clock: Arc<dyn Clock>,
    default_server: bool,
    updates: Option<Arc<UpdateChecker>>,
    flavor: Flavor,
) -> Env {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let objects = Arc::new(pyn_core::ChunkedBackend::new(Arc::new(
        MemoryObjectStore::new(),
    )));
    let audit = Arc::new(MemoryAuditStore::new());
    let rules = match flavor {
        Flavor::Exclusive => "[meta]\ndefault = \"exclusive\"\n",
        _ => "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n",
    };
    let hooks = Arc::new(pyn_core::memory::MemoryWebhookStore::new());
    let meta = Arc::new(
        MemoryMetadataStore::new()
            .with_outbox(hooks.clone())
            .with_audit_ids(&audit),
    );
    if with_repo {
        runtime
            .block_on(meta.create_repo(RepoRecord {
                id: RepoId::new("t"),
                owner: UserId::new("alice"),
                name: "game".into(),
                visibility: Visibility::Private,
                settings: RepoSettings::default(),
                storage_cap: None,
                object_format: Default::default(),
                initial_policy: None,
                import_policy: None,
                created_at: chrono::Utc::now(),
                about: Default::default(),
                fork_of: None,
                restriction: None,
            }))
            .unwrap();
    }
    let config = if accounts.is_empty() && setup_token.is_none() {
        AccessConfig::default()
    } else {
        AccessConfig {
            registration: RegistrationMode::Open,
            require_email_verification: false,
            ..AccessConfig::default()
        }
    };
    let mut service = AccessService::new(
        Arc::new(MemoryAccessStore::new().with_outbox(hooks.clone())),
        clock.clone(),
        Arc::new(pyn_server::events::WebhookLimitEvents::new(
            hooks.clone(),
            "https://pyn.test".into(),
        )),
    )
    .with_config(config)
    .with_registry(meta.clone())
    .with_audit(audit.clone())
    .with_webhooks(
        hooks,
        pyn_core::WebhookSettings {
            // Two-factor enrolment and webhooks need a server key.
            secret_key: Some(pyn_core::SecretKey::from_hex(&"5a".repeat(32)).unwrap()),
            ..Default::default()
        },
    );
    if let Some(token) = setup_token {
        service = service.with_setup_token(token).unwrap();
    }
    let access = Arc::new(service);
    for name in accounts {
        runtime
            .block_on(access.register(Registration::new(name, "correct horse battery")))
            .unwrap();
    }
    let repos = if default_server {
        Repositories::new(
            meta.clone(),
            objects.clone(),
            audit.clone(),
            access.clone(),
            clock,
            Rules::empty(),
        )
        .with_initial_policy(pyn_core::rules::DEFAULT_INITIAL_POLICY)
        .unwrap()
    } else {
        Repositories::new(
            meta.clone(),
            objects.clone(),
            audit.clone(),
            access.clone(),
            clock,
            Rules::from_toml(rules).unwrap(),
        )
    };
    let repos = Arc::new(match flavor {
        Flavor::UploadCap(bytes) => repos.with_unreferenced_upload_cap(bytes),
        _ => repos,
    });
    let app = router(AppState {
        repos,
        objects,
        access: access.clone(),
        auth: Arc::new(BearerAuth {
            access: access.clone(),
        }),
        dev_auth: Some(Arc::new(DevHeaderAuth) as Arc<dyn AuthProvider>),
        trusted_proxies: Default::default(),
        updates,
        storage: Default::default(),
        certificate: Default::default(),
        ready: Default::default(),
    });
    let requests = Arc::new(Mutex::new(Vec::new()));
    let front = Arc::new(pyn_testkit::front::Front::default());
    let app = app.layer(axum::middleware::from_fn({
        let log = requests.clone();
        let front = front.clone();
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let (log, front) = (log.clone(), front.clone());
            async move { recorded(&log, &front, flavor, req, next).await }
        }
    }));
    let url = format!(
        "http://{}",
        runtime.block_on(pyn_testkit::server::spawn(app))
    );
    Env {
        url,
        requests,
        front,
        meta,
        audit,
        access,
        default_repo: with_repo.then_some(REPO),
        _runtime: runtime,
        config: tempfile::tempdir().unwrap(),
        work: tempfile::tempdir().unwrap(),
    }
}

/// Logs a request and, for a server without (all of) packed transfer, answers as an older server would.
async fn recorded(
    log: &Mutex<Vec<String>>,
    front: &pyn_testkit::front::Front,
    flavor: Flavor,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = req.uri().path().to_string();
    log.lock().unwrap().push(format!("{} {path}", req.method()));
    let gone = match flavor {
        Flavor::All
        | Flavor::UploadCap(_)
        | Flavor::NoMergeRemovals
        | Flavor::NoSharedNumbers
        | Flavor::NoEmptyCommits
        | Flavor::Exclusive => false,
        Flavor::NoObjects => path.ends_with("/objects/packed"),
        Flavor::None => path.ends_with("/packed"),
        Flavor::NoIssues => path.contains("/issues") || path.ends_with("/labels"),
        Flavor::NoMilestones => path.contains("/milestone"),
    };
    if gone {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    if flavor == Flavor::None && path == "/v1/capabilities" {
        let old = serde_json::json!({"local_commits": true, "version": "0.3.0"});
        return axum::Json(old).into_response();
    }
    if flavor == Flavor::NoEmptyCommits && path == "/v1/capabilities" {
        let old = serde_json::json!({"local_commits": true, "version": "0.4.8"});
        return axum::Json(old).into_response();
    }
    let response = front.handle(req, next).await;
    let kind = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .map(|v| v.as_bytes().to_vec())
        .unwrap_or_default();
    let json = kind.starts_with(b"application/json");
    let pack = kind == pyn_pack::CONTENT_TYPE.as_bytes();
    if flavor == Flavor::NoSharedNumbers && (json || pack) {
        let (mut parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let reply = if pack {
            hide_in_pack(&bytes)
        } else {
            let mut reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            hide_shared_numbers(&mut reply, false);
            serde_json::to_vec(&reply).unwrap()
        };
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
        return (parts, reply).into_response();
    }
    let merge = path.ends_with("/merge") || path.ends_with("/merge/preview");
    if flavor != Flavor::NoMergeRemovals || !merge || !response.status().is_success() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let mut report: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    report.as_object_mut().unwrap().remove("removed");
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    (parts, serde_json::to_vec(&report).unwrap()).into_response()
}

impl Env {
    /// The email the server records on `user`'s commits, once the account exists.
    pub fn commit_email(&self, user: &str) -> String {
        self._runtime
            .block_on(self.access.commit_address(&UserId::new(user)))
            .unwrap()
            .expect("an account")
    }

    /// The requests logged since the last call.
    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }

    /// Runs a future on the server's runtime.
    pub fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self._runtime.block_on(f)
    }

    /// The configuration folder every command of this environment uses (sign-ins and approvals).
    pub fn config_dir(&self) -> &Path {
        self.config.path()
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        let p = self.work.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Runs the CLI with the timezone pinned to UTC.
    pub fn run(&self, cwd: &Path, user: &str, args: &[&str]) -> Output {
        self.run_in_tz(cwd, user, args, "UTC")
    }

    pub fn run_in_tz(&self, cwd: &Path, user: &str, args: &[&str], tz: &str) -> Output {
        self.run_with_vars(cwd, user, args, tz, &[])
    }

    /// Runs the CLI with extra environment variables, such as an editor.
    pub fn run_with_vars(
        &self,
        cwd: &Path,
        user: &str,
        args: &[&str],
        tz: &str,
        vars: &[(&str, &str)],
    ) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pyn"));
        cmd.args(args)
            .current_dir(cwd)
            .env("PYN_SERVER", &self.url)
            .env("PYN_USER", user)
            .env("PYN_CONFIG_DIR", self.config.path())
            .env("TZ", tz)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("PYN_TOKEN")
            .env_remove("PYN_DIR")
            .env_remove("PYN_REPO")
            .env_remove("GIT_EDITOR")
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("PYN_EDITOR")
            .env_remove("VISUAL")
            .env_remove("EDITOR");
        if let Some(repo) = self.default_repo {
            cmd.env("PYN_REPO", repo);
        }
        cmd.envs(vars.iter().copied());
        cmd.output().unwrap()
    }

    /// Starts the CLI as `user` and returns it with standard output piped, for a command that keeps running.
    pub fn spawn(&self, cwd: &Path, user: &str, args: &[&str]) -> std::process::Child {
        self.spawn_to(cwd, user, args, std::process::Stdio::piped())
    }

    /// Like `spawn`, with standard output going to `stdout`.
    pub fn spawn_to(
        &self,
        cwd: &Path,
        user: &str,
        args: &[&str],
        stdout: impl Into<std::process::Stdio>,
    ) -> std::process::Child {
        use std::process::Stdio;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pyn"));
        cmd.args(args)
            .current_dir(cwd)
            .env("PYN_SERVER", &self.url)
            .env("PYN_USER", user)
            .env("PYN_CONFIG_DIR", self.config.path())
            .env("TZ", "UTC")
            .env_remove("PYN_TOKEN")
            .env_remove("PYN_DIR")
            .env_remove("PYN_REPO")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped());
        if let Some(repo) = self.default_repo {
            cmd.env("PYN_REPO", repo);
        }
        cmd.spawn().unwrap()
    }

    /// Runs the CLI as `user` with an open pipe as standard input that never gets data or end of file;
    /// `None` when it is still running after `limit`.
    pub fn run_open_stdin(
        &self,
        cwd: &Path,
        user: &str,
        args: &[&str],
        vars: &[(&str, &str)],
        limit: std::time::Duration,
    ) -> Option<Output> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pyn"));
        cmd.args(args)
            .current_dir(cwd)
            .env("PYN_SERVER", &self.url)
            .env("PYN_USER", user)
            .env("PYN_CONFIG_DIR", self.config.path())
            .env("TZ", "UTC")
            .env_remove("PYN_TOKEN")
            .env_remove("PYN_DIR")
            .env_remove("GIT_EDITOR")
            .env_remove("PYN_EDITOR")
            .env_remove("VISUAL")
            .env_remove("EDITOR")
            .envs(vars.iter().copied());
        if let Some(repo) = self.default_repo {
            cmd.env("PYN_REPO", repo);
        }
        spawn_with_open_stdin(cmd, limit)
    }

    /// Runs the CLI as `user` with `input` on standard input.
    pub fn run_stdin(&self, cwd: &Path, user: &str, args: &[&str], input: &str) -> Output {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new(env!("CARGO_BIN_EXE_pyn"))
            .args(args)
            .current_dir(cwd)
            .env("PYN_SERVER", &self.url)
            .env("PYN_USER", user)
            .env("PYN_CONFIG_DIR", self.config.path())
            .env("TZ", "UTC")
            .env_remove("PYN_TOKEN")
            .env_remove("PYN_DIR")
            .env_remove("PYN_REPO")
            .env_remove("PYN_SETUP_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// Runs the CLI with its standard output a pipe whose reader has already gone.
    pub fn run_into_closed_pipe(&self, cwd: &Path, user: &str, args: &[&str]) -> Output {
        let mut child = self.spawn(cwd, user, args);
        drop(child.stdout.take());
        child.wait_with_output().unwrap()
    }

    /// Runs the CLI authenticated by `token` instead of a development user.
    pub fn run_with_token(&self, cwd: &Path, token: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_pyn"))
            .args(args)
            .current_dir(cwd)
            .env("PYN_SERVER", &self.url)
            .env("PYN_TOKEN", token)
            .env("PYN_CONFIG_DIR", self.config.path())
            .env("TZ", "UTC")
            .env_remove("PYN_USER")
            .env_remove("PYN_DIR")
            .env_remove("PYN_REPO")
            .output()
            .unwrap()
    }

    /// The clone source for `owner/name` on this server.
    pub fn source(&self, repo: &str) -> String {
        format!("{}/{repo}", self.url)
    }

    pub fn ok(&self, cwd: &Path, user: &str, args: &[&str]) -> String {
        let out = self.run(cwd, user, args);
        assert!(
            out.status.success(),
            "pyn {args:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `owner` invites `member` to `org` and `member` accepts.
    pub fn join_org(&self, cwd: &Path, owner: &str, org: &str, member: &str) {
        self.ok(cwd, owner, &["org", "member", "add", org, member]);
        self.ok(cwd, member, &["invitation", "accept", org]);
    }

    pub fn fails(&self, cwd: &Path, user: &str, args: &[&str]) -> String {
        let out = self.run(cwd, user, args);
        assert!(!out.status.success(), "pyn {args:?} should have failed");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// Creates the server branch `name` and switches the store workspace `ws` to a local branch following it.
    pub fn server_branch(&self, ws: &Path, user: &str, name: &str) {
        self.ok(&self.dir("seed"), user, &["branch", name]);
        self.ok(ws, user, &["fetch"]);
        self.ok(ws, user, &["switch", name]);
    }

    /// Checks `text` in as `path` from outside any workspace.
    pub fn seed(&self, user: &str, path: &str, text: &str, base: Option<u64>) {
        let dir = self.dir("seed");
        let file = dir.join("upload");
        std::fs::write(&file, text).unwrap();
        // A shared path has no number to be based on: the write names the head commit.
        let numbered = path.starts_with("Content/") || path.starts_with(".pyn/");
        let base = base.map(|b| match numbered {
            true => b.to_string(),
            false => {
                let log = self.ok(&dir, user, &["log", "--format=%H", "-n", "1"]);
                log.trim().to_string()
            }
        });
        let mut extra: Vec<&str> = Vec::new();
        if let Some(b) = &base {
            extra.extend(["--base", b]);
        }
        if path.starts_with("Content/") {
            let mut args = vec!["lock", path];
            args.extend(&extra);
            self.ok(&dir, user, &args);
        }
        let mut args = vec![
            "commit",
            path,
            "--file",
            file.to_str().unwrap(),
            "-m",
            "seed",
        ];
        args.extend(&extra);
        self.ok(&dir, user, &args);
    }
}

/// Splits table output into rows of cells; columns are separated by two or more spaces.
pub fn cell_rows(out: &str) -> Vec<Vec<String>> {
    out.lines()
        .map(|l| {
            l.split("  ")
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(String::from)
                .collect()
        })
        .collect()
}

/// Runs `cmd` with an open pipe as standard input and kills it after `limit`; `None` on a timeout.
pub fn spawn_with_open_stdin(mut cmd: Command, limit: std::time::Duration) -> Option<Output> {
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take();
    let start = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Some(child.wait_with_output().unwrap())
}
