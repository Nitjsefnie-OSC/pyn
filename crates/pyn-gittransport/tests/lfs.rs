//! The Git LFS Batch client against a local server: endpoint resolution, verified and resumable downloads, uploads,
//! credentials.

use crate::common;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;

use common::lfssrv::{LfsServer, sha256_hex};
use pyn_git::Config;
use pyn_gittransport::credential::Prompt;
use pyn_gittransport::lfs::{Client, Object, endpoint};
use pyn_gittransport::{Env, Error};
use reqwest::Url;
use tempfile::tempdir;

fn env(home: &Path) -> Env {
    Env::default()
        .with("HOME", home.to_str().unwrap())
        .with("GIT_CONFIG_NOSYSTEM", "1")
        .with("GIT_TERMINAL_PROMPT", "0")
}

struct Answers(Vec<String>);

impl Prompt for Answers {
    fn ask(&mut self, _prompt: &str, _secret: bool) -> pyn_gittransport::Result<String> {
        if self.0.is_empty() {
            return Err(Error::Credential("no more answers".into()));
        }
        Ok(self.0.remove(0))
    }
}

fn client(url: &str, config: &str, answers: &[&str], home: &Path) -> Client {
    Client::new(
        Url::parse(url).unwrap(),
        &Config::parse(config.as_bytes()).unwrap(),
        &env(home),
        Box::new(Answers(answers.iter().map(|s| (*s).into()).collect())),
    )
    .unwrap()
}

fn object(content: &[u8]) -> Object {
    Object {
        oid: sha256_hex(content),
        size: content.len() as u64,
    }
}

fn install_to(dir: &Path) -> impl FnMut(&Object, &Path) -> pyn_gittransport::Result<()> + '_ {
    move |o, p| {
        fs::rename(p, dir.join(&o.oid))?;
        Ok(())
    }
}

#[test]
fn endpoint_is_explicit_or_derived_from_the_remote() {
    let cfg = |s: &str| Config::parse(s.as_bytes()).unwrap();
    let e = |c: &str, remote: Option<&str>, url: Option<&str>, push: bool| {
        endpoint(&cfg(c), remote, url, push).map(|u| u.to_string())
    };
    assert_eq!(
        e(
            "",
            Some("origin"),
            Some("https://h.example/team/game"),
            false
        )
        .unwrap(),
        "https://h.example/team/game.git/info/lfs"
    );
    assert_eq!(
        e(
            "",
            Some("origin"),
            Some("https://h.example/team/game.git/"),
            false
        )
        .unwrap(),
        "https://h.example/team/game.git/info/lfs"
    );
    let c = "[lfs]\n\turl = https://lfs.example/a\n\tpushurl = https://push.example/a\n\
             [remote \"origin\"]\n\tlfsurl = https://lfs.example/origin\n\tlfspushurl = https://push.example/origin\n";
    assert_eq!(
        e(c, Some("origin"), Some("https://x/y"), false).unwrap(),
        "https://lfs.example/origin"
    );
    assert_eq!(
        e(c, Some("origin"), Some("https://x/y"), true).unwrap(),
        "https://push.example/origin"
    );
    assert_eq!(
        e(c, Some("other"), None, false).unwrap(),
        "https://lfs.example/a"
    );
    let rewritten = "[url \"https://real.example/\"]\n\tinsteadOf = short:\n";
    assert_eq!(
        e(rewritten, Some("origin"), Some("short:t/g"), false).unwrap(),
        "https://real.example/t/g.git/info/lfs"
    );
    assert!(e("", Some("origin"), Some("git@h.example:t/g.git"), false).is_err());
    assert!(e("", None, None, false).is_err());
    assert!(e("[lfs]\n\turl = ssh://h/x\n", None, None, false).is_err());
}

#[test]
fn downloads_are_verified_and_installed() {
    let srv = LfsServer::start();
    let content = vec![9u8; 200_000];
    let want = object(&content);
    srv.put(&content);
    let tmp = tempdir().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let mut c = client(&srv.url("/r.git/info/lfs"), "", &[], tmp.path());
    c.download(
        std::slice::from_ref(&want),
        &tmp.path().join("tmp"),
        &mut install_to(&out),
    )
    .unwrap();
    assert_eq!(fs::read(out.join(&want.oid)).unwrap(), content);
    assert_eq!(srv.count("POST /r.git/info/lfs/objects/batch"), 1);
}

#[test]
fn a_corrupt_download_is_refused_and_not_installed() {
    let srv = LfsServer::start();
    let content = vec![3u8; 5000];
    srv.put(&content);
    srv.state.lock().unwrap().corrupt_downloads = true;
    let tmp = tempdir().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let mut c = client(&srv.url("/lfs"), "", &[], tmp.path());
    let err = c
        .download(
            &[object(&content)],
            &tmp.path().join("tmp"),
            &mut install_to(&out),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not match"), "{err}");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
    let part = format!("{}.part", sha256_hex(&content));
    assert!(!tmp.path().join("tmp").join(part).exists());
}

#[test]
fn a_missing_object_names_the_server_error() {
    let srv = LfsServer::start();
    let tmp = tempdir().unwrap();
    let mut c = client(&srv.url("/lfs"), "", &[], tmp.path());
    let err = c
        .download(
            &[object(b"absent")],
            &tmp.path().join("tmp"),
            &mut |_, _| Ok(()),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("does not exist") && err.contains("404"),
        "{err}"
    );
}

#[test]
fn a_partial_download_resumes_with_a_range_request() {
    let srv = LfsServer::start();
    let content: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let want = object(&content);
    srv.put(&content);
    let tmp = tempdir().unwrap();
    let work = tmp.path().join("tmp");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join(format!("{}.part", want.oid)), &content[..40_000]).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let mut c = client(&srv.url("/lfs"), "", &[], tmp.path());
    c.download(std::slice::from_ref(&want), &work, &mut install_to(&out))
        .unwrap();
    assert_eq!(fs::read(out.join(&want.oid)).unwrap(), content);
    assert_eq!(srv.state.lock().unwrap().ranges, ["bytes=40000-"]);
}

#[test]
fn a_stale_partial_file_with_wrong_content_is_discarded_and_retried() {
    let srv = LfsServer::start();
    let content = vec![5u8; 10_000];
    let want = object(&content);
    srv.put(&content);
    let tmp = tempdir().unwrap();
    let work = tmp.path().join("tmp");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join(format!("{}.part", want.oid)), vec![7u8; 4000]).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let mut c = client(&srv.url("/lfs"), "", &[], tmp.path());
    c.download(std::slice::from_ref(&want), &work, &mut install_to(&out))
        .unwrap();
    assert_eq!(fs::read(out.join(&want.oid)).unwrap(), content);
}

#[test]
fn credentials_come_from_the_url_a_helper_or_a_prompt() {
    let srv = LfsServer::start();
    srv.require("ann", "s3cret");
    let content = b"payload".to_vec();
    srv.put(&content);
    let tmp = tempdir().unwrap();
    let mut clients = Vec::new();

    let url = format!("http://ann:s3cret@{}/lfs", srv.addr);
    clients.push(("url", client(&url, "", &[], tmp.path())));
    let helper =
        "[credential]\n\thelper = \"!f() { echo username=ann; echo password=s3cret; }; f\"\n";
    clients.push(("helper", client(&srv.url("/lfs"), helper, &[], tmp.path())));
    clients.push((
        "prompt",
        client(&srv.url("/lfs"), "", &["ann", "s3cret"], tmp.path()),
    ));
    for (how, mut c) in clients {
        let out = tmp.path().join(how);
        fs::create_dir_all(&out).unwrap();
        c.download(
            &[object(&content)],
            &tmp.path().join("tmp"),
            &mut install_to(&out),
        )
        .unwrap_or_else(|e| panic!("{how}: {e}"));
        assert_eq!(fs::read(out.join(sha256_hex(&content))).unwrap(), content);
    }
}

#[test]
fn wrong_credentials_fail_without_leaking_the_password() {
    let srv = LfsServer::start();
    srv.require("ann", "s3cret");
    let tmp = tempdir().unwrap();
    let url = format!("http://ann:wrong-pw@{}/lfs", srv.addr);
    let mut c = client(&url, "", &[], tmp.path());
    let err = c
        .download(&[object(b"x")], &tmp.path().join("tmp"), &mut |_, _| Ok(()))
        .unwrap_err()
        .to_string();
    assert!(!err.contains("wrong-pw"), "{err}");
}

#[test]
fn credentials_are_not_sent_to_another_host() {
    let srv = LfsServer::start();
    srv.require("ann", "s3cret");
    let content = b"elsewhere".to_vec();
    srv.put(&content);
    {
        let mut st = srv.state.lock().unwrap();
        st.open_objects = true;
        st.href_host = Some(format!("localhost:{}", srv.addr.port()));
    }
    let tmp = tempdir().unwrap();
    let url = format!("http://ann:s3cret@{}/lfs", srv.addr);
    let mut c = client(&url, "", &[], tmp.path());
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    c.download(
        &[object(&content)],
        &tmp.path().join("tmp"),
        &mut install_to(&out),
    )
    .unwrap();
    let seen = srv.state.lock().unwrap().auth_seen.len();
    assert_eq!(seen, 1, "only the batch call carries credentials");
}

#[test]
fn uploads_send_what_the_server_lacks_and_verify_it() {
    let srv = LfsServer::start();
    let have = b"already there".to_vec();
    srv.put(&have);
    let fresh = vec![1u8; 70_000];
    let dir = tempdir().unwrap();
    fs::write(dir.path().join(sha256_hex(&fresh)), &fresh).unwrap();
    let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
    let sent = c
        .upload(&[object(&have), object(&fresh)], &|o| {
            fs::File::open(dir.path().join(&o.oid))
        })
        .unwrap();
    assert_eq!(sent, 1);
    assert_eq!(srv.has(&sha256_hex(&fresh)).unwrap(), fresh);
    assert_eq!(srv.count("PUT"), 1);
    assert_eq!(srv.count("POST /lfs/objects/verify"), 1);
    let sent = c.upload(&[object(&fresh)], &|_| unreachable!()).unwrap();
    assert_eq!(sent, 0);
}

#[test]
fn a_refused_upload_and_a_failing_batch_report_why() {
    let srv = LfsServer::start();
    srv.state.lock().unwrap().refuse_uploads = true;
    let tmp = tempdir().unwrap();
    let data = b"nope".to_vec();
    fs::write(tmp.path().join(sha256_hex(&data)), &data).unwrap();
    let mut c = client(&srv.url("/lfs"), "", &[], tmp.path());
    let err = c
        .upload(&[object(&data)], &|o| {
            fs::File::open(tmp.path().join(&o.oid))
        })
        .unwrap_err()
        .to_string();
    assert!(err.contains("403") && err.contains("read only"), "{err}");

    srv.state.lock().unwrap().batch_status = Some(500);
    let err = c
        .upload(&[object(&data)], &|_| unreachable!())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("500") && err.contains("batch refused"),
        "{err}"
    );
}

#[cfg(unix)]
mod ssh_endpoint {
    use super::*;
    use pyn_gittransport::lfs_ssh::resolve;

    use pyn_testkit::script;

    /// An ssh client that logs the remote command and answers `git-lfs-authenticate` with `answer` (or fails when empty).
    fn shim(dir: &Path, answer: &str) -> String {
        let log = dir.join("auth.log");
        let body = format!(
            "for a; do cmd=\"$a\"; done\nprintf '%s\\n' \"$cmd\" >> '{}'\n{}",
            log.display(),
            if answer.is_empty() {
                "echo denied >&2; exit 1".to_owned()
            } else {
                format!("printf '%s' '{answer}'")
            }
        );
        let path = dir.join("ssh-lfs");
        script::write_script(&path, &body);
        path.to_str().unwrap().to_owned()
    }

    fn commands(dir: &Path) -> Vec<String> {
        fs::read_to_string(dir.join("auth.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn resolved_client(
        tmp: &Path,
        shim: &str,
        url: &str,
        push: bool,
    ) -> (Client, pyn_gittransport::lfs_ssh::Resolved) {
        let env = env(tmp).with("GIT_SSH_COMMAND", shim);
        let cfg = Config::parse(b"").unwrap();
        let op = if push { "upload" } else { "download" };
        let r = resolve(&cfg, &env, Some("origin"), Some(url), push, op).unwrap();
        let c = Client::new(r.base.clone(), &cfg, &env, Box::new(Answers(vec![]))).unwrap();
        (c, r)
    }

    #[test]
    fn the_granted_href_and_headers_reach_the_server() {
        let srv = LfsServer::start();
        let content = vec![5u8; 3000];
        let want = object(&content);
        srv.put(&content);
        let tmp = tempdir().unwrap();
        let answer = format!(
            r#"{{"href":"{}","header":{{"Authorization":"Bearer granted"}},"expires_in":3600}}"#,
            srv.url("/org/repo.git/info/lfs")
        );
        let shim = shim(tmp.path(), &answer);
        let env = env(tmp.path()).with("GIT_SSH_COMMAND", &shim);
        let cfg = Config::parse(b"").unwrap();
        let r = resolve(
            &cfg,
            &env,
            Some("origin"),
            Some("git@host.example:org/repo.git"),
            false,
            "download",
        )
        .unwrap();
        assert_eq!(
            commands(tmp.path()),
            ["git-lfs-authenticate 'org/repo.git' download"]
        );
        let mut c = Client::from_resolved(r, &cfg, &env, Box::new(Answers(vec![]))).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        c.download(
            std::slice::from_ref(&want),
            &tmp.path().join("tmp"),
            &mut install_to(&out),
        )
        .unwrap();
        assert_eq!(fs::read(out.join(&want.oid)).unwrap(), content);
        let seen = srv.state.lock().unwrap().auth_seen.clone();
        assert!(
            seen.len() >= 2 && seen.iter().all(|a| a == "Bearer granted"),
            "{seen:?}"
        );
        assert_eq!(commands(tmp.path()).len(), 1);
    }

    #[test]
    fn lapsed_headers_are_asked_for_again() {
        let srv = LfsServer::start();
        let content = vec![6u8; 100];
        let want = object(&content);
        srv.put(&content);
        let tmp = tempdir().unwrap();
        let answer = format!(
            r#"{{"href":"{}","header":{{"Authorization":"Bearer short"}},"expires_at":"2000-01-01T00:00:00Z"}}"#,
            srv.url("/r.git/info/lfs")
        );
        let shim = shim(tmp.path(), &answer);
        let env = env(tmp.path()).with("GIT_SSH_COMMAND", &shim);
        let cfg = Config::parse(b"").unwrap();
        let r = resolve(
            &cfg,
            &env,
            Some("origin"),
            Some("ssh://git@host.example/org/repo.git"),
            false,
            "download",
        )
        .unwrap();
        let mut c = Client::from_resolved(r, &cfg, &env, Box::new(Answers(vec![]))).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        c.download(
            std::slice::from_ref(&want),
            &tmp.path().join("tmp"),
            &mut install_to(&out),
        )
        .unwrap();
        assert!(
            commands(tmp.path()).len() >= 3,
            "{:?}",
            commands(tmp.path())
        );
    }

    #[test]
    fn a_remote_that_cannot_authenticate_falls_back_to_https() {
        let tmp = tempdir().unwrap();
        let shim = shim(tmp.path(), "");
        let (_, r) = resolved_client(tmp.path(), &shim, "git@host.example:org/repo", true);
        assert_eq!(
            r.base.as_str(),
            "https://host.example/org/repo.git/info/lfs"
        );
        assert!(r.grant.is_none());
        assert_eq!(
            commands(tmp.path()),
            ["git-lfs-authenticate 'org/repo' upload"]
        );
    }
}

fn tus_upload_fixture(dir: &Path, size: usize) -> (Vec<u8>, Object) {
    let data: Vec<u8> = (0..size).map(|i| (i * 13 % 251) as u8).collect();
    fs::write(dir.join(sha256_hex(&data)), &data).unwrap();
    let object = object(&data);
    (data, object)
}

fn upload_one(c: &mut Client, dir: &Path, o: &Object) -> pyn_gittransport::Result<usize> {
    c.upload(std::slice::from_ref(o), &|o| {
        fs::File::open(dir.join(&o.oid))
    })
}

#[test]
fn a_server_that_offers_tus_gets_a_resumable_upload() {
    let srv = LfsServer::start();
    srv.state.lock().unwrap().tus = true;
    let dir = tempdir().unwrap();
    let (data, o) = tus_upload_fixture(dir.path(), 70_000);
    let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
    assert_eq!(upload_one(&mut c, dir.path(), &o).unwrap(), 1);
    assert_eq!(srv.has(&o.oid).unwrap(), data);
    assert_eq!(
        srv.state.lock().unwrap().offered,
        [["tus".to_string(), "basic".to_string()]]
    );
    let log = srv.log();
    assert_eq!(log.len(), 5, "{log:?}");
    assert!(
        log[1].starts_with("HEAD ") && log[1].ends_with("/tus"),
        "{log:?}"
    );
    assert!(log[2].starts_with("POST "), "{log:?}");
    assert!(log[3].starts_with("PATCH "), "{log:?}");
    assert!(log[4].starts_with("POST /lfs/objects/verify"), "{log:?}");
    assert_eq!(srv.count("PUT"), 0);
}

#[test]
fn an_interrupted_tus_upload_continues_from_the_servers_offset() {
    let srv = LfsServer::start();
    let dir = tempdir().unwrap();
    let (data, o) = tus_upload_fixture(dir.path(), 50_000);
    {
        let mut st = srv.state.lock().unwrap();
        st.tus = true;
        st.partial.insert(o.oid.clone(), data[..20_000].to_vec());
        st.tus_lengths.insert(o.oid.clone(), data.len());
    }
    let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
    assert_eq!(upload_one(&mut c, dir.path(), &o).unwrap(), 1);
    assert_eq!(srv.has(&o.oid).unwrap(), data);
    assert_eq!(
        srv.count("POST /lfs/objects/"),
        2,
        "a batch and a verify, no creation"
    );
    assert_eq!(srv.count("PATCH"), 1);
}

#[test]
fn a_server_that_accepts_part_of_a_patch_is_asked_again_from_its_new_offset() {
    let srv = LfsServer::start();
    let dir = tempdir().unwrap();
    let (data, o) = tus_upload_fixture(dir.path(), 25_000);
    {
        let mut st = srv.state.lock().unwrap();
        st.tus = true;
        st.tus_accept_limit = Some(10_000);
    }
    let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
    assert_eq!(upload_one(&mut c, dir.path(), &o).unwrap(), 1);
    assert_eq!(srv.has(&o.oid).unwrap(), data);
    assert_eq!(srv.count("PATCH"), 3);
    assert_eq!(srv.count("HEAD"), 3);
}

#[test]
fn a_refused_tus_upload_is_reported_and_basic_is_used_when_tus_is_off() {
    let srv = LfsServer::start();
    let dir = tempdir().unwrap();
    let (data, o) = tus_upload_fixture(dir.path(), 4_000);
    srv.state.lock().unwrap().tus = true;
    let mut corrupt = data.clone();
    corrupt[0] ^= 1;
    fs::write(dir.path().join(&o.oid), &corrupt).unwrap();
    let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
    let err = upload_one(&mut c, dir.path(), &o).unwrap_err().to_string();
    assert!(
        err.contains("422") && err.contains("digest mismatch"),
        "{err}"
    );
    assert!(srv.has(&o.oid).is_none());

    let srv = LfsServer::start();
    srv.state.lock().unwrap().tus = true;
    fs::write(dir.path().join(&o.oid), &data).unwrap();
    let mut c = client(
        &srv.url("/lfs"),
        "[lfs]\n\ttustransfers = false\n",
        &[],
        dir.path(),
    );
    assert_eq!(upload_one(&mut c, dir.path(), &o).unwrap(), 1);
    assert_eq!(srv.state.lock().unwrap().offered, [["basic".to_string()]]);
    assert_eq!(srv.count("PUT"), 1);
    assert_eq!(srv.count("PATCH"), 0);
}

#[test]
fn an_object_over_the_part_size_goes_up_in_parts_without_asking_between_them() {
    let srv = LfsServer::start();
    srv.state.lock().unwrap().tus = true;
    let dir = tempdir().unwrap();
    let (data, o) = tus_upload_fixture(dir.path(), 95_000);
    let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
    c.limit_part_size(10_000);
    assert_eq!(upload_one(&mut c, dir.path(), &o).unwrap(), 1);
    assert_eq!(srv.has(&o.oid).unwrap(), data);
    let mut parts = vec![10_000; 9];
    parts.push(5_000);
    assert_eq!(srv.state.lock().unwrap().patched, parts);
    assert_eq!(srv.count("HEAD"), 1);
}

#[test]
fn an_empty_object_is_completed_by_one_empty_patch() {
    let srv = LfsServer::start();
    srv.state.lock().unwrap().tus = true;
    let dir = tempdir().unwrap();
    let (data, o) = tus_upload_fixture(dir.path(), 0);
    let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
    c.limit_part_size(10_000);
    assert_eq!(upload_one(&mut c, dir.path(), &o).unwrap(), 1);
    assert_eq!(srv.has(&o.oid).unwrap(), data);
    assert_eq!(srv.state.lock().unwrap().patched, [0]);
}

#[test]
fn parts_that_arrive_renew_the_attempts() {
    let srv = LfsServer::start();
    srv.state.lock().unwrap().tus = true;
    let dir = tempdir().unwrap();
    let (data, o) = tus_upload_fixture(dir.path(), 60_000);
    let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
    c.limit_part_size(10_000);
    let opened = AtomicUsize::new(0);
    let sent = c
        .upload(std::slice::from_ref(&o), &|o| {
            // Every part fails once before it is sent: more failures than one upload has attempts.
            if opened.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                return Err(std::io::Error::other("cut off"));
            }
            fs::File::open(dir.path().join(&o.oid))
        })
        .unwrap();
    assert_eq!(sent, 1);
    assert_eq!(srv.has(&o.oid).unwrap(), data);
    assert_eq!(srv.state.lock().unwrap().patched, [10_000; 6]);
}

#[test]
fn a_server_that_never_gets_further_ends_the_upload() {
    let dir = tempdir().unwrap();
    let (_, o) = tus_upload_fixture(dir.path(), 25_000);
    let run = |set: fn(&mut common::lfssrv::Inner)| {
        let srv = LfsServer::start();
        {
            let mut st = srv.state.lock().unwrap();
            st.tus = true;
            set(&mut st);
        }
        let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
        c.limit_part_size(10_000);
        let err = upload_one(&mut c, dir.path(), &o).unwrap_err().to_string();
        assert!(err.contains("could not be completed"), "{err}");
        srv.count("PATCH")
    };
    assert_eq!(run(|st| st.tus_accept_limit = Some(0)), 4);
    // Each part it confirms is gone when the next one comes.
    assert_eq!(run(|st| st.tus_forgets = true), 8);
    // The first short acceptance looks like progress; the same one again does not.
    let short = run(|st| {
        st.tus_forgets = true;
        st.tus_accept_limit = Some(5_000);
    });
    assert_eq!(short, 5);
}

#[test]
fn a_413_for_an_uploads_bytes_says_whether_the_server_answered() {
    let page = "<html>413 Request Entity Too Large</html>";
    let json = r#"{"message":"over the limit"}"#;
    let dir = tempdir().unwrap();
    let (_, o) = tus_upload_fixture(dir.path(), 25_000);
    for (tus, answer, server) in [
        (true, (true, ""), Some("413 Payload Too Large")),
        (true, (true, json), Some("over the limit")),
        (true, (false, page), None),
        (false, (false, json), Some("over the limit")),
        (false, (false, page), None),
    ] {
        let srv = LfsServer::start();
        {
            let mut st = srv.state.lock().unwrap();
            st.tus = tus;
            st.too_large = Some(answer);
        }
        let mut c = client(&srv.url("/lfs"), "", &[], dir.path());
        c.limit_part_size(10_000);
        let Err(Error::LfsTooLarge(e)) = upload_one(&mut c, dir.path(), &o) else {
            panic!("no 413 for {answer:?}");
        };
        assert_eq!(e.server.as_deref(), server, "{answer:?}");
        assert_eq!(
            (e.oid, e.sent, e.whole, e.more),
            (o.oid.clone(), if tus { 10_000 } else { 25_000 }, !tus, 0)
        );
    }
}

fn many(n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| format!("object number {i}\n").repeat(50).into_bytes())
        .collect()
}

fn config_for(n: &str) -> String {
    format!("[lfs]\n\tconcurrenttransfers = {n}\n")
}

/// Downloads `contents`, with the server failing those at the `fail` positions, and returns the error text, the installed ids and
/// the most transfers the server saw at once.
fn download_all(
    contents: &[Vec<u8>],
    setting: &str,
    fail: &[usize],
) -> (String, Vec<String>, usize) {
    let srv = LfsServer::start();
    let ids: Vec<String> = contents.iter().map(|c| srv.put(c)).collect();
    {
        let mut st = srv.state.lock().unwrap();
        st.object_delay_ms = 150;
        st.fail_objects = fail.iter().map(|i| ids[*i].clone()).collect();
    }
    let home = tempdir().unwrap();
    let out = tempdir().unwrap();
    let mut c = client(&srv.url("/lfs"), &config_for(setting), &[], home.path());
    let objects: Vec<Object> = contents.iter().map(|c| object(c)).collect();
    let err = c
        .download(
            &objects,
            &out.path().join("tmp"),
            &mut install_to(out.path()),
        )
        .err()
        .map(|e| e.to_string().replace(&srv.addr.to_string(), "ADDR"))
        .unwrap_or_default();
    let mut got: Vec<String> = fs::read_dir(out.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.len() == 64)
        .collect();
    got.sort();
    let peak = srv.state.lock().unwrap().max_in_flight;
    (err, got, peak)
}

#[test]
fn downloads_overlap_with_concurrent_transfers_and_match_a_sequential_run() {
    let contents = many(12);
    let (err1, got1, peak1) = download_all(&contents, "1", &[]);
    let (err4, got4, peak4) = download_all(&contents, "4", &[]);
    assert_eq!((err1.as_str(), err4.as_str()), ("", ""));
    assert_eq!(got1.len(), 12);
    assert_eq!(got1, got4);
    assert_eq!(peak1, 1);
    assert!((2..=4).contains(&peak4), "{peak4}");
}

#[test]
fn a_failing_download_is_reported_the_same_at_any_concurrency() {
    let contents = many(10);
    let (err1, got1, _) = download_all(&contents, "1", &[2, 7]);
    let (err8, got8, _) = download_all(&contents, "8", &[2, 7]);
    assert!(
        err1.contains("500") && err1.contains("(and 1 more failed)"),
        "{err1}"
    );
    assert_eq!(err1, err8, "the first failure in object order is named");
    assert_eq!(got1.len(), 8);
    assert_eq!(got1, got8);
}

#[test]
fn uploads_overlap_and_report_failures_in_object_order() {
    for setting in ["1", "6"] {
        let srv = LfsServer::start();
        let contents = many(9);
        let dir = tempdir().unwrap();
        for c in &contents {
            fs::write(dir.path().join(sha256_hex(c)), c).unwrap();
        }
        let bad = sha256_hex(&contents[4]);
        {
            let mut st = srv.state.lock().unwrap();
            st.object_delay_ms = 150;
            st.fail_objects = vec![bad.clone()];
        }
        let home = tempdir().unwrap();
        let mut c = client(&srv.url("/lfs"), &config_for(setting), &[], home.path());
        let objects: Vec<Object> = contents.iter().map(|c| object(c)).collect();
        let err = c
            .upload(&objects, &|o| fs::File::open(dir.path().join(&o.oid)))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(&bad) && err.contains("500"),
            "{setting}: {err}"
        );
        for (i, content) in contents.iter().enumerate() {
            assert_eq!(srv.has(&sha256_hex(content)).is_some(), i != 4, "{setting}");
        }
        let peak = srv.state.lock().unwrap().max_in_flight;
        assert_eq!(peak > 1, setting != "1", "{setting}: {peak}");
        assert_eq!(srv.count("POST /lfs/objects/verify"), 8);
    }
}

#[test]
fn credentials_are_asked_once_for_concurrent_transfers() {
    let srv = LfsServer::start();
    srv.require("ann", "pw");
    let contents = many(8);
    for c in &contents {
        srv.put(c);
    }
    srv.state.lock().unwrap().object_delay_ms = 100;
    let home = tempdir().unwrap();
    let out = tempdir().unwrap();
    let mut c = client(
        &srv.url("/lfs"),
        &config_for("8"),
        &["ann", "pw"],
        home.path(),
    );
    let objects: Vec<Object> = contents.iter().map(|c| object(c)).collect();
    c.download(
        &objects,
        &out.path().join("tmp"),
        &mut install_to(out.path()),
    )
    .unwrap();
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 9);
}

#[test]
fn the_concurrency_setting_must_be_a_positive_integer() {
    let home = tempdir().unwrap();
    for bad in ["0", "-3", "many", "", "2.5"] {
        let err = Client::new(
            Url::parse("http://127.0.0.1:1/lfs").unwrap(),
            &Config::parse(config_for(bad).as_bytes()).unwrap(),
            &env(home.path()),
            Box::new(Answers(vec![])),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("lfs.concurrenttransfers"), "{bad}: {err}");
    }
}

#[test]
fn no_proxy_hosts_are_excepted_from_the_configured_proxy() {
    let content = b"direct";
    for (no_proxy, reached) in [("127.0.0.1", true), ("other.example", false)] {
        let srv = LfsServer::start();
        srv.put(content);
        let tmp = tempdir().unwrap();
        let mut c = Client::new(
            Url::parse(&srv.url("/lfs")).unwrap(),
            &Config::parse(b"[http]\n\tproxy = http://127.0.0.1:1\n").unwrap(),
            &env(tmp.path()).with("NO_PROXY", no_proxy),
            Box::new(Answers(vec![])),
        )
        .unwrap();
        let result = c.download(&[object(content)], &tmp.path().join("tmp"), &mut |_, _| {
            Ok(())
        });
        assert_eq!(result.is_ok(), reached, "{no_proxy}: {result:?}");
        assert_eq!(!srv.log().is_empty(), reached, "{no_proxy}");
    }
}

/// Answers one request per reply, in order, and hands on each request's head.
fn scripted(listener: TcpListener, replies: Vec<String>, seen: Sender<String>) {
    std::thread::spawn(move || {
        for reply in replies {
            let mut stream = listener.accept().unwrap().0;
            let mut head = Vec::new();
            let mut byte = [0u8];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .map_or(0, |n| n.parse().unwrap());
            std::io::copy(&mut (&stream).take(length), &mut std::io::sink()).unwrap();
            seen.send(head).unwrap();
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });
}

#[test]
fn an_lfs_server_is_sent_no_operation_id_nor_is_the_host_it_redirects_to() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", server.local_addr().unwrap().port());
    let elsewhere = format!("http://localhost:{}/x", other.local_addr().unwrap().port());
    let content = b"content";
    let wanted = object(content);
    let batch = format!(
        r#"{{"objects":[{{"oid":"{}","size":{},"actions":{{"download":{{"href":"{base}/obj"}}}}}}]}}"#,
        wanted.oid, wanted.size
    );
    let ok = |body: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let redirect = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {elsewhere}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let (tx, seen) = std::sync::mpsc::channel();
    scripted(server, vec![ok(&batch), redirect], tx.clone());
    scripted(other, vec![ok("content")], tx);

    let home = tempdir().unwrap();
    client(&format!("{base}/info/lfs"), "", &[], home.path())
        .download(
            std::slice::from_ref(&wanted),
            &home.path().join("tmp"),
            &mut install_to(home.path()),
        )
        .unwrap();
    let requests: Vec<String> = seen.iter().collect();
    assert_eq!(requests.len(), 3);
    for head in requests {
        assert!(!head.contains("x-operation-id"), "{head}");
    }
}
