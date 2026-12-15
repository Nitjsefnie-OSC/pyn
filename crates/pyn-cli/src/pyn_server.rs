//! The backend for a repository hosted on a pyn server, over its HTTP API.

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
}

impl PynServer {
    pub fn new(api: Api) -> Self {
        Self {
            api,
            store: None,
            branch: String::new(),
        }
    }

    pub fn with_store(mut self, store: Option<LocalStore>, branch: String) -> Self {
        self.store = store;
        self.branch = branch;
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

    /// Revision `id` of `path` on the branch, paging the oldest-first history only until a page reaches it.
    pub fn path_revision(&self, path: &str, id: u64) -> Result<Option<api::Revision>> {
        let api = &self.api;
        let mut pager = Pager::new("history");
        loop {
            let mut query = vec![("path", path.to_string()), ("limit", "200".to_string())];
            query.extend(pager.cursor().map(|b| ("before", b.to_string())));
            let page: api::HistoryPage = api
                .send(api.on_branch(api.get(&api.repo_route("/history")?).query(&query)))?
                .json()?;
            let reached = page.revisions.last().is_some_and(|r| r.id >= id);
            let more = pager.advance(page.revisions.len(), page.next_cursor)?;
            if let Some(found) = page.revisions.into_iter().find(|r| r.id == id) {
                return Ok(Some(found));
            }
            if reached || !more {
                return Ok(None);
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
        loop {
            let mut req = api.get(&api.repo_route("/snapshot")?);
            req = match commit {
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
            if !more {
                return Ok((page.commit, all));
            }
        }
    }

    fn blob(&self, id: &str, probe: Option<usize>) -> Result<Vec<u8>> {
        let Some(store) = &self.store else {
            anyhow::bail!("this home does not serve objects by id");
        };
        let mut bytes = store.blob(self, id)?;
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

    fn download(&self, path: &str, revision: Option<u64>, dest: &Path) -> Result<(u64, String)> {
        transfer::download(&self.api, path, revision, dest)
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
    api.send(req)?.json()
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

/// A path's revisions, oldest first, in the history `at` contains.
pub fn path_history_at(api: &Api, path: &str, at: Option<&str>) -> Result<Vec<api::Revision>> {
    let mut revs: Vec<api::Revision> = Vec::new();
    let mut pager = Pager::new("history");
    loop {
        let mut query = vec![("path", path.to_string()), ("limit", "200".to_string())];
        query.extend(pager.cursor().map(|b| ("before", b.to_string())));
        let page: api::HistoryPage = api
            .send(api.at_ref(api.get(&api.repo_route("/history")?).query(&query), at))?
            .json()?;
        let more = pager.advance(page.revisions.len(), page.next_cursor)?;
        revs.extend(page.revisions);
        if !more {
            return Ok(revs);
        }
    }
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
        let mut query = vec![("limit", (limit - revs.len()).min(200).to_string())];
        query.extend(filter.map(|f| ("filter", f.to_string())));
        query.extend(pager.cursor().map(|b| ("before", b.to_string())));
        let page: api::HistoryPage = api
            .send(api.at_ref(api.get(&api.repo_route("/history")?).query(&query), at))?
            .json()?;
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
        let (api, canned) = api_with(vec![page(&[1, 2], Some("2")), page(&[3], None)]);
        let revs = PynServer::new(api).path_history("a").unwrap();
        assert_eq!(revs.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2, 3]);
        let seen = canned.seen.lock().unwrap();
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert!(seen[0].contains(&pair("limit", "200")) && seen[0].contains(&pair("path", "a")));
        assert!(!seen[0].iter().any(|(k, _)| k == "before"));
        assert!(seen[1].contains(&pair("before", "2")));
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
        assert_eq!(revs.iter().map(|r| r.id).collect::<Vec<_>>(), [4]);

        let (api, _) = api_with(vec![page(&[], Some("s1")), page(&[], Some("s1"))]);
        assert!(repo_history_at(&api, Some("*.c"), 10, None).is_err());
        let (api, _) = api_with(vec![page(&[], Some("s1"))]);
        assert!(repo_history_at(&api, None, 10, None).is_err());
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
