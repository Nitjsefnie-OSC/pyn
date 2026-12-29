use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;

use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
    MemoryRateLimitStore, MemoryWebhookStore,
};
use pyn_core::{
    AccessService, AccessStore, AuditStore, AuthProvider, ChunkedBackend, Clock, EmailSender,
    MappedBackend, MetadataStore, ObjectBackend, RandomJitter, RateLimitStore, Repositories,
    ScaledClock, SecretKey, SystemClock, WebhookSettings, WebhookStore, count_plaintext_secrets,
    encrypt_plaintext_secrets, generate_setup_token,
};
use pyn_fs::FsObjectStore;
use pyn_postgres::{PgMetadataStore, PoolSettings, TimeSource};
use pyn_proto::StorageKind;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::known_settings::unknown_in_environment;
use pyn_server::metrics::{MeteredAudit, MeteredEmail, MeteredStore, Metrics, Sources, instrument};
use pyn_server::observe::LoggedAudit;
use pyn_server::passwords::{PooledPasswords, TokioPause};
use pyn_server::ready::Readiness;
use pyn_server::settings::{Collector, Database, Problem, Settings, WebhookWorker, parse_logging};
use pyn_server::shutdown::{self, Drain, Outcome};
use pyn_server::storage::{ObjectStoreSetting, StorageReport, check_layout};
use pyn_server::tls_listener::TlsListener;
use pyn_server::update_check::{GithubReleases, ReleaseSource, UpdateChecker};
use pyn_server::webhook_delivery::{DeliveryWorker, SafeSender, WorkerConfig};
use pyn_server::{AppState, router_with_log};

const NOT_CHECKED: &str = "not checked: that PYN_DATABASE_URL is reachable, that the S3 bucket exists and its keys work, that PYN_DATA_DIR is writable, and that PYN_ADDR is free to bind";

struct Stores {
    meta: Arc<dyn MetadataStore>,
    access: Arc<dyn AccessStore>,
    audit: Arc<dyn AuditStore>,
    limits: Arc<dyn RateLimitStore>,
    webhooks: Arc<dyn WebhookStore>,
    /// The PostgreSQL store itself, for its pool figures.
    database: Option<Arc<PgMetadataStore>>,
    kind: &'static str,
}

/// The store the server reads and writes, its calls counted below the chunking.
fn chunked(store: Arc<dyn ObjectBackend>, metrics: &Arc<Metrics>) -> Arc<dyn ObjectBackend> {
    let metrics = metrics.clone();
    let metered = MappedBackend::new(store, move |inner| {
        Arc::new(MeteredStore::new(inner, metrics.clone()))
    });
    Arc::new(ChunkedBackend::new(Arc::new(metered)))
}

/// PostgreSQL when `PYN_DATABASE_URL` is set, otherwise in-memory (only with `PYN_DATABASE_ALLOW_IN_MEMORY`).
async fn stores(database: Option<&Database>, time: TimeSource) -> anyhow::Result<Stores> {
    Ok(match database {
        Some(db) => {
            let pg = Arc::new(
                PgMetadataStore::connect_with(&db.url, db.create, db.pool)
                    .await?
                    .with_time_source(time),
            );
            Stores {
                meta: pg.clone(),
                access: pg.clone(),
                audit: pg.clone(),
                limits: pg.clone(),
                webhooks: pg.clone(),
                database: Some(pg.clone()),
                kind: "postgres",
            }
        }
        None => {
            let hooks = Arc::new(MemoryWebhookStore::new());
            let audit = Arc::new(MemoryAuditStore::new());
            let meta = Arc::new(
                MemoryMetadataStore::new()
                    .with_outbox(hooks.clone())
                    .with_audit_ids(&audit),
            );
            let access = MemoryAccessStore::new()
                .with_outbox(hooks.clone())
                .with_locks(meta.clone());
            Stores {
                meta,
                access: Arc::new(access),
                audit,
                limits: Arc::new(MemoryRateLimitStore::new()),
                webhooks: hooks,
                database: None,
                kind: "in-memory",
            }
        }
    })
}

/// The release lookup, only when `on`; off by default, and then no source is even built and nothing is contacted.
fn update_checker(
    on: bool,
    source: impl FnOnce() -> anyhow::Result<Arc<dyn ReleaseSource>>,
    clock: Arc<dyn Clock>,
    drain: &Drain,
    tasks: &mut Vec<JoinHandle<()>>,
) -> anyhow::Result<Option<Arc<UpdateChecker>>> {
    if !on {
        return Ok(None);
    }
    tracing::info!(
        "PYN_UPDATE_CHECK is on: this server asks api.github.com for the latest pyn releases about once a day"
    );
    let checker = Arc::new(UpdateChecker::new(
        source()?,
        clock,
        env!("CARGO_PKG_VERSION"),
    ));
    tasks.push(
        checker
            .clone()
            .spawn(std::time::Duration::from_secs(600), drain.clone()),
    );
    Ok(Some(checker))
}

/// Watches the certificate at the public address unless it is switched off or there is nothing public to check.
fn start_certificate_check(
    public_url: &str,
    every: Option<Duration>,
    drain: &Drain,
    tasks: &mut Vec<JoinHandle<()>>,
) -> Arc<pyn_server::certificate::CertificateReport> {
    use pyn_server::certificate::{CertificateReport, Target, spawn_monitor};
    let report = Arc::new(CertificateReport::default());
    let Some(every) = every else {
        return report;
    };
    match Target::from_public_url(public_url) {
        Ok(target) => {
            tracing::info!(
                host = target.host,
                "the TLS certificate at the public address is checked about every {} seconds",
                every.as_secs()
            );
            tasks.push(spawn_monitor(
                target,
                report.clone(),
                every,
                Duration::from_secs(30),
                drain.clone(),
            ));
        }
        Err(skip) => tracing::debug!("the TLS certificate is not checked: {}", skip.reason()),
    }
    report
}

/// Encrypts what an earlier release stored unencrypted, or without a key says how much of it there is.
async fn encrypt_stored_secrets(
    store: &dyn AccessStore,
    key: Option<&SecretKey>,
) -> anyhow::Result<()> {
    let Some(key) = key else {
        let left = count_plaintext_secrets(store).await?;
        if left.secrets > 0 || left.seeds > 0 {
            tracing::warn!(
                webhook_secrets = left.secrets,
                two_factor_seeds = left.seeds,
                "secrets are stored unencrypted; set PYN_SECRET_KEY and restart to encrypt them"
            );
        }
        return Ok(());
    };
    let done = encrypt_plaintext_secrets(store, key).await?;
    if done.secrets > 0 || done.seeds > 0 {
        tracing::info!(
            webhook_secrets = done.secrets,
            two_factor_seeds = done.seeds,
            "encrypted secrets that were stored unencrypted"
        );
    }
    Ok(())
}

/// Starts the loop that delivers queued webhook events unless `PYN_WEBHOOK_WORKER` is `false`. Every copy of the
/// server may run one: deliveries are claimed with row locks and a lease.
fn start_webhook_delivery(
    store: Arc<dyn WebhookStore>,
    clock: Arc<dyn Clock>,
    settings: &WebhookSettings,
    worker: Option<WebhookWorker>,
    access: Arc<AccessService>,
    metrics: Arc<Metrics>,
    drain: &Drain,
) -> Option<JoinHandle<()>> {
    let Some(worker) = worker else {
        tracing::info!("PYN_WEBHOOK_WORKER is false: this copy does not deliver webhooks");
        return None;
    };
    let config = WorkerConfig {
        concurrency: worker.concurrency,
        ..WorkerConfig::default()
    };
    let mut sender = SafeSender::new(settings.allow_http, worker.allowed_hosts);
    if worker.allow_loopback {
        tracing::warn!(
            "PYN_WEBHOOKS_ALLOW_LOOPBACK is on: webhooks may be delivered to loopback addresses; development only"
        );
        sender = sender.allowing_loopback();
    }
    if worker.allow_tls12 {
        sender = sender.allowing_tls12();
    }
    Some(
        Arc::new(
            DeliveryWorker::new(
                store,
                clock,
                Arc::new(sender),
                Arc::new(RandomJitter),
                settings.secret_key.clone(),
                access.public_url(),
                config,
            )
            .following(access)
            .with_metrics(metrics),
        )
        .spawn(drain.clone()),
    )
}

/// Asks this server's own `/healthz` on the configured address; an unspecified bind address is probed on loopback.
async fn healthcheck(addr: &str) -> anyhow::Result<()> {
    let url = pyn_server::host_admin::healthz_url(addr)?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()?;
    client.get(url).send().await?.error_for_status()?;
    Ok(())
}

/// The first problem as the start-up failure, with a pointer when there are more.
fn first_problem(problems: Vec<Problem>) -> anyhow::Error {
    let Some((first, rest)) = problems.split_first() else {
        return anyhow::anyhow!("the settings are invalid");
    };
    let (first, more) = (&first.message, rest.len());
    if more == 0 {
        anyhow::anyhow!("{first}")
    } else {
        anyhow::anyhow!(
            "{first}\n({more} more problem(s); run pyn-server --check-config to list every one)"
        )
    }
}

/// Tries the SMTP connection and sign-in the settings describe, without sending; `None` when no mail server is set.
async fn mailer_line(settings: &Settings) -> Option<Result<String, String>> {
    if !matches!(settings.mailer, pyn_server::email::MailerSetting::Smtp(_)) {
        return None;
    }
    Some(match settings.email.check().await {
        Ok(()) => Ok("mailer ok: the SMTP server answered and accepted the sign-in".to_string()),
        Err(why) => Err(format!("mailer problem: {why}")),
    })
}

/// Names only, never a secret or a password.
fn log_bootstrap(plan: &pyn_core::Bootstrap, report: &pyn_core::BootstrapReport) {
    match (&plan.administrator, &report.administrator) {
        (_, Some(user)) => {
            tracing::info!(%user, "bootstrap: server set up with the first administrator")
        }
        (Some(_), None) => {
            tracing::info!(
                "bootstrap: the server is already set up; the administrator entry is ignored"
            )
        }
        (None, None) => {}
    }
    for name in &report.created {
        tracing::info!(name, "bootstrap: service credential created");
    }
    for name in &report.present {
        tracing::info!(name, "bootstrap: service credential already present");
    }
    for (name, fields) in &report.differing {
        tracing::warn!(
            name,
            fields = fields.join(", "),
            "bootstrap: service credential exists with other settings than the file; the stored ones stay (revoke it through the API and add the entry under a new name to change them)"
        );
    }
    for name in &report.revoked {
        tracing::warn!(
            name,
            "bootstrap: service credential exists and is revoked; it stays revoked (add the entry under a new name for a working one)"
        );
    }
}

/// Runs every start-up parse without starting anything and prints what it found.
async fn check_config() -> anyhow::Result<()> {
    let result = Settings::load();
    for line in unknown_in_environment() {
        println!("warning: {line}");
    }
    let mut bootstrap_failed = false;
    let failed = match &result {
        Ok(settings) => {
            println!("configuration ok");
            if let Some(b) = &settings.bootstrap {
                match b.check_setup_entries() {
                    Ok(()) => println!(
                        "bootstrap file ok: {} administrator, {} service credential(s)",
                        usize::from(b.administrator.is_some()),
                        b.credentials.len()
                    ),
                    Err(e) => {
                        println!("PYN_BOOTSTRAP_FILE: {e}");
                        bootstrap_failed = true;
                    }
                }
                if b.administrator.is_some() {
                    println!(
                        "the administrator entry is checked at the first start only, and its password is not read here"
                    );
                }
            }
            match mailer_line(settings).await {
                Some(Ok(line)) => {
                    println!("{line}");
                    false
                }
                Some(Err(line)) => {
                    println!("{line}");
                    true
                }
                None => false,
            }
        }
        Err(problems) => {
            for problem in problems {
                println!("{}", problem.line());
            }
            println!("{} problem(s) found", problems.len());
            true
        }
    };
    println!("{NOT_CHECKED}");
    if failed || bootstrap_failed {
        std::process::exit(1);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => {
            println!("{}", pyn_server::host_admin::HELP);
            return Ok(());
        }
        Some("--version" | "-V") => {
            println!("pyn-server {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--check-config") => {
            anyhow::ensure!(
                args.len() == 1,
                "--check-config takes no arguments\n{}",
                pyn_server::host_admin::HELP
            );
            return check_config().await;
        }
        _ => {}
    }
    let host_command = pyn_server::host_admin::parse(&args)?;
    if host_command.is_none()
        && let Some(first) = args.first().filter(|a| *a != "--healthcheck")
    {
        anyhow::bail!("unknown argument {first}\n{}", pyn_server::host_admin::HELP);
    }
    if std::env::args().nth(1).as_deref() == Some("--healthcheck") {
        let addr = std::env::var("PYN_ADDR").unwrap_or_else(|_| "127.0.0.1:7878".into());
        return healthcheck(&addr).await;
    }
    let (settings, logging) = if host_command.is_some() {
        let mut collector = Collector::default();
        let logging = parse_logging(&mut collector);
        collector.finish().map_err(first_problem)?;
        (None, logging)
    } else {
        let settings = Settings::load().map_err(first_problem)?;
        let logging = settings.logging;
        (Some(settings), logging)
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let subscriber = if host_command.is_some() {
        // Standard output carries a generated password and nothing else.
        pyn_server::observe::subscriber(logging.format, filter, std::io::stderr)
    } else {
        pyn_server::observe::subscriber(logging.format, filter, std::io::stdout)
    };
    tracing::subscriber::set_global_default(subscriber)?;
    // The default hook writes plain text, which would break a JSON log; a filter that drops the event keeps it.
    if logging.format == pyn_server::observe::LogFormat::Json {
        let plain = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !tracing::enabled!(target: "panic", tracing::Level::ERROR) {
                return plain(info);
            }
            let location = info.location().map(ToString::to_string);
            let detail = info.payload_as_str().unwrap_or("no message");
            tracing::error!(target: "panic", location, detail, "panic");
        }));
    }
    if let Some(command) = host_command {
        return pyn_server::host_admin::run(command).await;
    }
    let Some(settings) = settings else {
        anyhow::bail!("a server start needs its settings");
    };
    for line in unknown_in_environment() {
        tracing::warn!("{line}");
    }
    let Settings {
        addr,
        logging: _,
        dev_auth,
        grace,
        delay,
        trusted_proxies,
        clock_speed,
        rules,
        initial_policy,
        request_limits,
        content: content_setting,
        database,
        instances: _,
        mailer,
        email,
        access: config,
        oidc,
        password_hashes: hashes,
        supplied_setup_token: supplied_token,
        bootstrap,
        webhooks: hook_settings,
        webhook_worker,
        max_locks,
        unreferenced_upload_cap,
        leftover_upload_cap,
        uploads_per_user,
        uploads_per_server,
        merges,
        branch_stale_days,
        lock_expiring_minutes,
        fork_caps,
        webhook_caps,
        org_webhook_cap,
        archive_limits,
        update_check,
        cert_interval,
        tls,
        metrics_listen,
    } = settings;
    let log_config = logging.config;
    let drain = Drain::default();
    let signals = shutdown::watch_signals()?;
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();
    let (clock, time): (Arc<dyn Clock>, TimeSource) = match clock_speed {
        Some(speed) => {
            tracing::warn!(
                speed,
                "PYN_DEV_CLOCK_SPEED is on: leases, sessions and rate windows run on a clock {speed} times faster than real time; development only"
            );
            (Arc::new(ScaledClock::new(speed)), TimeSource::Caller)
        }
        None => (Arc::new(SystemClock), TimeSource::Database),
    };

    if database.is_none() {
        tracing::warn!(
            "PYN_DATABASE_ALLOW_IN_MEMORY is on: repositories, accounts and locks are kept in memory and lost when the server stops"
        );
    }

    if matches!(content_setting, ObjectStoreSetting::Memory) {
        tracing::warn!(
            "PYN_DATA_ALLOW_IN_MEMORY is on: file content is kept in memory and lost when the server stops"
        );
    }

    let Stores {
        meta,
        access: access_store,
        audit,
        limits,
        webhooks,
        database: pools,
        kind: meta_kind,
    } = stores(database.as_ref(), time).await?;
    let metrics = Arc::new(Metrics::default());
    let audit: Arc<dyn AuditStore> = if logging.audit {
        Arc::new(LoggedAudit(audit))
    } else {
        audit
    };
    let audit: Arc<dyn AuditStore> = Arc::new(MeteredAudit::new(audit, metrics.clone()));
    let email: Arc<dyn EmailSender> = Arc::new(MeteredEmail::new(email, metrics.clone()));

    let (objects, storage): (Arc<dyn ObjectBackend>, Arc<StorageReport>) = match content_setting {
        ObjectStoreSetting::Filesystem(dir) => {
            let fs = FsObjectStore::open(dir).await?;
            check_layout(&fs, "PYN_DATA_DIR", true).await?;
            tasks.push(fs.spawn_sweeper(Duration::from_secs(900)));
            (
                chunked(Arc::new(fs), &metrics),
                Arc::new(StorageReport::new(StorageKind::Filesystem, None)),
            )
        }
        ObjectStoreSetting::S3(settings) => {
            let bucket = settings.bucket.clone();
            let store = pyn_server::storage::open_s3(*settings).await?;
            check_layout(store.as_ref(), "PYN_S3_BUCKET", true).await?;
            tasks.push(store.spawn_sweeper(Duration::from_secs(900)));
            let report = Arc::new(StorageReport::new(StorageKind::S3, Some(bucket.clone())));
            tasks.push(pyn_server::storage::spawn_monitor(
                store.clone(),
                report.clone(),
                pyn_server::storage::PROBE_INTERVAL,
                drain.clone(),
            ));
            tracing::info!(bucket, "file content is kept in an S3 bucket");
            (chunked(store, &metrics), report)
        }
        ObjectStoreSetting::Memory => (
            chunked(Arc::new(MemoryObjectStore::new()), &metrics),
            Arc::new(StorageReport::default()),
        ),
    };
    let mut record_job: Option<PgMetadataStore> = None;
    if let Some(db) = database.as_ref() {
        // Data migrations may run a long statement: they use a pool of their own with no statement timeout.
        let pg = PgMetadataStore::connect_with(
            &db.url,
            false,
            PoolSettings {
                max_connections: 2,
                statement_timeout: None,
                background_connections: 0,
                ..db.pool
            },
        )
        .await?;
        let history = pg.migrate_history().await?;
        if history.commits > 0 {
            tracing::info!(
                repositories = history.repositories,
                commits = history.commits,
                "migrated existing history into git commits"
            );
        }
        let branches = pg.migrate_branches().await?;
        if branches.branches > 0 || branches.pointers > 0 {
            tracing::info!(
                branches = branches.branches,
                pointers = branches.pointers,
                "created default branches for existing repositories"
            );
        }
        record_job = Some(pg);
    }

    let mailer_configured = matches!(mailer, pyn_server::email::MailerSetting::Smtp(_));
    if mailer.is_log() {
        tracing::warn!(
            "PYN_MAILER=log is on: every email, verification links included, is written to the log instead of sent; for testing only"
        );
    }
    match &hook_settings.secret_key {
        Some(key) => tracing::info!(
            key_id = key.key_id(),
            "webhook secrets and two-factor seeds are encrypted at rest"
        ),
        None => tracing::warn!(
            "PYN_SECRET_KEY is not set: two-factor enrollment and new webhook secrets are refused"
        ),
    }
    let (size_objects, size_access) = (objects.clone(), access_store.clone());
    encrypt_stored_secrets(access_store.as_ref(), hook_settings.secret_key.as_ref()).await?;
    let setup_token = match &supplied_token {
        Some(token) => token.clone(),
        None => generate_setup_token()?,
    };
    let events = Arc::new(pyn_server::events::WebhookLimitEvents::new(
        webhooks.clone(),
        config.public_url.clone(),
    ));
    let mut service = AccessService::new(access_store, clock.clone(), events.clone())
        .with_webhooks(webhooks.clone(), hook_settings.clone())
        .with_webhook_caps(webhook_caps.0, webhook_caps.1)
        .with_org_webhook_cap(org_webhook_cap);
    if let Some(provider) = oidc {
        tracing::info!("sign-in with the OpenID Connect provider is on");
        service = service.with_oidc(provider);
    }
    let access = Arc::new(
        service
            .with_config(config)
            .with_registry(meta.clone())
            .with_objects(objects.clone())
            .with_account_audit(audit.clone())
            .with_rate_limits(limits)
            .with_email(email)
            .with_passwords(Arc::new(PooledPasswords::new(hashes)))
            .with_pause(Arc::new(TokioPause))
            .with_setup_token(&setup_token)?,
    );
    events.follow(&access);
    if mailer_configured {
        let access = access.clone();
        tokio::spawn(async move {
            match access.check_mailer().await {
                Ok(()) => {
                    tracing::info!("mailer check passed: the SMTP server accepted the sign-in")
                }
                Err(why) => {
                    tracing::warn!(%why, "mailer check failed; emails will not be delivered until this is fixed")
                }
            }
        });
    }
    if let Some(plan) = bootstrap.filter(|p| !p.is_empty()) {
        let report = access
            .apply_bootstrap(&plan)
            .await
            .map_err(|e| anyhow::anyhow!("the bootstrap file cannot be applied: {e}"))?;
        log_bootstrap(&plan, &report);
    }
    if access.load_setup().await? {
        if supplied_token.is_some() {
            tracing::warn!("PYN_SETUP_TOKEN is set but this server is already set up; remove it");
        }
    } else if supplied_token.is_some() {
        tracing::warn!(
            "this server is not set up yet; finish setup with the PYN_SETUP_TOKEN you supplied"
        );
    } else {
        tracing::warn!(
            "this server is not set up yet; the one-time setup token is printed on stderr"
        );
        eprintln!(
            "----- pyn one-time setup token -----\n{setup_token}\n------------------------------------"
        );
        eprintln!(
            "{}",
            pyn_server::setup_hint(std::env::var("PYN_PUBLIC_URL").ok().as_deref())
        );
    }
    if let Some(warning) = pyn_server::insecure_cookie_warning(&addr, &access.public_url()) {
        tracing::warn!("{warning}");
    }
    if !access.passkeys_available() {
        tracing::info!(
            "passkeys are off: PYN_PUBLIC_URL ({}) needs a host name over https (or localhost){}",
            access.public_url(),
            if std::env::var_os("PYN_WEBAUTHN_RP_ID").is_some() {
                ", and PYN_WEBAUTHN_RP_ID must be a parent domain of that host"
            } else {
                ""
            }
        );
    }
    for warning in access.startup_warnings() {
        tracing::warn!("{warning}");
    }
    match access.two_factor_without_key_warning().await {
        Ok(Some(warning)) => tracing::warn!("{warning}"),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, "cannot tell whether two-factor authentication is required without a key")
        }
    }
    if let Some(warning) = access.single_admin_warning().await? {
        tracing::warn!("{warning}");
    }
    let mut repos = Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock.clone(),
        rules,
    )
    .with_initial_policy(&initial_policy)?;
    if pyn_core::Rules::from_toml(&initial_policy)?
        .check_new()
        .is_err()
    {
        tracing::warn!(
            "PYN_CONFIG lists .pyn/pyn.toml as shared; the file is kept exclusive all the same"
        );
    }
    if let Some(limit) = max_locks {
        repos = repos.with_default_max_locks(limit)?;
    }
    if let Some(bytes) = unreferenced_upload_cap {
        repos = repos.with_unreferenced_upload_cap(bytes);
    }
    if let Some(bytes) = leftover_upload_cap {
        repos = repos.with_leftover_upload_cap(bytes);
    }
    repos = repos.with_upload_limits(uploads_per_user, uploads_per_server);
    repos = repos.with_max_concurrent_merges(merges);
    repos = repos.with_branch_stale_days(branch_stale_days);
    repos =
        repos.with_lock_expiring_lead(chrono::Duration::minutes(i64::from(lock_expiring_minutes)));
    repos = repos.with_fork_caps(fork_caps.0, fork_caps.1);
    repos = repos.with_archive_limits(archive_limits);
    tracing::info!(
        bytes = repos.unreferenced_upload_cap(),
        "cap on unreferenced uploads per repository"
    );
    tracing::info!(
        bytes = repos.leftover_upload_cap(),
        "cap on failed-upload leftovers per repository"
    );
    let repos = Arc::new(repos);
    repos.settle_removed_policies().await?;
    repos.settle_pending_policies().await?;

    let updates = update_checker(
        update_check,
        || Ok(Arc::new(GithubReleases::new()?)),
        clock.clone(),
        &drain,
        &mut tasks,
    )?;
    let certificate =
        start_certificate_check(&access.public_url(), cert_interval, &drain, &mut tasks);
    tasks.extend(start_webhook_delivery(
        webhooks.clone(),
        clock,
        &hook_settings,
        webhook_worker,
        access.clone(),
        metrics.clone(),
        &drain,
    ));
    tasks.push(pyn_server::account_deletion::spawn(
        access.clone(),
        Duration::from_secs(3600),
        drain.clone(),
        metrics.clone(),
    ));
    tasks.push(pyn_server::access_session_sweep::spawn(
        access.clone(),
        Duration::from_secs(60),
        drain.clone(),
        metrics.clone(),
    ));
    tasks.push(pyn_server::lock_stream_api::spawn_sweep(
        repos.clone(),
        Duration::from_secs(5),
        drain.clone(),
        metrics.clone(),
    ));
    // Not among `tasks`: aborting it could cut an avatar's removal from its write-back.
    let removals = pyn_server::removal_sweep::spawn(
        repos.clone(),
        Duration::from_secs(600),
        drain.clone(),
        metrics.clone(),
    );
    tasks.push(pyn_server::tus_sweep::spawn(
        repos.clone(),
        Duration::from_secs(600),
        drain.clone(),
        metrics.clone(),
    ));

    let dev_auth: Option<Arc<dyn AuthProvider>> = if dev_auth {
        tracing::warn!(
            addr,
            "PYN_DEV_AUTH is on: anyone who can reach this server can act as any user"
        );
        Some(Arc::new(DevHeaderAuth))
    } else {
        None
    };
    let state = AppState {
        repos,
        objects,
        access: access.clone(),
        auth: Arc::new(BearerAuth { access }),
        dev_auth,
        trusted_proxies,
        updates,
        storage,
        certificate,
        ready: Readiness::new(drain.clone()),
    };
    let sources = Sources {
        state: state.clone(),
        database: pools,
        webhooks,
    };
    let app = instrument(
        router_with_log(state, request_limits, log_config),
        metrics.clone(),
    );

    if let Some(metrics_addr) = metrics_listen {
        let listener = tokio::net::TcpListener::bind(&metrics_addr)
            .await
            .map_err(|e| anyhow::anyhow!("PYN_METRICS_LISTEN {metrics_addr}: {e}"))?;
        tracing::info!("metrics listening on {}", listener.local_addr()?);
        let router = pyn_server::metrics::router(metrics, sources);
        tasks.push(tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router).await {
                tracing::error!(error = %e, "the metrics listener stopped");
            }
        }));
    }

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let bound = listener.local_addr()?;
    tracing::info!("pyn-server listening on {bound} with {meta_kind} storage");
    if let Some(pg) = record_job {
        let (objects, access) = (size_objects, size_access);
        let (lists_objects, lists_access) = (objects.clone(), access.clone());
        tasks.push(tokio::spawn(async move {
            // After the start-up probe is answered, so a large backfill or a hanging store cannot fail the start.
            let named = pg.backfill_object_record().await;
            match &named {
                Ok(0) => {}
                Ok(named) => tracing::info!(objects = named, "named the stored objects the revisions name"),
                Err(error) => tracing::warn!(%error, "naming the stored objects failed; the next start continues"),
            }
            let sized = pg
                .fill_unknown_sizes(|repo, owner, id| {
                    let (objects, access) = (objects.clone(), access.clone());
                    async move {
                        let look = async {
                            let Some(account) = access.account(&owner).await? else {
                                return Ok(None);
                            };
                            let scope = pyn_core::RepoScope::new(account.id, repo);
                            let space = pyn_core::Space::repo(&scope, pyn_core::Area::Content);
                            objects.store(&space).size(&id).await
                        };
                        tokio::time::timeout(Duration::from_secs(30), look)
                            .await
                            .unwrap_or_else(|_| {
                                Err(pyn_core::PynError::Storage("the object store did not answer".into()))
                            })
                    }
                })
                .await;
            match sized {
                Ok(0) => {}
                Ok(sized) => tracing::info!(objects = sized, "recorded the sizes of stored objects"),
                Err(error) => tracing::warn!(%error, "recording the sizes of stored objects failed"),
            }
            match pg.fill_path_versions().await {
                Ok(0) => {}
                Ok(filled) => tracing::info!(repositories = filled, "counted the versions of each path"),
                Err(error) => tracing::warn!(%error, "counting the versions of each path failed; the next start continues"),
            }
            match pg.fill_commit_index().await {
                Ok(0) => {}
                Ok(filled) => tracing::info!(commits = filled, "indexed the stored commits"),
                Err(error) => tracing::warn!(%error, "indexing the stored commits failed; the next start continues"),
            }
            // Lists mark a repository as complete, which it is not while rows may be missing.
            if named.is_err() {
                return;
            }
            let listed = pg
                .read_piece_lists(lists_objects.as_ref(), |owner| {
                    let access = lists_access.clone();
                    async move { Ok(access.account(&owner).await?.map(|a| a.id)) }
                })
                .await;
            match listed {
                Ok(0) => {}
                Ok(listed) => tracing::info!(files = listed, "recorded the piece lists of stored files"),
                Err(error) => tracing::warn!(%error, "recording the piece lists failed; the next start continues"),
            }
        }));
    }
    let plain = axum::serve(
        listener,
        app.clone()
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let drain = drain.clone();
        async move { drain.closed().await }
    })
    .into_future();
    let tls_serve = match tls {
        Some((tls_addr, tls_server)) => {
            use axum::serve::ListenerExt;
            tasks.push(tls_server.watch());
            let tcp = tokio::net::TcpListener::bind(&tls_addr).await?;
            let tls_listener = TlsListener::new(tcp, tls_server)?.tap_io(|_| {});
            tracing::info!("pyn-server listening with TLS 1.3 on {tls_addr}");
            Some(
                axum::serve(
                    tls_listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown({
                    let drain = drain.clone();
                    async move { drain.closed().await }
                })
                .into_future(),
            )
        }
        None => None,
    };
    let server = async move {
        match tls_serve {
            Some(tls_serve) => {
                let (a, b) = tokio::join!(plain, tls_serve);
                a.and(b)
            }
            None => plain.await,
        }
    };
    let outcome = shutdown::run(server, &drain, delay, grace, signals).await?;
    drain.start();
    if tokio::time::timeout(pyn_server::removal_sweep::FINISH_WAIT, removals)
        .await
        .is_err()
    {
        tracing::warn!("an object removal was still running at exit");
    }
    for task in &tasks {
        task.abort();
    }
    match outcome {
        Outcome::Clean => {
            tracing::info!("pyn-server stopped");
            Ok(())
        }
        Outcome::Forced { .. } => std::process::exit(1),
    }
}
#[cfg(test)]
mod tests {
    use super::update_checker;

    #[test]
    fn an_off_update_check_builds_no_source() {
        let clock: std::sync::Arc<dyn pyn_core::Clock> = std::sync::Arc::new(pyn_core::SystemClock);
        let checker = update_checker(
            false,
            || panic!("the source must not be built"),
            clock,
            &super::Drain::default(),
            &mut Vec::new(),
        );
        assert!(checker.unwrap().is_none());
    }
}
