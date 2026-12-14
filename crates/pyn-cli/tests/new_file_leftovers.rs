//! What a command killed while it wrote files leaves beside them: the next command that changes the tree removes it.

use std::fs;

use crate::work_trees::Site;

fn journal(at: &std::path::Path, name: &str, lines: &[&str]) -> std::path::PathBuf {
    let dir = at.join(".pyn/local_only/state/new-files");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join(name);
    fs::write(&file, lines.join("\n") + "\n").unwrap();
    file
}

#[test]
fn files_of_a_process_that_is_gone_are_removed_and_nothing_else() {
    let s = Site::new();
    for path in [
        ".pyn-new-4242-0",
        "d/.pyn-new-4242-1",
        ".pyn-new-notes",
        "d/.pyn-new-4242-9",
    ] {
        s.write(&s.main, path, "left\n");
    }
    fs::remove_file(s.main.join("d/.pyn-new-4242-9")).unwrap();
    fs::create_dir(s.main.join("d/.pyn-new-4242-8")).unwrap();
    let list = journal(
        &s.main,
        "4242-0",
        &[
            ".pyn-new-4242-0",
            "d/.pyn-new-4242-1",
            "d/.pyn-new-4242-9",
            "d/.pyn-new-4242-8",
            ".pyn-new-notes",
            "a.txt",
            "../outside",
        ],
    );
    s.write(&s.root, "outside", "not ours\n");
    s.ok(&s.main, &["switch", "-c", "x"]);
    assert!(!s.main.join(".pyn-new-4242-0").exists());
    assert!(!s.main.join("d/.pyn-new-4242-1").exists());
    assert!(!list.exists(), "the journal goes with its files");
    for kept in [".pyn-new-notes", "a.txt", "d/.pyn-new-4242-8"] {
        assert!(s.main.join(kept).exists(), "{kept}");
    }
    assert!(s.root.join("outside").exists());
}

#[test]
fn the_files_of_a_process_that_is_running_stay() {
    let s = Site::new();
    s.write(&s.main, ".pyn-new-4243-0", "being written\n");
    let list = journal(&s.main, "4243-0", &[".pyn-new-4243-0"]);
    let held = fs::File::open(&list).unwrap();
    held.lock().unwrap();
    s.ok(&s.main, &["switch", "-c", "x"]);
    assert!(s.main.join(".pyn-new-4243-0").exists());
    assert!(list.exists());
    drop(held);
    s.ok(&s.main, &["switch", "main"]);
    assert!(!s.main.join(".pyn-new-4243-0").exists());
}

#[test]
fn a_linked_tree_clears_only_its_own_files() {
    let s = Site::new();
    let tree = s.root.join("t");
    s.ok(
        &s.main,
        &["worktree", "add", "-b", "other", tree.to_str().unwrap()],
    );
    s.write(&s.main, ".pyn-new-4244-0", "main\n");
    s.write(&tree, ".pyn-new-4244-0", "tree\n");
    journal(&s.main, "4244-0", &[".pyn-new-4244-0"]);
    s.ok(&tree, &["switch", "-c", "y"]);
    assert!(
        s.main.join(".pyn-new-4244-0").exists(),
        "the main tree's file is its own to clear"
    );
    assert!(tree.join(".pyn-new-4244-0").exists());
    s.ok(&s.main, &["switch", "-c", "x"]);
    assert!(!s.main.join(".pyn-new-4244-0").exists());
    assert!(tree.join(".pyn-new-4244-0").exists());
}

#[test]
fn a_journal_line_cannot_reach_a_file_outside_the_tree() {
    let s = Site::new();
    s.write(&s.root, "outside/.pyn-new-3-4", "not ours\n");
    s.write(&s.root, "elsewhere/.pyn-new-1-2", "not ours\n");
    fs::create_dir_all(s.main.join("d")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(s.root.join("elsewhere"), s.main.join("link")).unwrap();
    let outside = s.root.join("outside/.pyn-new-3-4");
    journal(
        &s.main,
        "4245-0",
        &[
            "d/../../outside/.pyn-new-3-4",
            &outside.to_string_lossy(),
            "link/.pyn-new-1-2",
            ".pyn/local_only/.pyn-new-5-6",
        ],
    );
    s.write(&s.main, ".pyn/local_only/.pyn-new-5-6", "ours to keep\n");
    s.ok(&s.main, &["switch", "-c", "x"]);
    assert!(outside.exists());
    assert!(s.root.join("elsewhere/.pyn-new-1-2").exists());
    assert!(s.main.join(".pyn/local_only/.pyn-new-5-6").exists());
}

#[cfg(unix)]
#[test]
fn a_leftover_whose_folder_is_not_utf8_is_removed() {
    use std::os::unix::ffi::OsStrExt;
    let s = Site::new();
    let folder = s.main.join(std::ffi::OsStr::from_bytes(b"d\xff"));
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join(".pyn-new-4246-0"), "left\n").unwrap();
    let dir = s.main.join(".pyn/local_only/state/new-files");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("4246-0"), b"d\xff/.pyn-new-4246-0\n").unwrap();
    s.ok(&s.main, &["switch", "-c", "x"]);
    assert!(!folder.join(".pyn-new-4246-0").exists());
}
