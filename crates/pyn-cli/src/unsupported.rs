//! Git commands pyn has no equivalent for yet: a clear message instead of a usage error.

const GIT_ONLY: &[&str] = &["fetch", "pull", "push", "tag", "rebase", "clean"];

/// The commands a git home or a pyn server workspace has, so anywhere else refuses before parsing their arguments.
pub const REFUSED_OFF_GIT: &[&str] = &["fetch", "pull", "push"];

/// The commands whose arguments only make sense on a pyn server, so a git home refuses before parsing them.
pub const REFUSED_BEFORE_PARSING: &[&str] = &["update", "get"];

/// What to print for `name` in a git repository.
pub fn message_on_git(name: &str) -> String {
    match name {
        "update" => {
            "pyn: 'update' brings a pyn server workspace up to date; in a git repository use \
                     'pyn pull'."
                .into()
        }
        "get" => "pyn: 'get' reads a file at a pyn revision, which a git repository does not \
                  have; see docs/concepts/git-compatibility.md."
            .into(),
        _ => message(name),
    }
}

pub fn message(name: &str) -> String {
    if name == "grep" {
        "pyn: 'grep' searches a git repository, and this is not one; see docs/concepts/git-compatibility.md."
            .into()
    } else if name == "stash" || name == "reflog" {
        format!(
            "pyn: '{name}' works inside a repository, and this is not one; see 'pyn init --help'."
        )
    } else if name == "worktree" {
        "pyn: 'worktree' manages a git repository's work trees, and this is not one; see docs/concepts/git-compatibility.md."
            .into()
    } else if name == "submodule" {
        "pyn: 'submodule' manages a git repository's nested repositories, and this is not one; see docs/concepts/git-compatibility.md."
            .into()
    } else if name == "lfs" {
        "pyn: 'lfs' manages Git LFS in a git repository, and this is not one; see docs/concepts/git-compatibility.md."
            .into()
    } else if name == "blame" || name == "annotate" {
        format!(
            "pyn: '{name}' reads a git repository's history, and this is not one; see docs/concepts/git-compatibility.md."
        )
    } else if GIT_ONLY.contains(&name) {
        format!(
            "pyn: '{name}' is a git command pyn does not support yet; see docs/concepts/git-compatibility.md."
        )
    } else {
        format!("pyn: '{name}' is not a pyn command. See 'pyn --help'.")
    }
}
