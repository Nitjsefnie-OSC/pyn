//! `pyn branch`, `pyn switch` and `pyn checkout` on a pyn server, and the workspace's current branch.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::lines::version_at;
use crate::local_branch_merge::unfiled_policy;
use crate::policy::Policy;
use crate::route::{Route, route};
use crate::transport::Method;
use anyhow::{Context, Result, bail};
use clap::Args;
use pyn_proto as api;

use crate::backend::Backend;
use crate::client::Api;
use crate::incoming::Seen;
use crate::local_store::LocalStore;
use crate::localfile;
use crate::snapshot::{self, short};
use crate::spelling::Names;
use crate::staging::Index;
use crate::sync::{self, mode_name};
use crate::taken::Fate;
use crate::workspace::{FileState, Workspace};

/// The default branch a repository starts with, and the one a workspace that records no branch is on.
pub const DEFAULT_BRANCH: &str = "main";

pub(crate) fn state_path(ws: &Workspace) -> PathBuf {
    ws.dir.join("local_only").join("state").join("branch")
}

/// The branch the workspace records, if any.
pub fn current(ws: Option<&Workspace>) -> Option<String> {
    let ws = ws?;
    let text = std::fs::read_to_string(state_path(ws)).ok()?;
    Some(text.trim().to_string())
        .filter(|b| !b.is_empty())
        .or_else(|| store_branch(ws))
}

/// The branch the store's `HEAD` is on, for a workspace whose own record was cut short.
fn store_branch(ws: &Workspace) -> Option<String> {
    let head = std::fs::read_to_string(ws.head_dir().join("HEAD")).ok()?;
    let name = head.trim().strip_prefix("ref: refs/heads/")?;
    Some(name.to_string()).filter(|b| !b.is_empty())
}

/// The name to show for the workspace's branch.
pub fn name(ws: Option<&Workspace>) -> String {
    current(ws).unwrap_or_else(|| DEFAULT_BRANCH.to_string())
}

/// The server branch the workspace's branch follows: with the local store its upstream, if it has one.
pub fn server_branch(ws: Option<&Workspace>) -> Option<String> {
    match ws.and_then(LocalStore::open) {
        Some(store) => store.upstream(&name(ws)).ok().flatten(),
        None => Some(name(ws)),
    }
}

/// Whether the workspace has taken files from a repository.
fn holds_files(ws: &Workspace) -> bool {
    ws.dir.join("local_only/state/files.toml").exists()
}

/// The branch a request to the server is about: the workspace's, or the upstream of a local branch. `None` leaves it
/// to the server's default, for a workspace that holds nothing yet.
pub fn api_branch(ws: Option<&Workspace>) -> Option<String> {
    match ws.and_then(LocalStore::open) {
        Some(store) => store.upstream(&name(ws)).ok().flatten(),
        None => current(ws).or_else(|| ws.filter(|w| holds_files(w)).map(|_| name(ws))),
    }
}

/// The repository's default branch, which the listing has first.
pub(crate) fn server_default(api: &Api) -> Result<String> {
    let page: api::BranchPage = api
        .send(
            api.get(&api.repo_route("/branches")?)
                .query(&[("limit", 1)]),
        )?
        .json()?;
    page.branches
        .into_iter()
        .find(|b| b.default)
        .map(|b| b.name)
        .context("the server listed no default branch")
}

/// Puts a workspace that records no branch and holds nothing on the repository's default branch. A server that
/// cannot be asked leaves it unrecorded.
pub(crate) fn adopt_default(api: &mut Api, ws: &Workspace) {
    if api.repo.is_none()
        || current(Some(ws)).is_some()
        || holds_files(ws)
        || LocalStore::open(ws).is_some()
    {
        return;
    }
    if let Ok(default) = server_default(api)
        && record(ws, &default).is_ok()
    {
        api.branch = Some(default);
    }
}

/// Writes the workspace's branch, without remembering a previous one.
pub(crate) fn record(ws: &Workspace, branch: &str) -> Result<()> {
    let path = state_path(ws);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::platform::write_whole(&path, format!("{branch}\n").as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

fn previous_path(ws: &Workspace) -> PathBuf {
    ws.dir
        .join("local_only")
        .join("state")
        .join("previous_branch")
}

/// The branch the workspace was on before the current one, for `switch -`.
pub(crate) fn previous(ws: &Workspace) -> Option<String> {
    let text = std::fs::read_to_string(previous_path(ws)).ok()?;
    Some(text.trim().to_string()).filter(|b| !b.is_empty())
}

pub(crate) fn set_current(ws: &Workspace, branch: &str) -> Result<()> {
    let here = name(Some(ws));
    let moved = here != branch && !is_detached(Some(ws));
    if moved {
        let path = previous_path(ws);
        crate::platform::write_whole(&path, format!("{here}\n").as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    record(ws, branch)
}

/// Refuses a command that reads or writes the server's branch when the workspace is on a local-only branch.
pub fn require_published(ws: &Workspace, what: &str) -> Result<()> {
    let here = name(Some(ws));
    if is_detached(Some(ws)) {
        bail!(
            "HEAD is detached, so `pyn {what}` has no branch to work with; switch to a branch first"
        );
    }
    if let Some(store) = LocalStore::open(ws)
        && store.tip(&here)?.is_some()
        && store.upstream(&here)?.is_none()
    {
        bail!(
            "branch '{here}' is not on the server, so `pyn {what}` has nothing to work with; \
             switch to a branch that follows one, or publish this branch with `pyn push -u origin {here}`"
        );
    }
    Ok(())
}

/// Whether the workspace's HEAD is on a commit rather than a branch.
pub fn is_detached(ws: Option<&Workspace>) -> bool {
    current(ws).as_deref() == Some(crate::local_branches::DETACHED)
}

/// The full id of the commit HEAD is at, from the local store; none without one or before the first commit.
pub fn head_commit(ws: Option<&Workspace>) -> Option<String> {
    let store = LocalStore::open(ws?)?;
    Some(store.tip(&name(ws)).ok()??.to_hex())
}

/// "On branch x", or "HEAD detached at <commit>".
fn where_line(ws: &Workspace) -> String {
    let at = LocalStore::open(ws).and_then(|s| s.tip(&name(Some(ws))).ok().flatten());
    match at {
        Some(id) if is_detached(Some(ws)) => format!("HEAD detached at {}", short(&id.to_hex())),
        _ => format!("On branch {}", name(Some(ws))),
    }
}

/// Prints which branch a workspace command is about, on standard output.
pub fn print_header(ws: Option<&Workspace>) {
    if let Some(ws) = ws {
        println!("{}", where_line(ws));
        if LocalStore::open(ws).is_some_and(|s| s.unborn(&name(Some(ws))).unwrap_or(false)) {
            println!("No commits yet");
        }
    }
}

/// Like `print_header`, on standard error, for output that scripts read.
pub fn note_branch(ws: Option<&Workspace>) {
    if let Some(ws) = ws {
        eprintln!("{}", where_line(ws));
    }
}

/// List, create, rename or delete branches.
#[derive(Debug, Args)]
pub struct BranchArgs {
    /// `<name> [<start>]` creates a branch; with -d or -D the branches to delete; with -m `[<old>] <new>`.
    pub(crate) names: Vec<String>,
    /// Delete a branch merged into its upstream or the current branch (with `--no-local-store`, into the default branch).
    #[arg(short = 'd', long)]
    pub(crate) delete: bool,
    /// Delete a branch even when it is not merged.
    #[arg(short = 'D')]
    pub(crate) force_delete: bool,
    /// Rename a branch (the current one if only the new name is given).
    #[arg(short = 'm', long = "move")]
    pub(crate) rename: bool,
    /// Rename a branch even if the new name exists (a git repository or a local store).
    #[arg(short = 'M')]
    pub(crate) force_rename: bool,
    /// Copy a branch, its reflog and its `branch.<name>.*` settings (a git repository only).
    #[arg(short = 'c', long)]
    pub(crate) copy: bool,
    /// Copy a branch even if the new name exists (a git repository only).
    #[arg(short = 'C')]
    pub(crate) force_copy: bool,
    /// Create or reset a branch even if it exists (a git repository only).
    #[arg(short = 'f', long)]
    pub(crate) force: bool,
    /// Make the branch track an upstream branch (a git repository or a local store).
    #[arg(short = 'u', long = "set-upstream-to", value_name = "UPSTREAM")]
    pub(crate) set_upstream_to: Option<String>,
    /// Remove the branch's upstream information (a git repository or a local store).
    #[arg(long)]
    pub(crate) unset_upstream: bool,
    /// List branches (the default with no arguments).
    #[arg(short = 'l', long)]
    pub(crate) list: bool,
    /// With the list, show each branch's commit and message; twice, the upstream and checked-out work tree too.
    #[arg(short = 'v', long, action = clap::ArgAction::Count)]
    pub(crate) verbose: u8,
    /// Print the current branch's name.
    #[arg(long)]
    pub(crate) show_current: bool,
    /// List local and remote-tracking branches.
    #[arg(short = 'a', long)]
    pub(crate) all: bool,
    /// List remote-tracking branches.
    #[arg(short = 'r', long)]
    pub(crate) remotes: bool,
    /// Suppress informational messages (a git repository or a local store).
    #[arg(short = 'q', long)]
    pub(crate) quiet: bool,
    #[command(flatten)]
    pub(crate) track: TrackArgs,
}

impl BranchArgs {
    /// Whether the command does more than list.
    pub(crate) fn writes(&self) -> bool {
        let listed = self.list || self.show_current || self.all || self.remotes;
        !self.names.is_empty() && !listed || self.set_upstream_to.is_some() || self.unset_upstream
    }
}

/// How `--track` sets the upstream of a new branch.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum TrackMode {
    Direct,
    Inherit,
}

/// `-t`/`--track[=direct|inherit]` and `--no-track` for a branch that is created (a git repository only).
#[derive(Debug, Default, Args)]
pub struct TrackArgs {
    /// Set the new branch's upstream to its start point, or with `=inherit` to the start point's own upstream.
    #[arg(
        short = 't',
        long,
        value_name = "direct|inherit",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "direct",
        overrides_with_all = ["track", "no_track"]
    )]
    pub(crate) track: Option<TrackMode>,
    /// Do not set an upstream, whatever `branch.autoSetupMerge` says.
    #[arg(long, overrides_with_all = ["track", "no_track"])]
    pub(crate) no_track: bool,
}

impl TrackArgs {
    /// Refuses the flags where there is no git repository to hold the configuration.
    pub(crate) fn refuse_off_git(&self, command: &str) {
        if self.track.is_some() || self.no_track {
            crate::usage_error(&format!(
                "`pyn {command} --track` and `--no-track` need a git repository"
            ));
        }
    }
}

pub(crate) fn flag(on: bool, off: bool) -> Option<bool> {
    match (on, off) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

/// Switch the workspace to another branch.
#[derive(Debug, Args)]
pub struct SwitchArgs {
    /// The branch to switch to; with -c, where the new branch starts.
    pub(crate) start: Option<String>,
    /// Create the branch and switch to it.
    #[arg(short = 'c', long)]
    pub(crate) create: Option<String>,
    /// Create the branch, or reset it if it exists, and switch to it (a git repository only).
    #[arg(short = 'C', long = "force-create")]
    pub(crate) force_create: Option<String>,
    /// Switch to a new branch with no commits (a git repository only).
    #[arg(long)]
    pub(crate) orphan: Option<String>,
    /// Discard local changes that the switch would overwrite.
    #[arg(short = 'f', long, alias = "discard-changes")]
    pub(crate) force: bool,
    /// Check out a commit with a detached HEAD (needs the local store).
    #[arg(short = 'd', long)]
    pub(crate) detach: bool,
    /// Update the checked-out submodules to the commits the result records (a git repository only).
    #[arg(long, overrides_with = "no_recurse_submodules")]
    pub(crate) recurse_submodules: bool,
    #[arg(long, overrides_with = "recurse_submodules")]
    pub(crate) no_recurse_submodules: bool,
    /// Create a branch tracking the one remote-tracking branch of that name when the branch is missing (the default).
    #[arg(long, overrides_with = "no_guess")]
    pub(crate) guess: bool,
    #[arg(long, overrides_with = "guess")]
    pub(crate) no_guess: bool,
    /// Suppress informational messages (a git repository only).
    #[arg(short = 'q', long)]
    pub(crate) quiet: bool,
    #[command(flatten)]
    pub(crate) track: TrackArgs,
}

/// Switch branches, or restore files from the workspace's revisions or from another commit.
#[derive(Debug, Args)]
pub struct CheckoutArgs {
    /// A branch to switch to, or with `--` the branch or commit to take the files from; with -b, where the new
    /// branch starts.
    pub(crate) args: Vec<String>,
    /// Files to restore: to what is staged or the last commit has, or to what the named commit has.
    #[arg(last = true)]
    pub(crate) paths: Vec<String>,
    /// Create the branch and switch to it.
    #[arg(short = 'b')]
    pub(crate) create: Option<String>,
    /// Create the branch, or reset it if it exists, and switch to it (a git repository only).
    #[arg(short = 'B')]
    pub(crate) reset: Option<String>,
    /// Discard local changes that the switch would overwrite.
    #[arg(short = 'f', long)]
    pub(crate) force: bool,
    /// Check out a commit with a detached HEAD (needs the local store).
    #[arg(long)]
    pub(crate) detach: bool,
    /// During a merge, take the current branch's version of the conflicted files.
    #[arg(long, conflicts_with = "theirs")]
    pub(crate) ours: bool,
    /// During a merge, take the merged-in version of the conflicted files.
    #[arg(long)]
    pub(crate) theirs: bool,
    /// Skip the typed confirmation before a checkout from a commit or branch overwrites an untracked or edited file, or
    /// before it discards an edit to an exclusive file.
    #[arg(long)]
    pub(crate) yes: bool,
    /// Restore paths outside the sparse-checkout patterns too (a git repository only).
    #[arg(long)]
    pub(crate) ignore_skip_worktree_bits: bool,
    /// Choose the hunks to take from the index or the named commit, one at a time (a git repository only).
    #[arg(short, long, conflicts_with = "yes")]
    pub(crate) patch: bool,
    /// Update the checked-out submodules to the commits the result records (a git repository only).
    #[arg(long, overrides_with = "no_recurse_submodules")]
    pub(crate) recurse_submodules: bool,
    #[arg(long, overrides_with = "recurse_submodules")]
    pub(crate) no_recurse_submodules: bool,
    /// Create a branch tracking the one remote-tracking branch of that name when the branch is missing (the default).
    #[arg(long, overrides_with = "no_guess")]
    pub(crate) guess: bool,
    #[arg(long, overrides_with = "guess")]
    pub(crate) no_guess: bool,
    /// Suppress informational messages (a git repository only).
    #[arg(short = 'q', long)]
    pub(crate) quiet: bool,
    #[command(flatten)]
    pub(crate) track: TrackArgs,
    #[command(flatten)]
    pub(crate) pathspec_file: crate::pathspec::PathspecFile,
}

impl CheckoutArgs {
    /// Fills in the pathspecs a `--pathspec-from-file` names; an argument is then only the commit to take them from.
    pub fn expand_pathspec_file(&mut self) -> Result<()> {
        let conflict = self.patch.then_some("--patch");
        if self.pathspec_file.pathspec_from_file.is_some() && self.args.len() > 1 {
            self.paths.extend(self.args.drain(1..));
        }
        self.pathspec_file.expand(&mut self.paths, conflict)
    }
}

fn branches(api: &Api) -> Result<Vec<api::Branch>> {
    api.list_branches()
}

fn branch_route(api: &Api, name: &str) -> Result<Route> {
    api.repo_route(route("/branches/{*}", &[&name]))
}

/// A branch by name; `None` when the server has no such branch.
pub(crate) fn find(api: &Api, name: &str) -> Result<Option<api::Branch>> {
    match api.send(api.get(&branch_route(api, name)?)) {
        Ok(resp) => Ok(Some(resp.json()?)),
        Err(e) => match e.downcast_ref::<crate::client::ApiError>() {
            Some(err) if err.code == "branch_not_found" => Ok(None),
            _ => Err(e),
        },
    }
}

/// What the server takes as a start point: a branch name as it is, a commit reference as the commit's full id.
pub(crate) fn start_point(backend: &dyn Backend, api: &Api, spec: &str) -> Result<String> {
    if find(api, spec)?.is_some() {
        return Ok(spec.to_string());
    }
    match snapshot::parse_commit(spec) {
        Some(_) => snapshot::resolve(backend, spec),
        None => Ok(spec.to_string()),
    }
}

pub(crate) fn create(
    backend: &dyn Backend,
    api: &Api,
    new: &str,
    start: Option<&str>,
) -> Result<api::Branch> {
    let start = match start {
        Some(s) => Some(start_point(backend, api, s)?),
        None => api.branch.clone(),
    };
    let body = api::CreateBranchRequest {
        name: new.to_string(),
        start,
    };
    api.send(
        api.request(Method::POST, &api.repo_route("/branches")?)
            .json(&body),
    )?
    .json()
}

pub fn branch_command(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    args: BranchArgs,
) -> Result<()> {
    let api = backend.pyn_server("branch")?;
    args.track.refuse_off_git("branch");
    if crate::json_out::on() {
        return print_json(api, ws, &args);
    }
    if let Some(w) = ws
        && let Some(store) = LocalStore::open(w)
    {
        return crate::local_switch::branch_command(&store, w, args);
    }
    let BranchArgs {
        names,
        delete,
        force_delete,
        rename,
        list,
        verbose,
        show_current,
        all,
        remotes,
        force_rename,
        copy,
        force_copy,
        force,
        set_upstream_to,
        unset_upstream,
        quiet,
        track: _,
    } = args;
    if force_rename
        || copy
        || force_copy
        || force
        || quiet
        || set_upstream_to.is_some()
        || unset_upstream
    {
        crate::usage_error(
            "`pyn branch` -M, -c, -C, -f, -q, -u and --unset-upstream need a git repository or the local store",
        );
    }
    if (all || remotes) && (delete || force_delete || rename || show_current || !names.is_empty()) {
        bail!("`pyn branch -a` and `-r` only list");
    }
    let modes = [delete || force_delete, rename, list || show_current].map(usize::from);
    if modes.iter().sum::<usize>() > 1 {
        bail!("choose one of --delete, --move and --list");
    }
    if show_current {
        match &api.branch {
            Some(here) => println!("{here}"),
            None => println!("{}", server_default(api)?),
        }
        return Ok(());
    }
    if delete || force_delete {
        if names.is_empty() {
            bail!("name the branches to delete");
        }
        return delete_branches(api, &names, force_delete);
    }
    if rename {
        let (old, new) = match names.as_slice() {
            [new] => (
                match &api.branch {
                    Some(here) => here.clone(),
                    None => server_default(api)?,
                },
                new.clone(),
            ),
            [old, new] => (old.clone(), new.clone()),
            _ => bail!("`pyn branch -m` takes `[<old>] <new>`"),
        };
        let body = api::RenameBranchRequest { name: new.clone() };
        api.send(
            api.request(Method::PATCH, &branch_route(api, &old)?)
                .json(&body),
        )?;
        if let Some(w) = ws
            && api.branch.as_ref() == Some(&old)
        {
            record(w, &new)?;
        }
        return Ok(());
    }
    match names.as_slice() {
        [] => list_branches(backend, api, ws, verbose > 0, Scope::of(all, remotes)),
        _ if list => bail!("`pyn branch --list` takes no branch names"),
        [new] => create(backend, api, new, None).map(drop),
        [new, start] => create(backend, api, new, Some(start)).map(drop),
        _ => crate::usage_error("`pyn branch` takes `<name> [<start>]`"),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Local,
    Remote,
    All,
}

impl Scope {
    fn of(all: bool, remotes: bool) -> Self {
        match (all, remotes) {
            (true, _) => Scope::All,
            (_, true) => Scope::Remote,
            _ => Scope::Local,
        }
    }
}

/// The server is the only remote, `origin`, and its branches are the same ones the workspace follows.
fn list_branches(
    backend: &dyn Backend,
    api: &Api,
    ws: Option<&Workspace>,
    verbose: bool,
    scope: Scope,
) -> Result<()> {
    let mut all = branches(api)?;
    all.sort_by(|a, b| a.name.cmp(&b.name));
    let here = api
        .branch
        .clone()
        .or_else(|| all.iter().find(|b| b.default).map(|b| b.name.clone()))
        .unwrap_or_default();
    let mut rows: Vec<(char, String, &api::Branch)> = Vec::new();
    if scope != Scope::Remote {
        rows.extend(all.iter().map(|b| {
            let mark = if b.name == here { '*' } else { ' ' };
            (mark, b.name.clone(), b)
        }));
    }
    if scope != Scope::Local {
        let prefix = if scope == Scope::All {
            "remotes/origin"
        } else {
            "origin"
        };
        rows.extend(all.iter().map(|b| (' ', format!("{prefix}/{}", b.name), b)));
    }
    let width = rows
        .iter()
        .map(|(_, n, _)| n.chars().count())
        .max()
        .unwrap_or(0);
    let palette = crate::branch_color::Palette::resolve();
    for (mark, shown, b) in rows {
        let remote = shown.starts_with("origin/") || shown.starts_with("remotes/origin/");
        let paint = |pad: usize| -> String {
            use crate::branch_color::Kind;
            let kind = match (mark, remote && mark != '*') {
                ('*', _) => Kind::Current,
                (_, true) => Kind::Remote,
                _ => Kind::Local,
            };
            match &palette {
                Some(p) => p.name(kind, &shown, pad),
                None => format!("{shown:<pad$}"),
            }
        };
        if !verbose {
            println!("{mark} {}", paint(0));
            continue;
        }
        let local = match ws {
            Some(w) if mark == '*' => local_tip(w, &here)?,
            _ => None,
        };
        let (id, subject) = match (&local, &b.commit) {
            (Some(l), _) => l.clone(),
            (None, Some(c)) => {
                let message = backend.commit(c)?.message;
                (
                    short(c).to_string(),
                    crate::commit_format::subject_and_body(&message).0,
                )
            }
            (None, None) => ("-".to_string(), "(no commits yet)".to_string()),
        };
        println!("{mark} {}  {id}  {subject}", paint(width));
    }
    Ok(())
}

/// `branch --json`: the list form only, with `ahead` for a local-store branch that follows a server branch.
fn print_json(api: &Api, ws: Option<&Workspace>, args: &BranchArgs) -> Result<()> {
    let listing_only = args.names.is_empty()
        && !(args.delete
            || args.force_delete
            || args.rename
            || args.force_rename
            || args.copy
            || args.force_copy
            || args.force
            || args.unset_upstream
            || args.show_current
            || args.all
            || args.remotes
            || args.quiet
            || args.verbose > 0
            || args.set_upstream_to.is_some());
    if !listing_only {
        crate::usage_error("`pyn branch --json` only lists branches");
    }
    let current = ws.filter(|w| !is_detached(Some(w))).map(|w| name(Some(w)));
    let branches: Vec<serde_json::Value> = match ws.and_then(LocalStore::open) {
        Some(store) => {
            let mut out = Vec::new();
            for (name, tip) in store.heads()? {
                let ahead = match store.upstream(&name)? {
                    Some(_) => Some(store.unpublished(&name)?.ahead),
                    None => None,
                };
                let mut entry = serde_json::json!({ "name": name, "head": tip.to_hex() });
                if let (Some(n), Some(fields)) = (ahead, entry.as_object_mut()) {
                    fields.insert("ahead".into(), n.into());
                }
                out.push(entry);
            }
            out
        }
        None => {
            let mut all = branches(api)?;
            all.sort_by(|a, b| a.name.cmp(&b.name));
            all.into_iter()
                .map(|b| serde_json::json!({ "name": b.name, "head": b.commit }))
                .collect()
        }
    };
    crate::json_out::print(serde_json::json!({
        "current": current,
        "head": head_commit(ws),
        "detached": is_detached(ws),
        "branches": branches,
    }));
    Ok(())
}

/// The workspace branch's tip and subject when it has local commits the server lacks.
fn local_tip(ws: &Workspace, branch: &str) -> Result<Option<(String, String)>> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(None);
    };
    let ahead = store.unpublished(branch)?.ahead;
    let Some(tip) = store.tip(branch)?.filter(|_| ahead > 0) else {
        return Ok(None);
    };
    let message = String::from_utf8_lossy(&store.repo().commit(&tip)?.message).into_owned();
    let subject = crate::commit_format::subject_and_body(&message).0;
    Ok(Some((
        short(&tip.to_hex()).to_string(),
        format!("{subject} (local, {ahead} not yet published)"),
    )))
}

fn delete_branches(api: &Api, names: &[String], force: bool) -> Result<()> {
    each_declined(names, |n| {
        if api.branch.as_ref() == Some(n) {
            return Err(crate::local_sync::Declined(format!(
                    "cannot delete branch '{n}': this workspace is on it; switch to another branch first"
                ))
                .into());
        }
        let Some(found) = find(api, n)? else {
            return Err(crate::local_sync::Declined(format!("branch '{n}' not found")).into());
        };
        let mut req = api.request(Method::DELETE, &branch_route(api, n)?);
        if force {
            req = req.query(&[("force", true)]);
        }
        api.send(req).map_err(|e| not_merged_hint(e, n))?;
        let was = found
            .commit
            .map_or_else(String::new, |c| format!(" (was {})", short(&c)));
        println!("Deleted branch {n}{was}.");
        Ok(())
    })
}

/// Runs `f` for every name, as git does: a declined one is reported and the rest still run, then the last ends the command.
pub(crate) fn each_declined(
    names: &[String],
    mut f: impl FnMut(&String) -> Result<()>,
) -> Result<()> {
    let mut last = None;
    for n in names {
        match f(n) {
            Err(e) if e.is::<crate::local_sync::Declined>() => {
                if let Some(earlier) = last.replace(e) {
                    eprintln!("error: {earlier}");
                }
            }
            other => other?,
        }
    }
    last.map_or(Ok(()), Err)
}

fn not_merged_hint(err: anyhow::Error, branch: &str) -> anyhow::Error {
    match err.downcast_ref::<crate::client::ApiError>() {
        Some(e) if e.code == "branch_not_merged" => crate::local_sync::Declined(format!(
            "the branch '{branch}' is not fully merged into the default branch; \
             if you are sure you want to delete it, run `pyn branch -D {branch}`"
        ))
        .into(),
        _ => err,
    }
}

pub fn switch_command(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    mut args: SwitchArgs,
) -> Result<()> {
    let api = backend.pyn_server("switch")?;
    args.track.refuse_off_git("switch");
    if args.force_create.is_some() || args.orphan.is_some() || args.quiet {
        crate::usage_error("`pyn switch` -C, --orphan and -q need a git repository");
    }
    let ws = ws.context("`pyn switch` works inside a workspace; run `pyn clone` first")?;
    if args.start.as_deref() == Some("-") && args.create.is_none() {
        args.start = Some(previous(ws).context("no previous branch to switch to")?);
    }
    let store = LocalStore::open(ws);
    if let Some(store) = &store {
        args.start = (args.start).map(|s| crate::local_switch::before(store, s));
    }
    if args.detach {
        let Some(store) = &store else {
            bail!(
                "`pyn switch --detach` needs the local store; a pyn server's branches always have a head"
            );
        };
        if args.create.is_some() {
            bail!("`pyn switch` takes either --detach or -c, not both");
        }
        let spec = args.start.as_deref().unwrap_or("HEAD");
        return crate::local_switch::detach(backend, ws, store, spec, args.force);
    }
    if let Some(store) = store {
        use crate::local_switch::{create_and_go, find_target, go as go_local};
        return match (args.create, args.start) {
            (Some(new), start) => {
                create_and_go(backend, ws, &store, (&new, start.as_deref()), args.force)
            }
            (None, Some(target)) => {
                let Some((name, found)) = find_target(backend, api, ws, &store, &target)? else {
                    bail!(
                        "invalid reference: {target}; `pyn switch` takes a branch (see `pyn branch`)"
                    );
                };
                go_local(backend, ws, &store, (&name, &found), (args.force, false))
            }
            (None, None) => bail!("missing branch name; see `pyn branch`"),
        };
    }
    match (args.create, args.start) {
        (Some(new), start) => {
            let made = create(backend, api, &new, start.as_deref())?;
            go(backend, api, ws, &made.name, args.force)
        }
        (None, Some(target)) => {
            if find(api, &target)?.is_none() {
                bail!(
                    "invalid reference: {target}; `pyn switch` takes a branch (see `pyn branch`)"
                );
            }
            go(backend, api, ws, &target, args.force)
        }
        (None, None) => bail!("missing branch name; see `pyn branch`"),
    }
}

pub fn checkout_command(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    cwd: &Path,
    args: CheckoutArgs,
    rp: &dyn Fn(&str) -> Result<String>,
) -> Result<()> {
    let api = backend.pyn_server("checkout")?;
    args.track.refuse_off_git("checkout");
    if args.patch {
        bail!("`pyn checkout --patch` needs a git repository; a pyn server restores whole files");
    }
    let ws = ws.context(
        "`pyn checkout` switches branches and restores files inside a workspace; run `pyn clone` first. \
         To take an exclusive lock use `pyn lock <path>`",
    )?;
    let CheckoutArgs {
        args: before,
        paths,
        create: new,
        reset,
        force,
        detach,
        ours,
        theirs,
        yes,
        ignore_skip_worktree_bits: _,
        patch: _,
        recurse_submodules,
        no_recurse_submodules: _,
        guess: _,
        no_guess: _,
        quiet,
        track: _,
        pathspec_file: _,
    } = args;
    if quiet {
        bail!("`pyn checkout -q` needs a git repository");
    }
    if recurse_submodules {
        bail!("`pyn checkout --recurse-submodules` needs a git repository");
    }
    if reset.is_some() {
        bail!("`pyn checkout -B` needs a git repository");
    }
    if ours || theirs {
        if paths.is_empty() || new.is_some() {
            bail!("`pyn checkout --ours` and `--theirs` take paths after `--`");
        }
        let named = paths.iter().map(|p| rp(p)).collect::<Result<Vec<_>>>()?;
        return crate::merging::take_side(backend, api, ws, theirs, &named);
    }
    if !paths.is_empty() {
        if new.is_some() {
            bail!("`pyn checkout -b` cannot be combined with paths");
        }
        let source = match before.as_slice() {
            [] => None,
            [one] => Some(named_commit(ws, one)?),
            _ => bail!("`pyn checkout <commit> -- <paths>` takes one commit"),
        };
        return restore_paths(backend, ws, cwd, source.as_deref(), &paths, yes);
    }
    let store = LocalStore::open(ws);
    let before = match before.as_slice() {
        [dash] if dash == "-" && new.is_none() && !detach => {
            previous(ws).map_or(before, |branch| vec![branch])
        }
        _ => before,
    };
    let before: Vec<String> = match &store {
        Some(store) => (before.into_iter())
            .map(|s| crate::local_switch::before(store, s))
            .collect(),
        None => before,
    };
    if detach {
        let Some(store) = &store else {
            bail!(
                "`pyn checkout --detach` needs the local store; a pyn server's branches always have a head"
            );
        };
        if new.is_some() {
            bail!("`pyn checkout` takes either --detach or -b, not both");
        }
        return match before.as_slice() {
            [] => crate::local_switch::detach(backend, ws, store, "HEAD", force),
            [spec] => crate::local_switch::detach(backend, ws, store, spec, force),
            _ => bail!("`pyn checkout --detach` takes one commit"),
        };
    }
    if let Some(new) = new {
        if before.len() > 1 {
            bail!("`pyn checkout -b <name>` takes at most one start point");
        }
        if let Some(store) = &store {
            let start = before.first().map(String::as_str);
            return crate::local_switch::create_and_go(backend, ws, store, (&new, start), force);
        }
        let made = create(backend, api, &new, before.first().map(String::as_str))?;
        return go(backend, api, ws, &made.name, force);
    }
    let found = match (&store, before.as_slice()) {
        (Some(store), [target]) => {
            crate::local_switch::find_target(backend, api, ws, store, target)?
        }
        _ => None,
    };
    match before.as_slice() {
        [] => bail!("missing branch name; see `pyn branch`"),
        [_] if let (Some(store), Some((name, found))) = (store.as_ref(), found.as_ref()) => {
            crate::local_switch::go(backend, ws, store, (name, found), (force, false))
        }
        [target] if store.is_none() && find(api, target)?.is_some() => {
            go(backend, api, ws, target, force)
        }
        [target] if Path::new(target).exists() || ws.root.join(target).exists() => {
            restore_paths(backend, ws, cwd, None, &before, yes)
        }
        [target] if matches!(target.as_str(), "HEAD" | "@") && store.is_some() => Ok(()),
        [target]
            if let Some(store) = store
                .as_ref()
                .filter(|s| crate::local_switch::resolve(s, ws, target).is_ok()) =>
        {
            crate::local_switch::detach(backend, ws, store, target, force)
        }
        [target] if snapshot::parse_commit(target).is_some() => bail!(
            "'{target}' is a commit, not a branch; without the local store pyn has no detached HEAD. \
             Create a branch there with `pyn checkout -b <name> {target}`, or bring the files to it with \
             `pyn update --revision {target}`"
        ),
        [target] => Err(crate::local_sync::Declined(format!(
            "pathspec '{target}' did not match any branch or file; to take an exclusive lock use `pyn lock <path>`"
        ))
        .into()),
        _ => Err(crate::local_sync::Declined(
            "`pyn checkout` takes one branch; name files after `--`".into(),
        )
        .into()),
    }
}

/// `spec` with the name of a tag of the local store, or with no server a branch, replaced by its commit.
pub(crate) fn named_commit(ws: &Workspace, spec: &str) -> Result<String> {
    let named = match LocalStore::open(ws) {
        Some(store) => crate::local_tags::expand(&store, spec)?,
        None => None,
    };
    Ok(named.map_or_else(|| spec.to_string(), |n| n.rev))
}

/// What each path needs, and the paths whose local changes are in the way with why.
pub(crate) type Plan = (BTreeMap<String, Step>, Vec<(String, &'static str)>);

/// What switching does to one path; a file that is replaced or removed must still be what the plan saw.
pub(crate) enum Step {
    Fetch(api::SnapshotEntry, Seen),
    Adopt(api::SnapshotEntry),
    Remove(Seen),
}

pub(crate) fn state_of(entry: &api::SnapshotEntry) -> FileState {
    FileState {
        revision: entry.revision,
        hash: entry.content.clone(),
        legacy: false,
        mode: mode_name(entry.mode).to_string(),
        file_mode: entry.file_mode,
        base: None,
        exclusive_hash: None,
    }
}

fn same_content(known: &FileState, want: &api::SnapshotEntry) -> bool {
    !known.legacy
        && known.hash == want.content
        && !localfile::mode_differs(known.file_mode, want.file_mode)
}

/// The steps with every removal first, so a path can turn from a folder into a file or back.
pub(crate) fn removals_first(
    steps: BTreeMap<String, Step>,
) -> impl Iterator<Item = (String, Step)> {
    let (removals, rest): (Vec<_>, Vec<_>) = steps
        .into_iter()
        .partition(|(_, step)| matches!(step, Step::Remove(_)));
    removals.into_iter().chain(rest)
}

/// Why a file of a revision the branch does not have stops a switch or merge.
pub(crate) const TAKEN: &str =
    "a revision your branch does not have would be replaced by one that does not build on it";

/// What each path needs for the workspace to match `snapshot`, and the paths whose local changes are in the way. Files in
/// `fates` are not at the commit that is left: a carried one needs nothing.
pub(crate) fn plan(
    ws: &Workspace,
    state: &BTreeMap<String, FileState>,
    index: &Index,
    snapshot: &[api::SnapshotEntry],
    fates: &BTreeMap<String, Fate>,
) -> Result<Plan> {
    let carried = |p: &str| fates.get(p) == Some(&Fate::Carried);
    let wanted: BTreeMap<&str, &api::SnapshotEntry> =
        snapshot.iter().map(|e| (e.path.as_str(), e)).collect();
    let paths: BTreeSet<&str> = state
        .keys()
        .map(String::as_str)
        .chain(wanted.keys().copied())
        .collect();
    let gone: BTreeSet<&str> = state
        .keys()
        .map(String::as_str)
        .filter(|p| !wanted.contains_key(p) && !carried(p))
        .collect();
    ws.check_replacing(paths.iter().copied(), std::iter::empty(), &gone)
        .map_err(declined_in_the_way)?;
    let stay = paths.iter().copied().filter(|p| carried(p));
    ws.check_collisions(wanted.keys().copied().chain(stay))?;
    let names = Names::of(ws, state, index)?;
    let (mut steps, mut conflicts) = (BTreeMap::new(), Vec::new());
    for path in paths.into_iter().filter(|p| !carried(p)) {
        let (known, want) = (state.get(path), wanted.get(path).copied());
        // A new file that is only staged, under this name in another case.
        let staged = names
            .other(ws, path)
            .filter(|n| want.is_some() && !state.contains_key(*n));
        let seen = match staged {
            Some(other) => {
                conflicts.push((other.to_string(), "staged changes would be lost"));
                Seen::at(ws, path)?
            }
            None => names.seen(ws, path)?,
        };
        let on_disk = seen.exists();
        let modified = known.is_some() && !(on_disk && seen.recorded(ws, path, known)?);
        if fates.get(path) == Some(&Fate::InTheWay) && !modified {
            conflicts.push((path.to_string(), TAKEN));
        }
        match (known, want) {
            (Some(k), Some(w)) if same_content(k, w) => {
                steps.insert(path.to_string(), Step::Adopt(w.clone()));
            }
            (Some(_), Some(w)) => {
                if modified {
                    conflicts.push((path.to_string(), "local changes would be overwritten"));
                }
                steps.insert(path.to_string(), Step::Fetch(w.clone(), seen));
            }
            (Some(_), None) => {
                if modified && on_disk {
                    conflicts.push((path.to_string(), "local changes would be lost"));
                }
                steps.insert(path.to_string(), Step::Remove(seen));
            }
            (None, Some(w)) if on_disk => {
                let staged = index.entries.get(path);
                let staged_same = staged.is_none_or(|s| !s.deleted && s.hash == w.content);
                if seen.is(w.file_mode, &w.content) && staged_same {
                    steps.insert(path.to_string(), Step::Adopt(w.clone()));
                } else {
                    conflicts.push((path.to_string(), "an untracked file would be overwritten"));
                    steps.insert(path.to_string(), Step::Fetch(w.clone(), seen));
                }
            }
            (None, Some(w)) => {
                steps.insert(path.to_string(), Step::Fetch(w.clone(), seen));
            }
            (None, None) => {}
        }
    }
    let written = steps
        .iter()
        .filter(|(_, s)| matches!(s, Step::Fetch(..)))
        .map(|(p, _)| p.as_str());
    ws.check_replacing(std::iter::empty(), written, &gone)
        .map_err(declined_in_the_way)?;
    for path in index.entries.keys() {
        let moves = matches!(steps.get(path), Some(Step::Fetch(..) | Step::Remove(_)));
        if moves && !conflicts.iter().any(|(p, _)| p == path) {
            conflicts.push((path.clone(), "staged changes would be lost"));
        }
    }
    Ok((steps, conflicts))
}

/// Gives folders the case they have in the target of `steps`, before the steps are taken.
pub(crate) fn respell_folders(
    ws: &Workspace,
    (state, index): (&BTreeMap<String, FileState>, &Index),
    steps: &BTreeMap<String, Step>,
) -> Result<()> {
    let (removed, written): (Vec<_>, Vec<_>) =
        (steps.iter()).partition(|(_, step)| matches!(step, Step::Remove(_)));
    let removed = removed.into_iter().map(|(p, _)| p.as_str()).collect();
    let written = written.into_iter().map(|(p, _)| p.as_str());
    Names::of(ws, state, index)?.respell_folders(ws, &removed, written);
    Ok(())
}

/// A file or folder in the way ends a switch with 1, as in git.
fn declined_in_the_way(e: anyhow::Error) -> anyhow::Error {
    match e.downcast::<crate::workspace::NotAFolder>() {
        Ok(e) => crate::local_sync::Declined(e.0).into(),
        Err(e) => e,
    }
}

pub(crate) fn remove_empty_parents(ws: &Workspace, path: &str) {
    let here = std::env::current_dir().unwrap_or_default();
    let mut dir = ws.abs(path);
    while dir.pop() && dir != ws.root && dir.starts_with(&ws.root) {
        if here.starts_with(&dir) || std::fs::remove_dir(&dir).is_err() {
            break;
        }
    }
}

/// Brings the workspace to the head of `target`, refusing first if local changes are in the way.
fn go(backend: &dyn Backend, api: &Api, ws: &Workspace, target: &str, force: bool) -> Result<()> {
    crate::merging::refuse_during_merge(ws, "switch")?;
    let already = name(Some(ws)) == target;
    let found = find(api, target)?.with_context(|| format!("branch '{target}' not found"))?;
    let (_, snap) = match &found.commit {
        Some(head) => backend.snapshot(Some(head))?,
        None => (None, Vec::new()),
    };
    let mut state = ws.load_state()?;
    let mut index = Index::load(ws)?;
    let (steps, conflicts) = plan(ws, &state, &index, &snap, &BTreeMap::new())?;
    if !conflicts.is_empty() && !force {
        let mut message = String::from("local changes would be overwritten by the switch:\n");
        for (path, why) in &conflicts {
            message.push_str(&format!("\t{path} ({why})\n"));
        }
        message.push_str(
            "commit them, put them back with `pyn checkout -- <path>`, or discard them with --force; nothing was changed",
        );
        return Err(crate::local_sync::Declined(message).into());
    }
    let locks = api.list_locks()?;
    let me = backend.whoami()?;
    carry_staged(&mut index, &steps);
    let mut staged = stage(ws, &steps, &|w, to| {
        let (_, hash) = match w.revision {
            Some(_) => backend.download(&w.path, w.revision, to)?,
            None => backend.download_object(&w.path, &w.content, to)?,
        };
        Ok((w.revision, hash))
    })?;
    respell_folders(ws, (&state, &index), &steps)?;
    let failed = apply_all(ws, &mut state, steps, &mut |path, w| {
        let (file, found) = staged.take(path)?;
        sync::place_file(ws, &file_entry(w, &locks), &file, found, &me)
    });
    drop(staged);
    if let Some(head) = &found.commit {
        sync::name_bases(&mut state, head, &snap);
    }
    ws.save_state(&state)?;
    index.save(ws)?;
    set_current(ws, target)?;
    if already {
        eprintln!("Already on '{target}'");
    } else {
        eprintln!("Switched to branch '{target}'");
    }
    match crate::local_switch::unwritten(&failed) {
        Some(problem) => Err(crate::git_home::Exits(1, problem).into()),
        None => Ok(()),
    }
}

/// Staged changes to files both branches share stay staged, on the new branch's revision; the rest are dropped, which only
/// happens when the switch is forced.
pub(crate) fn carry_staged(index: &mut Index, steps: &BTreeMap<String, Step>) {
    index.entries.retain(|path, entry| match steps.get(path) {
        Some(Step::Adopt(w)) => {
            entry.base_revision = w.revision;
            entry.base_commit = None;
            true
        }
        Some(Step::Fetch(..) | Step::Remove(_)) => false,
        None => true,
    });
}

/// Takes every step it can, as git does, and returns the paths that failed; `state` is that of the target for them too.
pub(crate) fn apply_all(
    ws: &Workspace,
    state: &mut BTreeMap<String, FileState>,
    steps: BTreeMap<String, Step>,
    fetch: &mut dyn FnMut(&str, &api::SnapshotEntry) -> Result<FileState>,
) -> Vec<(String, anyhow::Error)> {
    let mut failed = Vec::new();
    for (path, step) in removals_first(steps) {
        let wanted = match &step {
            Step::Adopt(w) | Step::Fetch(w, _) => Some(state_of(w)),
            Step::Remove(_) => None,
        };
        if let Err(e) = apply_step(ws, state, (path.clone(), step), fetch) {
            match wanted {
                Some(wanted) => state.insert(path.clone(), wanted),
                None => state.remove(&path),
            };
            failed.push((path, e));
        }
    }
    failed
}

pub(crate) fn apply_step(
    ws: &Workspace,
    state: &mut BTreeMap<String, FileState>,
    (path, step): (String, Step),
    fetch: &mut dyn FnMut(&str, &api::SnapshotEntry) -> Result<FileState>,
) -> Result<()> {
    match step {
        Step::Adopt(w) => {
            state.insert(path, state_of(&w));
        }
        Step::Remove(seen) => {
            crate::incoming::remove(ws, &path, &seen)?;
            remove_empty_parents(ws, &path);
            state.remove(&path);
        }
        Step::Fetch(w, seen) => {
            seen.check(ws, &path)?;
            let fetched = fetch(&path, &w)?;
            state.insert(path, fetched);
        }
    }
    Ok(())
}

/// The revision and content hash of a download.
type Found = (Option<u64>, String);

/// Downloads kept on disk until every one is in hand, removed with the value.
pub(crate) struct Staged {
    dir: PathBuf,
    files: BTreeMap<String, (PathBuf, Found)>,
}

impl Staged {
    pub(crate) fn take(&mut self, path: &str) -> Result<(PathBuf, Found)> {
        self.files
            .remove(path)
            .with_context(|| format!("{path} was not downloaded"))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Downloads the content of every fetch step, so that nothing is changed when one cannot be had.
pub(crate) fn stage(
    ws: &Workspace,
    steps: &BTreeMap<String, Step>,
    download: &dyn Fn(&api::SnapshotEntry, &Path) -> Result<Found>,
) -> Result<Staged> {
    let dir = ws.state_dir().join("switch-stage");
    let _ = std::fs::remove_dir_all(&dir);
    let mut staged = Staged {
        dir,
        files: BTreeMap::new(),
    };
    for (n, (path, step)) in steps.iter().enumerate() {
        if let Step::Fetch(w, _) = step {
            std::fs::create_dir_all(&staged.dir)
                .with_context(|| format!("creating {}", staged.dir.display()))?;
            let file = staged.dir.join(n.to_string());
            let found = download(w, &file)
                .with_context(|| format!("reading the content of {path}; no file was changed"))?;
            staged.files.insert(path.clone(), (file, found));
        }
    }
    Ok(staged)
}

pub(crate) fn file_entry(w: &api::SnapshotEntry, locks: &[api::Lock]) -> api::FileEntry {
    api::FileEntry {
        path: w.path.clone(),
        mode: w.mode,
        revision: w.revision,
        content: Some(w.content.clone()),
        file_mode: w.file_mode,
        lock: locks.iter().find(|l| l.path == w.path).cloned(),
    }
}

/// Puts files back: to what is staged or the last commit has, or to what `source` (a branch or commit) has.
pub(crate) fn restore_paths(
    backend: &dyn Backend,
    ws: &Workspace,
    cwd: &Path,
    source: Option<&str>,
    paths: &[String],
    yes: bool,
) -> Result<()> {
    put_back(
        backend,
        ws,
        cwd,
        (source, false, source.is_some()),
        paths,
        yes,
    )
}

/// The policy that gives a file the server has no version of yet its mode: the last commit's, else the one the server
/// applies to commits without a policy file. When neither can be read every such file is exclusive. None with no server.
fn policy_of_new_files(ws: &Workspace, api: &Api) -> Result<Option<Policy>> {
    let declared = match LocalStore::open(ws) {
        // Exclusive rules are a server's to enforce.
        Some(store) if store.standalone() => return Ok(None),
        Some(store) => store.declared_policy_at_tip(&name(Some(ws)))?,
        None => ws.policy(),
    };
    let policy = declared.or_else(|| unfiled_policy(api).ok().flatten());
    Ok(Some(policy.unwrap_or_else(Policy::none)))
}

/// [`restore_paths`]; with `drop_missing`, tracked files the source lacks are removed, as `git restore` does. Unless
/// `over_unmerged`, an unmerged path is refused, since the file can hold its resolution.
pub(crate) fn put_back(
    backend: &dyn Backend,
    ws: &Workspace,
    cwd: &Path,
    (source, drop_missing, over_unmerged): (Option<&str>, bool, bool),
    paths: &[String],
    yes: bool,
) -> Result<()> {
    let api = backend.pyn_server("checkout")?;
    let mut state = ws.load_state()?;
    // Without a commit the files come from the index, as in git: what is staged, else the last commit.
    let staged = match source {
        None => Index::load(ws)?.entries,
        Some(_) => BTreeMap::new(),
    };
    for (path, entry) in &staged {
        if entry.deleted {
            state.remove(path);
            continue;
        }
        let known = state.entry(path.clone()).or_insert_with(|| FileState {
            revision: Some(0),
            hash: String::new(),
            legacy: false,
            mode: mode_name(api::Mode::Shared).to_string(),
            file_mode: entry.file_mode,
            base: None,
            exclusive_hash: None,
        });
        known.hash = entry.hash.clone();
        known.legacy = false;
        known.file_mode = entry.file_mode;
    }
    let snap = match source {
        Some(spec) => Some(backend.snapshot(Some(&source_commit(backend, spec)?))?.1),
        None => None,
    };
    let tracked = match drop_missing && snap.is_some() {
        true => crate::rm_mv::tracked(&state, &Index::load(ws)?),
        false => BTreeSet::new(),
    };
    let known: BTreeSet<&str> = match &snap {
        Some(s) => (s.iter().map(|e| e.path.as_str()))
            .chain(tracked.iter().map(String::as_str))
            .collect(),
        None => state.keys().map(String::as_str).collect(),
    };
    let open = match over_unmerged {
        true => BTreeMap::new(),
        false => crate::merging::unmerged(ws)?,
    };
    let mut refused = BTreeSet::new();
    let mut chosen = BTreeSet::new();
    for arg in paths {
        let prefix = ws.repo_prefix(cwd, arg)?;
        let inside = |p: &str| {
            prefix.is_empty()
                || p == prefix
                || p.strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        };
        if open.keys().any(|p| inside(p)) {
            refused.extend(open.keys().filter(|p| inside(p)));
            continue;
        }
        let mut found = known.iter().filter(|p| inside(p)).peekable();
        if found.peek().is_none() {
            if staged.get(&prefix).is_some_and(|e| e.deleted) {
                bail!(
                    "the deletion of {prefix} is staged; take it back with `pyn restore --staged {prefix}` first, \
                     then restore the file"
                );
            }
            return Err(crate::local_sync::Declined(format!(
                "pathspec '{arg}' did not match any file known to pyn"
            ))
            .into());
        }
        chosen.extend(found.map(|p| p.to_string()));
    }
    if !refused.is_empty() {
        let lines: Vec<String> = (refused.iter())
            .map(|p| format!("path '{p}' is unmerged"))
            .collect();
        return Err(crate::git_home::Refused(lines.join("\nerror: ")).into());
    }
    ws.check_paths(&chosen)?;
    ws.check_collisions(chosen.iter().chain(state.keys()))?;
    let mut gone = BTreeSet::new();
    if let Some(s) = &snap {
        let held: BTreeSet<&str> = s.iter().map(|e| e.path.as_str()).collect();
        (chosen, gone) = chosen.into_iter().partition(|p| held.contains(p.as_str()));
    }
    // A local commit records a file the server has no version of as shared, whatever the policy says.
    let is_new = |p: &&String| {
        let known = state.get(*p);
        snap.is_none() && known.is_some_and(|k| k.revision == Some(0) && k.mode != "exclusive")
    };
    let new: BTreeSet<String> = chosen.iter().filter(is_new).cloned().collect();
    if !new.is_empty()
        && let Some(policy) = policy_of_new_files(ws, api)?
    {
        for path in &new {
            if let Some(known) = state.get_mut(path) {
                known.mode = mode_name(policy.mode_for(path)).to_string();
            }
        }
    }
    // The locks only decide what is read-only, so what the local store holds comes back without the server too.
    let locks = api.list_locks().unwrap_or_default();
    let me = backend.whoami().unwrap_or_default();
    let mut targets = Vec::new();
    for path in &chosen {
        let (entry, revision, incoming) = match &snap {
            Some(s) => {
                let w = s
                    .iter()
                    .find(|e| &e.path == path)
                    .with_context(|| format!("{path} is not in the snapshot"))?;
                (
                    file_entry(w, &locks),
                    w.revision,
                    Some((w.content.as_str(), w.file_mode)),
                )
            }
            None => {
                let k = state
                    .get(path)
                    .with_context(|| format!("{path} is not tracked"))?;
                // A new file needs no lock, so it stays writable.
                let mode = if k.mode == "exclusive" && !new.contains(path) {
                    api::Mode::Exclusive
                } else {
                    api::Mode::Shared
                };
                let entry = api::FileEntry {
                    path: path.clone(),
                    mode,
                    revision: k.revision,
                    content: Some(k.hash.clone()),
                    file_mode: k.file_mode,
                    lock: locks.iter().find(|l| &l.path == path).cloned(),
                };
                (entry, k.revision, None)
            }
        };
        targets.push((entry, revision, incoming));
    }
    ws.check_replacing(
        std::iter::empty(),
        chosen.iter().map(String::as_str),
        &gone.iter().map(String::as_str).collect(),
    )?;
    let mut lost = losing_targets(ws, &state, &targets)?;
    lost.extend(losing_removals(ws, &state, &gone, false)?);
    if !lost.is_empty() && !yes {
        let tracked_exclusive = lost
            .iter()
            .all(|p| state.get(p).is_some_and(|k| k.mode == "exclusive"));
        let why = if tracked_exclusive {
            EXCLUSIVE_EDITS
        } else {
            LOCAL_LOSSES
        };
        confirm_discard(why, &lost)?;
    }
    drop_files(ws, &gone, (false, true))?;
    for (entry, revision, _) in &targets {
        let content = match &snap {
            Some(s) => s.iter().find(|e| e.path == entry.path).map(|e| &e.content),
            None => state.get(&entry.path).map(|k| &k.hash),
        };
        let content = content.with_context(|| format!("{} is not tracked", entry.path))?;
        if staged.contains_key(&entry.path) {
            let bytes = std::fs::read(crate::staging::content_path(ws, content))
                .with_context(|| format!("reading the staged content of {}", entry.path))?;
            sync::place_bytes(ws, entry, &bytes, &me)?;
            continue;
        }
        // Content of a local commit is recorded at the revision it builds on, which the server has other content for.
        if let Some(bytes) = backend.held_blob(content) {
            sync::place_bytes(ws, entry, &bytes, &me)?;
            continue;
        }
        if *revision == Some(0) {
            sync::place_blob(backend, ws, entry, content, &me)?;
            continue;
        }
        let seen = Seen::at(ws, &entry.path)?;
        sync::fetch(backend, ws, entry, (*revision, &seen), &me)?;
    }
    match &snap {
        Some(snap) => record_converted(ws, snap, &targets),
        None => Ok(()),
    }
}

/// A file recorded as exclusive that is shared now and has `HEAD`'s version again is recorded as that version.
fn record_converted(
    ws: &Workspace,
    source: &[api::SnapshotEntry],
    targets: &[Target],
) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(());
    };
    let Some(tip) = store.tip(&name(Some(ws)))? else {
        return Ok(());
    };
    let (mut state, index) = (ws.load_state()?, Index::load(ws)?);
    let mut changed = false;
    for (entry, ..) in targets {
        let path = entry.path.as_str();
        let converted = entry.mode == api::Mode::Shared
            && state.get(path).is_some_and(|k| k.mode == "exclusive")
            && !index.entries.contains_key(path);
        let Some(w) = source.iter().find(|e| converted && e.path == path) else {
            continue;
        };
        if version_at(&store, &tip, path) == Some((w.content.clone(), w.file_mode)) {
            state.insert(path.to_string(), state_of(w));
            changed = true;
        }
    }
    match changed {
        true => ws.save_state(&state),
        false => Ok(()),
    }
}

/// `pyn restore <path> <revision>` in a workspace with local commits: as `git restore --source`, the working tree
/// (and with `staged` the index) takes that revision's content, to be committed and pushed.
pub fn restore_revision(
    backend: &dyn Backend,
    ws: &Workspace,
    path: &str,
    revision: u64,
    (staged, worktree): (bool, bool),
    yes: bool,
) -> Result<()> {
    let api = backend.pyn_server("restore")?;
    let revs = backend.path_history(path)?;
    if revs.is_empty() {
        bail!("{path} has no revisions");
    }
    let source = revs
        .iter()
        .find(|r| r.id == Some(revision))
        .with_context(|| format!("{path} has no revision {revision}"))?;
    if source.deleted {
        bail!("r{revision} of {path} is its deletion, which has no content to restore");
    }
    ws.check_paths(BTreeSet::from([path.to_string()]))?;
    let state = ws.load_state()?;
    let mode = match state.get(path) {
        Some(k) if k.mode != "exclusive" => api::Mode::Shared,
        _ => api::Mode::Exclusive,
    };
    let entry = api::FileEntry {
        path: path.to_string(),
        mode,
        revision: Some(revision),
        content: Some(source.content.clone()),
        file_mode: source.file_mode,
        lock: api.list_locks()?.into_iter().find(|l| l.path == path),
    };
    if worktree {
        let me = backend.whoami()?;
        if !yes
            && loses_content(
                ws,
                state.get(path),
                path,
                Some((&source.content, source.file_mode)),
            )?
        {
            let why = match state.get(path) {
                None => "pyn does not track this file, and its content cannot be recovered:",
                Some(k) if k.mode == "exclusive" => EXCLUSIVE_EDITS,
                Some(_) => "These files have local edits that cannot be recovered:",
            };
            confirm_discard(why, &[path.to_string()])?;
        }
        // The record keeps the revision the copy builds on, so the content reads as a change.
        let seen = Seen::at(ws, path)?;
        sync::fetch(backend, ws, &entry, (Some(revision), &seen), &me)?;
    }
    if staged {
        let bytes = backend.content(path, revision, None)?;
        crate::staging::stage_content(ws, path, &bytes, source.file_mode)?;
    }
    crate::restore_notes::note(ws, path, revision, &source.content)?;
    crate::lockcheck::note_offline(backend, &[&path.to_string()]);
    Ok(())
}

/// The commit a `--source` names: a branch's head, or a commit id.
pub(crate) fn source_commit(backend: &dyn Backend, spec: &str) -> Result<String> {
    Ok(match find(backend.pyn_server("restore")?, spec)? {
        Some(b) => b.commit.context("that branch has no commits yet")?,
        None => snapshot::resolve(backend, spec)?,
    })
}

/// The files among `paths` whose content removing them would lose: what differs from the record, or from what is
/// staged when the index keeps it.
fn losing_removals(
    ws: &Workspace,
    state: &BTreeMap<String, FileState>,
    paths: &BTreeSet<String>,
    unstaging: bool,
) -> Result<Vec<String>> {
    let index = Index::load(ws)?;
    let mut lost = Vec::new();
    for path in paths {
        let staged = index.entries.get(path).filter(|_| !unstaging);
        let incoming = staged.map(|e| (e.hash.as_str(), e.file_mode));
        if loses_content(ws, state.get(path), path, incoming)? {
            lost.push(path.clone());
        }
    }
    Ok(lost)
}

/// Removes `paths` from the index, the work tree, or both. Nothing behind a link is touched.
fn drop_files(
    ws: &Workspace,
    paths: &BTreeSet<String>,
    (staged, worktree): (bool, bool),
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    if staged {
        let state = ws.load_state()?;
        let mut index = Index::load(ws)?;
        for path in paths {
            crate::rm_mv::stage_removal(&mut index, &state, path);
        }
        index.save(ws)?;
    }
    if worktree {
        for path in paths.iter().filter(|p| ws.has(p)) {
            let file = ws.abs(path);
            if std::fs::symlink_metadata(&file)?.is_file() {
                crate::workspace::set_read_only(&file, false)?;
            }
            crate::rm_mv::remove_file(ws, path)?;
        }
    }
    Ok(())
}

/// `pyn restore --source <commit> <path>`: the working tree (and with `staged` the index) takes the commit's version
/// of a shared file, and drops a tracked file the commit lacks, as `git restore` does.
pub fn restore_from_commit(
    backend: &dyn Backend,
    ws: &Workspace,
    cwd: &Path,
    (typed, commit): (&str, &str),
    (staged, worktree): (bool, bool),
    yes: bool,
    rp: &dyn Fn(&str) -> Result<String>,
) -> Result<()> {
    let path = rp(typed)?;
    let id = source_commit(backend, commit)?;
    let (_, snap) = backend.snapshot(Some(&id))?;
    let Some(source) = snap.into_iter().find(|e| e.path == path) else {
        let state = ws.load_state()?;
        if !crate::rm_mv::tracked(&state, &Index::load(ws)?).contains(&path) {
            return Err(crate::local_sync::Declined(format!(
                "pathspec '{typed}' did not match any file known to pyn"
            ))
            .into());
        }
        let gone = BTreeSet::from([path.clone()]);
        ws.check_paths(&gone)?;
        if worktree && !yes {
            let lost = losing_removals(ws, &state, &gone, staged)?;
            if !lost.is_empty() {
                let why = match state.get(&path) {
                    Some(k) if k.mode == "exclusive" => EXCLUSIVE_EDITS,
                    _ => LOCAL_LOSSES,
                };
                confirm_discard(why, &lost)?;
            }
        }
        drop_files(ws, &gone, (staged, worktree))?;
        crate::lockcheck::note_offline(backend, &[&path]);
        return Ok(());
    };
    // An exclusive file is restored by revision number, if the commit's version has one.
    if source.revision.is_some()
        && crate::is_exclusive(backend, &path)
        && let Err(e) = crate::revision_number(commit)
    {
        crate::usage_error(&e);
    }
    let commit = id;
    if worktree {
        let typed = [typed.to_string()];
        restore_paths(backend, ws, cwd, Some(&commit), &typed, yes)?;
    }
    if staged {
        let bytes = match backend.held_blob(&source.content) {
            Some(bytes) => bytes,
            None => {
                let cache = ws.dir.join("local_only").join("cache");
                std::fs::create_dir_all(&cache)?;
                let incoming = cache.join(format!("restored-{}", std::process::id()));
                let read = backend
                    .download_object(&path, &source.content, &incoming)
                    .and_then(|_| Ok(std::fs::read(&incoming)?));
                let _ = std::fs::remove_file(&incoming);
                read?
            }
        };
        crate::staging::stage_content(ws, &path, &bytes, source.file_mode)?;
    }
    Ok(())
}

/// Whether writing `incoming` (content id and mode; `None` when unknown) at `path` would lose a file that is neither
/// it nor the recorded one: an edit, a mode or type change, or a file pyn does not track.
fn loses_content(
    ws: &Workspace,
    known: Option<&FileState>,
    path: &str,
    incoming: Option<(&str, api::FileMode)>,
) -> Result<bool> {
    let abs = ws.abs(path);
    if !ws.has(path) {
        return Ok(false);
    }
    let (file_mode, bytes) = localfile::read(&abs)?;
    let same = incoming.is_some_and(|(id, mode)| {
        crate::workspace::hash_of(&bytes) == id && !localfile::mode_differs(mode, file_mode)
    });
    Ok(!same && known.is_none_or(|k| k.changed(file_mode, &bytes)))
}

/// A file to put back, the revision it goes to and, when restoring from a commit, that version's content id and mode.
type Target<'a> = (
    api::FileEntry,
    Option<u64>,
    Option<(&'a str, api::FileMode)>,
);

/// The paths among `targets` whose working content a restore would lose. Without a source version, only tracked
/// exclusive files count: putting a shared file back to what the workspace has is a plain discard.
fn losing_targets(
    ws: &Workspace,
    state: &BTreeMap<String, FileState>,
    targets: &[Target],
) -> Result<Vec<String>> {
    let mut lost = Vec::new();
    for (entry, _, incoming) in targets {
        let known = state.get(&entry.path);
        let counts = incoming.is_some() || known.is_some_and(|k| k.mode == "exclusive");
        if counts && loses_content(ws, known, &entry.path, *incoming)? {
            lost.push(entry.path.clone());
        }
    }
    Ok(lost)
}

const EXCLUSIVE_EDITS: &str =
    "These exclusive files have local edits that cannot be merged or recovered:";
const LOCAL_LOSSES: &str =
    "These files are untracked or have local edits that cannot be recovered:";

/// Names the paths that would lose edits and asks for the path (or the count) typed back, as `restore` does.
fn confirm_discard(why: &str, edited: &[String]) -> Result<()> {
    eprintln!("{why}");
    for path in edited {
        eprintln!("  {path}");
    }
    let expected = match edited {
        [one] => one.clone(),
        many => many.len().to_string(),
    };
    let what = if edited.len() == 1 {
        "path"
    } else {
        "number of files"
    };
    eprint!("Type the {what} to discard them, or pass --yes: ");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() != expected {
        bail!("not confirmed; nothing was changed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fetch(path: &str) -> (String, Step) {
        let entry = api::SnapshotEntry {
            path: path.into(),
            content: "c".into(),
            mode: api::Mode::Shared,
            revision: Some(1),
            file_mode: api::FileMode::Regular,
        };
        (path.into(), Step::Fetch(entry, Seen::NOTHING))
    }

    #[test]
    fn a_failed_download_leaves_the_workspace_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        std::fs::write(dir.path().join("a.txt"), "old").unwrap();
        let steps: BTreeMap<_, _> = [fetch("a.txt"), fetch("b.txt")].into();
        let result = stage(&ws, &steps, &|entry, to| {
            if entry.path == "b.txt" {
                bail!("connection lost");
            }
            std::fs::write(to, "new")?;
            Ok((Some(1), "h".into()))
        });
        let err = result.err().expect("the download fails");
        assert!(err.to_string().contains("no file was changed"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "old"
        );
        assert!(!dir.path().join("b.txt").exists());
        assert!(!ws.state_dir().join("switch-stage").exists());
    }
}
