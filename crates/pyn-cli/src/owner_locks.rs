//! `pyn locks --all` and `pyn unlock --force --all`: locks across a user's or organization's repositories.

use std::io::Write;

use anyhow::{Result, bail};
use clap::Args;
use pyn_proto as api;

use crate::address;
use crate::client::Api;
use crate::json_out;
use crate::lock_view::LockView;
use crate::paging::Pager;
use crate::route::route;
use crate::table;
use crate::time;
use crate::transport::Method;

/// The filters `--all` takes; each narrows the selection.
#[derive(Args, Clone, Default)]
pub struct Filters {
    /// The user or organization; by default the current repository's owner, or you.
    #[arg(long, requires = "all")]
    pub owner: Option<String>,
    /// Only locks this account holds.
    #[arg(long, requires = "all")]
    pub holder: Option<String>,
    /// Only leases ending within this long (30m, 4h, 2d, 1w); alone, within the server's expiry warning lead.
    #[arg(long, requires = "all", value_name = "WITHIN", num_args = 0..=1, value_parser = minutes)]
    pub expiring: Option<Option<u32>>,
    /// Only locks held at least this long (30m, 4h, 2d, 1w).
    #[arg(long, requires = "all", value_name = "AGE", value_parser = minutes)]
    pub older_than: Option<u32>,
}

/// A duration such as `30m`, `4h`, `2d` or `1w`, in minutes.
fn minutes(s: &str) -> Result<u32, String> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let per: u32 = match unit {
        "m" => 1,
        "h" => 60,
        "d" => 24 * 60,
        "w" => 7 * 24 * 60,
        _ => return Err(format!("{s:?} is not a duration like 30m, 4h, 2d or 1w")),
    };
    n.parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(per))
        .ok_or_else(|| format!("{s:?} is not a duration like 30m, 4h, 2d or 1w"))
}

/// The owner and repository name the filters and the global `--repo` (a name or `owner/name`) select.
fn target(api: &Api, f: &Filters, repo: Option<&str>) -> Result<(String, Option<String>)> {
    let (repo_owner, name) = match repo {
        Some(r) => match r.split_once('/') {
            Some((o, n)) => (Some(o.to_string()), Some(address::stored_name(n))),
            None => (None, Some(address::stored_name(r))),
        },
        None => (None, None),
    };
    let typed_owner = f.owner.as_deref().map(address::stored_name);
    if let (Some(a), Some(b)) = (&typed_owner, &repo_owner)
        && a != b
    {
        bail!("--owner {a} and --repo {b}/... name different owners");
    }
    let owner = match typed_owner.or(repo_owner) {
        Some(o) => o,
        None => match api.repo.as_deref().and_then(|r| r.split_once('/')) {
            Some((o, _)) => o.to_string(),
            None => api.send(api.get("/v1/me"))?.json::<api::Account>()?.user,
        },
    };
    Ok((owner, name))
}

fn query(f: &Filters, name: Option<&str>) -> Vec<(&'static str, String)> {
    let mut q = Vec::new();
    if let Some(h) = &f.holder {
        q.push(("holder", h.clone()));
    }
    if let Some(n) = name {
        q.push(("repo", n.to_string()));
    }
    if let Some(m) = f.older_than {
        q.push(("older_than_minutes", m.to_string()));
    }
    match f.expiring {
        Some(Some(m)) => q.push(("expiring_within_minutes", m.to_string())),
        Some(None) => q.push(("expiring", "true".into())),
        None => {}
    }
    q
}

fn fetch(api: &Api, owner: &str, q: &[(&'static str, String)]) -> Result<Vec<api::OwnerLock>> {
    let mut out = Vec::new();
    let mut pager = Pager::new("lock");
    loop {
        let mut params = q.to_vec();
        params.push(("limit", "200".into()));
        if let Some(a) = pager.cursor() {
            params.push(("after", a.to_string()));
        }
        let page: api::OwnerLockPage = api
            .send(
                api.get(route("/v1/owners/{owner}/locks", &[&owner]))
                    .query(&params),
            )?
            .json()?;
        let more = pager.advance(page.locks.len(), page.next_after)?;
        out.extend(page.locks);
        if !more {
            return Ok(out);
        }
    }
}

fn rows(locks: &[api::OwnerLock]) -> Vec<Vec<String>> {
    locks
        .iter()
        .map(|l| {
            vec![
                format!("{}/{}", l.owner, l.name),
                l.lock.who(),
                l.lock
                    .acquired_at
                    .map_or_else(|| "-".to_string(), time::local),
                l.lock.until(),
                l.lock.path.clone(),
            ]
        })
        .collect()
}

const HEADER: [&str; 5] = ["REPOSITORY", "HOLDER", "ACQUIRED", "EXPIRES", "PATH"];

/// `pyn locks --all`: every page, as one table.
pub fn list(api: &Api, f: &Filters, repo: Option<&str>) -> Result<()> {
    let (owner, name) = target(api, f, repo)?;
    let locks = fetch(api, &owner, &query(f, name.as_deref()))?;
    if json_out::on() {
        json_out::print_as("locks", &locks);
        return Ok(());
    }
    crate::lock_view::learn_viewer(api, locks.iter().map(|l| &l.lock));
    table::show(&HEADER, &rows(&locks), "no locks");
    Ok(())
}

/// `pyn unlock --force --all`: shows what the filters select and, once confirmed, removes it.
pub fn force_release(
    api: &Api,
    f: &Filters,
    repo: Option<&str>,
    reason: &str,
    yes: bool,
) -> Result<()> {
    let (owner, name) = target(api, f, repo)?;
    let q = query(f, name.as_deref());
    if q.is_empty() {
        bail!("select the locks with --holder, --expiring, --older-than or --repo");
    }
    // Locks without a holder are in repositories where the caller has no role; the release leaves those out.
    let selected: Vec<_> = fetch(api, &owner, &q)?
        .into_iter()
        .filter(|l| l.lock.owner.is_some())
        .collect();
    if selected.is_empty() {
        if json_out::on() {
            json_out::print_as(
                "result",
                &api::OwnerForceUnlockResult {
                    released: Vec::new(),
                    refused: Vec::new(),
                },
            );
        } else {
            println!("no locks match");
        }
        return Ok(());
    }
    if !yes {
        let mut err = std::io::stderr();
        writeln!(err, "{}", table::render(&HEADER, &rows(&selected)))?;
        if !crate::interactive() {
            bail!("pass --yes to remove these locks without asking");
        }
        let question = format!(
            "Remove {}? [y/N] ",
            table::count(selected.len() as u64, "lock", "locks")
        );
        if !crate::pr::ask(&question, &mut std::io::stdin().lock(), &mut err)? {
            bail!("not confirmed; no lock was removed");
        }
    }
    let mut body = api::OwnerForceUnlockRequest {
        reason: reason.to_string(),
        holder: f.holder.clone(),
        repo: name,
        older_than_minutes: f.older_than,
        ..Default::default()
    };
    match f.expiring {
        Some(Some(m)) => body.expiring_within_minutes = Some(m),
        Some(None) => body.expiring = true,
        None => {}
    }
    let done: api::OwnerForceUnlockResult = api
        .send(
            api.request(
                Method::POST,
                route("/v1/owners/{owner}/force-unlock", &[&owner]),
            )
            .json(&body),
        )?
        .json()?;
    if json_out::on() {
        json_out::print_as("result", &done);
    } else {
        for l in &done.released {
            println!(
                "removed {}'s lock on {}/{}: {}",
                l.lock.holder(),
                l.owner,
                l.name,
                l.lock.path
            );
        }
        for r in &done.refused {
            eprintln!(
                "not removed {}/{}: {}: {}",
                r.owner, r.name, r.path, r.message
            );
        }
    }
    if done.refused.is_empty() {
        return Ok(());
    }
    if json_out::on() {
        crate::workspace_lock::exit(1);
    }
    Err(crate::git_home::Refused(format!(
        "{} not removed",
        table::count(done.refused.len() as u64, "lock was", "locks were")
    ))
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_in_minutes() {
        assert_eq!(minutes("30m"), Ok(30));
        assert_eq!(minutes("4h"), Ok(240));
        assert_eq!(minutes("2d"), Ok(2880));
        assert_eq!(minutes("1w"), Ok(10080));
        for bad in ["4", "h", "4x", "-1h", "99999999999w"] {
            assert!(minutes(bad).is_err(), "{bad}");
        }
    }
}
