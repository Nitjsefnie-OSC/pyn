#![cfg(target_os = "linux")]

use std::sync::Arc;

use pyn_postgres::PgMetadataStore;

/// The process's peak resident memory in KiB, from the last reset.
fn peak_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// Held per file, 1 MB on 10000 files would be 10 GB; held once the push stays far below this bound.
const BOUND_KIB: u64 = 384 * 1024;

const CHILD: &str = "PYN_MEMORY_BOUND_CHILD";

/// Runs the push in a process of its own, so what other tests hold does not count towards its peak.
#[test]
#[ignore = "needs PYN_DATABASE_URL"]
fn a_push_of_a_long_message_on_many_files_stays_within_a_memory_bound() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "memory_bound::the_push_peak",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(status.success(), "the push used more memory than its bound");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_push_peak() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    pyn_core::contract::a_long_message_on_a_commit_of_many_files_is_held_once(store).await;
    let peak = peak_kib();
    assert!(peak < BOUND_KIB, "the push peaked at {peak} KiB");
}
