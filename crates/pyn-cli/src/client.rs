use anyhow::{Context, Result, bail};
use pyn_gittransport::operation::OPERATION_ID_HEADER;
use pyn_proto as api;
use serde::de::DeserializeOwned;

use crate::paging::Pager;
use crate::route::{Route, route};
use crate::transport::{Auth, Call, Method, Reply, Transport};

/// A session with a pyn server: the transport it travels over and who and what it acts on.
pub struct Api {
    pub transport: Box<dyn Transport>,
    pub base: String,
    pub token: Option<String>,
    pub user: Option<String>,
    /// `owner/name` of the repository that repository-scoped commands act on.
    pub repo: Option<String>,
    /// The branch the workspace is on; reads and commits go to it, and the server's default branch when `None`.
    pub branch: Option<String>,
    /// `branch` is the upstream of a local branch: reads answer for the default branch once the server has deleted it.
    pub follows_upstream: bool,
    /// The working directory is a git repository, so no workspace can name the repository.
    pub on_git: bool,
    /// The most bytes a packed push sends in one request (`upload_part_size`).
    pub part_size: usize,
}

impl Api {
    /// The route for something inside the current repository, such as `/files`.
    pub fn repo_route(&self, tail: impl Into<Route>) -> Result<Route> {
        let repo = self.repo.as_ref().context(self.no_repo_message())?;
        Ok(route("/v1/repos/{repo}", &[repo]).join(tail))
    }

    pub fn no_repo_message(&self) -> &'static str {
        if self.on_git {
            "no repository: this is a git repository, so pass --repo owner/name (or set PYN_REPO)"
        } else {
            "no repository: run this inside a workspace, or pass --repo owner/name (or set PYN_REPO)"
        }
    }

    pub fn request(&self, method: Method, path: impl Into<Route>) -> Call {
        let mut call = Call::new(method, path);
        call.auth = match (&self.token, &self.user) {
            (Some(token), _) => Auth::Token(token.clone()),
            (None, Some(user)) => Auth::DevUser(user.clone()),
            _ => Auth::Anonymous,
        };
        call
    }

    /// A request that carries no credentials, for signing in and registering.
    pub fn anonymous(&self, method: Method, path: impl Into<Route>) -> Call {
        Call::new(method, path)
    }

    pub fn get(&self, path: impl Into<Route>) -> Call {
        self.request(Method::GET, path)
    }

    /// `req` limited to the workspace's branch.
    pub fn on_branch(&self, req: Call) -> Call {
        match &self.branch {
            Some(b) => req.query(&[("branch", b)]),
            None => req,
        }
    }

    /// `req` read at `at` (a branch, tag or commit) when given, otherwise on the workspace's branch.
    pub fn at_ref(&self, req: Call, at: Option<&str>) -> Call {
        match at {
            Some(r) => req.query(&[("ref", r)]),
            None => self.on_branch(req),
        }
    }

    pub fn send(&self, call: Call) -> Result<Reply> {
        let elsewhere = self.without_upstream(&call);
        match (self.answer(self.transport.send(call)?), elsewhere) {
            (Err(e), Some(call))
                if e.downcast_ref::<ApiError>()
                    .is_some_and(|e| e.code == "branch_not_found") =>
            {
                self.answer(self.transport.send(call)?)
            }
            (answer, _) => answer,
        }
    }

    /// The read to make if the upstream it names is gone: the same one of the default branch, as for a local branch the
    /// server never had. Writes are never redirected.
    fn without_upstream(&self, call: &Call) -> Option<Call> {
        let upstream = self.branch.as_ref().filter(|_| self.follows_upstream)?;
        let named = |(k, v): &(String, String)| k == "branch" && v == upstream;
        if call.method != Method::GET || !call.query.iter().any(named) {
            return None;
        }
        let mut call = call.clone();
        call.query.retain(|pair| !named(pair));
        Some(call)
    }

    /// A reply as `send` returns it: an error for a non-2xx status.
    pub fn answer(&self, reply: Reply) -> Result<Reply> {
        let reply = ok(reply)?;
        crate::account::note_moved(self, &reply);
        Ok(reply)
    }

    /// Like `send`, for a sensitive action: on `403 fresh_check_required` it asks for a second-factor code and tries once more.
    pub fn send_sensitive(&self, call: Call) -> Result<Reply> {
        match self.send(call.clone()) {
            Err(e) if crate::two_factor::is_fresh_required(&e) => {
                crate::two_factor::fresh_check(self)?;
                self.send(call)
            }
            other => other,
        }
    }

    /// Fails with an upgrade hint unless the server advertises support for local commits.
    pub fn require_local_commits(&self) -> Result<()> {
        let reply = self
            .transport
            .send(self.anonymous(Method::GET, "/v1/capabilities"))?;
        // A server without the route is old; any other refusal, such as `not_initialised`, is its own answer.
        let supported = reply.status != 404
            && ok(reply)?
                .json::<api::ServerCapabilities>()
                .is_ok_and(|c| c.local_commits);
        if !supported {
            bail!(
                "this server is too old for local commits (it does not advertise them); upgrade it, \
                 or use `--no-local-store` / `local_store = false` to commit straight to the server"
            );
        }
        Ok(())
    }

    /// Every file the server lists, following pages.
    pub fn list_files(&self) -> Result<Vec<api::FileEntry>> {
        self.files_on(self.branch.as_deref())
    }

    /// The files of `branch`, or of the default branch.
    pub fn files_on(&self, branch: Option<&str>) -> Result<Vec<api::FileEntry>> {
        let mut all = Vec::new();
        let mut pager = Pager::new("file");
        loop {
            let mut req = self.get(&self.repo_route("/files")?);
            if let Some(b) = branch {
                req = req.query(&[("branch", b)]);
            }
            if let Some(a) = pager.cursor() {
                req = req.query(&[("after", a)]);
            }
            let page: api::FilePage = self.send(req)?.json()?;
            let more = pager.advance(page.entries.len(), page.next_after)?;
            all.extend(page.entries);
            if !more {
                return Ok(all);
            }
        }
    }

    /// Every item of the paged list `req` asks for, in pages of the largest size, sending each page's `split` cursor
    /// back as `cursor` (`after` or `before`) until there is none.
    pub fn all_pages<P: DeserializeOwned, T>(
        &self,
        req: &Call,
        cursor: &str,
        split: impl Fn(P) -> (Vec<T>, Option<String>),
    ) -> Result<Vec<T>> {
        let mut all = Vec::new();
        let mut pager = Pager::new("list");
        loop {
            let mut call = req.clone().query(&[("limit", PAGE_MAX)]);
            if let Some(n) = pager.cursor() {
                call = call.query(&[(cursor, n)]);
            }
            let (items, next) = split(self.send(call)?.json()?);
            let more = pager.advance(items.len(), next)?;
            all.extend(items);
            if !more {
                return Ok(all);
            }
        }
    }

    /// Every live lock in the current repository, ordered by path.
    pub fn list_locks(&self) -> Result<Vec<api::Lock>> {
        let req = self.get(&self.repo_route("/locks")?);
        self.all_pages(&req, "after", |p: api::LockPage| (p.locks, p.next_after))
    }

    /// Every branch of the current repository, the default one first.
    pub fn list_branches(&self) -> Result<Vec<api::Branch>> {
        let req = self.get(&self.repo_route("/branches")?);
        self.all_pages(&req, "after", |p: api::BranchPage| {
            (p.branches, p.next_after)
        })
    }
}

/// The largest page the server's paged lists return.
pub const PAGE_MAX: &str = "200";

/// A non-2xx response: the server's error code and message.
#[derive(Debug)]
pub struct ApiError {
    pub code: String,
    pub status: u16,
    pub message: String,
    /// The second-factor methods a `second_factor_required` listed.
    pub methods: Option<Vec<api::SecondFactorMethod>>,
    /// The lock a `lock_held` named.
    pub lock: Option<api::BlockingLock>,
    /// The server's id of the request, to find it in the server's log; older servers send none.
    pub request_id: Option<String>,
    /// The operation id the server logged the request under; older servers send none.
    pub operation_id: Option<String>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}): {}", self.code, self.status, self.message)?;
        if self.code == "password_change_required" {
            write!(f, "; run `pyn password` to choose a new one")?;
        }
        // Only a server error sends someone to the log; a refusal explains itself.
        if let Some(id) = self.request_id.as_ref().filter(|_| self.status >= 500) {
            match &self.operation_id {
                Some(op) => write!(f, " (request id: {id}, operation id: {op})")?,
                None => write!(f, " (request id: {id})")?,
            }
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

/// A non-2xx answer without the server's error body, such as one from a proxy in front of it.
#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    /// The first line of a plain-text body, when there was one.
    pub line: Option<String>,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "server returned {}", status_line(self.status))?;
        match &self.line {
            Some(line) => write!(f, ": {line}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for HttpError {}

/// Turn a non-2xx response into an error with the server's code and message.
pub fn ok(resp: Reply) -> Result<Reply> {
    if resp.is_success() {
        return Ok(resp);
    }
    let status = resp.status;
    let retry_after = resp.header("retry-after").map(str::to_string);
    let operation_id = resp
        .header(OPERATION_ID_HEADER)
        .map(|id| crate::sanitize::text(id).into_owned());
    if resp
        .header("content-type")
        .is_some_and(|t| t.starts_with("text/plain"))
    {
        // An older server or a proxy: its first line still says what was wrong.
        let text = resp.text_prefix(1024)?;
        let line = text
            .lines()
            .next()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| crate::sanitize::text(l).into_owned());
        return Err(HttpError { status, line }.into());
    }
    match resp.json::<api::ErrorBody>() {
        Ok(e) => {
            let mut message =
                crate::sanitize::text(&crate::time::localize(&e.message)).into_owned();
            if status == 429
                && let Some(wait) = &retry_after
            {
                message.push_str(&format!(" (try again in {}s)", crate::sanitize::text(wait)));
            }
            if e.code == "account_pending_deletion" {
                message.push_str(" (run `pyn account restore`)");
            }
            if e.code == "agent_tokens_blocked" {
                message = format!(
                    "the organization that owns this repository does not allow agent tokens ({message})"
                );
            }
            Err(ApiError {
                code: crate::sanitize::text(&e.code).into_owned(),
                status,
                message,
                methods: e.methods,
                lock: e.lock,
                request_id: e
                    .request_id
                    .map(|id| crate::sanitize::text(&id).into_owned()),
                operation_id,
            }
            .into())
        }
        Err(_) => Err(HttpError { status, line: None }.into()),
    }
}

fn status_line(status: u16) -> String {
    match reqwest::StatusCode::from_u16(status) {
        Ok(s) => s.to_string(),
        Err(_) => status.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_servers_error_text_is_shown_without_control_characters() {
        let body = serde_json::json!({"code": "bad\u{1b}", "message": "no\u{1b}[2J \u{9b}way"})
            .to_string();
        let reply = Reply::new(
            400,
            Vec::new(),
            Box::new(std::io::Cursor::new(body.into_bytes())),
        );
        let err = ok(reply).err().unwrap();
        let e = err.downcast_ref::<ApiError>().unwrap();
        assert_eq!((e.code.as_str(), e.message.as_str()), ("bad", "no[2J way"));
    }

    #[test]
    fn a_plain_text_rejection_is_shown_after_the_status() {
        let body = "Failed to deserialize the JSON body: missing field `slug`\u{1b}[2J\nmore";
        let reply = Reply::new(
            422,
            vec![("content-type".into(), "text/plain; charset=utf-8".into())],
            Box::new(std::io::Cursor::new(body.as_bytes().to_vec())),
        );
        assert_eq!(
            ok(reply).err().unwrap().to_string(),
            "server returned 422 Unprocessable Entity: Failed to deserialize the JSON body: missing field `slug`[2J"
        );
    }

    #[test]
    fn a_server_error_names_the_operation_the_server_echoes() {
        let refused = |status| {
            let body = serde_json::json!({"code": "storage", "message": "m", "request_id": "r1"});
            let reply = Reply::new(
                status,
                vec![("x-operation-id".into(), "o1".into())],
                Box::new(std::io::Cursor::new(body.to_string().into_bytes())),
            );
            ok(reply).err().unwrap()
        };
        assert_eq!(
            refused(500).to_string(),
            "storage (500): m (request id: r1, operation id: o1)"
        );
        let denied = refused(409);
        assert_eq!(denied.to_string(), "storage (409): m");
        assert_eq!(
            crate::json_out::error_doc(&denied, "m")["error"]["operation_id"],
            "o1"
        );
    }

    #[test]
    fn a_refusal_names_its_request_when_the_server_does() {
        let refused = |status: u16, body: serde_json::Value| {
            let reply = Reply::new(
                status,
                Vec::new(),
                Box::new(std::io::Cursor::new(body.to_string().into_bytes())),
            );
            ok(reply).err().unwrap()
        };
        let body = serde_json::json!({"code": "storage", "message": "m", "request_id": "r\u{1b}1"});
        let new = refused(500, body.clone());
        assert_eq!(new.to_string(), "storage (500): m (request id: r1)");
        let doc = crate::json_out::error_doc(&new, "m");
        assert_eq!(doc["error"]["request_id"], "r1");
        let denied = refused(409, body);
        assert_eq!(denied.to_string(), "storage (409): m");
        assert_eq!(
            crate::json_out::error_doc(&denied, "m")["error"]["request_id"],
            "r1"
        );
        let old = refused(500, serde_json::json!({"code": "storage", "message": "m"}));
        assert_eq!(old.to_string(), "storage (500): m");
        assert!(
            crate::json_out::error_doc(&old, "m")["error"]
                .get("request_id")
                .is_none()
        );
    }
}
