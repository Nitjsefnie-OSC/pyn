//! Linked work trees of a pyn repository when something is in the way: work that would be lost, folders that are not what
//! the registry says, and commands that run at once.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use crate::work_trees::{Site, text};

fn local(tree: &Path) -> PathBuf {
    tree.join(".pyn/local_only")
}

/// Everything below `dir` but lock files and what is only remembered about the disk.
fn all(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name.starts_with("workspace.lock")
                || name == "case_insensitive"
                || name == "refs.lock"
                || name == "renaming.lock"
            {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                found.insert(path.clone(), Vec::new());
                folders.push(path);
            } else if meta.is_file() {
                found.insert(path.clone(), fs::read(&path).unwrap());
            } else {
                let to = fs::read_link(&path).unwrap();
                found.insert(path, to.to_string_lossy().into_owned().into_bytes());
            }
        }
    }
    found
}

/// The error text of a command that must fail and leave every file as it was.
fn refused(s: &Site, at: &Path, args: &[&str]) -> String {
    let before = all(&s.root);
    let err = s.fails(at, args);
    let after = all(&s.root);
    let differ: Vec<_> = before
        .iter()
        .filter(|(path, was)| after.get(*path) != Some(was))
        .map(|(path, _)| path)
        .chain(after.keys().filter(|path| !before.contains_key(*path)))
        .collect();
    assert!(differ.is_empty(), "{args:?} changed {differ:?}");
    err
}

/// Holds the workspace lock of `tree` as a running command does.
fn busy(tree: &Path) -> fs::File {
    let state = local(tree).join("state");
    let file = fs::File::create(state.join("workspace.lock")).unwrap();
    file.lock().unwrap();
    file
}

/// Runs two commands at once.
fn both(s: &Site, one: (&Path, &[&str]), two: (&Path, &[&str])) -> [Output; 2] {
    std::thread::scope(|scope| {
        let first = scope.spawn(|| s.run_with(one.0, &[], one.1));
        let second = scope.spawn(|| s.run_with(two.0, &[], two.1));
        [first.join().unwrap(), second.join().unwrap()]
    })
}

/// A second repository beside the first, with a commit of its own.
fn second(s: &Site) -> PathBuf {
    let n = s.root.join("n");
    fs::create_dir_all(&n).unwrap();
    s.ok(&n, &["init"]);
    s.ok(&n, &["config", "user.name", "Sol Reyes"]);
    s.ok(&n, &["config", "user.email", "sol@example.com"]);
    s.commit(&n, "n.txt", "n\n", "n");
    n
}

#[test]
fn remove_refuses_a_tree_that_holds_another_tree_or_repository() {
    let s = Site::new();
    let l = s.link("l");
    s.ok(&s.main, &["worktree", "add", "../l/inner"]);
    s.write(&l, "inner/p", "work\n");
    let err = refused(&s, &s.main, &["worktree", "remove", "../l"]);
    assert!(
        err.contains("--force") && err.contains("inner") && err.contains("first"),
        "{err}"
    );
    s.ok(&s.main, &["worktree", "remove", "-f", "../l/inner"]);

    // A git repository whose files no scan lists.
    fs::create_dir_all(l.join("vendored/.git/objects")).unwrap();
    let err = refused(&s, &s.main, &["worktree", "remove", "../l"]);
    assert!(err.contains("git repository"), "{err}");
    // As in git an ignored one is no reason.
    fs::create_dir_all(l.join(".pyn")).unwrap();
    s.commit(&l, ".pyn/ignore", "vendored\n", "ignore");
    s.ok(&s.main, &["worktree", "remove", "../l"]);
    assert!(!l.exists());
}

#[test]
fn a_folder_that_is_another_repositorys_tree_is_left_alone() {
    let s = Site::new();
    let l = s.link("l");
    let old = s.root.join("l-old");
    fs::rename(&l, &old).unwrap();
    let n = second(&s);
    s.ok(&n, &["worktree", "add", "../l"]);
    s.write(&l, "new.txt", "work\n");
    for args in [
        &["worktree", "remove", "../l"][..],
        &["worktree", "remove", "-f", "../l"],
        &["worktree", "remove", "-f", "-f", "../l"],
        &["worktree", "move", "../l", "../z"],
        &["worktree", "repair", "../l"],
        &["worktree", "repair"],
    ] {
        let err = refused(&s, &s.main, args);
        assert!(!err.is_empty(), "{args:?}");
    }
    // The branch is still that of the tree that was moved, and a rename takes that one along and not the other.
    assert!(
        refused(&s, &s.main, &["branch", "-D", "l"]).contains("used by worktree"),
        "the moved tree has it"
    );
    s.ok(&s.main, &["branch", "-m", "l", "l1"]);
    assert_eq!(s.branch(&l), "l");
    assert_eq!(s.branch(&old), "l1");
    assert_eq!(s.changed(&old), Vec::<String>::new());
    assert_eq!(s.subjects(&old, &[]), ["one"]);
    assert_eq!(s.changed(&l), ["new.txt"]);
    s.ok(&old, &["worktree", "repair"]);
    assert!(s.ok(&s.main, &["worktree", "list"]).contains("l-old"));
}

#[test]
fn a_missing_tree_is_dropped_and_one_without_its_pointer_is_not() {
    let s = Site::new();
    let l = s.link("l");
    fs::remove_file(local(&l).join("worktree")).unwrap();
    refused(&s, &s.main, &["worktree", "remove", "../l"]);
    refused(&s, &s.main, &["worktree", "remove", "-f", "../l"]);
    s.ok(&s.main, &["worktree", "repair"]);
    assert_eq!(s.branch(&l), "l");
    fs::remove_dir_all(&l).unwrap();
    s.ok(&s.main, &["worktree", "remove", "../l"]);
    assert!(!s.registry().exists());
}

#[test]
fn remove_and_move_wait_for_the_command_in_the_tree_and_keep_what_is_put_aside() {
    let s = Site::new();
    let l = s.link("l");
    let lock = busy(&l);
    for args in [
        &["worktree", "remove", "../l"][..],
        &["worktree", "remove", "-f", "../l"],
        &["worktree", "move", "../l", "../z"],
    ] {
        let err = refused(&s, &s.main, args);
        assert!(err.contains("busy"), "{err}");
    }
    drop(lock);
    let tip = s.head(&l);
    let aside = local(&l).join("state/autostash");
    fs::write(&aside, format!("{tip}\n")).unwrap();
    let err = refused(&s, &s.main, &["worktree", "remove", "../l"]);
    assert!(
        err.contains("put aside") && err.contains("rebase --quit"),
        "{err}"
    );
    fs::remove_file(&aside).unwrap();
    s.write(&l, "a.txt", "edit\n");
    let err = refused(&s, &s.main, &["worktree", "remove", "../l"]);
    assert!(
        err.contains("commit or stash") && err.contains("--force"),
        "{err}"
    );
    // A command may remove the tree it runs in.
    s.ok(&l, &["worktree", "remove", "-f", "."]);
    assert!(!l.exists());
}

#[test]
fn a_rename_goes_by_the_branch_a_tree_is_on_once_its_command_has_ended() {
    let s = Site::new();
    let l = s.link("l");
    s.ok(&s.main, &["branch", "other"]);
    let lock = busy(&l);
    let out = std::thread::scope(|scope| {
        let rename = scope.spawn(|| s.run_with(&s.main, &[], &["branch", "-m", "l", "l1"]));
        std::thread::sleep(Duration::from_millis(400));
        // What the end of a `switch other` writes.
        fs::write(local(&l).join("state/branch"), "other\n").unwrap();
        fs::write(s.registry().join("l/HEAD"), "ref: refs/heads/other\n").unwrap();
        drop(lock);
        rename.join().unwrap()
    });
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(s.branch(&l), "other");
    let head = fs::read_to_string(s.registry().join("l/HEAD")).unwrap();
    assert_eq!(head, "ref: refs/heads/other\n");
}

#[test]
fn a_killed_rename_takes_the_other_trees_along() {
    let s = Site::new();
    let l = s.link("l");
    let store = local(&s.main).join("store");
    let tip = fs::read_to_string(store.join("refs/heads/l")).unwrap();
    fs::create_dir_all(store.join("refs/renaming")).unwrap();
    fs::write(store.join("refs/renaming/l"), &tip).unwrap();
    fs::remove_file(store.join("refs/heads/l")).unwrap();
    fs::create_dir_all(store.join("refs/heads/l")).unwrap();
    fs::write(store.join("refs/heads/l/x"), &tip).unwrap();
    s.ok(&s.main, &["branch", "new"]);
    assert_eq!(s.branch(&l), "l/x");
    assert_eq!(s.changed(&l), Vec::<String>::new());
}

#[test]
fn a_commit_cannot_make_a_folder_pass_for_another_work_tree() {
    let s = Site::new();
    let l = s.link("l");
    s.ok(&s.main, &["switch", "-c", "planted"]);
    for (folder, named) in [
        ("sub", s.registry().join("l")),
        ("gone", s.registry().join("gone")),
        (
            "near",
            PathBuf::from("../../../.pyn/local_only/store/worktrees/l"),
        ),
    ] {
        let text = format!("gitdir: {}\n", named.display());
        s.write(
            &s.main,
            &format!("{folder}/.pyn/local_only/worktree"),
            &text,
        );
        s.write(&s.main, &format!("{folder}/file"), "x\n");
    }
    s.ok(&s.main, &["add", "."]);
    s.ok(&s.main, &["commit", "-m", "planted"]);
    s.ok(&s.main, &["switch", "main"]);
    assert!(!s.main.join("sub/file").exists());
    s.ok(&s.main, &["switch", "planted"]);
    s.write(&s.main, "sub/file", "edit\n");
    s.write(&s.main, "near/new", "n\n");
    assert_eq!(s.changed(&s.main), ["near/new", "sub/file"]);
    s.ok(&s.main, &["worktree", "add", "--detach", "../c", "planted"]);
    assert!(s.root.join("c/gone/file").exists());
    s.ok(&s.main, &["worktree", "remove", "../c"]);
    // And what is in the folder does not act as the tree the file names.
    s.run_with(&s.main.join("sub"), &[], &["switch", "-c", "stolen"]);
    s.run_with(&s.main.join("near"), &[], &["switch", "-c", "stolen"]);
    assert_eq!(s.branch(&l), "l");
    fs::remove_dir_all(&l).unwrap();
    s.run_with(&s.main.join("near"), &[], &["switch", "-c", "stolen"]);
    let head = fs::read_to_string(s.registry().join("l/HEAD")).unwrap();
    assert_eq!(head, "ref: refs/heads/l\n");
}

#[cfg(unix)]
#[test]
fn repair_writes_through_no_link() {
    use std::os::unix::fs::symlink;
    let s = Site::new();
    let l = s.link("l");
    let pointer = local(&l).join("worktree");
    let outside = s.root.join("outside");
    fs::write(&outside, "mine\n").unwrap();
    fs::remove_file(&pointer).unwrap();
    symlink(&outside, &pointer).unwrap();
    s.ok(&s.main, &["worktree", "repair"]);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "mine\n");
    assert!(fs::symlink_metadata(&pointer).unwrap().is_file());
    assert_eq!(s.branch(&l), "l");

    let elsewhere = s.root.join("elsewhere");
    fs::rename(l.join(".pyn"), &elsewhere).unwrap();
    symlink(&elsewhere, l.join(".pyn")).unwrap();
    fs::write(elsewhere.join("local_only/worktree"), "gitdir: /nowhere\n").unwrap();
    let err = refused(&s, &s.main, &["worktree", "repair"]);
    assert!(err.contains("symbolic link"), "{err}");
}

#[test]
fn repair_takes_no_tree_from_another_entry_or_for_a_copy() {
    let s = Site::new();
    let (l, z) = (s.link("l"), s.link("z"));
    fs::rename(&l, s.root.join("l-old")).unwrap();
    fs::rename(&z, &l).unwrap();
    let out = s.run_with(&s.main, &[], &["worktree", "repair", "../l"]);
    assert_eq!(out.status.code(), Some(1), "the entry `l` names that place");
    assert_eq!(s.branch(&l), "z");
    s.ok(&s.main, &["worktree", "repair", "../l-old"]);
    assert_eq!(s.branch(&s.root.join("l-old")), "l");
    assert_eq!(s.branch(&l), "z");

    let copy = s.root.join("copy");
    for (path, bytes) in all(&l) {
        let to = copy.join(path.strip_prefix(&l).unwrap());
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        match path.is_dir() {
            true => fs::create_dir_all(&to).unwrap(),
            false => fs::write(&to, bytes).unwrap(),
        }
    }
    assert!(s.fails(&copy, &["status"]).contains("copy"));
    refused(&s, &s.main, &["worktree", "repair", "../copy"]);
}

#[test]
fn trees_made_at_once_do_not_take_each_other_apart() {
    let s = Site::new();
    let from = s.link("from");
    for dir in ["p", "q"] {
        fs::create_dir_all(s.root.join(dir)).unwrap();
    }
    for n in 0..12 {
        // The same folder name in two places.
        let (one, two) = (format!("../p/w{n}"), format!("../q/w{n}"));
        let (b1, b2) = (format!("p{n}"), format!("q{n}"));
        let made = both(
            &s,
            (&s.main, &["worktree", "add", "-b", &b1, &one]),
            (&from, &["worktree", "add", "-b", &b2, &two]),
        );
        for (out, (path, name)) in made.iter().zip([(&one, &b1), (&two, &b2)]) {
            assert!(out.status.success(), "{}", text(&out.stderr));
            let tree = s.main.join(path);
            assert_eq!(&s.branch(&tree), name);
            assert_eq!(s.changed(&tree), Vec::<String>::new());
        }
        // The same place, listed on the way: one has it, whole.
        let path = format!("../same{n}");
        let (b1, b2) = (format!("r{n}"), format!("s{n}"));
        let (made, unlisted) = std::thread::scope(|scope| {
            let list = scope.spawn(|| {
                (0..4)
                    .map(|_| {
                        s.run_with(&from, &[], &["worktree", "list"])
                            .status
                            .success()
                    })
                    .filter(|ok| !ok)
                    .count()
            });
            let made = both(
                &s,
                (&s.main, &["worktree", "add", "-b", &b1, &path]),
                (&from, &["worktree", "add", "-b", &b2, &path]),
            );
            (made, list.join().unwrap())
        });
        assert_eq!(unlisted, 0);
        let won: Vec<&String> = made
            .iter()
            .zip([&b1, &b2])
            .filter(|(out, _)| out.status.success())
            .map(|(_, name)| name)
            .collect();
        assert!(won.len() <= 1, "both have the place");
        if let [name] = won.as_slice() {
            let tree = s.main.join(&path);
            assert_eq!(&&s.branch(&tree), name);
            assert_eq!(s.changed(&tree), Vec::<String>::new());
        }
    }
    let list = s.ok(&s.main, &["worktree", "list"]);
    assert!(
        !list.contains("locked") && !list.contains("prunable"),
        "{list}"
    );
}

#[test]
fn prune_leaves_a_tree_that_is_being_made() {
    let s = Site::new();
    let from = s.link("from");
    for n in 0..15 {
        let path = format!("../w{n}");
        let [made, pruned] = both(
            &s,
            (&s.main, &["worktree", "add", &path]),
            (&from, &["worktree", "prune"]),
        );
        assert!(made.status.success(), "{}", text(&made.stderr));
        assert!(pruned.status.success(), "{}", text(&pruned.stderr));
        assert_eq!(s.branch(&s.main.join(&path)), format!("w{n}"));
    }
    // What a killed `add` leaves is locked, as git leaves it.
    let half = s.registry().join("half");
    fs::create_dir_all(&half).unwrap();
    fs::write(half.join("locked"), "initializing\n").unwrap();
    s.ok(&s.main, &["worktree", "prune"]);
    assert!(half.exists());
}

#[test]
fn add_over_a_tree_that_is_gone_needs_force() {
    let s = Site::new();
    let l = s.link("l");
    fs::remove_dir_all(&l).unwrap();
    let err = refused(&s, &s.main, &["worktree", "add", "../l"]);
    assert!(
        err.contains("already registered") && err.contains("add -f"),
        "{err}"
    );
    refused(&s, &s.main, &["worktree", "add", "-b", "x", "../l"]);
    s.ok(&s.main, &["worktree", "add", "-f", "../l"]);
    assert_eq!(s.branch(&l), "l");
    assert_eq!(s.ok(&s.main, &["worktree", "list"]).lines().count(), 2);

    s.ok(&s.main, &["worktree", "lock", "../l"]);
    fs::remove_dir_all(&l).unwrap();
    for force in [
        &["worktree", "add", "../l"][..],
        &["worktree", "add", "-f", "../l"],
    ] {
        let err = refused(&s, &s.main, force);
        assert!(err.contains("locked") && err.contains("-f -f"), "{err}");
    }
    // One that fails keeps the entry it was to replace.
    let lock = local(&s.main).join("store/refs/heads/zz.lock");
    fs::write(&lock, "").unwrap();
    let args = ["worktree", "add", "-f", "-f", "-b", "zz", "../l"];
    refused(&s, &s.main, &args);
    fs::remove_file(&lock).unwrap();
    s.ok(&s.main, &["worktree", "add", "-f", "-f", "../l"]);
    assert_eq!(s.branch(&l), "l");
    assert!(!s.registry().join("l1").exists());
}

#[test]
fn an_add_that_fails_takes_back_what_it_made_and_no_more() {
    let s = Site::new();
    let lock = local(&s.main).join("store/refs/heads/zz.lock");
    fs::write(&lock, "").unwrap();
    fs::create_dir_all(s.root.join("empty")).unwrap();
    for path in ["../empty", "../p/q/new"] {
        let err = refused(&s, &s.main, &["worktree", "add", "-b", "zz", path]);
        assert!(err.contains("zz"), "{err}");
    }
    fs::remove_file(&lock).unwrap();
    let full = s.root.join("full");
    s.write(&full, "x", "y");
    let err = refused(&s, &s.main, &["worktree", "add", "../full"]);
    assert!(err.contains("empty folder"), "{err}");
    let err = refused(&s, &s.main, &["worktree", "add", "../again", "main"]);
    assert!(err.contains("add -f"), "{err}");
}

#[test]
fn a_tree_is_not_moved_into_pyns_own_folder_and_takes_the_trees_in_it_along() {
    let s = Site::new();
    let l = s.link("l");
    s.ok(&s.main, &["worktree", "add", "../l/inner"]);
    for dest in [
        ".pyn/local_only/state",
        ".pyn/local_only/new",
        "../l/.pyn/x",
    ] {
        let err = refused(&s, &s.main, &["worktree", "move", "../l/inner", dest]);
        assert!(err.contains("own folder"), "{err}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&s.main, s.root.join("via")).unwrap();
        let dest = "../via/.pyn/local_only/deep/new";
        for args in [
            ["worktree", "move", "../l", dest].as_slice(),
            &["worktree", "add", dest],
        ] {
            assert!(refused(&s, &s.main, args).contains("own folder"));
        }
    }
    s.ok(&s.main, &["worktree", "move", "../l", "../z"]);
    assert!(!l.exists());
    let list = s.ok(&s.main, &["worktree", "list"]);
    assert!(!list.contains("prunable"), "{list}");
    assert_eq!(s.branch(&s.root.join("z/inner")), "inner");
    s.ok(&s.main, &["worktree", "prune"]);
    s.ok(&s.main, &["worktree", "remove", "../z/inner"]);
    s.ok(&s.main, &["worktree", "remove", "../z"]);
}

#[test]
fn settings_written_from_two_trees_at_once_are_all_kept() {
    let s = Site::new();
    let l = s.link("l");
    let store = local(&s.main).join("store");
    let tip = fs::read_to_string(store.join("refs/heads/main")).unwrap();
    fs::create_dir_all(store.join("refs/remotes/origin")).unwrap();
    fs::write(store.join("refs/remotes/origin/main"), tip).unwrap();
    for n in 0..40 {
        let (one, two) = (format!("a{n}"), format!("b{n}"));
        let made = both(
            &s,
            (&s.main, &["branch", &one, "origin/main"]),
            (&l, &["branch", &two, "origin/main"]),
        );
        for out in made {
            assert!(out.status.success(), "{}", text(&out.stderr));
        }
        let config = fs::read_to_string(store.join("config")).unwrap();
        for name in [one, two] {
            assert!(config.contains(&format!("[branch \"{name}\"]")), "{name}");
        }
    }
    // With the settings out of reach no branch is made that lacks its upstream.
    fs::write(store.join("config.lock"), "").unwrap();
    refused(&s, &s.main, &["branch", "c", "origin/main"]);
}

/// A repository whose branch `other` has another `a.txt`, some files more and `z.txt`, and the work tree `w` on `feat`
/// with an edit to `d/b.txt`, which both branches share.
fn two_branches() -> (Site, PathBuf) {
    let s = Site::new();
    s.ok(&s.main, &["switch", "-c", "other"]);
    for n in 0..5 {
        s.write(&s.main, &format!("more/{n}.txt"), &format!("{n}\n"));
    }
    s.write(&s.main, "a.txt", "two\n");
    s.write(&s.main, "z.txt", "last\n");
    s.ok(&s.main, &["add", "."]);
    s.ok(&s.main, &["commit", "-m", "two"]);
    s.ok(&s.main, &["switch", "main"]);
    let w = s.link("feat");
    s.write(&w, "d/b.txt", "mine\n");
    (s, w)
}

/// Where the store of `s` keeps the content `bytes`.
fn object(s: &Site, bytes: &[u8]) -> PathBuf {
    let kind = pyn_object::Kind::Blob;
    let id = pyn_object::hash_object(pyn_object::Algorithm::Sha256, kind, bytes).unwrap();
    let (folder, file) = {
        let hex = id.to_hex();
        (hex[..2].to_string(), hex[2..].to_string())
    };
    let store = local(&s.main).join("store/objects");
    store.join(folder).join(file)
}

/// Runs `args` in `w`, which must write `z.txt` of `other`, and `meanwhile` once the files before that one are written.
#[cfg(unix)]
fn amid(s: &Site, w: &Path, args: &[&str], meanwhile: impl FnOnce()) -> Output {
    use std::io::Write;
    let (last, kept) = (object(s, b"last\n"), s.root.join("kept"));
    fs::rename(&last, &kept).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&last).status();
    assert!(made.unwrap().success());
    std::thread::scope(|scope| {
        let run = scope.spawn(|| s.run_with(w, &[], args));
        // Opens once the command reads the content, which then waits for what is written here.
        let mut pipe = fs::OpenOptions::new().write(true).open(&last).unwrap();
        fs::remove_file(&last).unwrap();
        fs::copy(&kept, &last).unwrap();
        assert_eq!(fs::read_to_string(w.join("a.txt")).unwrap(), "two\n");
        meanwhile();
        pipe.write_all(&fs::read(&kept).unwrap()).unwrap();
        drop(pipe);
        run.join().unwrap()
    })
}

/// `w` is at the commit `tip` with its files, on no branch, and only the edit made before is a change, also once
/// committed.
#[cfg(unix)]
fn holds_only_the_edit(s: &Site, w: &Path, tip: &str) {
    assert_eq!(s.branch(w), "");
    assert_eq!(s.head(w), tip);
    assert_eq!(s.changed(w), ["d/b.txt"]);
    assert_eq!(fs::read_to_string(w.join("z.txt")).unwrap(), "last\n");
    s.ok(w, &["commit", "-a", "-m", "mine"]);
    assert_eq!(s.changed(w), Vec::<String>::new());
    assert_eq!(s.subjects(w, &[]), ["mine", "two", "one"]);
    let held = s.ok(w, &["diff", "--name-only", "HEAD~1", "HEAD"]);
    assert_eq!(held, "d/b.txt\n");
}

#[cfg(unix)]
#[test]
fn a_switch_whose_branch_goes_meanwhile_ends_on_its_commit() {
    let takes: [(&[&str], &str); 4] = [
        (&["worktree", "add", "../n", "other"], "/n'"),
        (&["branch", "-m", "other", "other2"], "gone"),
        (&["branch", "-D", "other"], "gone"),
        (&["branch", "-M", "spare", "other"], "moved"),
    ];
    for (take, named) in takes {
        for switch in [&["switch", "other"][..], &["checkout", "other"]] {
            let (s, w) = two_branches();
            s.commit(&s.main, "s.txt", "s\n", "spare");
            s.ok(&s.main, &["branch", "spare"]);
            let tip = s.ok(&s.main, &["log", "-1", "--format=%H", "other"]);
            let out = amid(&s, &w, switch, || {
                s.ok(&s.main, take);
            });
            let err = text(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{take:?}: {err}");
            assert!(
                err.contains(named) && err.contains("pyn switch -c"),
                "{err}"
            );
            holds_only_the_edit(&s, &w, tip.trim());
            // The way out that the message names, and the way back.
            s.ok(&w, &["switch", "-c", "kept"]);
            assert_eq!(s.branch(&w), "kept");
            s.ok(&w, &["switch", "feat"]);
            assert_eq!(s.changed(&w), Vec::<String>::new());
        }
    }
}

#[cfg(unix)]
#[test]
fn a_new_branch_and_a_rebase_follow_the_same_rule() {
    for args in [
        &["switch", "-c", "new", "other"][..],
        &["checkout", "-b", "new", "other"],
    ] {
        let (s, w) = two_branches();
        let tip = s.ok(&s.main, &["log", "-1", "--format=%H", "other"]);
        let out = amid(&s, &w, args, || {
            s.ok(&s.main, &["branch", "-D", "new"]);
        });
        assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
        holds_only_the_edit(&s, &w, tip.trim());
    }
    // A rebase that goes to its branch first stops there, with the branch as the other command left it.
    let (s, w) = two_branches();
    s.ok(&w, &["checkout", "--", "d/b.txt"]);
    let tip = s.ok(&s.main, &["log", "-1", "--format=%H", "other"]);
    let out = amid(&s, &w, &["rebase", "main", "other"], || {
        s.ok(&s.main, &["branch", "-m", "other", "other2"]);
    });
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    s.write(&w, "d/b.txt", "mine\n");
    holds_only_the_edit(&s, &w, tip.trim());
    let now = s.ok(&s.main, &["log", "-1", "--format=%H", "other2"]);
    assert_eq!(now, tip);
}

#[test]
fn a_file_that_cannot_be_written_shows_as_a_change() {
    let broken = |s: &Site| {
        let last = object(s, b"last\n");
        fs::rename(&last, s.root.join("kept")).unwrap();
        fs::write(&last, "damaged").unwrap();
    };
    let mend = |s: &Site| {
        let last = object(s, b"last\n");
        fs::remove_file(&last).unwrap();
        fs::rename(s.root.join("kept"), &last).unwrap();
    };
    // As git does, a switch takes the files it can and goes on the branch.
    let (s, w) = two_branches();
    broken(&s);
    let out = s.run_with(&w, &[], &["switch", "other"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("z.txt"), "{err}");
    mend(&s);
    assert_eq!(s.branch(&w), "other");
    assert_eq!(s.changed(&w), ["d/b.txt", "z.txt"]);
    s.ok(&w, &["checkout", "--", "z.txt"]);
    assert_eq!(s.changed(&w), ["d/b.txt"]);

    // And a merge leaves `HEAD` where it was.
    let (s, w) = two_branches();
    broken(&s);
    s.fails(&w, &["merge", "other"]);
    mend(&s);
    assert_eq!(s.branch(&w), "feat");
    assert_eq!(s.subjects(&w, &[]), ["one"]);
    let changed = s.changed(&w);
    assert!(
        changed.contains(&"a.txt".to_string()) && changed.contains(&"more/0.txt".to_string()),
        "{changed:?}"
    );
}

#[test]
fn content_that_cannot_be_had_stops_a_switch_before_any_file_changes() {
    let (s, w) = two_branches();
    let last = object(&s, b"last\n");
    fs::rename(&last, s.root.join("kept")).unwrap();
    for args in [&["switch", "other"][..], &["merge", "other"]] {
        let err = refused(&s, &w, args);
        assert!(err.contains("z.txt"), "{err}");
    }
}
