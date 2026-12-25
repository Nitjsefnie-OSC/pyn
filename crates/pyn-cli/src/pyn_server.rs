//! The backend for a repository hosted on a pyn server, over its HTTP API.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::route::route;
use crate::transport::Method;
use anyhow::Result;
use pyn_object::ObjectId;
use pyn_proto as api;

use crate::backend::Backend;
use crate::client::{Api, ApiError};
use crate::local_store::LocalStore;
use crate::log_filter::CommitFilter;
use crate::paging::Pager;
use crate::{local_switch, local_view, standalone, transfer};

pub struct PynServer {
    api: Api,
    store: Option<LocalStore>,
    /// The workspace's branch, whose tip is `HEAD` in a repository with no server.
    branch: String,
    /// The command is for a repository other than the store's, so `HEAD` is not the store's.
    foreign: bool,
}

impl PynServer {
    pub fn new(api: Api) -> Self {
        Self {
            api,
            store: None,
            branch: String::new(),
            foreign: false,
        }
    }

    pub fn with_store(mut self, store: Option<LocalStore>, branch: String) -> Self {
        self.store = store;
        self.branch = branch;
        self
    }

    pub fn for_other_repo(mut self, foreign: bool) -> Self {
        self.foreign = foreign;
        self
    }

    /// The store that answers everything, when no server is connected.
    fn alone(&self) -> Option<&LocalStore> {
        self.store.as_ref().filter(|s| s.standalone())
    }

    /// The commit of the local store that `id` starts, when `refused` says the server has none by it.
    fn kept(&self, id: &str, refused: &anyhow::Error) -> Option<(&LocalStore, ObjectId)> {
        let unknown = refused
            .downcast_ref::<ApiError>()
            .is_some_and(|e| e.code == "commit_not_found");
        let store = self.store.as_ref().filter(|_| unknown)?;
        Some((store, store.repo().resolve(id).ok()?))
    }

    /// Revision `id` of `path` on the branch, paging the newest-first history only until a page reaches it. With it the
    /// history oldest first, when all of it was read.
    pub fn path_revision(
        &self,
        path: &str,
        id: u64,
    ) -> Result<(Option<api::Revision>, Option<Vec<api::Revision>>)> {
        let api = &self.api;
        let mut read = Vec::new();
        let mut pager = Pager::new("history");
        loop {
            let query = path_query(path, pager.cursor());
            let mut page: api::HistoryPage = api
                .send(api.on_branch(api.get(&api.repo_route("/history")?).query(&query)))?
                .json()?;
            from_commits(&mut page.revisions, &page.commits);
            let oldest = page.revisions.iter().rev().find_map(|r| r.id);
            let reached = oldest.is_some_and(|oldest| oldest <= id);
            let more = pager.advance(page.revisions.len(), page.next_cursor)?;
            read.extend(page.revisions);
            if reached || !more {
                let found = read.iter().find(|r| r.id == Some(id)).cloned();
                read.reverse();
                return Ok((found, (!more).then_some(read)));
            }
        }
    }
}

impl Backend for PynServer {
    fn pyn_server(&self, _feature: &str) -> Result<&Api> {
        Ok(&self.api)
    }

    fn whoami(&self) -> Result<String> {
        if self.alone().is_some() {
            return Ok(String::new());
        }
        let api = &self.api;
        let me: api::Account = api.send(api.get("/v1/me"))?.json()?;
        Ok(me.user)
    }

    fn commit_identity(&self) -> Result<(String, Option<String>)> {
        let api = &self.api;
        let me: api::Account = api.send(api.get("/v1/me"))?.json()?;
        Ok((me.user, me.commit_email))
    }

    fn list_files(&self) -> Result<Vec<api::FileEntry>> {
        if self.alone().is_some() {
            return Ok(Vec::new());
        }
        let files = self.api.list_files()?;
        Ok(crate::local_store::without_local_state(files, |e| {
            (&e.path, e.file_mode)
        }))
    }

    fn listed_files(&self) -> Result<Vec<api::FileEntry>> {
        match self.alone() {
            Some(store) => store.files_at_tip(&self.branch),
            None => self.list_files(),
        }
    }

    fn exclusive_read_only(&self) -> Result<Option<bool>> {
        if self.alone().is_some() {
            return Ok(None);
        }
        let api = &self.api;
        let repo: api::RepoInfo = api.send(api.get(&api.repo_route("")?))?.json()?;
        Ok(Some(repo.exclusive_read_only))
    }

    fn tree(&self, path: Option<&str>) -> Result<api::TreeListing> {
        tree_at(&self.api, path, None)
    }

    fn head_commit(&self) -> Result<Option<String>> {
        if let Some(store) = self.alone() {
            return Ok(store.tip(&self.branch)?.map(|id| id.to_hex()));
        }
        let api = &self.api;
        let page: api::CommitPage = api
            .send(api.on_branch(api.get(&api.repo_route("/commits")?).query(&[("limit", 1)])))?
            .json()?;
        Ok(page.commits.into_iter().next().map(|c| c.id))
    }

    fn head(&self) -> Result<Option<String>> {
        if let Some(store) = self.store.as_ref().filter(|_| !self.foreign) {
            if let Some(tip) = store.tip(&self.branch)? {
                return Ok(Some(tip.to_hex()));
            }
            if store.unborn(&self.branch)? {
                return Ok(None);
            }
        }
        self.head_commit()
    }

    fn commit_page(&self, before: Option<&str>, limit: usize) -> Result<api::CommitPage> {
        self.commit_page_filtered(before, limit, &CommitFilter::default())
    }

    fn commit_page_filtered(
        &self,
        before: Option<&str>,
        limit: usize,
        filter: &CommitFilter,
    ) -> Result<api::CommitPage> {
        let api = &self.api;
        let mut req = api
            .get(&api.repo_route("/commits")?)
            .query(&[("limit", limit)])
            .query(&filter.query());
        if filter.from.is_none() {
            req = api.on_branch(req);
        }
        if let Some(b) = before {
            req = req.query(&[("before", b)]);
        }
        api.send(req)?.json()
    }

    fn commit(&self, id: &str) -> Result<api::Commit> {
        if let Some(store) = self.alone() {
            return local_view::commit(store, id);
        }
        let api = &self.api;
        match api.send(api.get(&api.repo_route(route("/commits/{}", &[&id]))?)) {
            Ok(reply) => reply.json(),
            Err(e) => match self.kept(id, &e) {
                Some((store, id)) => local_view::commit(store, &id.to_hex()),
                None => Err(e),
            },
        }
    }

    fn snapshot(&self, commit: Option<&str>) -> Result<(Option<String>, Vec<api::SnapshotEntry>)> {
        let (id, entries) = self.snapshot_complete(commit)?;
        let entries = crate::local_store::without_local_state(entries, |e| (&e.path, e.file_mode));
        Ok((id, entries))
    }

    fn snapshot_complete(
        &self,
        commit: Option<&str>,
    ) -> Result<(Option<String>, Vec<api::SnapshotEntry>)> {
        if let Some(store) = self.alone() {
            let id = match commit {
                Some(c) => Some(store.repo().resolve(c)?),
                None => store.tip(&self.branch)?,
            };
            let entries = match &id {
                Some(id) => local_switch::entries_at(self, store, id)?,
                None => Vec::new(),
            };
            return Ok((id.map(|id| id.to_hex()), entries));
        }
        let api = &self.api;
        let mut all = Vec::new();
        let mut pager = Pager::new("snapshot");
        // The first page's commit: later pages are read at it, as the branch may move meanwhile.
        let mut first: Option<String> = None;
        loop {
            let mut req = api.get(&api.repo_route("/snapshot")?);
            req = match first.as_deref().or(commit) {
                Some(c) => req.query(&[("commit", c)]),
                None => api.on_branch(req),
            };
            if let Some(a) = pager.cursor() {
                req = req.query(&[("after", a)]);
            }
            let reply = match api.send(req) {
                Ok(reply) => reply,
                Err(e) => match commit.and_then(|c| self.kept(c, &e)) {
                    Some((store, id)) => {
                        let entries = local_switch::entries_at(self, store, &id)?;
                        return Ok((Some(id.to_hex()), entries));
                    }
                    None => return Err(e),
                },
            };
            let page: api::SnapshotPage = reply.json()?;
            let more = pager.advance(page.entries.len(), page.next_after)?;
            all.extend(page.entries);
            first = first.or(page.commit);
            if !more {
                return Ok((first, all));
            }
        }
    }

    fn blob(&self, id: &str, probe: Option<usize>) -> Result<Vec<u8>> {
        let mut bytes = match &self.store {
            Some(store) => store.blob(self, id)?,
            None => self.object(id)?,
        };
        if let Some(len) = probe {
            bytes.truncate(len);
        }
        Ok(bytes)
    }

    fn held_blob(&self, id: &str) -> Option<Vec<u8>> {
        let store = self.store.as_ref()?;
        let id = crate::local_store::parse_id(id).ok()?;
        let found = store.repo().objects().read_local_opt(&id).ok()??;
        (found.kind == pyn_object::Kind::Blob).then_some(found.data)
    }

    fn fetch_page(&self, request: &api::FetchRequest) -> Result<api::FetchResponse> {
        let api = &self.api;
        api.send(
            api.request(Method::POST, &api.repo_route("/fetch")?)
                .json(request),
        )?
        .json()
    }

    fn object(&self, id: &str) -> Result<Vec<u8>> {
        if self.alone().is_some() {
            return Err(crate::agents::Coded {
                code: standalone::CODE,
                message: format!(
                    "the content {id} is not in the local store; {}",
                    standalone::ASK_AGAIN
                ),
            }
            .into());
        }
        let api = &self.api;
        api.send(api.get(&api.repo_route(route("/objects/{}", &[&id]))?))?
            .bytes()
    }

    fn objects(&self, ids: &[String]) -> Result<Vec<Vec<u8>>> {
        if self.alone().is_some() {
            return ids.iter().map(|id| self.object(id)).collect();
        }
        let got = std::sync::Mutex::new(std::collections::HashMap::new());
        crate::packed::in_parallel(ids, |id| {
            let bytes = self.object(id)?;
            got.lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone(), bytes);
            Ok(())
        })?;
        let mut got = got.into_inner().unwrap_or_else(|e| e.into_inner());
        ids.iter()
            .map(|id| {
                got.remove(id)
                    .ok_or_else(|| anyhow::anyhow!("{id} was not fetched"))
            })
            .collect()
    }

    fn push_commits(&self, request: &api::PushRequest) -> Result<api::PushResponse> {
        let api = &self.api;
        api.send(
            api.request(Method::POST, &api.repo_route("/push")?)
                .json(request),
        )?
        .json()
    }

    fn content(&self, path: &str, revision: u64, probe: Option<usize>) -> Result<Vec<u8>> {
        let api = &self.api;
        let route = api.repo_route("/content")?;
        let get = || {
            api.get(&route)
                .query(&[("path", path)])
                .query(&[("revision", revision)])
        };
        if let Some(len) = probe
            && let Ok(resp) = api.send(get().header("range", format!("bytes=0-{}", len.max(1) - 1)))
        {
            return Ok(resp.bytes()?.to_vec());
        }
        Ok(api.send(get())?.bytes()?.to_vec())
    }

    fn read(&self, path: &str, revision: Option<u64>, out: &mut dyn std::io::Write) -> Result<()> {
        let api = &self.api;
        let mut req = api
            .get(&api.repo_route("/content")?)
            .query(&[("path", path)]);
        req = match revision {
            Some(r) => req.query(&[("revision", r)]),
            None => api.on_branch(req),
        };
        api.send(req)?.copy_to(out)?;
        Ok(())
    }

    fn download(
        &self,
        path: &str,
        revision: Option<u64>,
        dest: &Path,
    ) -> Result<(Option<u64>, String)> {
        transfer::download(&self.api, path, revision, dest)
    }

    fn download_object(&self, path: &str, id: &str, dest: &Path) -> Result<(Option<u64>, String)> {
        transfer::download_object(&self.api, path, id, dest)
    }

    fn upload(&self, file: &Path) -> Result<String> {
        transfer::upload_file(&self.api, file)
    }

    fn upload_bytes(&self, bytes: Vec<u8>) -> Result<String> {
        transfer::upload_bytes(&self.api, bytes)
    }

    fn commit_file(&self, request: &api::CheckinRequest) -> Result<api::Revision> {
        let api = &self.api;
        let request = api::CheckinRequest {
            branch: api.branch.clone(),
            ..request.clone()
        };
        api.send(
            api.request(Method::POST, &api.repo_route("/checkin")?)
                .json(&request),
        )?
        .json()
    }

    fn commit_changeset(&self, request: &api::ChangesetRequest) -> Result<api::ChangesetResponse> {
        let api = &self.api;
        let request = api::ChangesetRequest {
            branch: api.branch.clone(),
            ..request.clone()
        };
        api.send(
            api.request(Method::POST, &api.repo_route("/changesets")?)
                .json(&request),
        )?
        .json()
    }

    fn path_history(&self, path: &str) -> Result<Vec<api::Revision>> {
        path_history_at(&self.api, path, None)
    }

    fn repo_history(&self, filter: Option<&str>, limit: usize) -> Result<Vec<api::Revision>> {
        repo_history_at(&self.api, filter, limit, None)
    }

    fn restore(&self, request: &api::RestoreRequest) -> Result<api::Revision> {
        let api = &self.api;
        let request = api::RestoreRequest {
            branch: api.branch.clone(),
            ..request.clone()
        };
        api.send(
            api.request(Method::POST, &api.repo_route("/restore")?)
                .json(&request),
        )?
        .json()
    }
}

/// The folder listing at `at` (a branch, tag or commit), or on the workspace's branch.
pub fn tree_at(api: &Api, path: Option<&str>, at: Option<&str>) -> Result<api::TreeListing> {
    let mut req = api.at_ref(api.get(&api.repo_route("/tree")?), at);
    if let Some(p) = path {
        req = req.query(&[("path", p)]);
    }
    let mut listing: api::TreeListing = api.send(req)?.json()?;
    let changes = listing
        .entries
        .iter_mut()
        .filter_map(|e| e.last_change.as_mut());
    from_commits(changes, &listing.commits);
    Ok(listing)
}

/// Gives each revision that leaves them to its commit the subject and time of that commit, from the `commits` of
/// its listing; `whole_messages` replaces the subject with the whole message where one is shown.
fn from_commits<'a>(
    revisions: impl IntoIterator<Item = &'a mut api::Revision>,
    commits: &[api::CommitSubject],
) {
    for r in revisions {
        let Some(c) = commits.iter().find(|c| c.id == r.commit) else {
            continue;
        };
        r.created_at.get_or_insert(c.created_at);
        r.message.get_or_insert_with(|| c.subject.clone());
    }
}

/// Whether the revision's message is its commit's: version 4 on, or no hash of its own.
fn on_commit(r: &api::Revision) -> bool {
    r.hash_version.is_none_or(|v| v >= 4)
}

/// Most ids `GET /commits/messages` takes in one request.
const MESSAGES_PER_REQUEST: usize = 100;

/// Gives each revision whose commit carries its message the whole message of that commit, read
/// in one request per 100 commits.
pub fn whole_messages(api: &Api, revisions: &mut [api::Revision]) -> Result<()> {
    let mut ids: Vec<&str> = Vec::new();
    for r in revisions.iter().filter(|r| on_commit(r)) {
        if !ids.contains(&r.commit.as_str()) {
            ids.push(&r.commit);
        }
    }
    let mut read: HashMap<String, String> = HashMap::new();
    for chunk in ids.chunks(MESSAGES_PER_REQUEST) {
        let req = api
            .get(&api.repo_route("/commits/messages")?)
            .query(&[("ids", chunk.join(","))]);
        let found: Vec<api::CommitMessage> = api.send(req)?.json()?;
        read.extend(found.into_iter().map(|m| (m.id, m.message)));
    }
    for r in revisions.iter_mut().filter(|r| on_commit(r)) {
        if let Some(message) = read.get(&r.commit) {
            r.message = Some(message.clone());
        }
    }
    Ok(())
}

/// What `at` names on the server: its kind and commit.
pub fn resolve_ref(api: &Api, at: &str) -> Result<api::ReadRef> {
    let req = api
        .get(&api.repo_route("/files")?)
        .query(&[("ref", at), ("limit", "1")]);
    let page: api::FilePage = api.send(req)?.json()?;
    Ok(page.at)
}

/// A file's bytes at `at`, written to `out`.
pub fn read_at(
    api: &Api,
    path: &str,
    at: Option<&str>,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let req = api
        .get(&api.repo_route("/content")?)
        .query(&[("path", path)]);
    api.send(api.at_ref(req, at))?.copy_to(out)?;
    Ok(())
}

/// The query for one page of a path's history, newest first.
fn path_query(path: &str, before: Option<&str>) -> Vec<(&'static str, String)> {
    let mut query = vec![
        ("path", path.to_string()),
        ("order", "newest".to_string()),
        ("limit", "200".to_string()),
    ];
    query.extend(before.map(|b| ("before", b.to_string())));
    query
}

/// A path's revisions, oldest first, in the history `at` contains.
pub fn path_history_at(api: &Api, path: &str, at: Option<&str>) -> Result<Vec<api::Revision>> {
    let mut revs: Vec<api::Revision> = Vec::new();
    let mut pager = Pager::new("history");
    loop {
        let query = path_query(path, pager.cursor());
        let mut page: api::HistoryPage = api
            .send(api.at_ref(api.get(&api.repo_route("/history")?).query(&query), at))?
            .json()?;
        from_commits(&mut page.revisions, &page.commits);
        let more = pager.advance(page.revisions.len(), page.next_cursor)?;
        revs.extend(page.revisions);
        if !more {
            revs.reverse();
            return Ok(revs);
        }
    }
}

/// The histories of `paths` as [`path_history_at`] gives them, without those the server does not give. Several are asked
/// for at once, unless that would take more requests than one for each.
pub fn path_histories_at(
    api: &Api,
    paths: &[&str],
    at: Option<&str>,
) -> BTreeMap<String, Vec<api::Revision>> {
    let mut out = BTreeMap::new();
    for group in filter_groups(paths) {
        if let [_, _, ..] = group[..]
            && let Some(mut all) = filtered_histories_at(api, &group, at)
        {
            out.append(&mut all);
            continue;
        }
        for path in group {
            if let Ok(all) = path_history_at(api, path, at) {
                out.insert(path.to_string(), all);
            }
        }
    }
    out
}

/// `paths` in groups whose names fit in one address; a name that no filter can hold is alone.
fn filter_groups<'a>(paths: &[&'a str]) -> Vec<Vec<&'a str>> {
    const LONGEST: usize = 4000;
    let (mut out, mut group, mut size) = (Vec::new(), Vec::new(), 0);
    for path in paths {
        if path.contains('\\') {
            out.push(vec![*path]);
            continue;
        }
        size += path.len();
        if size > LONGEST && !group.is_empty() {
            out.push(std::mem::take(&mut group));
            size = path.len();
        }
        group.push(*path);
    }
    if !group.is_empty() {
        out.push(group);
    }
    out
}

/// A glob that matches each of `paths` and, as a name without a folder matches anywhere, at most a few others.
fn filter_of(paths: &[&str]) -> String {
    let literal = |path: &&str| -> String {
        path.chars()
            .map(|c| match c {
                '*' | '?' | '[' | ']' | '{' | '}' | ',' => format!("[{c}]"),
                c => c.to_string(),
            })
            .collect()
    };
    format!(
        "{{{}}}",
        paths.iter().map(literal).collect::<Vec<_>>().join(",")
    )
}

fn filtered_histories_at(
    api: &Api,
    paths: &[&str],
    at: Option<&str>,
) -> Option<BTreeMap<String, Vec<api::Revision>>> {
    let filter = filter_of(paths);
    let mut out: BTreeMap<String, Vec<api::Revision>> =
        paths.iter().map(|p| (p.to_string(), Vec::new())).collect();
    let mut pager = Pager::scan("history");
    for _ in paths {
        let mut page = repo_history_page(api, Some(&filter), 200, pager.cursor(), at).ok()?;
        from_commits(&mut page.revisions, &page.commits);
        let more = pager.advance(page.revisions.len(), page.next_cursor).ok()?;
        for r in page.revisions {
            if let Some(all) = out.get_mut(&r.path) {
                all.push(r);
            }
        }
        if !more {
            // Read newest first; a shared version has no number to sort by.
            out.values_mut().for_each(|all| all.reverse());
            return Some(out);
        }
    }
    None
}

/// One page of the newest-first revisions the history `at` contains, from the cursor `before` on.
pub fn repo_history_page(
    api: &Api,
    filter: Option<&str>,
    limit: usize,
    before: Option<&str>,
    at: Option<&str>,
) -> Result<api::HistoryPage> {
    let mut query = vec![("limit", limit.to_string())];
    query.extend(filter.map(|f| ("filter", f.to_string())));
    query.extend(before.map(|b| ("before", b.to_string())));
    api.send(api.at_ref(api.get(&api.repo_route("/history")?).query(&query), at))?
        .json()
}

/// Newest-first revisions across the history `at` contains, up to `limit`.
pub fn repo_history_at(
    api: &Api,
    filter: Option<&str>,
    limit: usize,
    at: Option<&str>,
) -> Result<Vec<api::Revision>> {
    let mut revs: Vec<api::Revision> = Vec::new();
    // A filtered history is a budgeted scan: its pages may be empty while the cursor moves on.
    let mut pager = match filter {
        Some(_) => Pager::scan("history"),
        None => Pager::new("history"),
    };
    while revs.len() < limit {
        let most = (limit - revs.len()).min(200);
        let mut page = repo_history_page(api, filter, most, pager.cursor(), at)?;
        from_commits(&mut page.revisions, &page.commits);
        let more = pager.advance(page.revisions.len(), page.next_cursor)?;
        revs.extend(page.revisions);
        if !more {
            break;
        }
    }
    Ok(revs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::transport::canned::api_with;

    fn page(ids: &[u64], next: Option<&str>) -> String {
        let revs: Vec<_> = ids
            .iter()
            .map(|id| {
                serde_json::json!({
                    "id": id, "path": "a", "content": "c", "author": "u", "message": "m",
                    "created_at": "2026-10-08T09:00:00Z", "commit": "c", "hash": "h",
                    "file_mode": "100644", "hash_version": 2, "deleted": false,
                    "restored_from": null, "previous": null, "base": null, "mode": null,
                    "changeset": null, "author_identity": null, "legacy_content": null,
                })
            })
            .collect();
        serde_json::json!({
            "revisions": revs, "next_cursor": next,
            "ref": {"kind": "branch", "name": "main", "commit": "c"},
        })
        .to_string()
    }

    #[test]
    fn a_paths_history_follows_the_cursor_in_pages_of_200() {
        let (api, canned) = api_with(vec![page(&[3, 2], Some("2")), page(&[1], None)]);
        let revs = PynServer::new(api).path_history("a").unwrap();
        assert_eq!(
            revs.iter().map(|r| r.id.unwrap()).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        let seen = canned.seen.lock().unwrap();
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert!(seen[0].contains(&pair("limit", "200")) && seen[0].contains(&pair("path", "a")));
        assert!(seen.iter().all(|q| q.contains(&pair("order", "newest"))));
        assert!(!seen[0].iter().any(|(k, _)| k == "before"));
        assert!(seen[1].contains(&pair("before", "2")));
    }

    #[test]
    fn a_snapshot_is_read_at_its_first_pages_commit_when_the_head_moves() {
        let page = |commit: &str, path: &str, next: Option<&str>| {
            serde_json::json!({
                "commit": commit, "next_after": next,
                "entries": [{
                    "path": path, "mode": "shared", "revision": null, "content": "h",
                    "file_mode": "100644",
                }],
            })
            .to_string()
        };
        let (api, canned) = api_with(vec![page("c1", "a", Some("a")), page("c2", "b", None)]);
        let (commit, entries) = PynServer::new(api).snapshot(None).unwrap();
        assert_eq!((commit.as_deref(), entries.len()), (Some("c1"), 2));
        let seen = canned.seen.lock().unwrap();
        assert!(seen[1].contains(&("commit".to_string(), "c1".to_string())));
    }

    #[test]
    fn a_stalled_history_cursor_stops_with_an_error() {
        let (api, _) = api_with(vec![page(&[], Some("1"))]);
        let err = PynServer::new(api).path_history("a").unwrap_err();
        assert!(err.to_string().contains("empty history page"), "{err}");

        let (api, canned) = api_with(vec![page(&[1], Some("1")), page(&[2], Some("1"))]);
        let err = path_history_at(&api, "a", None).unwrap_err();
        assert!(
            err.to_string().contains("repeated a history cursor"),
            "{err}"
        );
        assert_eq!(canned.seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_filtered_history_scan_may_page_through_empty_pages() {
        let (api, _) = api_with(vec![page(&[], Some("s1")), page(&[4], None)]);
        let revs = repo_history_at(&api, Some("*.c"), 10, None).unwrap();
        assert_eq!(revs.iter().map(|r| r.id.unwrap()).collect::<Vec<_>>(), [4]);

        let (api, _) = api_with(vec![page(&[], Some("s1")), page(&[], Some("s1"))]);
        assert!(repo_history_at(&api, Some("*.c"), 10, None).is_err());
        let (api, _) = api_with(vec![page(&[], Some("s1"))]);
        assert!(repo_history_at(&api, None, 10, None).is_err());
    }

    fn v4(id: u64, commit: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "path": format!("f{id}"), "content": "c", "author": "u", "message": null,
            "created_at": null, "commit": commit, "hash": "h", "file_mode": "100644",
            "hash_version": 4, "deleted": false, "restored_from": null, "previous": null,
            "base": null, "mode": null, "changeset": null, "author_identity": null,
            "legacy_content": null,
        })
    }

    fn subject(commit: &str) -> serde_json::Value {
        serde_json::json!({
            "id": commit, "subject": format!("subject of {commit}"), "subject_truncated": false,
            "has_body": true, "author": {"name": "u", "email": "u@x", "offset_minutes": 0},
            "created_at": "2026-10-08T09:00:00Z",
        })
    }

    #[test]
    fn a_folder_listing_of_commits_with_bodies_reads_no_message() {
        let commits: Vec<String> = (0..300).map(|n| format!("c{n}")).collect();
        let entries: Vec<_> = commits
            .iter()
            .enumerate()
            .map(|(n, c)| {
                serde_json::json!({
                    "name": format!("f{n}"), "path": format!("f{n}"), "kind": "file",
                    "mode": "exclusive", "last_change": v4(n as u64 + 1, c), "lock": null,
                })
            })
            .collect();
        let listing = serde_json::json!({
            "path": "", "entries": entries,
            "commits": commits.iter().map(|c| subject(c)).collect::<Vec<_>>(),
            "ref": {"kind": "branch", "name": "main", "commit": "c0"},
        });
        let (api, canned) = api_with(vec![listing.to_string()]);
        let listing = tree_at(&api, None, None).unwrap();
        assert_eq!(
            canned.seen.lock().unwrap().len(),
            1,
            "only the listing is read"
        );
        let last = listing.entries[7].last_change.as_ref().unwrap();
        assert_eq!(last.message.as_deref(), Some("subject of c7"));
        assert!(last.created_at.is_some());
    }

    /// A shared version built from its commit: no number and no hash.
    fn unnumbered(commit: &str) -> serde_json::Value {
        let mut r = v4(0, commit);
        for field in ["id", "hash", "hash_version"] {
            r[field] = serde_json::Value::Null;
        }
        r
    }

    fn newest_first(revs: Vec<serde_json::Value>, next: Option<&str>) -> String {
        serde_json::json!({
            "revisions": revs, "next_cursor": next,
            "ref": {"kind": "branch", "name": "main", "commit": "c"},
        })
        .to_string()
    }

    #[test]
    fn a_history_with_unnumbered_versions_is_given_oldest_first() {
        let pages = || {
            vec![
                newest_first(vec![unnumbered("c4"), v4(2, "c3")], Some("x")),
                newest_first(vec![unnumbered("c2"), v4(1, "c1")], None),
            ]
        };
        let commits = |revs: &[api::Revision]| -> Vec<String> {
            revs.iter().map(|r| r.commit.clone()).collect()
        };
        let (api, _) = api_with(pages());
        let revs = path_history_at(&api, "a", None).unwrap();
        assert_eq!(commits(&revs), ["c1", "c2", "c3", "c4"]);

        let (api, _) = api_with(pages());
        let (found, all) = PynServer::new(api).path_revision("a", 1).unwrap();
        assert_eq!(found.unwrap().commit, "c1");
        assert_eq!(commits(&all.unwrap()), ["c1", "c2", "c3", "c4"]);

        // a page that reaches the number ends the read
        let (api, canned) = api_with(pages());
        let (found, all) = PynServer::new(api).path_revision("a", 2).unwrap();
        assert_eq!(found.unwrap().commit, "c3");
        assert!(all.is_none());
        assert_eq!(canned.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_version_without_a_hash_takes_its_commits_message() {
        let mut revs = vec![serde_json::from_value::<api::Revision>(unnumbered("c1")).unwrap()];
        let found = serde_json::json!([{"id": "c1", "message": "subject\n\nbody"}]);
        let (api, _) = api_with(vec![found.to_string()]);
        whole_messages(&api, &mut revs).unwrap();
        assert_eq!(revs[0].message.as_deref(), Some("subject\n\nbody"));
    }

    #[test]
    fn a_revision_lookup_reads_no_message() {
        let page = serde_json::json!({
            "revisions": [v4(2, "c2"), v4(1, "c1")], "commits": [subject("c1"), subject("c2")],
            "next_cursor": null, "ref": {"kind": "branch", "name": "main", "commit": "c2"},
        });
        let (api, canned) = api_with(vec![page.to_string()]);
        let found = PynServer::new(api)
            .path_revision("a", 2)
            .unwrap()
            .0
            .unwrap();
        assert_eq!(found.message.as_deref(), Some("subject of c2"));
        assert_eq!(canned.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn whole_messages_are_read_once_per_hundred_commits() {
        let mut revs: Vec<api::Revision> = (0..150)
            .map(|n| serde_json::from_value(v4(n, &format!("c{}", n % 120))).unwrap())
            .collect();
        let mut old: api::Revision = serde_json::from_value(v4(200, "old")).unwrap();
        old.hash_version = Some(2);
        old.message = Some("as written".into());
        revs.push(old);
        let answer = |range: std::ops::Range<u32>| {
            let found: Vec<_> = range
                .map(|n| serde_json::json!({"id": format!("c{n}"), "message": format!("s{n}\n\nbody")}))
                .collect();
            serde_json::Value::from(found).to_string()
        };
        let (api, canned) = api_with(vec![answer(0..100), answer(100..120)]);
        whole_messages(&api, &mut revs).unwrap();
        let seen = canned.seen.lock().unwrap();
        let sizes: Vec<usize> = seen.iter().map(|q| q[0].1.split(',').count()).collect();
        assert_eq!(sizes, [100, 20], "each commit is named once");
        assert_eq!(revs[125].message.as_deref(), Some("s5\n\nbody"));
        assert_eq!(revs[150].message.as_deref(), Some("as written"));
    }

    #[test]
    fn every_listing_through_all_pages_refuses_a_stalled_cursor() {
        let locks = |next: &str| serde_json::json!({"locks": [], "next_after": next}).to_string();
        let (api, canned) = api_with(vec![locks("p")]);
        let err = api.list_locks().unwrap_err();
        assert!(err.to_string().contains("empty list page"), "{err}");
        assert_eq!(canned.seen.lock().unwrap().len(), 1);
    }
}
