//! The stranded-version report (docs/concepts/pyn-toml.md): the shared versions branches keep of a path that became
//! exclusive.

use pyn_proto as api;

use crate::lock_view::LockView;
use crate::table;
use crate::time;

/// Prints the live locks a policy change released, who held each and until when.
pub fn print_released(locks: &[api::Lock]) {
    if locks.is_empty() {
        return;
    }
    println!("The policy change made these paths shared, so their locks were released:");
    for l in locks {
        println!(
            "  released {}'s lock on {} (held until {})",
            l.holder(),
            l.path,
            l.until()
        );
    }
}

/// Prints `versions` under `heading`; nothing when there are none.
pub fn print(heading: &str, versions: &[api::StrandedVersion]) {
    if versions.is_empty() {
        return;
    }
    println!("{heading}");
    let rows: Vec<Vec<String>> = versions
        .iter()
        .map(|v| {
            vec![
                v.branch.clone(),
                v.branch_owner.clone(),
                v.revision.map_or_else(
                    || crate::snapshot::short(&v.commit).to_string(),
                    |r| format!("r{r}"),
                ),
                crate::commit_format::shown_name(&v.author, v.author_current.as_deref()),
                time::local(v.created_at),
                v.path.clone(),
            ]
        })
        .collect();
    println!(
        "{}",
        table::shown(
            &["BRANCH", "OWNER", "REVISION", "BY", "WHEN", "PATH"],
            &rows
        )
    );
    println!(
        "To keep a stranded version, its owner takes the lock on the path and checks it in as the new head."
    );
}
