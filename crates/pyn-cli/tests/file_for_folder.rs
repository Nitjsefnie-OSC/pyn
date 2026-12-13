//! A file where a folder was, or a folder where a file was, in a repository with no server: `add`, `commit` and
//! `reset --hard` leave what git leaves in a repository of its own.

use crate::common::twin::Twin;

/// The same repository in pyn and in git, with a tracked folder and a tracked file.
fn twin() -> Twin {
    let t = Twin::new();
    t.write("d/a.txt", "a\n");
    t.write("d/b.txt", "b\n");
    t.write("top.txt", "top\n");
    t.step(&["add", "."]);
    t.step(&["commit", "-m", "base"]);
    t
}

fn same(t: &Twin) {
    let git = t.git_ok(&["status", "--porcelain", "-uall"]);
    assert_eq!(t.pyn_ok(&["status", "--porcelain"]), git);
}

fn remove(t: &Twin, path: &str) {
    t.each(|root| {
        let path = root.join(path);
        match path.is_dir() {
            true => std::fs::remove_dir_all(path).unwrap(),
            false => std::fs::remove_file(path).unwrap(),
        }
    });
}

#[test]
fn a_staged_new_file_that_is_gone_leaves_the_index() {
    for args in [
        &["add", "-A"][..],
        &["add", "-u"],
        &["add", "."],
        &["add", "new/f.txt"],
        &["add", "new"],
    ] {
        let t = twin();
        t.write("new/f.txt", "x\n");
        t.step(&["add", "new/f.txt"]);
        remove(&t, "new");
        assert!(
            t.pyn_ok(&["status", "--porcelain"])
                .contains("AD new/f.txt")
        );
        t.step(args);
        same(&t);
        assert!(
            !t.pyn_ok(&["status", "--porcelain"]).contains("new"),
            "{args:?}"
        );
    }
}

#[test]
fn a_file_takes_the_place_of_a_staged_folder_and_is_committed() {
    for args in [&["add", "-A"][..], &["add", "new"]] {
        let t = twin();
        t.write("new/f.txt", "x\n");
        t.step(&["add", "new/f.txt"]);
        remove(&t, "new");
        t.write("new", "a file now\n");
        t.step(args);
        same(&t);
        t.step(&["commit", "-m", "file"]);
        same(&t);
        t.same_trees();
    }
}

#[test]
fn a_file_below_a_tracked_file_stages_the_removal_of_that_file() {
    let t = twin();
    remove(&t, "top.txt");
    t.write("top.txt/in.txt", "in\n");
    t.step(&["add", "top.txt/in.txt"]);
    same(&t);
    t.step(&["commit", "-m", "folder"]);
    same(&t);
    t.same_trees();
}

#[test]
fn a_path_commit_takes_the_removal_its_files_need() {
    let t = twin();
    remove(&t, "top.txt");
    t.write("top.txt/in.txt", "in\n");
    t.write("d/a.txt", "edited\n");
    t.step(&["add", "-A"]);
    t.step(&["commit", "-m", "folder", "--", "top.txt/in.txt"]);
    same(&t);
    t.same_trees();
}

#[test]
fn a_hard_reset_puts_a_folder_back_where_a_file_or_a_link_is() {
    for way in ["file", "staged", "committed", "link"] {
        let t = twin();
        remove(&t, "d");
        match way {
            "link" => t.each(|root| {
                std::fs::create_dir(root.join("elsewhere")).unwrap();
                std::fs::write(root.join("elsewhere/a.txt"), "theirs\n").unwrap();
                std::os::unix::fs::symlink("elsewhere", root.join("d")).unwrap();
            }),
            _ => t.write("d", "a file now\n"),
        }
        if way != "file" && way != "link" {
            t.step(&["add", "-A"]);
        }
        let mut to = "HEAD";
        if way == "committed" {
            t.step(&["commit", "-m", "file"]);
            to = "HEAD~1";
        }
        t.step(&["reset", "--hard", to]);
        same(&t);
        t.same_trees();
        assert_eq!(
            std::fs::read_to_string(t.pyn.join("d/a.txt")).unwrap(),
            "a\n"
        );
        if way == "link" {
            let kept = std::fs::read_to_string(t.pyn.join("elsewhere/a.txt")).unwrap();
            assert_eq!(kept, "theirs\n", "nothing is written through the link");
        }
    }
}

#[test]
fn unstaging_a_file_of_a_folder_drops_the_file_staged_in_its_place() {
    let t = twin();
    remove(&t, "d");
    t.write("d", "a file now\n");
    t.step(&["add", "-A"]);
    t.step(&["restore", "--staged", "d/a.txt"]);
    same(&t);
    t.step(&["commit", "-m", "b is gone"]);
    same(&t);

    let t = twin();
    remove(&t, "top.txt");
    t.write("top.txt/in.txt", "in\n");
    t.step(&["add", "-A"]);
    remove(&t, "top.txt");
    t.write("top.txt", "top\n");
    t.write("d/a.txt", "edited\n");
    t.step(&["add", "top.tx?", "d"]);
    same(&t);
    t.step(&["commit", "-m", "edited"]);
    same(&t);
}

#[test]
fn a_hard_reset_keeps_a_file_that_was_taken_out_of_the_index() {
    for edited in [true, false] {
        let t = twin();
        t.commit("f.txt", "f\n", "f");
        t.step(&["rm", "--cached", "f.txt"]);
        if edited {
            t.write("f.txt", "edited\n");
        }
        t.step(&["reset", "--hard", "HEAD~1"]);
        same(&t);
        t.same_trees();
        assert!(t.pyn.join("f.txt").exists());
    }
}
