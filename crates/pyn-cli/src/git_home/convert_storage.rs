//! The storage limits a conversion is checked against before anything is sent: the owner's, its resource owner's and
//! the repository's own cap. The server counts each piece of content once per repository.

use std::collections::HashSet;

use anyhow::Result;
use pyn_chunk::cut_point;
use pyn_proto as api;
use sha2::{Digest, Sha256};

use crate::client::Api;
use crate::limits::bytes;
use crate::route::route;

/// A ceiling, the bytes already counted against it and what to call it.
pub(super) struct Ceiling {
    pub what: String,
    pub limit: u64,
    pub used: u64,
}

/// The ceilings a repository's content counts against.
pub(super) fn ceilings(api: &Api, owner: &str, name: &str, exists: bool) -> Result<Vec<Ceiling>> {
    let report: api::OwnerUsage = api
        .send(api.get(route("/v1/owners/{owner}/usage", &[&owner])))?
        .json()?;
    let held = |u: &api::Usage| u.stored_bytes.saturating_add(u.lfs_bytes);
    let mut found = Vec::new();
    if let Some(limit) = report.limits.effective.storage_bytes {
        found.push(Ceiling {
            what: format!("{owner}'s storage limit"),
            limit,
            used: held(&report.usage),
        });
    }
    let shared = report.limits.resource_owner.as_ref();
    if let (Some(group), Some(used)) = (shared, &report.resource_owner_usage)
        && let Some(limit) = group.storage_bytes
    {
        found.push(Ceiling {
            what: format!("the storage limit of resource owner {}", group.name),
            limit,
            used: held(used),
        });
    }
    if exists {
        let repo: api::RepoUsage = api
            .send(api.get(route("/v1/repos/{owner}/{name}/usage", &[&owner, &name])))?
            .json()?;
        if let Some(limit) = repo.storage_cap {
            found.push(Ceiling {
                what: format!("the storage cap of {owner}/{name}"),
                limit,
                used: repo.stored_bytes.saturating_add(repo.lfs_bytes),
            });
        }
    }
    Ok(found)
}

/// The bytes the server keeps of one large file: each distinct piece once.
pub(super) fn distinct_bytes(mut bytes: &[u8]) -> u64 {
    let (mut seen, mut total) = (HashSet::new(), 0u64);
    while !bytes.is_empty() {
        let (piece, rest) = bytes.split_at(cut_point(bytes).clamp(1, bytes.len()));
        if seen.insert(Sha256::digest(piece)) {
            total += piece.len() as u64;
        }
        bytes = rest;
    }
    total
}

/// The first ceiling that `needed` more bytes, the least the history adds, would pass. Adding nothing always fits.
pub(super) fn over(needed: u64, found: &[Ceiling]) -> Option<String> {
    let c = found
        .iter()
        .find(|c| needed > 0 && c.used.saturating_add(needed) > c.limit)?;
    Some(format!(
        "this history does not fit {}: it is {} and {} already counts, and the history needs about {} more (distinct file \
         content), {} over. Raise the limit or move less",
        c.what,
        bytes(c.limit),
        bytes(c.used),
        bytes(needed),
        bytes(c.used.saturating_add(needed).saturating_sub(c.limit)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ceiling(what: &str, limit: u64, used: u64) -> Ceiling {
        Ceiling {
            what: what.into(),
            limit,
            used,
        }
    }

    #[test]
    fn a_history_that_fits_every_ceiling_is_taken() {
        let found = [ceiling("a", 100, 40), ceiling("b", 1000, 0)];
        assert_eq!(over(60, &found), None);
        assert_eq!(over(0, &[]), None);
    }

    #[test]
    fn a_full_or_passed_ceiling_refuses_only_something_new() {
        assert_eq!(over(0, &[ceiling("a", 40, 40)]), None);
        assert_eq!(over(0, &[ceiling("a", 40, 50)]), None);
        assert!(over(1, &[ceiling("a", 40, 40)]).is_some());
    }

    #[test]
    fn a_large_file_counts_each_distinct_piece_once() {
        let zeros = vec![0u8; 3 * pyn_chunk::MAX_CHUNK];
        assert_eq!(distinct_bytes(&zeros), pyn_chunk::MAX_CHUNK as u64);
        assert_eq!(distinct_bytes(b"small"), 5);
        assert_eq!(distinct_bytes(b""), 0);
    }

    #[test]
    fn the_first_ceiling_passed_is_named_with_what_is_needed() {
        let found = [ceiling("a", 100, 40), ceiling("the cap", 1024, 0)];
        let text = over(2048, &found).unwrap();
        assert!(text.contains("does not fit a:"), "{text}");
        assert!(text.contains("100 B") && text.contains("40 B"), "{text}");
        assert!(text.contains("2.0 KiB"), "{text}");
        let text = over(61, &found).unwrap();
        assert!(text.contains("1 B over"), "{text}");
    }
}
