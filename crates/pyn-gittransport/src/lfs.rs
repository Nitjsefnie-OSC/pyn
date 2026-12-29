//! A Git LFS Batch API client with the `basic` and `tus` transfers: endpoint resolution, credentials through git's credential
//! flow, verified resumable downloads and uploads. No LFS program is involved.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, mpsc};
use std::time::{Duration, SystemTime};

use pyn_git::Config;
use reqwest::Url;
use reqwest::blocking::{Body, Client as Http, RequestBuilder, Response};
use reqwest::header::{ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, RANGE};
use reqwest::redirect::Policy;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::credential::{Flow, Offer, Prompt};
use crate::env::Env;
use crate::error::{Error, Result};
use crate::http::{build_client, tls_hint};
use crate::lfs_ssh::{Grant, Renewal, Resolved, lapsing};
use crate::operation::ids_note;
use crate::plaintext::Plaintext;
use crate::url::{RemoteUrl, redact_text, rewrite, scoped_values};

pub(crate) const MEDIA: &str = "application/vnd.git-lfs+json";
const BATCH_SIZE: usize = 100;
const MAX_REDIRECTS: usize = 10;
const DEFAULT_CONCURRENCY: usize = 8;
const TUS_VERSION: &str = "1.0.0";
/// Passes at one object's upload (HEAD, then PATCH) that bring the server no further before the upload is given up.
const TUS_ATTEMPTS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub oid: String,
    pub size: u64,
}

/// A 413 for the bytes of an object's upload.
#[derive(Debug, thiserror::Error)]
#[error("{oid}: the upload was refused with 413 Payload Too Large")]
pub struct TooLarge {
    pub oid: String,
    /// The size of the refused request.
    pub sent: u64,
    /// What the LFS server said; `None` when the answer came from something in front of it.
    pub server: Option<String>,
    /// The transfer sends each object in one request, so no part size makes the request smaller.
    pub whole: bool,
    /// How many other objects failed.
    pub more: usize,
}

pub(crate) fn lfs(msg: impl Into<String>) -> Error {
    Error::Lfs(msg.into())
}

/// The LFS endpoint for `remote`: `remote.<name>.lfspushurl` and `lfs.pushurl` (pushing only), `remote.<name>.lfsurl`,
/// `lfs.url`, else derived from the remote's own URL by appending `.git/info/lfs`.
pub fn endpoint(
    config: &Config,
    remote: Option<&str>,
    remote_url: Option<&str>,
    push: bool,
) -> Result<Url> {
    let keyed = |k: &str| remote.and_then(|r| config.get(&format!("remote.{r}.{k}")));
    let explicit = push
        .then(|| keyed("lfspushurl").or_else(|| config.get("lfs.pushurl")))
        .flatten()
        .or_else(|| keyed("lfsurl"))
        .or_else(|| config.get("lfs.url"))
        .filter(|v| !v.is_empty());
    let url = match explicit {
        Some(raw) => Url::parse(raw).map_err(|_| lfs("lfs.url is not a valid URL"))?,
        None => {
            let remote_url = remote_url.ok_or_else(|| {
                lfs("no LFS endpoint: the repository has no remote and lfs.url is not set")
            })?;
            let RemoteUrl::Http(mut url) = RemoteUrl::parse(&rewrite(config, remote_url, push))?
            else {
                return Err(lfs(format!(
                    "no LFS endpoint can be derived from '{}': set lfs.url",
                    redact_text(remote_url)
                )));
            };
            let path = url.path().trim_end_matches('/').to_owned();
            let git = if path.ends_with(".git") { "" } else { ".git" };
            url.set_path(&format!("{path}{git}/info/lfs"));
            url.set_query(None);
            url.set_fragment(None);
            url
        }
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Err(lfs(format!(
            "the LFS endpoint must be http or https, not {}",
            url.scheme()
        )));
    }
    Ok(url)
}

#[derive(Deserialize)]
struct BatchResponse {
    transfer: Option<String>,
    #[serde(default)]
    objects: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    oid: String,
    #[serde(default)]
    actions: HashMap<String, Action>,
    error: Option<ObjectError>,
}

#[derive(Deserialize)]
struct Action {
    href: String,
    #[serde(default)]
    header: HashMap<String, String>,
}

#[derive(Deserialize)]
struct ObjectError {
    code: Option<u16>,
    message: Option<String>,
}

type Origin = (String, String, Option<u16>);

fn origin(u: &Url) -> Origin {
    (
        u.scheme().to_owned(),
        u.host_str().unwrap_or("").to_ascii_lowercase(),
        u.port_or_known_default(),
    )
}

/// Credential state shared by the transfer threads; `generation` counts credential changes.
struct Session {
    flow: Flow,
    auth: Option<Offer>,
    unconfirmed: bool,
    generation: u64,
    grant: Option<Grant>,
}

pub struct Client {
    http: Http,
    plaintext: Plaintext,
    pub(crate) base: Url,
    session: Mutex<Session>,
    renewal: Option<Renewal>,
    extra_headers: Vec<(String, String)>,
    concurrency: usize,
    tus: bool,
    part_size: u64,
    deadline: Option<std::time::Instant>,
}

/// A bounded redirect policy that never leads to plain `http` on another machine without the opt-out.
fn redirects(plaintext: Plaintext) -> Policy {
    Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match plaintext.check(attempt.url()) {
            Ok(()) => attempt.follow(),
            Err(why) => attempt.error(why),
        }
    })
}

/// `lfs.concurrenttransfers`: a positive integer, 8 when unset.
fn concurrency(config: &Config) -> Result<usize> {
    match config.get("lfs.concurrenttransfers") {
        None => Ok(DEFAULT_CONCURRENCY),
        Some(v) => v
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                lfs(format!(
                    "lfs.concurrenttransfers must be a positive integer, not '{v}'"
                ))
            }),
    }
}

/// Runs `work` over `jobs` on up to `workers` scoped threads, handing each result to `done` on the calling thread
/// as it arrives. One worker runs inline.
fn pool<T: Sync, R: Send>(
    jobs: &[T],
    workers: usize,
    work: &(dyn Fn(&T) -> R + Sync),
    mut done: impl FnMut(usize, R),
) {
    if workers <= 1 || jobs.len() <= 1 {
        for (i, job) in jobs.iter().enumerate() {
            done(i, work(job));
        }
        return;
    }
    let next = &AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        for _ in 0..workers.min(jobs.len()) {
            let tx = tx.clone();
            s.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else { break };
                    if tx.send((i, work(job))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (i, r) in rx {
            done(i, r);
        }
    });
}

impl Client {
    /// `base` is the endpoint (ending in `info/lfs`); a user name and password in it are offered first.
    pub fn new(base: Url, config: &Config, env: &Env, prompt: Box<dyn Prompt>) -> Result<Self> {
        let plaintext = Plaintext::new(config, env);
        let http = build_client(config, env, &base, redirects(plaintext.clone()))?;
        let extra_headers = scoped_values(config, "http", "extraheader", &base)
            .into_iter()
            .filter_map(|h| h.split_once(':'))
            .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
            .collect();
        let concurrency = concurrency(config)?;
        let tus = config.get_bool("lfs.tustransfers")?.unwrap_or(true);
        let flow = Flow::new(config.clone(), env.clone(), prompt, &base);
        let mut base = base;
        let _ = base.set_username("");
        let _ = base.set_password(None);
        Ok(Self {
            http,
            plaintext,
            base,
            session: Mutex::new(Session {
                flow,
                auth: None,
                unconfirmed: false,
                generation: 0,
                grant: None,
            }),
            renewal: None,
            extra_headers,
            concurrency,
            tus,
            part_size: u64::MAX,
            deadline: None,
        })
    }

    /// A client for a resolved endpoint: the headers a remote granted go on every request to it, and are renewed
    /// when they lapse.
    pub fn from_resolved(
        resolved: Resolved,
        config: &Config,
        env: &Env,
        prompt: Box<dyn Prompt>,
    ) -> Result<Self> {
        let mut c = Self::new(resolved.base, config, env, prompt)?;
        c.session().grant = resolved.grant;
        c.renewal = resolved.renewal;
        Ok(c)
    }

    /// Asks the remote again when the grant is about to lapse; the lock is not held while it runs.
    fn renew(&self) -> Result<()> {
        let Some(renewal) = &self.renewal else {
            return Ok(());
        };
        let now = SystemTime::now();
        if !self
            .session()
            .grant
            .as_ref()
            .is_some_and(|g| lapsing(g.expires, now))
        {
            return Ok(());
        }
        let fresh = renewal.grant(now)?;
        self.session().grant = Some(fresh);
        Ok(())
    }

    fn session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn shown(&self) -> String {
        RemoteUrl::Http(self.base.clone()).display()
    }

    /// Limits every request from now on to `limit` in total.
    pub fn limit_total_time(&mut self, limit: std::time::Duration) {
        self.deadline = Some(std::time::Instant::now() + limit);
    }

    /// Limits the bytes one tus PATCH carries; without a limit each sends the rest of the object.
    pub fn limit_part_size(&mut self, bytes: u64) {
        self.part_size = bytes.max(1);
    }

    /// Sends the request `make` builds; credentials go only to the endpoint's host, and a 401 asks the next source.
    pub(crate) fn send(
        &self,
        url: &Url,
        headers: &[(String, String)],
        make: &dyn Fn(&Http) -> io::Result<RequestBuilder>,
    ) -> Result<Response> {
        self.plaintext.check(url).map_err(lfs)?;
        let home = origin(url) == origin(&self.base);
        if home {
            self.renew()?;
        }
        let granted = match (home, self.session().grant.as_ref()) {
            (true, Some(g)) => g.header.clone(),
            _ => Vec::new(),
        };
        let own_auth = headers
            .iter()
            .chain(&granted)
            .any(|(n, _)| n.eq_ignore_ascii_case("authorization"));
        loop {
            let (auth, generation) = {
                let st = self.session();
                (st.auth.clone(), st.generation)
            };
            let mut req = make(&self.http)?;
            if let Some(at) = self.deadline {
                let left = at.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(lfs("the server did not answer in time".to_string()));
                }
                req = req.timeout(left);
            }
            for (n, v) in headers {
                req = req.header(n.as_str(), v.as_str());
            }
            for (n, v) in &granted {
                req = req.header(n.as_str(), v.as_str());
            }
            if home {
                for (n, v) in &self.extra_headers {
                    req = req.header(n.as_str(), v.as_str());
                }
                if let (false, Some(a)) = (own_auth, &auth) {
                    req = req.basic_auth(
                        a.cred.username.as_deref().unwrap_or(""),
                        a.cred.password.as_deref(),
                    );
                }
            }
            let resp = req.send().map_err(|e| {
                let mut hint = tls_hint(&e, url);
                if let (true, Some(why)) = (e.is_redirect(), std::error::Error::source(&e)) {
                    hint = format!(": {}", redact_text(&why.to_string()));
                }
                lfs(format!(
                    "{}: {}{hint}",
                    RemoteUrl::Http(url.clone()).display(),
                    redact_text(&e.without_url().to_string())
                ))
            })?;
            let status = resp.status();
            if status.as_u16() == 401 && home && !own_auth {
                let mut st = self.session();
                if st.generation == generation {
                    if let Some(a) = st.auth.take() {
                        st.flow.reject(&a, &self.base);
                    }
                    match st.flow.next(&self.base)? {
                        Some(offer) => {
                            st.auth = Some(offer);
                            st.unconfirmed = true;
                            st.generation += 1;
                        }
                        None => {
                            return Err(lfs(format!(
                                "Authentication failed for '{}'",
                                self.shown()
                            )));
                        }
                    }
                }
                continue;
            }
            if status.is_success() {
                let mut st = self.session();
                if st.unconfirmed && st.generation == generation {
                    st.unconfirmed = false;
                    if let Some(a) = st.auth.clone() {
                        st.flow.approve(&a, &self.base);
                    }
                }
            }
            return Ok(resp);
        }
    }

    /// Asks the server what to do with `objects`; the adapter it chose comes back with the entries.
    fn batch(&self, operation: &str, objects: &[Object]) -> Result<(Transfer, Vec<Entry>)> {
        let mut url = self.base.clone();
        let path = format!("{}/objects/batch", url.path().trim_end_matches('/'));
        url.set_path(&path);
        let body = serde_json::json!({
            "operation": operation,
            "transfers": if operation == "upload" && self.tus { vec!["tus", "basic"] } else { vec!["basic"] },
            "hash_algo": "sha256",
            "objects": objects.iter().map(|o| serde_json::json!({"oid": o.oid, "size": o.size})).collect::<Vec<_>>(),
        })
        .to_string();
        let resp = self.send(&url, &[], &|c| {
            Ok(c.post(url.clone())
                .header(ACCEPT, MEDIA)
                .header(CONTENT_TYPE, MEDIA)
                .body(body.clone()))
        })?;
        let status = resp.status();
        if !status.is_success() {
            let ids = ids_note(status.as_u16(), resp.headers());
            let text = resp.text().unwrap_or_default();
            return Err(status_error(status.as_u16(), &text, &self.shown(), &ids));
        }
        let parsed: BatchResponse = serde_json::from_reader(resp).map_err(|e| {
            lfs(format!(
                "the LFS server sent an unreadable batch response: {e}"
            ))
        })?;
        let transfer = match parsed.transfer.as_deref() {
            None | Some("basic") => Transfer::Basic,
            Some("tus") if operation == "upload" && self.tus => Transfer::Tus,
            Some(_) => {
                return Err(lfs(
                    "the LFS server chose a transfer adapter that was not offered",
                ));
            }
        };
        Ok((transfer, parsed.objects))
    }

    fn action_url(&self, action: &Action) -> Result<Url> {
        let url =
            Url::parse(&action.href).map_err(|_| lfs("the LFS server sent an invalid URL"))?;
        if !matches!(url.scheme(), "http" | "https")
            || (self.base.scheme() == "https" && url.scheme() != "https")
        {
            return Err(lfs(format!(
                "the LFS server sent a {} URL, which pyn does not use",
                url.scheme()
            )));
        }
        Ok(url)
    }

    /// Downloads `objects` into `tmp`, verifies size and sha256 and hands each to `install`. Every object that can be
    /// had is installed; the error names the ones that could not.
    pub fn download(
        &mut self,
        objects: &[Object],
        tmp: &Path,
        install: &mut dyn FnMut(&Object, &Path) -> Result<()>,
    ) -> Result<()> {
        std::fs::create_dir_all(tmp)?;
        let mut failures = Vec::new();
        for chunk in unique(objects).chunks(BATCH_SIZE) {
            let (_, entries) = self.batch("download", chunk)?;
            let mut outcomes: Vec<Option<Error>> = Vec::with_capacity(chunk.len());
            let mut jobs = Vec::new();
            for (i, object) in chunk.iter().enumerate() {
                outcomes.push(match entries.iter().find(|e| e.oid == object.oid) {
                    None => Some(lfs("the LFS server did not answer for it")),
                    Some(e) => match (&e.error, e.actions.get("download")) {
                        (Some(err), _) => Some(object_error(err)),
                        (None, None) => Some(lfs("the LFS server offers no download for it")),
                        (None, Some(action)) => {
                            jobs.push((i, object, action));
                            None
                        }
                    },
                });
            }
            pool(
                &jobs,
                self.concurrency,
                &|(_, object, action)| self.fetch_one(object, action, tmp),
                |n, fetched| {
                    if let Some(&(i, object, _)) = jobs.get(n)
                        && let Some(slot) = outcomes.get_mut(i)
                    {
                        *slot = fetched.and_then(|path| install(object, &path)).err();
                    }
                },
            );
            for (object, outcome) in chunk.iter().zip(outcomes) {
                if let Some(e) = outcome {
                    failures.push((object.oid.clone(), e));
                }
            }
        }
        summarize(failures)
    }

    fn fetch_one(&self, object: &Object, action: &Action, tmp: &Path) -> Result<PathBuf> {
        let url = self.action_url(action)?;
        let headers: Vec<_> = action.header.clone().into_iter().collect();
        let part = tmp.join(format!("{}.part", object.oid));
        for attempt in 0..2 {
            let mut have = std::fs::metadata(&part).map_or(0, |m| m.len());
            if have > object.size {
                let _ = std::fs::remove_file(&part);
                have = 0;
            }
            if have < object.size || object.size == 0 {
                let resp = self.send(&url, &headers, &|c| {
                    let r = c.get(url.clone());
                    Ok(if have > 0 {
                        r.header(RANGE, format!("bytes={have}-"))
                    } else {
                        r
                    })
                })?;
                match resp.status().as_u16() {
                    200 => write_body(resp, &part, false)?,
                    206 if have > 0 => write_body(resp, &part, true)?,
                    416 if attempt == 0 => {
                        let _ = std::fs::remove_file(&part);
                        continue;
                    }
                    code => {
                        let ids = ids_note(code, resp.headers());
                        let shown = RemoteUrl::Http(url).display();
                        return Err(status_error(code, "", &shown, &ids));
                    }
                }
            }
            if verify(&part, object)? {
                return Ok(part);
            }
            let _ = std::fs::remove_file(&part);
            if attempt == 1 {
                return Err(lfs(
                    "the downloaded content does not match its size and sha256",
                ));
            }
        }
        Err(lfs("the download could not be completed"))
    }

    /// Offers `objects` to the server and uploads those it lacks, reading each through `open`. Returns how many were
    /// sent.
    pub fn upload(
        &mut self,
        objects: &[Object],
        open: &(dyn Fn(&Object) -> io::Result<File> + Sync),
    ) -> Result<usize> {
        let (mut failures, mut sent) = (Vec::new(), 0);
        for chunk in unique(objects).chunks(BATCH_SIZE) {
            let (transfer, entries) = self.batch("upload", chunk)?;
            let mut outcomes: Vec<Option<Error>> = Vec::with_capacity(chunk.len());
            let mut jobs = Vec::new();
            for (i, object) in chunk.iter().enumerate() {
                let Some(entry) = entries.iter().find(|e| e.oid == object.oid) else {
                    outcomes.push(Some(lfs("the LFS server did not answer for it")));
                    continue;
                };
                if let Some(err) = &entry.error {
                    outcomes.push(Some(object_error(err)));
                    continue;
                }
                if let Some(put) = entry.actions.get("upload") {
                    jobs.push((i, object, put, entry.actions.get("verify")));
                }
                outcomes.push(None);
            }
            pool(
                &jobs,
                self.concurrency,
                &|(_, object, put, verify)| {
                    match transfer {
                        Transfer::Basic => self.put_one(object, put, open),
                        Transfer::Tus => self.tus_one(object, put, open),
                    }
                    .and_then(|()| match verify {
                        Some(action) => self.verify_upload(object, action),
                        None => Ok(()),
                    })
                },
                |n, put| {
                    match put {
                        Ok(()) => sent += 1,
                        Err(e) => {
                            if let Some(slot) = jobs.get(n).and_then(|j| outcomes.get_mut(j.0)) {
                                *slot = Some(e);
                            }
                        }
                    };
                },
            );
            for (object, outcome) in chunk.iter().zip(outcomes) {
                if let Some(e) = outcome {
                    failures.push((object.oid.clone(), e));
                }
            }
        }
        summarize(failures).map(|()| sent)
    }

    fn put_one(
        &self,
        object: &Object,
        put: &Action,
        open: &(dyn Fn(&Object) -> io::Result<File> + Sync),
    ) -> Result<()> {
        let url = self.action_url(put)?;
        let headers: Vec<_> = put.header.clone().into_iter().collect();
        let resp = self.send(&url, &headers, &|c| {
            Ok(c.put(url.clone())
                .header(CONTENT_TYPE, "application/octet-stream")
                .header(CONTENT_LENGTH, object.size)
                .body(Body::sized(open(object)?, object.size)))
        })?;
        if !resp.status().is_success() {
            return Err(refusal(resp, object, object.size, Transfer::Basic, url));
        }
        Ok(())
    }

    /// Uploads over tus: ask where the server stands (creating the upload if it is new), send the rest in parts, and
    /// after an interruption ask again and continue from there.
    fn tus_one(
        &self,
        object: &Object,
        put: &Action,
        open: &(dyn Fn(&Object) -> io::Result<File> + Sync),
    ) -> Result<()> {
        let mut url = self.action_url(put)?;
        let mut headers: Vec<_> = put.header.clone().into_iter().collect();
        headers.push(("Tus-Resumable".into(), TUS_VERSION.into()));
        let mut interrupted = None;
        let mut confirmed = None;
        // Only passing the furthest offset renews the attempts, or a server that loses parts would keep this going.
        let (mut furthest, mut stalled) = (0, 0);
        while stalled < TUS_ATTEMPTS {
            let offset = match confirmed.take() {
                Some(offset) => offset,
                None => {
                    if stalled > 0 {
                        // The server may still be finishing the request that broke off.
                        std::thread::sleep(Duration::from_millis(200 * stalled as u64));
                    }
                    match self.tus_offset(&url, &headers, object)? {
                        Some(offset) => offset,
                        None => {
                            url = self.tus_create(&url, &headers, object)?;
                            0
                        }
                    }
                }
            };
            if offset > object.size {
                return Err(lfs("the LFS server holds more of the upload than its size"));
            }
            if offset == object.size && object.size > 0 {
                return Ok(());
            }
            if offset > furthest {
                (furthest, stalled, interrupted) = (offset, 0, None);
            }
            let len = (object.size - offset).min(self.part_size);
            let patch = self.send(&url, &headers, &|c| {
                let mut file = open(object)?;
                file.seek(SeekFrom::Start(offset))?;
                Ok(c.patch(url.clone())
                    .header(CONTENT_TYPE, "application/offset+octet-stream")
                    .header("Upload-Offset", offset)
                    .header(CONTENT_LENGTH, len)
                    // `sized` may read past `len` when the file goes on.
                    .body(Body::sized(file.take(len), len)))
            });
            let resp = match patch {
                Ok(resp) => resp,
                Err(e) => {
                    interrupted = Some(e);
                    stalled += 1;
                    continue;
                }
            };
            match resp.status().as_u16() {
                200 | 204 => match header_u64(&resp, "upload-offset") {
                    Some(n) if n >= object.size => return Ok(()),
                    Some(n) if n == offset + len => confirmed = Some(n),
                    Some(n) if n > furthest => {
                        (furthest, stalled, interrupted) = (n, 0, None);
                    }
                    _ => stalled += 1,
                },
                409 => stalled += 1,
                _ => return Err(refusal(resp, object, len, Transfer::Tus, url)),
            }
        }
        Err(interrupted.unwrap_or_else(|| lfs("the upload could not be completed")))
    }

    /// The offset the server holds for the upload, or `None` when it has none.
    fn tus_offset(
        &self,
        url: &Url,
        headers: &[(String, String)],
        object: &Object,
    ) -> Result<Option<u64>> {
        let resp = self.send(url, headers, &|c| Ok(c.head(url.clone())))?;
        match resp.status().as_u16() {
            200 => {
                if header_u64(&resp, "upload-length").is_some_and(|n| n != object.size) {
                    return Err(lfs("the LFS server holds an upload of another length"));
                }
                header_u64(&resp, "upload-offset")
                    .map(Some)
                    .ok_or_else(|| lfs("the LFS server sent no Upload-Offset"))
            }
            404 | 410 => Ok(None),
            code => Err(status_error(
                code,
                "",
                &RemoteUrl::Http(url.clone()).display(),
                &ids_note(code, resp.headers()),
            )),
        }
    }

    /// Creates the upload and returns the URL to patch.
    fn tus_create(&self, url: &Url, headers: &[(String, String)], object: &Object) -> Result<Url> {
        let resp = self.send(url, headers, &|c| {
            Ok(c.post(url.clone())
                .header("Upload-Length", object.size)
                .header(CONTENT_LENGTH, 0))
        })?;
        let code = resp.status().as_u16();
        if code != 201 {
            let ids = ids_note(code, resp.headers());
            let text = resp.text().unwrap_or_default();
            let shown = RemoteUrl::Http(url.clone()).display();
            return Err(status_error(code, &text, &shown, &ids));
        }
        let Some(location) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
            return Ok(url.clone());
        };
        let at = url
            .join(location)
            .map_err(|_| lfs("the LFS server sent an invalid upload location"))?;
        self.action_url(&Action {
            href: at.to_string(),
            header: HashMap::new(),
        })
    }

    fn verify_upload(&self, object: &Object, action: &Action) -> Result<()> {
        let url = self.action_url(action)?;
        let headers: Vec<_> = action.header.clone().into_iter().collect();
        let body = serde_json::json!({"oid": object.oid, "size": object.size}).to_string();
        let resp = self.send(&url, &headers, &|c| {
            Ok(c.post(url.clone())
                .header(ACCEPT, MEDIA)
                .header(CONTENT_TYPE, MEDIA)
                .body(body.clone()))
        })?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let ids = ids_note(code, resp.headers());
            return Err(lfs(format!(
                "the LFS server could not verify the upload (HTTP {code}){ids}"
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Transfer {
    Basic,
    Tus,
}

fn header_u64(resp: &Response, name: &str) -> Option<u64> {
    resp.headers().get(name)?.to_str().ok()?.trim().parse().ok()
}

/// `objects` without repeated ids, in order.
fn unique(objects: &[Object]) -> Vec<Object> {
    let mut seen = std::collections::HashSet::new();
    objects
        .iter()
        .filter(|o| seen.insert(o.oid.clone()))
        .cloned()
        .collect()
}

fn write_body(mut resp: Response, part: &Path, append: bool) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(part)?;
    io::copy(&mut resp, &mut file)?;
    file.flush()?;
    Ok(())
}

fn verify(path: &Path, object: &Object) -> Result<bool> {
    let mut file = File::open(path)?;
    let (mut hash, mut len, mut buf) = (Sha256::new(), 0u64, vec![0u8; 64 * 1024]);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(
            buf.get(..n)
                .ok_or_else(|| lfs("a read overran its buffer"))?,
        );
        len += n as u64;
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(len == object.size && hex == object.oid)
}

fn object_error(e: &ObjectError) -> Error {
    lfs(format!(
        "{} (code {})",
        redact_text(e.message.as_deref().unwrap_or("the LFS server refused it")),
        e.code.unwrap_or(0)
    ))
}

/// The `message` of an LFS server's error body.
fn server_message(body: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    Some(redact_text(body.get("message")?.as_str()?))
}

/// The error for a refused upload request that carried `sent` bytes of `object`.
fn refusal(resp: Response, object: &Object, sent: u64, transfer: Transfer, url: Url) -> Error {
    let code = resp.status().as_u16();
    let tus = resp.headers().contains_key("tus-resumable");
    let ids = ids_note(code, resp.headers());
    let text = resp.text().unwrap_or_default();
    if code != 413 {
        return status_error(code, &text, &RemoteUrl::Http(url).display(), &ids);
    }
    Error::LfsTooLarge(TooLarge {
        oid: object.oid.clone(),
        sent,
        server: server_message(&text).or_else(|| tus.then(|| "413 Payload Too Large".into())),
        whole: matches!(transfer, Transfer::Basic),
        more: 0,
    })
}

pub(crate) fn status_error(code: u16, body: &str, what: &str, ids: &str) -> Error {
    let message = server_message(body)
        .map(|m| format!(": {m}"))
        .unwrap_or_default();
    lfs(match code {
        401 => format!("Authentication failed for '{what}'"),
        403 => format!("access to '{what}' was denied (HTTP 403){message}"),
        404 => format!("'{what}' was not found (HTTP 404){message}"),
        code => format!("unexpected HTTP status {code} from '{what}'{message}{ids}"),
    })
}

/// The first of `failures`, each an object id and its error, with a count of the rest.
fn summarize(failures: Vec<(String, Error)>) -> Result<()> {
    let more = failures.len().saturating_sub(1);
    match failures.into_iter().next() {
        None => Ok(()),
        Some((_, Error::LfsTooLarge(first))) => Err(Error::LfsTooLarge(TooLarge { more, ..first })),
        Some((oid, first)) if more == 0 => Err(lfs(format!("{oid}: {first}"))),
        Some((oid, first)) => Err(lfs(format!("{oid}: {first} (and {more} more failed)"))),
    }
}
