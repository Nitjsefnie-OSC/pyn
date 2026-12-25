//! `pyn verify`: the server's report plus an independent recomputation of the revision hashes it served.

use std::collections::BTreeMap;

use anyhow::Result;
use pyn_hash::{
    REVISION_V1, REVISION_V2, REVISION_V3, REVISION_V4, REVISION_V5, RevisionFields,
    RevisionV2Fields, RevisionV4Fields, revision_hash, revision_hash_v2, revision_hash_v3,
    revision_hash_v4, revision_hash_v5,
};
use pyn_object::{ObjectId, Signature};
use pyn_proto as api;

use crate::client::{Api, ApiError};
use crate::local_store::{build_trees, commit_headers, file_mode, parse_id, snapshot_files};
use crate::paging::Pager;
use crate::route::route;
use crate::table;

/// One break: its kind, the revision or event, and where.
type Finding = (String, String, String);

/// Prints every break found and returns whether history is intact.
pub fn run(api: &Api, path: Option<&str>, verbose: bool) -> Result<bool> {
    let report = served_report(api, path)?;
    let mut found: Vec<Finding> = report.problems.iter().map(finding).collect();

    // A server that refuses to serve a corrupt revision has already reported it above.
    match served_revisions(api, path) {
        Ok(revs) => {
            found.extend(check_chains(&revs));
            match check_unhashed(api, &revs) {
                Ok(more) => found.extend(more),
                Err(e) if !found.is_empty() && e.downcast_ref::<ApiError>().is_some() => {}
                Err(e) => return Err(e),
            }
        }
        Err(e) if !found.is_empty() && e.downcast_ref::<ApiError>().is_some() => {}
        Err(e) => return Err(e),
    }
    if path.is_none() {
        match served_commits(api) {
            Ok(commits) => found.extend(check_commits(&commits)),
            Err(e) if !found.is_empty() && e.downcast_ref::<ApiError>().is_some() => {}
            Err(e) => return Err(e),
        }
    }
    found.sort();
    found.dedup();

    if !found.is_empty() {
        let rows: Vec<Vec<String>> = found
            .iter()
            .map(|(k, w, p)| vec![k.clone(), w.clone(), p.clone()])
            .collect();
        table::show(&["PROBLEM", "WHAT", "PATH"], &rows, "");
    }
    if verbose {
        let log = report
            .audit_events
            .map_or(String::new(), |n| format!(" and {n} audit events"));
        eprintln!(
            "checked {} revisions of {} paths and {} commits{log}: {}",
            report.revisions,
            report.paths,
            report.commits,
            if found.is_empty() { "ok" } else { "broken" }
        );
    }
    Ok(found.is_empty())
}

/// The server's steps added together, following its cursor until it is done.
fn served_report(api: &Api, path: Option<&str>) -> Result<api::VerifyReport> {
    let mut total = api::VerifyReport {
        paths: 0,
        revisions: 0,
        commits: 0,
        audit_events: None,
        problems: Vec::new(),
        next_cursor: None,
    };
    let mut pager = Pager::scan("verify");
    loop {
        let mut req = api
            .get(&api.repo_route("/verify")?)
            .query(&[("paged", "true")]);
        if let Some(p) = path {
            req = req.query(&[("path", p)]);
        }
        if let Some(c) = pager.cursor() {
            req = req.query(&[("cursor", c)]);
        }
        let step: api::VerifyReport = api.send(req)?.json()?;
        total.paths = total.paths.saturating_add(step.paths);
        total.revisions = total.revisions.saturating_add(step.revisions);
        total.commits = total.commits.saturating_add(step.commits);
        total.audit_events = match (total.audit_events, step.audit_events) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
        total.problems.extend(step.problems);
        if !pager.advance(0, step.next_cursor)? {
            return Ok(total);
        }
    }
}

fn finding(p: &api::VerifyProblem) -> Finding {
    let what = match (&p.commit, p.revision, p.event) {
        (Some(c), _, _) => format!("commit {}", crate::snapshot::short(c)),
        (None, Some(r), _) => format!("r{r}"),
        (None, None, Some(e)) => format!("event {e}"),
        _ => "-".into(),
    };
    let place = match (&p.commit, &p.path) {
        (Some(_), _) => "(commits)".to_string(),
        (None, path) => path.clone().unwrap_or_else(|| "(audit log)".into()),
    };
    (p.kind.clone(), what, place)
}

fn served_revisions(api: &Api, path: Option<&str>) -> Result<Vec<api::Revision>> {
    let mut all: Vec<api::Revision> = Vec::new();
    let mut pager = Pager::new("history");
    loop {
        let mut req = api.get(&api.repo_route("/history")?);
        req = req.query(&[("limit", "200")]);
        if let Some(p) = path {
            req = req.query(&[("path", p)]);
        }
        if let Some(b) = pager.cursor() {
            req = req.query(&[("before", b)]);
        }
        let page: api::HistoryPage = api.send(req)?.json()?;
        let more = pager.advance(page.revisions.len(), page.next_cursor)?;
        all.extend(page.revisions);
        if !more {
            return Ok(all);
        }
    }
}

/// Whether the revision's `hash_version` disagrees with its stored fields.
fn version_problem(r: &api::Revision) -> bool {
    !matches!(
        (r.hash_version, &r.author_identity, r.deleted),
        (Some(REVISION_V1 | REVISION_V4), None, false)
            | (Some(REVISION_V2), Some(_), false)
            | (Some(REVISION_V3), Some(_), true)
            | (Some(REVISION_V5), None, true)
    )
}

fn expected(r: &api::Revision) -> String {
    let algorithm = |hex: &str| ObjectId::parse(hex).map_or("unknown", |id| id.algorithm().name());
    if r.hash_version.is_some_and(|v| v >= REVISION_V4) {
        let fields = RevisionV4Fields {
            path: &r.path,
            file_mode: r.file_mode.as_str(),
            blob_algorithm: algorithm(&r.content),
            blob_id: &r.content,
            previous: r.previous.as_deref(),
            user: &r.author,
            restored_from: r.restored_from,
            commit_algorithm: algorithm(&r.commit),
            commit_id: &r.commit,
        };
        return if r.deleted {
            revision_hash_v5(&fields)
        } else {
            revision_hash_v4(&fields)
        };
    }
    let Some(who) = &r.author_identity else {
        return revision_hash(&RevisionFields {
            path: &r.path,
            content: r.legacy_content.as_deref().unwrap_or(&r.content),
            previous: r.previous.as_deref(),
            author: &r.author,
            created_micros: r.created_at.map_or(0, |t| t.timestamp_micros()),
            message: r.message.as_deref().unwrap_or_default(),
            restored_from: r.restored_from,
        });
    };
    let fields = RevisionV2Fields {
        path: &r.path,
        file_mode: r.file_mode.as_str(),
        blob_algorithm: algorithm(&r.content),
        blob_id: &r.content,
        previous: r.previous.as_deref(),
        user: &r.author,
        author_name: &who.name,
        author_email: &who.email,
        created_micros: r.created_at.map_or(0, |t| t.timestamp_micros()),
        author_offset_minutes: who.offset_minutes,
        message: r.message.as_deref().unwrap_or_default(),
        restored_from: r.restored_from,
        commit_algorithm: algorithm(&r.commit),
        commit_id: &r.commit,
    };
    if r.deleted {
        revision_hash_v3(&fields)
    } else {
        revision_hash_v2(&fields)
    }
}

fn served_commits(api: &Api) -> Result<Vec<api::Commit>> {
    let mut all: Vec<api::Commit> = Vec::new();
    let mut pager = Pager::new("commit");
    loop {
        let mut req = api
            .get(&api.repo_route("/commits")?)
            .query(&[("limit", "200")]);
        if let Some(b) = pager.cursor() {
            req = req.query(&[("before", b)]);
        }
        let page: api::CommitPage = api.send(req)?.json()?;
        let more = pager.advance(page.commits.len(), page.next_before)?;
        all.extend(page.commits);
        if !more {
            return Ok(all);
        }
    }
}

fn signature(p: &api::Person, at: chrono::DateTime<chrono::Utc>) -> Signature {
    Signature {
        name: p.name.clone().into_bytes(),
        email: p.email.clone().into_bytes(),
        time: at.timestamp(),
        offset_minutes: p.offset_minutes,
    }
}

/// Whether the commit's fields give its git commit id, with or without its restore headers.
fn id_matches(c: &api::Commit) -> bool {
    let mut headers = commit_headers(c);
    if commit_id(c, headers.clone()).as_deref() == Some(c.id.as_str()) {
        return true;
    }
    // A restore made on the server records `restored_from`, but its commit has no header for it.
    headers.retain(|(name, _)| name.as_slice() != pyn_object::RESTORED_FROM);
    commit_id(c, headers).as_deref() == Some(c.id.as_str())
}

/// The git commit id the commit's fields give, or `None` if they are not valid ids.
fn commit_id(c: &api::Commit, extra_headers: Vec<(Vec<u8>, Vec<u8>)>) -> Option<String> {
    let tree = ObjectId::parse(&c.tree).ok()?;
    let parents = c
        .parents
        .iter()
        .map(|p| ObjectId::parse(p))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let message = if c.message.ends_with('\n') {
        c.message.clone()
    } else {
        format!("{}\n", c.message)
    };
    let git = pyn_object::Commit {
        tree,
        parents,
        author: signature(&c.author, c.authored_at.unwrap_or(c.created_at)),
        committer: signature(&c.committer, c.created_at),
        extra_headers,
        message: message.into_bytes(),
    };
    let algorithm = ObjectId::parse(&c.tree).ok()?.algorithm();
    git.id(algorithm).ok().map(|id: ObjectId| id.to_hex())
}

/// Recomputes every commit id from its fields and checks that each commit's parents are among the commits listed,
/// whatever order they are served in (git's log order can list a parent before a child with equal times).
fn check_commits(commits: &[api::Commit]) -> Vec<Finding> {
    let mut out = Vec::new();
    let known: std::collections::HashSet<&str> = commits.iter().map(|c| c.id.as_str()).collect();
    for c in commits {
        let at = |kind: &str| {
            (
                kind.to_string(),
                format!("commit {}", crate::snapshot::short(&c.id)),
                "(commits)".to_string(),
            )
        };
        if !id_matches(c) {
            out.push(at("hash_mismatch"));
        }
        if !c.parents.iter().all(|p| known.contains(p.as_str())) {
            out.push(at("broken_link"));
        }
        if c.revisions.iter().any(|r| r.commit != c.id) {
            out.push(at("broken_link"));
        }
    }
    out
}

/// A shared version with neither a number nor a hash.
fn unhashed(r: &api::Revision) -> bool {
    r.id.is_none() && r.hash.is_none() && r.hash_version.is_none()
}

fn served_snapshot(api: &Api, commit: &str) -> Result<Vec<api::SnapshotEntry>> {
    let mut all = Vec::new();
    let mut pager = Pager::new("snapshot");
    loop {
        let mut req = api
            .get(&api.repo_route("/snapshot")?)
            .query(&[("commit", commit), ("limit", "1000")]);
        if let Some(a) = pager.cursor() {
            req = req.query(&[("after", a)]);
        }
        let page: api::SnapshotPage = api.send(req)?.json()?;
        let more = pager.advance(page.entries.len(), page.next_after)?;
        all.extend(page.entries);
        if !more {
            return Ok(all);
        }
    }
}

/// Checks each version with no hash against its commit's tree, recomputing the commit id and the tree id.
fn check_unhashed(api: &Api, revs: &[api::Revision]) -> Result<Vec<Finding>> {
    let mut by_commit: BTreeMap<&str, Vec<&api::Revision>> = BTreeMap::new();
    for r in revs.iter().filter(|r| unhashed(r)) {
        by_commit.entry(&r.commit).or_default().push(r);
    }
    let mut out = Vec::new();
    for (id, versions) in by_commit {
        let what = format!("commit {}", crate::snapshot::short(id));
        let c: api::Commit = api
            .send(api.get(&api.repo_route(route("/commits/{}", &[&id]))?))?
            .json()?;
        if c.id != id || !id_matches(&c) {
            out.push(("hash_mismatch".into(), what, "(commits)".into()));
            continue;
        }
        let files = snapshot_files(served_snapshot(api, id)?)?;
        if build_trees(&files)?.0 != parse_id(&c.tree)? {
            out.push(("tree_mismatch".into(), what, "(commits)".into()));
            continue;
        }
        for r in versions {
            let held = files.get(r.path.as_bytes());
            let same = match held {
                None => r.deleted,
                Some(e) => {
                    !r.deleted && e.id.to_hex() == r.content && e.mode == file_mode(r.file_mode)
                }
            };
            if !same {
                out.push(("tree_mismatch".into(), what.clone(), r.path.clone()));
            }
        }
    }
    Ok(out)
}

/// Recomputes every hash and checks each path's links, whatever order the revisions arrive in. Numbers are allocated
/// across branches and the history served is the default branch's, so a skipped number links to a record on another
/// branch; the server's verify reads every branch and checks that link. A shared version has no number and is in no chain;
/// one with no hash either is left to `check_unhashed`, and is reported here if it claims to be exclusive.
fn check_chains(revs: &[api::Revision]) -> Vec<Finding> {
    let mut by_path: BTreeMap<&str, Vec<&api::Revision>> = BTreeMap::new();
    for r in revs {
        by_path.entry(&r.path).or_default().push(r);
    }
    let mut out = Vec::new();
    for (path, mut chain) in by_path {
        for r in chain.iter().filter(|r| r.id.is_none()) {
            let commit = format!("commit {}", crate::snapshot::short(&r.commit));
            let bare = unhashed(r);
            if bare && r.mode != Some(api::Mode::Exclusive) {
                continue;
            }
            // An exclusive revision always has a number and a hash.
            if bare || version_problem(r) {
                out.push(("version_mismatch".into(), commit, path.to_string()));
            } else if r.hash.as_ref() != Some(&expected(r)) {
                out.push(("hash_mismatch".into(), commit, path.to_string()));
            }
        }
        // A revision may be based on one whose number is hidden.
        let hidden = chain.iter().any(|r| r.id.is_none());
        chain.retain(|r| r.id.is_some());
        chain.sort_by_key(|r| r.id);
        let ids: std::collections::HashSet<u64> = chain.iter().filter_map(|r| r.id).collect();
        let mut prior: Option<&api::Revision> = None;
        for r in chain {
            let at = |kind: &str| {
                (
                    kind.to_string(),
                    format!("r{}", r.id.unwrap_or_default()),
                    path.to_string(),
                )
            };
            if version_problem(r) {
                out.push(at("version_mismatch"));
            } else if r.hash.as_ref() != Some(&expected(r)) {
                out.push(at("hash_mismatch"));
            }
            let linked = match prior {
                None => r.previous.is_none() == (r.id == Some(1)),
                Some(p) if p.id.and_then(|i| i.checked_add(1)) == r.id => {
                    r.previous.is_some() && r.previous == p.hash
                }
                Some(p) => r.id > p.id && r.previous.is_some() && r.previous != p.hash,
            };
            if !linked {
                out.push(at("broken_link"));
            }
            if r.base
                .is_some_and(|b| Some(b) >= r.id || (!hidden && !ids.contains(&b)))
            {
                out.push(at("base_mismatch"));
            }
            prior = Some(r);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::canned::api_with;

    fn step(revisions: u64, audit: Option<u64>, problem: bool, next: Option<&str>) -> String {
        let problems = if problem {
            r#"[{"kind":"hash_mismatch","path":"a","revision":2,"event":null}]"#
        } else {
            "[]"
        };
        serde_json::json!({
            "paths": 1, "revisions": revisions, "commits": 2, "audit_events": audit,
            "problems": serde_json::from_str::<serde_json::Value>(problems).unwrap(),
            "next_cursor": next,
        })
        .to_string()
    }

    #[test]
    fn steps_are_followed_to_the_end_and_added_into_one_report() {
        let (api, canned) = api_with(vec![
            step(10, None, false, Some("c:")),
            step(5, Some(3), true, Some("a:7")),
            step(0, Some(4), false, None),
        ]);
        let report = served_report(&api, None).unwrap();
        assert_eq!(
            (
                report.paths,
                report.revisions,
                report.commits,
                report.audit_events
            ),
            (3, 15, 6, Some(7))
        );
        assert_eq!(report.problems.len(), 1);
        let seen = canned.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert!(seen.iter().all(|q| q.contains(&pair("paged", "true"))));
        assert!(!seen[0].iter().any(|(k, _)| k == "cursor"));
        assert!(seen[1].contains(&pair("cursor", "c:")));
        assert!(seen[2].contains(&pair("cursor", "a:7")));
    }

    #[test]
    fn a_single_step_and_a_cursor_that_does_not_advance() {
        let (api, _) = api_with(vec![step(2, Some(1), false, None)]);
        let report = served_report(&api, Some("a")).unwrap();
        assert_eq!((report.revisions, report.audit_events), (2, Some(1)));

        let (api, _) = api_with(vec![
            step(1, None, false, Some("c:")),
            step(1, None, false, Some("c:")),
        ]);
        let err = served_report(&api, None).unwrap_err().to_string();
        assert!(err.contains("without progress"), "{err}");
    }

    #[test]
    fn server_totals_near_the_limit_saturate() {
        let (api, _) = api_with(vec![
            step(u64::MAX, Some(u64::MAX), false, Some("c:")),
            step(1, Some(1), false, None),
        ]);
        let report = served_report(&api, None).unwrap();
        assert_eq!(
            (report.revisions, report.audit_events),
            (u64::MAX, Some(u64::MAX))
        );
    }

    fn rev(id: u64, previous: Option<&str>) -> api::Revision {
        serde_json::from_value(serde_json::json!({
            "id": id, "path": "a", "content": "c", "author": "x", "hash_version": 1,
            "message": "m", "created_at": "2026-01-01T00:00:00Z", "restored_from": null,
            "mode": null, "changeset": null, "file_mode": "100644", "commit": "k",
            "hash": format!("h{id}"), "previous": previous,
        }))
        .unwrap()
    }

    fn links(revs: &[api::Revision]) -> usize {
        check_chains(revs)
            .iter()
            .filter(|(kind, _, _)| kind == "broken_link")
            .count()
    }

    #[test]
    fn a_number_skipped_on_the_default_branch_is_not_a_broken_link() {
        // r2 is on a branch: main serves r1 and r3, and r3 links to r2.
        assert_eq!(links(&[rev(1, None), rev(3, Some("h2"))]), 0);
        // a path first made on a branch and then on main starts at r2
        assert_eq!(links(&[rev(2, Some("h1")), rev(3, Some("h2"))]), 0);
    }

    #[test]
    fn a_tampered_or_missing_link_is_still_found() {
        assert_eq!(links(&[rev(1, None), rev(2, Some("x"))]), 1);
        assert_eq!(links(&[rev(1, None), rev(2, None)]), 1);
        assert_eq!(links(&[rev(1, Some("x"))]), 1);
        // a skipped number that links to the record before the gap
        assert_eq!(links(&[rev(1, None), rev(3, Some("h1"))]), 1);
        assert_eq!(links(&[rev(1, None), rev(3, None)]), 1);
        assert_eq!(links(&[rev(2, None)]), 1);
    }

    #[test]
    fn a_version_without_a_number_is_hashed_and_left_out_of_the_chain() {
        let mut shared = rev(2, Some("h1"));
        shared.id = None;
        let mut next = rev(3, Some("h2"));
        next.base = Some(2);
        let found = check_chains(&[rev(1, None), shared, next]);
        let kinds: Vec<_> = found
            .iter()
            .map(|(k, w, _)| (k.as_str(), w.as_str()))
            .collect();
        assert!(kinds.contains(&("hash_mismatch", "commit k")), "{kinds:?}");
        assert!(
            !kinds
                .iter()
                .any(|(k, _)| matches!(*k, "broken_link" | "base_mismatch")),
            "{kinds:?}"
        );
    }

    #[test]
    fn a_version_without_a_hash_is_left_out_of_the_chain() {
        let mut shared = rev(2, Some("h1"));
        (shared.id, shared.hash, shared.hash_version) = (None, None, None);
        let found = check_chains(&[shared.clone()]);
        assert!(found.is_empty(), "{found:?}");

        // the numbered revisions around it are still checked
        let found = check_chains(&[rev(1, None), shared, rev(2, Some("x"))]);
        assert!(
            found
                .iter()
                .any(|(k, w, _)| k == "broken_link" && w == "r2")
        );
    }

    #[test]
    fn an_exclusive_version_without_a_hash_is_reported() {
        let mut bare = rev(2, Some("h1"));
        (bare.id, bare.hash, bare.hash_version) = (None, None, None);
        bare.mode = Some(api::Mode::Exclusive);
        let found = check_chains(&[bare]);
        assert_eq!(
            found,
            [("version_mismatch".into(), "commit k".into(), "a".into())]
        );
    }

    /// A commit of one file `a` holding `content`, restoring revision 1 when `header` is set.
    fn committed(content: &str, header: bool) -> api::Commit {
        let entry = serde_json::from_value(serde_json::json!({
            "path": "a", "mode": "shared", "revision": null, "content": content, "file_mode": "100644",
        }))
        .unwrap();
        let tree = build_trees(&snapshot_files(vec![entry]).unwrap())
            .unwrap()
            .0;
        let mut c: api::Commit = serde_json::from_value(serde_json::json!({
            "id": "", "parents": [], "tree": tree.to_hex(), "message": "m",
            "author": {"name": "n", "email": "e", "offset_minutes": 0},
            "committer": {"name": "n", "email": "e", "offset_minutes": 0},
            "created_at": "2026-01-01T00:00:00Z", "revisions": [],
        }))
        .unwrap();
        let headers = if header {
            vec![pyn_object::restored_header("a", 1)]
        } else {
            Vec::new()
        };
        c.id = commit_id(&c, headers).unwrap();
        c
    }

    #[test]
    fn a_version_without_a_hash_must_be_what_its_commits_tree_holds() {
        let (held, other) = ("1".repeat(64), "2".repeat(64));
        let c = committed(&held, false);
        let bodies = || {
            vec![
                serde_json::to_string(&c).unwrap(),
                serde_json::json!({"commit": c.id, "next_after": null, "entries": [{
                    "path": "a", "mode": "shared", "revision": null, "content": held, "file_mode": "100644",
                }]})
                .to_string(),
            ]
        };
        let mut shared = rev(1, None);
        (shared.id, shared.hash, shared.hash_version) = (None, None, None);
        (shared.commit, shared.content) = (c.id.clone(), held.clone());

        let (api, _) = api_with(bodies());
        assert!(check_unhashed(&api, &[shared.clone()]).unwrap().is_empty());

        shared.content = other;
        let (api, _) = api_with(bodies());
        let found = check_unhashed(&api, &[shared]).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].0.as_str(), found[0].2.as_str()),
            ("tree_mismatch", "a")
        );
    }

    #[test]
    fn a_restore_commit_has_its_id_with_or_without_the_header() {
        for header in [false, true] {
            let mut c = committed(&"1".repeat(64), header);
            let mut restored = rev(2, None);
            restored.restored_from = Some(1);
            c.revisions = vec![restored];
            assert!(id_matches(&c), "header {header}");
        }
    }

    #[test]
    fn a_numbered_revision_without_a_hash_is_reported() {
        let mut bare = rev(1, None);
        (bare.hash, bare.hash_version) = (None, None);
        let found = check_chains(&[bare]);
        assert!(
            found.iter().any(|(k, _, _)| k == "version_mismatch"),
            "{found:?}"
        );
    }

    #[test]
    fn a_revision_id_at_the_limit_is_a_broken_link() {
        let found = check_chains(&[rev(u64::MAX, None), rev(u64::MAX, Some("h"))]);
        assert!(found.iter().any(|(kind, _, _)| kind == "broken_link"));
    }
}
