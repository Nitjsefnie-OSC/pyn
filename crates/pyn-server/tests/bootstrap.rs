//! The bootstrap file through the real `pyn-server` binary: `--check-config` and a start on the in-memory store.

use std::fs::File;
use std::process::{Command, Output};

use serde_json::json;

const SECRET: &str =
    "pyns_0123456789ab_00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const PASSWORD: &str = "correct horse battery";

fn file(dir: &std::path::Path, text: &str) -> String {
    let path = dir.join("bootstrap.toml");
    std::fs::write(&path, text).unwrap();
    path.to_str().unwrap().to_string()
}

fn good() -> String {
    format!(
        "[server]\nregistration = \"invite\"\npublic_url = \"https://pyn.example.com\"\n\n\
         [administrator]\nusername = \"root\"\npassword = \"{PASSWORD}\"\n\n\
         [[service_credentials]]\nname = \"provisioner\"\nscopes = [\"manage_accounts\"]\nsecret = \"{SECRET}\"\n"
    )
}

fn check(path: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .arg("--check-config")
        .env_clear()
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .env("PYN_BOOTSTRAP_FILE", path)
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn check_config_validates_the_file_and_prints_counts_only() {
    let dir = tempfile::tempdir().unwrap();
    let output = check(&file(dir.path(), &good()));
    let out = text(&output);
    assert!(output.status.success(), "{out}");
    assert!(
        out.contains("bootstrap file ok: 1 administrator, 1 service credential(s)"),
        "{out}"
    );
    assert!(
        !out.contains("00112233") && !out.contains(PASSWORD),
        "{out}"
    );
}

#[test]
fn check_config_reports_a_malformed_file_a_weak_secret_and_a_missing_file_without_values() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "[[service_credentials]]\nname = \"a\"\nscopes = \"hunter2hunter2\"\n",
            "line 3",
        ),
        (
            "[[service_credentials]]\nname = \"a\"\nscopes = [\"manage_accounts\"]\nsecret = \"hunter2hunter2\"\n",
            "service credential a",
        ),
        ("[surprise]\n", "surprise"),
    ];
    for (body, expect) in cases {
        let output = check(&file(dir.path(), body));
        let out = text(&output);
        assert_eq!(output.status.code(), Some(1), "{out}");
        assert!(out.contains("PYN_BOOTSTRAP_FILE"), "{out}");
        assert!(out.contains(expect), "{out}");
        assert!(!out.contains("hunter2"), "{out}");
    }
    let missing = dir.path().join("absent.toml");
    let output = check(missing.to_str().unwrap());
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
}

fn start_with(text: &str) -> (std::process::ExitStatus, String) {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .env_clear()
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .env("PYN_ADDR", "127.0.0.1:0")
        .env("PYN_BOOTSTRAP_FILE", file(dir.path(), text))
        .output()
        .unwrap();
    (output.status, text_of(&output))
}

fn text_of(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn a_non_string_value_is_never_printed_at_start_or_by_check_config() {
    let digits = ["123456789012", "12345678901234567890", "4242424242", "true"];
    let files = [
        "[administrator]\nusername = \"root\"\npassword = 123456789012\n",
        "[[service_credentials]]\nname = \"a\"\nscopes = [\"manage_accounts\"]\nsecret = 12345678901234567890\n",
        "[administrator]\nusername = \"root\"\npassword = 4242424242.4242\n",
        "[administrator]\nusername = \"root\"\npassword = true\n",
    ];
    let dir = tempfile::tempdir().unwrap();
    for body in files {
        let (status, out) = start_with(body);
        assert!(!status.success(), "{out}");
        let checked = check(&file(dir.path(), body));
        assert_eq!(checked.status.code(), Some(1));
        for output in [out, text(&checked)] {
            assert!(output.contains("line "), "{output}");
            for d in digits {
                assert!(!output.contains(d), "{d} in {output}");
            }
        }
    }
}

#[test]
fn check_config_says_the_administrator_is_only_checked_at_the_first_start() {
    let dir = tempfile::tempdir().unwrap();
    let body = "[administrator]\nusername = \"root\"\npassword_file = \"gone\"\n";
    let output = check(&file(dir.path(), body));
    let out = text(&output);
    assert!(output.status.success(), "{out}");
    assert!(
        out.contains("administrator entry is checked at the first start"),
        "{out}"
    );
    let bad = "[administrator]\nusername = \"Not.Valid\"\n";
    assert_eq!(check(&file(dir.path(), bad)).status.code(), Some(1));
}

#[test]
fn a_start_needing_setup_without_its_password_names_the_field() {
    let (status, out) =
        start_with("[administrator]\nusername = \"root\"\npassword_file = \"gone\"\n");
    assert!(!status.success());
    assert!(out.contains("password_file"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_sets_the_server_up_and_the_credential_works_with_nothing_logged() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("out.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pyn-server"))
        .env_clear()
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .env("PYN_ADDR", "127.0.0.1:0")
        .env("PYN_BOOTSTRAP_FILE", file(dir.path(), &good()))
        .stdout(File::create(&log).unwrap())
        .stderr(File::create(dir.path().join("err.log")).unwrap())
        .spawn()
        .unwrap();
    let addr = pyn_testkit::server::bound_addr(&mut child, &log);
    async {
        let base = format!("http://{}", addr.clone().expect("the server started"));
        let http = reqwest::Client::new();
        let status: serde_json::Value = http
            .get(format!("{base}/v1/setup"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["initialised"], true, "{status}");
        assert_eq!(status["registration"], "invite");
        assert_eq!(status["public_url"], "https://pyn.example.com");

        let listed = http
            .get(format!("{base}/v1/admin/users"))
            .bearer_auth(SECRET)
            .send()
            .await
            .unwrap();
        assert!(listed.status().is_success(), "{}", listed.status());

        let login = http
            .post(format!("{base}/v1/login"))
            .json(&json!({"username": "root", "password": PASSWORD}))
            .send()
            .await
            .unwrap();
        assert!(login.status().is_success(), "{}", login.status());
    }
    .await;
    let _ = child.kill();
    let _ = child.wait();
    let out = std::fs::read_to_string(&log).unwrap();
    let err = std::fs::read_to_string(dir.path().join("err.log")).unwrap();
    assert!(out.contains("service credential created"), "{out}");
    assert!(!format!("{out}{err}").contains("00112233"), "{out}{err}");
    assert!(!format!("{out}{err}").contains(PASSWORD));
    assert!(!err.contains("one-time setup token"), "{err}");
}
