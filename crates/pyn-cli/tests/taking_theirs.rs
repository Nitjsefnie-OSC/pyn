//! Taking the server's side of an exclusive file in a pull needs no lock; pushing a commit that changed the file before
//! does (issue #1679).

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, REPO, start};

const HERO: &str = "art/hero.png";
const SKY: &str = "art/sky.png";

fn rules(limit: u32) -> String {
    format!(
        "[meta]\ndefault = \"shared\"\nmax_locks_per_user = {limit}\n[exclusive]\npaths = [\"art/\"]\n"
    )
}

fn clone(env: &Env, name: &str, user: &str) -> PathBuf {
    let ws = env.dir(name);
    env.ok(
        &env.dir("home"),
        user,
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn write(ws: &Path, path: &str, text: &str) {
    let file = ws.join(path);
    if file.exists() {
        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&file, perms).unwrap();
    }
    std::fs::write(file, text).unwrap();
}

fn published(env: &Env, name: &str) -> PathBuf {
    clone(env, name, "alice")
}

/// Bob holds the lock on the sky, all that a limit of 1 allows, with his edit of the hero, or its deletion, committed
/// without one; alice then publishes her own hero. Returns bob's workspace.
fn hero_changed_by_both(limit: u32, deleted: bool) -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", ".pyn/pyn.toml", &rules(limit), None);
    env.seed("alice", HERO, "hero one", None);
    env.seed("alice", SKY, "sky one", None);
    let bob = clone(&env, "bob", "bob");
    if deleted {
        env.ok(&bob, "bob", &["lock", HERO]);
        env.ok(&bob, "bob", &["rm", HERO]);
        env.ok(&bob, "bob", &["commit", "-m", "bob drops the hero"]);
        env.ok(&bob, "bob", &["unlock", HERO]);
    } else {
        env.ok(&bob, "bob", &["edit", HERO]);
        write(&bob, HERO, "hero bob");
        env.ok(&bob, "bob", &["commit", "-a", "-m", "bob's hero"]);
    }
    env.ok(&bob, "bob", &["lock", SKY]);
    write(&bob, SKY, "sky bob");
    env.ok(&bob, "bob", &["commit", "-a", "-m", "bob's sky"]);

    let alice = clone(&env, "alice", "alice");
    env.ok(&alice, "alice", &["lock", HERO]);
    write(&alice, HERO, "hero alice");
    env.ok(&alice, "alice", &["commit", "-a", "-m", "alice's hero"]);
    env.ok(&alice, "alice", &["push"]);
    (env, bob)
}

fn hero_changed_on_both_sides() -> (Env, PathBuf) {
    hero_changed_by_both(1, false)
}

#[test]
fn taking_the_servers_hero_in_a_rebase_needs_no_lock_and_makes_no_revision() {
    let (env, bob) = hero_changed_on_both_sides();
    let err = env.fails(&bob, "bob", &["pull", "--rebase"]);
    assert!(err.contains("CONFLICT") && err.contains(HERO), "{err}");

    // In a rebase the server's side is "ours".
    env.ok(&bob, "bob", &["checkout", "--ours", "--", HERO]);
    env.ok(&bob, "bob", &["add", HERO]);
    let out = env.ok(&bob, "bob", &["pull", "--continue"]);
    assert!(!out.contains("lock"), "{out}");
    assert_eq!(
        std::fs::read_to_string(bob.join(HERO)).unwrap(),
        "hero alice"
    );

    env.ok(&bob, "bob", &["push"]);
    let seen = published(&env, "seen");
    assert_eq!(
        std::fs::read_to_string(seen.join(HERO)).unwrap(),
        "hero alice"
    );
    assert_eq!(std::fs::read_to_string(seen.join(SKY)).unwrap(), "sky bob");
    let history = env.ok(&seen, "alice", &["log"]);
    assert!(
        history.contains("alice's hero")
            && history.contains("bob's sky")
            && !history.contains("bob's hero"),
        "{history}"
    );
}

#[test]
fn keeping_my_own_hero_still_needs_the_lock() {
    let (env, bob) = hero_changed_on_both_sides();
    env.fails(&bob, "bob", &["pull", "--rebase"]);
    write(&bob, HERO, "hero bob and alice");
    env.ok(&bob, "bob", &["add", HERO]);
    let err = env.fails(&bob, "bob", &["pull", "--continue"]);
    assert!(err.contains(&format!("pyn lock {HERO}")), "{err}");
}

/// Bob pulls alice's hero over his own commit of it, takes hers and concludes the merge, all without the hero's lock.
fn took_alices_hero(limit: u32, deleted: bool) -> (Env, PathBuf) {
    let (env, bob) = hero_changed_by_both(limit, deleted);
    let err = env.fails(&bob, "bob", &["pull"]);
    assert!(err.contains("CONFLICT") && err.contains(HERO), "{err}");
    env.ok(&bob, "bob", &["checkout", "--theirs", "--", HERO]);
    env.ok(&bob, "bob", &["add", HERO]);
    env.ok(&bob, "bob", &["commit", "-m", "Merge, keep alice's hero"]);
    assert_eq!(read(&bob, HERO), "hero alice");
    (env, bob)
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

/// The workspace records the hero at `revision`, the one the branch points at.
fn assert_recorded_at(ws: &Path, revision: u64) {
    let state = std::fs::read_to_string(ws.join(".pyn/local_only/state/files.toml")).unwrap();
    let hero = state.split("[files.").find(|t| t.contains(HERO)).unwrap();
    assert!(hero.contains(&format!("revision = {revision}")), "{state}");
}

#[test]
fn a_push_of_an_own_edit_the_merge_dropped_is_refused_and_the_named_way_out_needs_no_lock() {
    let (env, bob) = took_alices_hero(1, false);
    let err = env.fails(&bob, "bob", &["push"]);
    assert!(
        err.contains("lock required")
            && err.contains(&format!("An earlier local commit still changes {HERO}"))
            && err.contains("`pyn reset --soft origin/main`")
            && err.contains("`pyn commit`")
            && !err.contains("pyn lock <path>")
            && !err.contains("lock limit"),
        "{err}"
    );

    // The way out, with the one lock bob's limit allows still on the sky.
    write(&bob, "notes.txt", "not added yet");
    env.ok(&bob, "bob", &["reset", "--soft", "origin/main"]);
    assert_eq!(read(&bob, SKY), "sky bob");
    assert_eq!(read(&bob, HERO), "hero alice");
    env.ok(&bob, "bob", &["commit", "-m", "bob's sky"]);
    env.ok(&bob, "bob", &["push"]);
    assert_eq!(read(&bob, "notes.txt"), "not added yet");
    assert_recorded_at(&bob, 2);
    let seen = published(&env, "seen");
    assert_eq!(read(&seen, HERO), "hero alice");
    assert_eq!(read(&seen, SKY), "sky bob");
    let history = env.ok(&seen, "alice", &["log", HERO]);
    assert!(
        !history.contains("bob's hero") && !history.contains("r3"),
        "{history}"
    );
}

#[test]
fn a_dropped_edit_with_no_record_gets_the_same_way_out() {
    let (env, bob) = took_alices_hero(1, false);
    let file = bob.join(".pyn/local_only/state/edit_bases.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    let (before, rest) = text.split_once(&format!("[files.\"{HERO}\"]")).unwrap();
    let after = rest.find("\n[").map_or("", |at| &rest[at..]);
    std::fs::write(&file, format!("{before}{after}")).unwrap();
    let err = env.fails(&bob, "bob", &["push"]);
    assert!(err.contains("`pyn reset --soft origin/main`"), "{err}");
}

#[test]
fn the_way_out_also_works_when_nothing_else_is_left_to_push() {
    let (env, bob) = took_alices_hero(1, false);
    env.ok(&bob, "bob", &["reset", "--soft", "origin/main"]);
    env.ok(&bob, "bob", &["restore", "--staged", SKY]);
    env.ok(&bob, "bob", &["checkout", "--yes", "--", SKY]);
    let out = env.ok(&bob, "bob", &["push"]);
    assert!(out.contains("Everything up-to-date"), "{out}");
    assert_eq!(read(&bob, HERO), "hero alice");
}

#[test]
fn under_the_lock_the_dropped_change_and_the_choice_of_the_servers_file_are_pushed() {
    for deleted in [false, true] {
        let (env, bob) = took_alices_hero(2, deleted);
        env.ok(&bob, "bob", &["lock", HERO]);
        env.ok(&bob, "bob", &["push"]);
        // Bob's change is revision 3, and the merge that takes alice's content again is 4.
        assert_recorded_at(&bob, 4);
        assert_eq!(read(&bob, HERO), "hero alice");
        let out = env.ok(&bob, "bob", &["status"]);
        assert!(!out.contains(HERO), "{out}");
        let out = env.ok(&bob, "bob", &["update"]);
        assert!(!out.contains("skipped"), "{out}");
        let seen = published(&env, "seen");
        assert_eq!(read(&seen, HERO), "hero alice");

        // The next edit is one of that revision.
        env.ok(&bob, "bob", &["lock", HERO]);
        write(&bob, HERO, "hero bob again");
        env.ok(&bob, "bob", &["commit", "-a", "-m", "again"]);
        env.ok(&bob, "bob", &["push"]);
        assert_eq!(read(&published(&env, "last"), HERO), "hero bob again");
    }
}

#[test]
fn an_edit_after_taking_the_servers_hero_is_one_of_the_servers_revision() {
    let (env, bob) = took_alices_hero(2, false);
    env.ok(&bob, "bob", &["lock", HERO]);
    write(&bob, HERO, "hero bob again");
    env.ok(&bob, "bob", &["commit", "-a", "-m", "again"]);
    env.ok(&bob, "bob", &["push"]);
    assert_eq!(read(&published(&env, "seen"), HERO), "hero bob again");
}

/// The server's branch `feature` has a hero of its own (revision 2), and main has alice's (revision 3).
fn hero_on_two_server_branches() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", ".pyn/pyn.toml", &rules(2), None);
    env.seed("alice", HERO, "hero one", None);
    let bob = clone(&env, "bob", "bob");
    env.ok(&bob, "bob", &["switch", "-c", "feature"]);
    env.ok(&bob, "bob", &["lock", HERO]);
    write(&bob, HERO, "hero feature");
    env.ok(&bob, "bob", &["commit", "-a", "-m", "feature's hero"]);
    env.ok(&bob, "bob", &["push", "-u", "origin", "feature"]);
    env.ok(&bob, "bob", &["switch", "main"]);
    let alice = clone(&env, "alice", "alice");
    env.ok(&alice, "alice", &["lock", HERO]);
    write(&alice, HERO, "hero alice");
    env.ok(&alice, "alice", &["commit", "-a", "-m", "alice's hero"]);
    env.ok(&alice, "alice", &["push"]);
    (env, bob)
}

#[test]
fn choosing_between_two_versions_of_the_server_needs_the_lock_to_conclude() {
    let (env, bob) = hero_on_two_server_branches();
    env.ok(&bob, "bob", &["pull"]);
    let out = env.run(&bob, "bob", &["merge", "origin/feature"]);
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert!(
        !out.status.success() && said.contains("CONFLICT") && said.contains(HERO),
        "{said}"
    );
    env.ok(&bob, "bob", &["checkout", "--ours", "--", HERO]);
    env.ok(&bob, "bob", &["add", HERO]);
    let err = env.fails(&bob, "bob", &["commit", "-m", "merge feature"]);
    assert!(err.contains(&format!("pyn lock {HERO}")), "{err}");
    env.ok(&bob, "bob", &["lock", HERO]);
    env.ok(&bob, "bob", &["commit", "-m", "merge feature"]);
    env.ok(&bob, "bob", &["push"]);
    assert_eq!(read(&published(&env, "seen"), HERO), "hero alice");
}

#[test]
fn the_way_out_is_the_lock_when_a_soft_reset_would_drop_the_merge_of_a_server_branch() {
    let (env, bob) = took_alices_hero(2, false);
    let alice = env.dir("alice");
    env.ok(&alice, "alice", &["switch", "-c", "side"]);
    write(&alice, "notes.txt", "side notes");
    env.ok(&alice, "alice", &["commit", "-a", "-u", "-m", "side notes"]);
    env.ok(&alice, "alice", &["push", "-u", "origin", "side"]);
    env.ok(&bob, "bob", &["fetch"]);
    env.ok(&bob, "bob", &["merge", "origin/side", "-m", "merge side"]);

    let err = env.fails(&bob, "bob", &["push"]);
    assert!(
        err.contains(&format!("An earlier local commit still changes {HERO}"))
            && err.contains("pyn lock <path>")
            && !err.contains("reset"),
        "{err}"
    );
    env.ok(&bob, "bob", &["lock", HERO]);
    env.ok(&bob, "bob", &["push"]);
    let seen = published(&env, "seen");
    assert_eq!(read(&seen, HERO), "hero alice");
    assert_eq!(read(&seen, "notes.txt"), "side notes");
}

#[test]
fn a_branch_from_the_dropped_edit_merges_and_pushes_later_without_the_lock() {
    let (env, bob) = took_alices_hero(2, false);
    // topic starts at bob's own commits, below the merge.
    env.ok(&bob, "bob", &["branch", "topic", "main~1"]);
    env.ok(&bob, "bob", &["lock", HERO]);
    env.ok(&bob, "bob", &["push"]);
    env.ok(&bob, "bob", &["switch", "topic"]);
    write(&bob, "notes.txt", "topic notes");
    env.ok(&bob, "bob", &["commit", "-a", "-u", "-m", "topic notes"]);
    env.ok(&bob, "bob", &["switch", "main"]);
    env.ok(&bob, "bob", &["merge", "topic", "-m", "merge topic"]);
    env.ok(&bob, "bob", &["push"]);
    let seen = published(&env, "seen");
    assert_eq!(read(&seen, HERO), "hero alice");
    assert_eq!(read(&seen, "notes.txt"), "topic notes");
}
