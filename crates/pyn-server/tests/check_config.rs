//! `pyn-server --check-config` and the unknown-variable warning, through the real binary.

use std::fs::File;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn check(env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .arg("--check-config")
        .env_clear()
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

fn out(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn problems(output: &Output) -> Vec<String> {
    lines(output)
        .into_iter()
        .filter(|l| l.starts_with("PYN_"))
        .collect()
}

#[test]
fn a_clean_environment_is_ok_and_says_what_it_did_not_check() {
    let output = check(&[]);
    assert!(output.status.success(), "{}", out(&output));
    let lines = lines(&output);
    assert_eq!(lines[0], "configuration ok");
    assert!(lines.last().unwrap().starts_with("not checked:"));
    assert!(lines.last().unwrap().contains("PYN_DATABASE_URL"));
    assert_eq!(lines.len(), 2, "{lines:?}");
}

#[test]
fn the_metrics_address_is_never_one_the_api_listens_on() {
    let off = check(&[("PYN_METRICS_LISTEN", "")]);
    assert!(off.status.success(), "{}", out(&off));
    let own = check(&[("PYN_METRICS_LISTEN", "127.0.0.1:9090")]);
    assert!(own.status.success(), "{}", out(&own));
    for bad in ["127.0.0.1:7878", "9090"] {
        let output = check(&[("PYN_METRICS_LISTEN", bad)]);
        assert_eq!(output.status.code(), Some(1), "{bad}: {}", out(&output));
        assert!(
            problems(&output)[0].starts_with("PYN_METRICS_LISTEN"),
            "{}",
            out(&output)
        );
    }
}

#[test]
fn without_a_database_the_check_and_the_start_refuse() {
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_pyn-server"))
            .args(args)
            .env_clear()
            .env("PYN_ADDR", "127.0.0.1:0")
            .output()
            .unwrap()
    };
    let output = command(&["--check-config"]);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    let found = problems(&output);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].starts_with("PYN_DATABASE_URL"), "{found:?}");
    assert!(found[1].starts_with("PYN_DATA_DIR"), "{found:?}");
    assert!(
        found[0].contains("PYN_DATABASE_ALLOW_IN_MEMORY"),
        "{found:?}"
    );
    let start = command(&[]);
    assert_eq!(start.status.code(), Some(1), "{}", out(&start));
    assert!(out(&start).contains("PYN_DATABASE_ALLOW_IN_MEMORY"));
}

#[test]
fn a_database_without_content_storage_is_refused_until_memory_is_asked_for() {
    let database = ("PYN_DATABASE_URL", "postgres://pyn:pw@127.0.0.1:5432/pyn");
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_pyn-server"))
            .args(args)
            .env_clear()
            .env("PYN_ADDR", "127.0.0.1:0")
            .envs([database])
            .output()
            .unwrap()
    };
    let output = command(&["--check-config"]);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    let found = problems(&output);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("PYN_DATA_DIR"), "{found:?}");
    assert!(found[0].contains("PYN_DATA_ALLOW_IN_MEMORY"), "{found:?}");
    let start = command(&[]);
    assert_eq!(start.status.code(), Some(1), "{}", out(&start));
    assert!(out(&start).contains("PYN_DATA_ALLOW_IN_MEMORY"));
    for kept in [
        ("PYN_DATA_DIR", "/data"),
        ("PYN_DATA_ALLOW_IN_MEMORY", "true"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
            .arg("--check-config")
            .env_clear()
            .envs([database, kept])
            .output()
            .unwrap();
        assert!(output.status.success(), "{kept:?}: {}", out(&output));
    }
}

#[test]
fn a_start_in_memory_warns() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("out.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .env_clear()
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .env("PYN_ADDR", "127.0.0.1:0")
        .stdout(File::create(&log).unwrap())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = pyn_testkit::server::bound_addr(&mut child, &log);
    let _ = child.kill();
    let _ = child.wait();
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(started.is_some(), "{text}");
    let warned = text
        .lines()
        .any(|l| l.contains("WARN") && l.contains("PYN_DATABASE_ALLOW_IN_MEMORY"));
    assert!(warned, "{text}");
    let warned = text
        .lines()
        .any(|l| l.contains("WARN") && l.contains("PYN_DATA_ALLOW_IN_MEMORY"));
    assert!(warned, "{text}");
}

#[test]
fn every_problem_is_reported_not_only_the_first() {
    let output = check(&[
        ("PYN_SESSION_DAYS", "many"),
        ("PYN_SESSION_REMEMBER_DAYS", "forever"),
        ("PYN_TRUSTED_PROXY_ADDRESSES", "proxy"),
        ("PYN_S3_REGION", "eu-west-1"),
        ("PYN_MAILER", "console"),
        ("PYN_SHUTDOWN_DRAIN_DELAY_SECS", "7200"),
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    let found = problems(&output);
    assert_eq!(found.len(), 6, "{found:?}");
    for name in [
        "PYN_SESSION_DAYS",
        "PYN_SESSION_REMEMBER_DAYS",
        "PYN_TRUSTED_PROXY_ADDRESSES",
        "PYN_S3_REGION",
        "PYN_MAILER",
        "PYN_SHUTDOWN_DRAIN_DELAY_SECS",
    ] {
        assert!(found.iter().any(|l| l.contains(name)), "{name}: {found:?}");
    }
    let lines = lines(&output);
    assert!(
        lines.contains(&"6 problem(s) found".to_string()),
        "{lines:?}"
    );
    assert!(lines.last().unwrap().starts_with("not checked:"));
}

#[test]
fn day_settings_outside_their_range_are_problems_not_a_panic() {
    let output = check(&[
        ("PYN_ORG_INVITATION_DAYS", "200000000000"),
        ("PYN_SESSION_DAYS", "-1"),
        ("PYN_SESSION_REMEMBER_DAYS", "36501"),
        ("PYN_ACCOUNT_DELETION_WINDOW_DAYS", "9223372036854775807"),
        ("PYN_DISABLED_ACCOUNT_RETENTION_DAYS", "-5"),
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    let found = problems(&output);
    assert_eq!(found.len(), 5, "{found:?}");
    assert!(found.iter().all(|l| l.contains("from ")), "{found:?}");

    let longest = [
        ("PYN_ORG_INVITATION_DAYS", "36500"),
        ("PYN_SESSION_DAYS", "36500"),
        ("PYN_ACCOUNT_DELETION_WINDOW_DAYS", "0"),
    ];
    let output = check(&longest);
    assert!(output.status.success(), "{}", out(&output));
}

#[test]
fn a_switch_takes_only_true_or_false() {
    const SWITCHES: [&str; 9] = [
        "PYN_PASSWORD_RESET",
        "PYN_REQUIRE_APPROVAL",
        "PYN_PASSWORD_SIGN_IN",
        "PYN_OIDC_CREATE_ACCOUNTS",
        "PYN_OWNED_ORGS_CAP_ADMINS",
        "PYN_CREATE_DATABASE",
        "PYN_DEV_AUTH",
        "PYN_DATABASE_ALLOW_IN_MEMORY",
        "PYN_DATA_ALLOW_IN_MEMORY",
    ];
    // PYN_CREATE_DATABASE is only read next to a database address.
    let database = ("PYN_DATABASE_URL", "postgres://pyn:pw@127.0.0.1:5432/pyn");
    for name in SWITCHES {
        for bad in ["1", "TRUE", "yes", "off", ""] {
            let output = check(&[database, ("PYN_DATA_DIR", "/data"), (name, bad)]);
            assert_eq!(output.status.code(), Some(1), "{name}={bad:?}");
            let found = problems(&output);
            assert_eq!(found.len(), 1, "{name}={bad:?}: {found:?}");
            assert!(found[0].contains(name), "{found:?}");
        }
        // Password sign-in cannot be off without a provider, whatever the spelling.
        let accepted: &[&str] = if name == "PYN_PASSWORD_SIGN_IN" {
            &["true"]
        } else {
            &["true", "false"]
        };
        for good in accepted {
            let output = check(&[database, ("PYN_DATA_DIR", "/data"), (name, good)]);
            assert!(output.status.success(), "{name}={good}: {}", out(&output));
        }
    }
}

#[test]
fn the_messages_match_the_real_start() {
    let env = [("PYN_TRUSTED_PROXY_ADDRESSES", "proxy")];
    let output = check(&env);
    let expected = "PYN_TRUSTED_PROXY_ADDRESSES: invalid source range \"proxy\"";
    assert!(lines(&output).iter().any(|l| l.contains(expected)));
    let start = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .env_clear()
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .envs(env)
        .output()
        .unwrap();
    assert_eq!(start.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&start.stderr).contains(expected));
}

#[test]
fn a_real_start_with_several_problems_points_at_the_check() {
    let start = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .env_clear()
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .env("PYN_TRUSTED_PROXY_ADDRESSES", "proxy")
        .env("PYN_SHUTDOWN_GRACE_SECS", "soon")
        .output()
        .unwrap();
    assert_eq!(start.status.code(), Some(1));
    let err = String::from_utf8_lossy(&start.stderr);
    assert!(err.contains("PYN_SHUTDOWN_GRACE_SECS must be"), "{err}");
    assert!(err.contains("1 more problem(s)") && err.contains("--check-config"));
}

#[test]
fn no_secret_value_is_ever_printed() {
    let secrets = [
        "sk-hunter2-secret",
        "smtp-pw-hunter3",
        "oidc-hunter4",
        "s3-hunter5",
        "db-hunter6",
        "key-hunter7",
        "tok hunter8",
    ];
    let output = check(&[
        ("PYN_SECRET_KEY", secrets[0]),
        ("PYN_MAILER", "smtp"),
        ("PYN_SMTP_HOST", "smtp.example.org"),
        ("PYN_SMTP_FROM", "pyn@example.org"),
        ("PYN_SMTP_PASSWORD", secrets[1]),
        ("PYN_OIDC_CLIENT_SECRET", secrets[2]),
        ("PYN_S3_BUCKET", "b"),
        (
            "PYN_S3_ENDPOINT",
            &format!("https://user:{}@s3.example", secrets[3]),
        ),
        ("PYN_S3_ACCESS_KEY_ID", "a"),
        ("PYN_S3_SECRET_ACCESS_KEY", secrets[5]),
        (
            "PYN_DATABASE_URL",
            &format!("mysql://u:{}@h/db", secrets[4]),
        ),
        ("PYN_SETUP_TOKEN", secrets[6]),
    ]);
    assert_eq!(output.status.code(), Some(1));
    let text = out(&output);
    for secret in secrets {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    for name in [
        "PYN_SECRET_KEY",
        "PYN_SMTP_USER",
        "PYN_OIDC_ISSUER",
        "PYN_S3_ENDPOINT",
        "PYN_DATABASE_URL",
        "PYN_SETUP_TOKEN",
    ] {
        assert!(text.contains(name), "{name} missing: {text}");
    }
}

#[test]
fn an_unknown_variable_is_a_warning_with_a_suggestion() {
    let output = check(&[
        ("PYN_PUBLIC_UR", "http://localhost"),
        ("PYN_NOT_A_SETTING_AT_ALL", "x"),
        ("PYN_SERVER_VERSION", "v0.1.0"),
        ("PYN_TOKEN", "t"),
        ("PYN_INSTALL_COLOR", "1"),
    ]);
    assert!(output.status.success(), "{}", out(&output));
    let lines = lines(&output);
    assert!(lines.contains(
        &"warning: PYN_PUBLIC_UR is not a setting this server reads; did you mean PYN_PUBLIC_URL?"
            .to_string()
    ));
    assert!(lines.contains(
        &"warning: PYN_NOT_A_SETTING_AT_ALL is not a setting this server reads".to_string()
    ));
    let warnings = lines.iter().filter(|l| l.starts_with("warning:")).count();
    assert_eq!(warnings, 2, "{lines:?}");
    assert!(lines.contains(&"configuration ok".to_string()));
}

#[test]
fn nothing_is_opened_or_contacted() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let started = Instant::now();
    let output = check(&[
        ("PYN_ADDR", &addr),
        ("PYN_DATABASE_URL", "postgres://u:p@127.0.0.1:1/none"),
        ("PYN_DATA_DIR", "/nonexistent/pyn-data"),
        ("PYN_UPDATE_CHECK", "on"),
    ]);
    assert!(output.status.success(), "{}", out(&output));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_policy_file_and_secret_files_are_read_like_the_real_start() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.toml");
    let output = check(&[("PYN_CONFIG", missing.to_str().unwrap())]);
    assert_eq!(problems(&output).len(), 1, "{}", out(&output));
    assert!(problems(&output)[0].starts_with("PYN_CONFIG: "));
    let good = dir.path().join("pyn.toml");
    std::fs::write(&good, "[meta]\ndefault = \"shared\"\n").unwrap();
    let output = check(&[("PYN_CONFIG", good.to_str().unwrap())]);
    assert!(output.status.success(), "{}", out(&output));
    let output = check(&[
        ("PYN_S3_BUCKET", "b"),
        ("PYN_S3_ENDPOINT", "https://s3.example"),
        ("PYN_S3_ACCESS_KEY_ID_FILE", missing.to_str().unwrap()),
        ("PYN_S3_SECRET_ACCESS_KEY", "x"),
    ]);
    assert!(
        problems(&output)[0].starts_with("PYN_S3_ACCESS_KEY_ID_FILE: cannot read"),
        "{}",
        out(&output)
    );
}

#[test]
fn an_empty_data_directory_goes_with_a_bucket_and_stops_a_server_without_one() {
    let output = check(&[
        ("PYN_DATA_DIR", ""),
        ("PYN_S3_BUCKET", "b"),
        ("PYN_S3_ENDPOINT", "https://s3.example"),
        ("PYN_S3_ACCESS_KEY_ID", "x"),
        ("PYN_S3_SECRET_ACCESS_KEY", "x"),
    ]);
    assert!(output.status.success(), "{}", out(&output));
    let output = check(&[("PYN_DATA_DIR", "")]);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    let found = problems(&output);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("PYN_DATA_DIR") && found[0].contains("PYN_S3_BUCKET"),
        "{found:?}"
    );
}

#[test]
fn several_copies_need_a_database_and_shared_storage() {
    let output = check(&[("PYN_INSTANCES", "2")]);
    assert!(problems(&output)[0].starts_with("PYN_INSTANCES above 1 needs"));
    let output = check(&[
        ("PYN_INSTANCES", "2"),
        (
            "PYN_DATABASE_URL",
            "postgres://u:p@db/pyn?sslmode=verify-full",
        ),
        ("PYN_DATA_DIR", "/data"),
    ]);
    assert!(output.status.success(), "{}", out(&output));
}

#[test]
fn a_database_on_another_machine_needs_a_verified_certificate_or_the_opt_out() {
    let url = (
        "PYN_DATABASE_URL",
        "postgres://u:hunter2@db/pyn?sslmode=require",
    );
    let output = check(&[url]);
    assert_eq!(output.status.code(), Some(1));
    let text = out(&output);
    assert!(text.contains("PYN_DATABASE_ALLOW_UNVERIFIED"), "{text}");
    assert!(text.contains("sslmode=verify-full"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
    let output = check(&[url, ("PYN_DATABASE_ALLOW_UNVERIFIED", "true")]);
    assert!(output.status.success(), "{}", out(&output));
    let output = check(&[url, ("PYN_DATABASE_ALLOW_UNVERIFIED", "yes")]);
    assert!(out(&output).contains("PYN_DATABASE_ALLOW_UNVERIFIED must be true or false"));
    let output = check(&[(
        "PYN_DATABASE_URL",
        "postgres://u:p@localhost/pyn?sslmode=require",
    )]);
    assert!(output.status.success(), "{}", out(&output));
}

/// scripts/test-check-env.sh and scripts/test-install.sh read the same table.
#[test]
fn the_shared_table_of_database_urls_is_what_the_server_refuses() {
    for row in include_str!("fixtures/database_urls.txt").lines() {
        if row.starts_with('#') {
            continue;
        }
        let [answer, settings, url] = row.split(' ').collect::<Vec<_>>()[..] else {
            panic!("three columns: {row}");
        };
        let mut env = vec![("PYN_DATABASE_URL", url)];
        env.extend(settings.split(',').filter_map(|s| s.split_once('=')));
        let output = check(&env);
        let refused = out(&output).contains("PYN_DATABASE_ALLOW_UNVERIFIED");
        assert_eq!(refused, answer == "unverified", "{row}: {}", out(&output));
        assert_eq!(output.status.success(), !refused, "{row}");
    }
}

#[test]
fn the_flag_takes_no_arguments_and_the_help_documents_it() {
    let output = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .args(["--check-config", "extra"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let help = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("--check-config"));
}

/// The uncommented `NAME=value` lines of the shipped `.env.example`, as the environment Compose would hand over.
fn example_env() -> Vec<(String, String)> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/.env.example");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn compose_environment() -> Vec<(String, String)> {
    let mut env = example_env();
    for (k, v) in [
        (
            "PYN_DATABASE_URL",
            "postgres://pyn:pw@db:5432/pyn?sslmode=verify-full",
        ),
        ("PYN_DATA_DIR", "/data"),
        (
            "PYN_TRUSTED_PROXY_ADDRESSES",
            "10.213.119.130,10.213.119.131",
        ),
    ] {
        env.push((k.into(), v.into()));
    }
    env
}

fn check_with(env: &[(String, String)]) -> Output {
    let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    check(&pairs)
}

#[test]
fn the_shipped_env_example_fails_only_on_its_placeholders() {
    let env = compose_environment();
    assert!(env.iter().any(|(k, _)| k == "PYN_SERVER_VERSION"));
    let output = check_with(&env);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    let found = problems(&output);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("PYN_SECRET_KEY"), "{found:?}");
    assert!(
        !out(&output).contains("warning:"),
        "compose variables must not be reported: {}",
        out(&output)
    );
}

#[test]
fn the_shipped_env_example_passes_once_the_secret_is_filled_in() {
    let mut env = compose_environment();
    env.retain(|(k, _)| k != "PYN_SECRET_KEY");
    env.push(("PYN_SECRET_KEY".into(), KEY.into()));
    let output = check_with(&env);
    assert!(output.status.success(), "{}", out(&output));
    assert_eq!(lines(&output)[0], "configuration ok");
    assert_eq!(lines(&output).len(), 2, "{}", out(&output));
}

#[test]
fn a_normal_start_warns_about_unknown_variables_and_still_starts() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("out.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .env_clear()
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .env("PYN_ADDR", "127.0.0.1:0")
        .env("PYN_REGISTRTION", "open")
        .env("PYN_SERVER_VERSION", "v0.1.0")
        .stdout(File::create(&log).unwrap())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = pyn_testkit::server::bound_addr(&mut child, &log);
    let _ = child.kill();
    let _ = child.wait();
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(started.is_some(), "{text}");
    assert!(text.contains("PYN_REGISTRTION is not a setting this server reads"));
    assert!(text.contains("did you mean PYN_REGISTRATION?"));
    assert!(!text.contains("PYN_SERVER_VERSION"), "{text}");
}
