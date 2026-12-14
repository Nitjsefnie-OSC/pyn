//! A `pyn merge` or `pyn rebase` that only fast-forwarded the local branch, so that `pyn push` can publish it as the server's own
//! fast-forward. It holds only while the branch ref is the very one the merge wrote; anything else discards it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use pyn_object::ObjectId;
use serde::{Deserialize, Serialize};

use crate::local_store::{LocalStore, parse_id};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Forward {
    /// The server branch the local one followed, or the one of its name when it followed none.
    pub destination: String,
    from: String,
    to: String,
    /// The identity of the ref file the fast-forward wrote.
    stamp: String,
}

impl Forward {
    /// The commit the fast-forwards started from.
    pub fn from(&self) -> Result<ObjectId> {
        parse_id(&self.from)
    }

    pub fn to(&self) -> Result<ObjectId> {
        parse_id(&self.to)
    }
}

type Notes = BTreeMap<String, Forward>;

fn file(store: &LocalStore) -> PathBuf {
    store.repo().git().common_dir().join("pyn-forwarded.toml")
}

fn load(store: &LocalStore) -> Notes {
    std::fs::read_to_string(file(store))
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .unwrap_or_default()
}

/// Changes with every write of the ref, also one that puts the same commit back.
fn stamp(store: &LocalStore, branch: &str) -> Option<String> {
    let path = store
        .repo()
        .git()
        .common_dir()
        .join("refs/heads")
        .join(branch);
    let meta = std::fs::metadata(path).ok()?;
    let written = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    #[cfg(unix)]
    let node = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let node = 0u64;
    Some(format!("{}.{node}", written.as_nanos()))
}

/// Notes that `branch`, whose ref is written, has just been fast-forwarded from `from` to `to`; `before` is the note
/// that stood until that write, whose start two fast-forwards in a row share.
pub fn note(
    store: &LocalStore,
    branch: &str,
    (from, to): (&ObjectId, &ObjectId),
    before: Option<Forward>,
) -> Result<()> {
    let Some(stamp) = stamp(store, branch) else {
        return Ok(());
    };
    let destination = store
        .upstream(branch)?
        .unwrap_or_else(|| branch.to_string());
    let from = before
        .filter(|b| b.destination == destination && b.to == from.to_hex())
        .map_or_else(|| from.to_hex(), |b| b.from);
    let mut notes = load(store);
    notes.insert(
        branch.to_string(),
        Forward {
            destination,
            from,
            to: to.to_hex(),
            stamp,
        },
    );
    crate::platform::write_whole(&file(store), toml::to_string(&notes)?.as_bytes())?;
    Ok(())
}

/// The fast-forward noted for `branch`, if the branch has not been written since.
pub fn standing(store: &LocalStore, branch: &str) -> Option<Forward> {
    let note = load(store).remove(branch)?;
    let unmoved = stamp(store, branch).as_ref() == Some(&note.stamp)
        && store.tip(branch).ok().flatten() == note.to().ok();
    unmoved.then_some(note)
}
