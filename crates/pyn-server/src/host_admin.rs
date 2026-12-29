//! Commands run on the server host against the configured database: no HTTP route, so they need host control.

use std::io::BufRead;
use std::sync::Arc;

use pyn_core::{
    AccessService, AccessStore, AdminRecovery, MetadataStore, Revoked, SecretKey, SystemClock,
    UserId, account, rotate_keys,
};
use pyn_postgres::{PgMetadataStore, PoolSettings};

use crate::events::WebhookLimitEvents;

pub const USAGE: &str = "usage:\n  pyn-server recover-admin <username> [--password-stdin]\n  pyn-server rotate-secret-key\n  pyn-server revoke-all-sessions [--include-tokens]\n  pyn-server migrate-objects (--from-data-dir PATH | --from-s3) (--to-data-dir PATH | --to-s3) [--dry-run] [--verify] [--jobs N] [--force]\n  pyn-server backup-objects (--to-dir PATH | --to-backup-s3) [--verify] [--jobs N]\n  pyn-server restore-objects (--from-dir PATH | --from-backup-s3) [--into-non-empty] [--verify] [--jobs N] [--force]\n  pyn-server check-objects [--jobs N]\n  pyn-server prune-backup-objects (--in-dir PATH | --in-backup-s3) --oldest-dump STAMP\n  pyn-server prune-deleted-objects\n  pyn-server skip-revision-numbers\n  pyn-server prune-orphaned-objects [--in-dir PATH | --in-backup-s3] [--yes [--remove-most]]\n  pyn-server reclaim-failed-uploads (--owner NAME | --repo OWNER/NAME) --older-than AGE";

/// What `--help` prints: the server runs in the foreground and takes its settings from `PYN_*` variables.
pub const HELP: &str = "pyn-server: the pyn server, configured with PYN_* environment variables (docs/configuration.md).\n\nusage:\n  pyn-server                          run the server in the foreground\n  pyn-server --healthcheck            ask the server on PYN_ADDR whether it is healthy\n  pyn-server --check-config           validate every PYN_* setting without starting; lists each problem, exit 0 if none, 1 otherwise\n  pyn-server recover-admin <username> [--password-stdin]\n  pyn-server rotate-secret-key\n  pyn-server revoke-all-sessions [--include-tokens]\n  pyn-server migrate-objects (--from-data-dir PATH | --from-s3) (--to-data-dir PATH | --to-s3) [--dry-run] [--verify] [--jobs N] [--force]\n  pyn-server backup-objects (--to-dir PATH | --to-backup-s3) [--verify] [--jobs N]\n  pyn-server restore-objects (--from-dir PATH | --from-backup-s3) [--into-non-empty] [--verify] [--jobs N] [--force]\n  pyn-server check-objects [--jobs N]\n  pyn-server prune-backup-objects (--in-dir PATH | --in-backup-s3) --oldest-dump STAMP\n  pyn-server prune-deleted-objects\n  pyn-server skip-revision-numbers\n  pyn-server prune-orphaned-objects [--in-dir PATH | --in-backup-s3] [--yes [--remove-most]]\n  pyn-server reclaim-failed-uploads (--owner NAME | --repo OWNER/NAME) --older-than AGE\n  pyn-server --help | -h              show this help\n  pyn-server --version | -V           show the version";

#[derive(Debug, PartialEq, Eq)]
pub enum HostCommand {
    RecoverAdmin {
        username: String,
        password_stdin: bool,
    },
    RotateSecretKey,
    RevokeAllSessions {
        include_tokens: bool,
    },
    MigrateObjects(crate::migrate_objects::Args),
    BackupObjects(crate::backup_objects::BackupArgs),
    RestoreObjects(crate::backup_objects::RestoreArgs),
    CheckObjects(crate::backup_objects::CheckArgs),
    PruneBackupObjects(crate::backup_objects::PruneBackupArgs),
    PruneDeletedObjects,
    SkipRevisionNumbers,
    PruneOrphanedObjects(crate::backup_objects::OrphanArgs),
    ReclaimFailedUploads {
        scope: FailedScope,
        older_than: chrono::Duration,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum FailedScope {
    Owner(String),
    Repo(String, String),
}

/// `30m`, `12h`, `7d` or `45s`.
fn parse_age(text: &str) -> anyhow::Result<chrono::Duration> {
    let bad = || anyhow::anyhow!("--older-than takes an age such as 30m, 12h or 7d\n{USAGE}");
    let (n, unit) = text.split_at(text.len().saturating_sub(1));
    let n: i64 = n.parse().map_err(|_| bad())?;
    let age = match unit {
        "s" => chrono::Duration::try_seconds(n),
        "m" => chrono::Duration::try_minutes(n),
        "h" => chrono::Duration::try_hours(n),
        "d" => chrono::Duration::try_days(n),
        _ => None,
    };
    age.filter(|a| *a >= chrono::Duration::zero())
        .ok_or_else(bad)
}

fn parse_reclaim(rest: &[String]) -> anyhow::Result<HostCommand> {
    let (mut scope, mut older_than) = (None, None);
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .filter(|v| !v.is_empty())
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{name} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "--owner" if scope.is_none() => scope = Some(FailedScope::Owner(value("--owner")?)),
            "--repo" if scope.is_none() => {
                let v = value("--repo")?;
                let (owner, name) = v
                    .split_once('/')
                    .filter(|(o, n)| !o.is_empty() && !n.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("--repo takes OWNER/NAME\n{USAGE}"))?;
                scope = Some(FailedScope::Repo(owner.into(), name.into()));
            }
            "--older-than" => older_than = Some(parse_age(&value("--older-than")?)?),
            other => anyhow::bail!("unexpected argument {other}\n{USAGE}"),
        }
    }
    match (scope, older_than) {
        (Some(scope), Some(older_than)) => {
            Ok(HostCommand::ReclaimFailedUploads { scope, older_than })
        }
        _ => anyhow::bail!(
            "reclaim-failed-uploads needs --owner or --repo, and --older-than\n{USAGE}"
        ),
    }
}

/// `None` when `args` (after the program name) name no host command, so the server starts normally.
pub fn parse(args: &[String]) -> anyhow::Result<Option<HostCommand>> {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("recover-admin") => {
            let mut username = None;
            let mut password_stdin = false;
            for arg in rest {
                match arg.as_str() {
                    "--password-stdin" => password_stdin = true,
                    flag if flag.starts_with('-') => {
                        anyhow::bail!("unknown option {flag}\n{USAGE}")
                    }
                    name if username.is_none() => username = Some(name.to_string()),
                    _ => anyhow::bail!("recover-admin takes one user name\n{USAGE}"),
                }
            }
            let username = username
                .ok_or_else(|| anyhow::anyhow!("recover-admin needs a user name\n{USAGE}"))?;
            Ok(Some(HostCommand::RecoverAdmin {
                username,
                password_stdin,
            }))
        }
        Some("rotate-secret-key") => {
            anyhow::ensure!(
                rest.is_empty(),
                "rotate-secret-key takes no arguments\n{USAGE}"
            );
            Ok(Some(HostCommand::RotateSecretKey))
        }
        Some("revoke-all-sessions") => {
            let include_tokens = match rest {
                [] => false,
                [flag] if flag == "--include-tokens" => true,
                _ => anyhow::bail!("revoke-all-sessions takes only --include-tokens\n{USAGE}"),
            };
            Ok(Some(HostCommand::RevokeAllSessions { include_tokens }))
        }
        Some("migrate-objects") => Ok(Some(HostCommand::MigrateObjects(
            crate::migrate_objects::Args::parse(rest)?,
        ))),
        Some("backup-objects") => Ok(Some(HostCommand::BackupObjects(
            crate::backup_objects::BackupArgs::parse(rest)?,
        ))),
        Some("restore-objects") => Ok(Some(HostCommand::RestoreObjects(
            crate::backup_objects::RestoreArgs::parse(rest)?,
        ))),
        Some("prune-backup-objects") => Ok(Some(HostCommand::PruneBackupObjects(
            crate::backup_objects::PruneBackupArgs::parse(rest)?,
        ))),
        Some("prune-orphaned-objects") => Ok(Some(HostCommand::PruneOrphanedObjects(
            crate::backup_objects::OrphanArgs::parse(rest)?,
        ))),
        Some("prune-deleted-objects") => {
            anyhow::ensure!(
                rest.is_empty(),
                "prune-deleted-objects takes no arguments\n{USAGE}"
            );
            Ok(Some(HostCommand::PruneDeletedObjects))
        }
        Some("skip-revision-numbers") => {
            anyhow::ensure!(
                rest.is_empty(),
                "skip-revision-numbers takes no arguments\n{USAGE}"
            );
            Ok(Some(HostCommand::SkipRevisionNumbers))
        }
        Some("reclaim-failed-uploads") => Ok(Some(parse_reclaim(rest)?)),
        Some("check-objects") => Ok(Some(HostCommand::CheckObjects(
            crate::backup_objects::CheckArgs::parse(rest)?,
        ))),
        _ => Ok(None),
    }
}

/// The `/healthz` URL of a server bound to `addr`; an unspecified bind address is reached on loopback.
pub fn healthz_url(addr: &str) -> anyhow::Result<String> {
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("PYN_ADDR must be host:port"))?;
    let host = match host.trim_matches(['[', ']']) {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        other => other,
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Ok(format!("http://{host}:{port}/healthz"))
}

/// The first line of `input` without its line ending.
pub fn read_password(mut input: impl BufRead) -> anyhow::Result<String> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    let password = line.trim_end_matches(['\n', '\r']);
    anyhow::ensure!(!password.is_empty(), "no password on standard input");
    Ok(password.to_string())
}

pub(crate) fn database_url() -> anyhow::Result<String> {
    std::env::var("PYN_DATABASE_URL").map_err(|_| {
        anyhow::anyhow!(
            "PYN_DATABASE_URL is not set: this command works on the database, and the in-memory store keeps nothing between runs"
        )
    })
}

const REVIEW_AFTER_RECOVERY: &str = "review the webhooks and service credentials of this server: recovery leaves them as they are \
     (`pyn admin webhook list`, `pyn admin service-credential list`)";

pub(crate) async fn connect() -> anyhow::Result<Arc<PgMetadataStore>> {
    let url = database_url()?;
    let pool = PoolSettings {
        tls: crate::settings::database_tls().map_err(anyhow::Error::msg)?,
        ..PoolSettings::default()
    };
    Ok(Arc::new(
        PgMetadataStore::connect_with(&url, false, pool).await?,
    ))
}

async fn host_service(
    store: Arc<PgMetadataStore>,
    configured_url: String,
) -> anyhow::Result<AccessService> {
    let recorded = store.server_settings().await?.and_then(|s| s.public_url);
    let events = WebhookLimitEvents::new(store.clone(), recorded.unwrap_or(configured_url));
    Ok(
        AccessService::new(store.clone(), Arc::new(SystemClock), Arc::new(events))
            .with_account_audit(store),
    )
}

/// Ends every session and sign-in token, and with `include_tokens` every token and service credential.
pub async fn revoke_all_sessions(
    store: Arc<PgMetadataStore>,
    public_url: String,
    include_tokens: bool,
) -> anyhow::Result<Revoked> {
    let service = host_service(store, public_url).await?;
    Ok(service
        .revoke_all_sessions_from_host(include_tokens)
        .await?)
}

/// Recovers `username` as an administrator; returns what happened and the password when one was generated.
pub async fn recover_admin(
    store: Arc<PgMetadataStore>,
    public_url: String,
    username: &str,
    password: Option<String>,
) -> anyhow::Result<(AdminRecovery, Option<String>)> {
    anyhow::ensure!(
        store.server_settings().await?.is_some(),
        "this server is not set up yet; finish first-run setup with the setup token instead"
    );
    let service = host_service(store, public_url).await?;
    let generated = match password {
        Some(_) => None,
        None => Some(account::generate_password()?),
    };
    let password = password.or_else(|| generated.clone()).unwrap_or_default();
    let done = service.recover_admin(username, &password).await?;
    Ok((done, generated))
}

/// Clears the failed-upload counts of the scope recorded at least `older_than` ago; returns the bytes released.
pub async fn reclaim_failed(
    store: &PgMetadataStore,
    scope: &FailedScope,
    older_than: chrono::Duration,
) -> anyhow::Result<u64> {
    let repos = match scope {
        FailedScope::Owner(owner) => store.list_repos(Some(&UserId::new(owner.as_str()))).await?,
        FailedScope::Repo(owner, name) => vec![
            store
                .find_repo(&UserId::new(owner.as_str()), name)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no repository {owner}/{name}"))?,
        ],
    };
    if repos.is_empty() {
        anyhow::bail!("no repositories found");
    }
    let mut released = 0u64;
    for repo in repos {
        released = released.saturating_add(
            store
                .reclaim_failed_uploads(Some(&repo.id), older_than)
                .await?,
        );
    }
    Ok(released)
}

fn key_from_env(name: &str) -> anyhow::Result<Option<SecretKey>> {
    match std::env::var(name) {
        Ok(text) => Ok(Some(
            SecretKey::from_hex(&text).map_err(|e| anyhow::anyhow!("{name}: {e}"))?,
        )),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => anyhow::bail!("{name} is not valid text"),
    }
}

pub async fn run(command: HostCommand) -> anyhow::Result<()> {
    match command {
        HostCommand::MigrateObjects(args) => crate::migrate_objects::run(args).await?,
        HostCommand::BackupObjects(args) => crate::backup_objects::backup(args).await?,
        HostCommand::RestoreObjects(args) => crate::backup_objects::restore(args).await?,
        HostCommand::CheckObjects(args) => crate::backup_objects::run_check(args).await?,
        HostCommand::PruneBackupObjects(args) => crate::backup_objects::prune_backup(args).await?,
        HostCommand::ReclaimFailedUploads { scope, older_than } => {
            let store = connect().await?;
            let released = reclaim_failed(store.as_ref(), &scope, older_than).await?;
            eprintln!(
                "cleared {released} byte(s) of failed uploads from the usage counts; the bytes stay in the store until cleanup removes them"
            );
        }
        HostCommand::PruneDeletedObjects => crate::backup_objects::prune_live().await?,
        HostCommand::SkipRevisionNumbers => {
            let floor = connect().await?.raise_revision_floor().await?;
            eprintln!("new exclusive revisions are numbered above r{floor}");
        }
        HostCommand::PruneOrphanedObjects(args) => {
            crate::backup_objects::prune_orphans(args).await?;
        }
        HostCommand::RecoverAdmin {
            username,
            password_stdin,
        } => {
            let password = password_stdin
                .then(|| read_password(std::io::stdin().lock()))
                .transpose()?;
            let public_url = std::env::var("PYN_PUBLIC_URL").unwrap_or_default();
            let (done, generated) =
                recover_admin(connect().await?, public_url, &username, password).await?;
            tracing::warn!(
                user = %done.user,
                created = done.created,
                reenabled = done.reenabled,
                tokens_revoked = done.tokens_revoked,
                factors_removed = done.factors_removed,
                "host recovery: administrator recovered"
            );
            if let Some(password) = generated {
                println!("{password}");
                eprintln!(
                    "{} is an administrator; the password above is shown once, change it after signing in",
                    done.user
                );
            } else {
                eprintln!(
                    "{} is an administrator with the password you gave",
                    done.user
                );
            }
            eprintln!("{REVIEW_AFTER_RECOVERY}");
        }
        HostCommand::RevokeAllSessions { include_tokens } => {
            let public_url = std::env::var("PYN_PUBLIC_URL").unwrap_or_default();
            let done = revoke_all_sessions(connect().await?, public_url, include_tokens).await?;
            tracing::warn!(
                include_tokens,
                "every session on the server ended from the host"
            );
            eprintln!(
                "ended {} web session(s), {} sign-in token(s), {} access token(s), {} service credential(s), {} access session(s), {} invitation(s) and {} verification link(s)",
                done.web_sessions,
                done.sign_in_tokens,
                done.tokens,
                done.service_credentials,
                done.access_sessions,
                done.invitations,
                done.verification_links
            );
        }
        HostCommand::RotateSecretKey => {
            let current = key_from_env("PYN_SECRET_KEY")?;
            let new = key_from_env("PYN_NEW_SECRET_KEY")?
                .ok_or_else(|| anyhow::anyhow!("PYN_NEW_SECRET_KEY is not set"))?;
            let store = connect().await?;
            let done = rotate_keys(store.as_ref(), current.as_ref(), &new).await?;
            eprintln!(
                "re-encrypted {} webhook secret(s) and {} two-factor seed(s) under key {}; set PYN_SECRET_KEY to the new key and restart the server",
                done.secrets,
                done.seeds,
                new.key_id()
            );
            if done.unreadable_retired > 0 {
                eprintln!(
                    "left {} retired webhook secret(s) that the current key cannot decrypt",
                    done.unreadable_retired
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_command_means_the_server_starts() {
        assert_eq!(parse(&[]).unwrap(), None);
        assert_eq!(parse(&args(&["--healthcheck"])).unwrap(), None);
    }

    #[test]
    fn recover_admin_takes_one_name_and_an_optional_flag() {
        assert_eq!(
            parse(&args(&["recover-admin", "alice"])).unwrap(),
            Some(HostCommand::RecoverAdmin {
                username: "alice".into(),
                password_stdin: false
            })
        );
        assert_eq!(
            parse(&args(&["recover-admin", "--password-stdin", "alice"])).unwrap(),
            Some(HostCommand::RecoverAdmin {
                username: "alice".into(),
                password_stdin: true
            })
        );
        for bad in [
            &["recover-admin"][..],
            &["recover-admin", "a", "b"],
            &["recover-admin", "a", "--password"],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn skip_revision_numbers_takes_no_arguments() {
        assert_eq!(
            parse(&args(&["skip-revision-numbers"])).unwrap(),
            Some(HostCommand::SkipRevisionNumbers)
        );
        assert!(parse(&args(&["skip-revision-numbers", "now"])).is_err());
    }

    #[test]
    fn reclaim_failed_uploads_takes_a_scope_and_an_age() {
        assert_eq!(
            parse(&args(&[
                "reclaim-failed-uploads",
                "--repo",
                "a/b",
                "--older-than",
                "2d"
            ]))
            .unwrap(),
            Some(HostCommand::ReclaimFailedUploads {
                scope: FailedScope::Repo("a".into(), "b".into()),
                older_than: chrono::Duration::days(2)
            })
        );
        for bad in [
            &["reclaim-failed-uploads", "--owner", "a"][..],
            &["reclaim-failed-uploads", "--older-than", "1d"],
            &[
                "reclaim-failed-uploads",
                "--repo",
                "a",
                "--older-than",
                "1d",
            ],
            &[
                "reclaim-failed-uploads",
                "--owner",
                "a",
                "--older-than",
                "1w",
            ],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rotate_secret_key_takes_no_arguments() {
        assert_eq!(
            parse(&args(&["rotate-secret-key"])).unwrap(),
            Some(HostCommand::RotateSecretKey)
        );
        assert!(parse(&args(&["rotate-secret-key", "x"])).is_err());
    }

    #[test]
    fn revoke_all_sessions_takes_only_the_tokens_flag() {
        for (list, include_tokens) in [
            (&["revoke-all-sessions"][..], false),
            (&["revoke-all-sessions", "--include-tokens"][..], true),
        ] {
            assert_eq!(
                parse(&args(list)).unwrap(),
                Some(HostCommand::RevokeAllSessions { include_tokens })
            );
        }
        assert!(parse(&args(&["revoke-all-sessions", "--tokens"])).is_err());
    }

    #[test]
    fn a_password_is_the_first_line_without_its_ending() {
        assert_eq!(
            read_password("s3cret pass\r\nmore\n".as_bytes()).unwrap(),
            "s3cret pass"
        );
        assert_eq!(
            read_password("no newline".as_bytes()).unwrap(),
            "no newline"
        );
        assert!(read_password("".as_bytes()).is_err());
        assert!(read_password("\n".as_bytes()).is_err());
    }
}
