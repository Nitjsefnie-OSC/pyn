//! `pyn activity`: recent events across the repositories the signed-in account takes part in or watches.

use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

use crate::address;
use crate::client::Api;
use crate::commit_format;
use crate::json_out;
use crate::table;
use crate::time;

#[derive(Clone, Copy, ValueEnum)]
pub enum Kind {
    /// File versions checked in, pushed, deleted or restored.
    Push,
    /// Branches created, deleted, renamed or merged.
    Branch,
    /// Tags created or deleted.
    Tag,
    /// Locks taken, released or forced.
    Lock,
    /// Members and roles changed (shown where you may view the audit log or manage members).
    Access,
    /// Pull requests opened, reviewed, merged, closed or reopened.
    Pull,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Branch => "branch",
            Self::Tag => "tag",
            Self::Lock => "lock",
            Self::Access => "access",
            Self::Pull => "pull",
        }
    }
}

pub struct Filter {
    pub owner: Option<String>,
    pub repo: Option<String>,
    pub kind: Option<Kind>,
    pub before: Option<i64>,
    pub limit: usize,
}

/// What the table shows of an entry; the kind is left out, so one a newer server adds does not fail the command.
#[derive(Deserialize)]
struct Entry {
    id: i64,
    at: DateTime<Utc>,
    owner: String,
    name: String,
    actor: Option<String>,
    actor_current: Option<String>,
    acting_admin: Option<String>,
    action: String,
    path: Option<String>,
    detail: String,
    #[serde(default)]
    times: BTreeMap<String, DateTime<Utc>>,
}

/// `entries` is kept as the server sent it, for `--json`.
#[derive(Deserialize)]
struct Page {
    entries: Vec<Value>,
    next_before: Option<i64>,
}

pub fn activity(api: &Api, filter: Filter) -> Result<()> {
    let mut query: Vec<(&str, String)> = vec![("limit", filter.limit.to_string())];
    match &filter.repo {
        Some(repo) => {
            let (owner, name) = address::split_repo(repo)?;
            query.push(("owner", owner.to_string()));
            query.push(("name", name.to_string()));
        }
        None => query.extend(filter.owner.map(|o| ("owner", address::stored_name(&o)))),
    }
    query.extend(filter.kind.map(|k| ("kind", k.as_str().to_string())));
    query.extend(filter.before.map(|b| ("before", b.to_string())));
    let page: Page = api.send(api.get("/v1/me/activity").query(&query))?.json()?;
    if json_out::on() {
        json_out::print(serde_json::json!({
            "entries": page.entries,
            "next_before": page.next_before,
        }));
        return Ok(());
    }
    let rows = rows(page.entries)?;
    table::show(
        &[
            "ID",
            "WHEN",
            "REPOSITORY",
            "ACTOR",
            "ACTION",
            "PATH",
            "DETAIL",
        ],
        &rows,
        "no recent activity",
    );
    if let Some(next) = page.next_before {
        eprintln!("more: --before {next}");
    }
    Ok(())
}

fn rows(entries: Vec<Value>) -> Result<Vec<Vec<String>>> {
    entries
        .into_iter()
        .map(|entry| {
            let e: Entry = serde_json::from_value(entry)?;
            Ok(vec![
                e.id.to_string(),
                time::local(e.at),
                format!("{}/{}", e.owner, e.name),
                commit_format::actor_as(
                    e.actor.as_deref().unwrap_or(crate::lock_view::UNNAMED),
                    e.actor_current.as_deref(),
                    e.acting_admin.as_deref(),
                ),
                e.action,
                e.path.unwrap_or_else(|| "-".into()),
                commit_format::detail_with_times(&e.detail, &e.times),
            ])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_of_an_unknown_kind_is_shown() {
        let entry = serde_json::json!({
            "id": 7, "at": "2026-01-01T00:00:00Z", "owner": "alice", "name": "game", "kind": "meteor",
            "action": "meteor_landed", "path": null, "detail": "boom", "crater": {"width": 3},
        });
        let rows = rows(vec![entry]).unwrap();
        assert_eq!(rows[0][4..], ["meteor_landed", "-", "boom"]);
    }
}
