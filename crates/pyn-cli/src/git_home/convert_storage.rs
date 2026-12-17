//! The storage limits a conversion is checked against before anything is sent: the owner's, its resource owner's and
//! the repository's own cap. The server counts distinct file content once per repository.

use anyhow::Result;
use pyn_proto as api;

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
    let held = |u: &api::Usage| {
        u.stored_bytes
            .saturating_add(u.lfs_bytes)
            .saturating_add(u.failed_bytes)
    };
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
                used: repo
                    .stored_bytes
                    .saturating_add(repo.lfs_bytes)
                    .saturating_add(repo.failed_bytes),
            });
        }
    }
    Ok(found)
}

/// The first ceiling `needed` more bytes would pass, as a refusal.
pub(super) fn over(needed: u64, found: &[Ceiling]) -> Option<String> {
    let c = found
        .iter()
        .find(|c| c.used.saturating_add(needed) > c.limit)?;
    Some(format!(
        "this history does not fit {}: it is {} and {} already counts, and the history needs about {} more (distinct file \
         content), {} over. Raise the limit or move less",
        c.what,
        bytes(c.limit),
        bytes(c.used),
        bytes(needed),
        bytes(c.used.saturating_add(needed) - c.limit),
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
