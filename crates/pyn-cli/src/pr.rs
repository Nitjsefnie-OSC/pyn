//! `pyn pr`: pull requests on a pyn server (docs/concepts/pull-requests.md).

use std::cell::RefCell;
use std::io::{BufRead, Read, Write};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use pyn_proto as api;

use crate::backend::Backend;
use crate::client::Api;
use crate::lock_view::LockView;
use crate::route::{Route, route};
use crate::transport::Method;
use crate::{table, time};

#[derive(Subcommand)]
pub enum PrCommand {
    /// Propose merging a branch into another; the current branch into the default branch unless told otherwise.
    Create {
        #[arg(short, long)]
        title: String,
        /// The description.
        #[arg(short, long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the description from a file (`-` for standard input).
        #[arg(short = 'F', long)]
        body_file: Option<String>,
        /// Open it as a draft, which cannot be merged until `pyn pr ready` marks it ready.
        #[arg(long)]
        draft: bool,
        /// The branch to merge into; the default branch if omitted.
        #[arg(long)]
        base: Option<String>,
        /// The branch to propose; the workspace's branch if omitted.
        #[arg(long)]
        head: Option<String>,
    },
    /// List pull requests, newest first.
    List {
        /// `open` (the default), `merged`, `closed` or `all`.
        #[arg(long, default_value = "open")]
        state: String,
        #[arg(long)]
        author: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        head: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// Show a pull request: its state, mergeability, changes, locks, description and discussion.
    Show {
        #[arg(value_parser = number)]
        number: u64,
        /// Also list its commits.
        #[arg(long)]
        commits: bool,
    },
    /// Merge a pull request into its base branch.
    Merge {
        #[arg(value_parser = number)]
        number: u64,
        /// Always make a merge commit.
        #[arg(long, conflicts_with = "ff_only")]
        no_ff: bool,
        /// Refuse unless the base can fast-forward.
        #[arg(long)]
        ff_only: bool,
        /// The merge commit's message.
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Mark a draft ready for review, or turn a pull request back into a draft with `--undo`.
    Ready {
        #[arg(value_parser = number)]
        number: u64,
        #[arg(long)]
        undo: bool,
    },
    /// Change a pull request's title or description.
    Edit {
        #[arg(value_parser = number)]
        number: u64,
        #[arg(short, long)]
        title: Option<String>,
        /// The new description.
        #[arg(short, long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the new description from a file (`-` for standard input).
        #[arg(short = 'F', long)]
        body_file: Option<String>,
    },
    /// Close a pull request without merging.
    Close {
        #[arg(value_parser = number)]
        number: u64,
    },
    /// Reopen a closed pull request.
    Reopen {
        #[arg(value_parser = number)]
        number: u64,
    },
    /// Add a comment to a pull request, to one line of its diff (`--path` and `--line`), or to a thread (`--reply`).
    Comment {
        #[arg(value_parser = number)]
        number: u64,
        #[arg(short, long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the comment from a file (`-` for standard input).
        #[arg(short = 'F', long)]
        body_file: Option<String>,
        /// The changed file to comment on.
        #[arg(long, requires = "line", conflicts_with = "reply")]
        path: Option<String>,
        /// The line, counted in the file on `--side`.
        #[arg(long, requires = "path")]
        line: Option<u32>,
        /// `right` (the head's file, the default) or `left` (the merge base's).
        #[arg(long, default_value = "right", requires = "path")]
        side: String,
        /// Reply to this thread.
        #[arg(long)]
        reply: Option<u64>,
    },
    /// Review a pull request: approve, request changes or comment.
    Review {
        #[arg(value_parser = number)]
        number: u64,
        #[arg(long, group = "verdict")]
        approve: bool,
        #[arg(long, group = "verdict")]
        request_changes: bool,
        #[arg(long, group = "verdict")]
        comment: bool,
        #[arg(short, long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the review from a file (`-` for standard input).
        #[arg(short = 'F', long)]
        body_file: Option<String>,
    },
    /// List a pull request's reviews.
    Reviews {
        #[arg(value_parser = number)]
        number: u64,
    },
    /// Dismiss an approval or a request for changes.
    Dismiss {
        #[arg(value_parser = number)]
        number: u64,
        review: u64,
        #[arg(short, long)]
        message: String,
    },
    /// List a pull request's line comment threads.
    Threads {
        #[arg(value_parser = number)]
        number: u64,
    },
    /// Resolve a line comment thread, or reopen it with `--undo`.
    Resolve {
        #[arg(value_parser = number)]
        number: u64,
        thread: u64,
        #[arg(long)]
        undo: bool,
    },
    /// Ask people to review a pull request, or withdraw the request with `--remove`.
    Reviewers {
        #[arg(value_parser = number)]
        number: u64,
        #[arg(required = true)]
        users: Vec<String>,
        #[arg(long)]
        remove: bool,
    },
    /// List who can be asked to review a pull request; needs to be its author or have the checkin permission.
    Candidates {
        #[arg(value_parser = number)]
        number: u64,
        /// Keep people and teams whose name or display name contains this text.
        #[arg(long)]
        search: Option<String>,
        /// Keep the members of this team (a slug from the teams listed).
        #[arg(long)]
        team: Option<String>,
    },
    /// Show the repository's review rule, or change it.
    Rule {
        /// Approvals a pull request needs to merge, 0 to 10.
        #[arg(long)]
        approvals: Option<u32>,
        /// Count only approvals given on the current head commit: `on` or `off`.
        #[arg(long)]
        dismiss_stale: Option<String>,
        /// Refuse the merge while changes are requested: `on` or `off`.
        #[arg(long)]
        block_on_changes: Option<String>,
    },
}

/// A pull request number, with or without its `!`.
fn number(s: &str) -> Result<u64, String> {
    s.strip_prefix('!')
        .unwrap_or(s)
        .parse()
        .map_err(|_| format!("{s:?} is not a pull request number"))
}

fn on_off(flag: &str, value: Option<String>) -> Result<Option<bool>> {
    match value.as_deref() {
        None => Ok(None),
        Some("on") => Ok(Some(true)),
        Some("off") => Ok(Some(false)),
        Some(other) => bail!("{flag} takes on or off, not {other:?}"),
    }
}

fn review_state_name(s: api::PullReviewState) -> &'static str {
    match s {
        api::PullReviewState::Comment => "commented",
        api::PullReviewState::Approve => "approved",
        api::PullReviewState::RequestChanges => "requested changes",
    }
}

fn print_body(body: &str) {
    for line in body.trim_end().lines() {
        println!("    {line}");
    }
}

fn show_review(r: &api::PullReviewStatus) {
    let rule = &r.rule;
    if rule.required_approvals > 0 {
        let stale = if r.stale_approvals > 0 {
            format!(
                " ({} on an earlier commit{})",
                r.stale_approvals,
                if rule.dismiss_stale_approvals {
                    ", not counted"
                } else {
                    ""
                }
            )
        } else {
            String::new()
        };
        println!(
            "approvals: {} of {} required{stale}",
            r.approvals, rule.required_approvals
        );
    }
    if !r.reviewers.is_empty() {
        let rows: Vec<Vec<String>> = r
            .reviewers
            .iter()
            .map(|v| {
                vec![
                    who(&v.reviewer).to_string(),
                    review_state_name(v.state).to_string(),
                    if v.stale { "earlier commit" } else { "head" }.to_string(),
                ]
            })
            .collect();
        println!(
            "{}",
            table::shown(&["REVIEWER", "REVIEW", "ON"], &rows).trim_end()
        );
    }
    if !r.requested_reviewers.is_empty() {
        let names: Vec<&str> = r
            .requested_reviewers
            .iter()
            .map(|q| who(&q.reviewer))
            .collect();
        println!("review requested from {}", names.join(", "));
    }
    if r.unresolved_threads > 0 {
        println!("{} unresolved line comment threads", r.unresolved_threads);
    }
    match r.blocked_by {
        Some(api::PullReviewBlock::ApprovalsRequired) => {
            println!("merge blocked: more approvals are required");
        }
        Some(api::PullReviewBlock::ChangesRequested) => {
            let names: Vec<&str> = r.changes_requested_by.iter().map(who).collect();
            println!("merge blocked: changes requested by {}", names.join(", "));
        }
        None => {}
    }
}

fn threads(api: &Api, number: u64) -> Result<()> {
    let list: Vec<api::PullThread> = api
        .send(api.get(&pull_route(api, number, "/threads")?))?
        .json()?;
    if list.is_empty() {
        println!("no line comments");
        return Ok(());
    }
    for (i, t) in list.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let at = match t.line {
            Some(l) => format!("{}:{l}", t.path),
            None => format!("{}:{} (outdated)", t.path, t.original_line),
        };
        let side = match t.side {
            api::DiffSide::Left => " left",
            api::DiffSide::Right => "",
        };
        let state = if t.resolved { " resolved" } else { "" };
        println!("thread {} on {at}{side}{state}", t.id);
        for c in &t.comments {
            println!("  {} {}", who(&c.author), time::local(c.created_at));
            print_body(&c.body);
        }
    }
    Ok(())
}

fn candidates(api: &Api, number: u64, search: Option<String>, team: Option<String>) -> Result<()> {
    let mut req = api.get(&pull_route(api, number, "/reviewer-candidates")?);
    if let Some(q) = &search {
        req = req.query(&[("q", q)]);
    }
    if let Some(t) = &team {
        req = req.query(&[("team", t)]);
    }
    let teams = RefCell::new(Vec::new());
    let found = api.all_pages(&req, "after", |p: api::PullReviewerCandidates| {
        *teams.borrow_mut() = p.teams;
        (p.reviewers, p.next_after)
    })?;
    let rows: Vec<Vec<String>> = found
        .into_iter()
        .map(|r| vec![r.user, r.display_name.unwrap_or_default()])
        .collect();
    table::show(&["USER", "NAME"], &rows, "nobody to ask");
    let rows: Vec<Vec<String>> = teams
        .into_inner()
        .into_iter()
        .map(|t| vec![t.slug, t.name])
        .collect();
    if !rows.is_empty() {
        println!();
        table::show(&["TEAM", "NAME"], &rows, "no teams");
    }
    Ok(())
}

fn rule(
    api: &Api,
    approvals: Option<u32>,
    dismiss_stale: Option<String>,
    block_on_changes: Option<String>,
) -> Result<()> {
    let route = api.repo_route("/review-rule")?;
    let mut r: api::PullReviewRule = api.send(api.get(&route))?.json()?;
    let dismiss = on_off("--dismiss-stale", dismiss_stale)?;
    let block = on_off("--block-on-changes", block_on_changes)?;
    if approvals.is_some() || dismiss.is_some() || block.is_some() {
        r.required_approvals = approvals.unwrap_or(r.required_approvals);
        r.dismiss_stale_approvals = dismiss.unwrap_or(r.dismiss_stale_approvals);
        r.block_on_requested_changes = block.unwrap_or(r.block_on_requested_changes);
        r = api
            .send(api.request(Method::PUT, &route).json(&r))?
            .json()?;
    }
    let word = |b: bool| if b { "on" } else { "off" };
    println!("required approvals      {}", r.required_approvals);
    println!(
        "dismiss stale approvals {}",
        word(r.dismiss_stale_approvals)
    );
    println!(
        "block on changes        {}",
        word(r.block_on_requested_changes)
    );
    Ok(())
}

pub(crate) fn text(body: Option<String>, file: Option<String>) -> Result<Option<String>> {
    match (body, file) {
        (Some(b), _) => Ok(Some(b)),
        (None, Some(f)) if f == "-" => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Ok(Some(s))
        }
        (None, Some(f)) => Ok(Some(
            std::fs::read_to_string(&f).with_context(|| format!("reading {f}"))?,
        )),
        (None, None) => Ok(None),
    }
}

fn update(api: &Api, number: u64, req: &api::UpdatePullRequest) -> Result<()> {
    api.send(
        api.request(Method::PATCH, &pull_route(api, number, "")?)
            .json(req),
    )?;
    Ok(())
}

/// Points a merge refused for a draft at `pyn pr ready`.
fn hint_draft(mut err: anyhow::Error, number: u64) -> anyhow::Error {
    if let Some(e) = err.downcast_mut::<crate::client::ApiError>()
        && e.code == "pull_request_draft"
    {
        e.message
            .push_str(&format!(" (run `pyn pr ready {number}`)"));
    }
    err
}

fn pull_route(api: &Api, number: u64, tail: impl Into<Route>) -> Result<Route> {
    api.repo_route(route("/pulls/{}", &[&number]).join(tail))
}

fn state_name(s: api::PullRequestState, draft: bool) -> &'static str {
    match (s, draft) {
        (api::PullRequestState::Open, true) => "draft",
        (api::PullRequestState::Open, false) => "open",
        (api::PullRequestState::Merged, _) => "merged",
        (api::PullRequestState::Closed, _) => "closed",
    }
}

fn who(i: &api::PublicIdentity) -> &str {
    &i.user
}

fn short(id: &str) -> &str {
    id.get(..10).unwrap_or(id)
}

/// The caller and their permissions in the repository; `None` when the server does not say (signed out).
fn caller(api: &Api) -> Option<api::Me> {
    let route = api.repo_route("/me").ok()?;
    api.send(api.get(&route)).ok()?.json().ok()
}

fn may_force_unlock(me: Option<&api::Me>) -> bool {
    me.is_some_and(|m| m.permissions.iter().any(|p| p == "force_unlock"))
}

fn held_by_others<'a>(locks: &'a [api::Lock], me: Option<&api::Me>) -> Vec<&'a api::Lock> {
    locks
        .iter()
        .filter(|l| me.is_none_or(|m| !l.held_by(&m.user)))
        .collect()
}

/// The heading and rows `pr show` prints for the locks on the changed paths.
fn lock_section<'a>(
    locks: &'a [api::Lock],
    me: Option<&api::Me>,
) -> (&'static str, Vec<&'a api::Lock>) {
    let others = held_by_others(locks, me);
    if others.is_empty() {
        (
            "locked by you on changed paths (does not block the merge):",
            locks.iter().collect(),
        )
    } else if may_force_unlock(me) {
        (
            "locked by others on changed paths blocks the merge (you may remove them first with `pyn unlock --force`):",
            others,
        )
    } else {
        (
            "locked by others on changed paths blocks the merge:",
            others,
        )
    }
}

fn lock_table(locks: &[&api::Lock]) -> String {
    let rows: Vec<Vec<String>> = locks
        .iter()
        .map(|l| vec![l.who(), l.until(), l.path.clone()])
        .collect();
    table::shown(&["HOLDER", "EXPIRES", "PATH"], &rows)
}

pub(crate) fn ask(question: &str, input: &mut impl BufRead, out: &mut impl Write) -> Result<bool> {
    write!(out, "{question}")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// `(author, base, head)` filter the list.
fn list(
    api: &Api,
    state: &str,
    (author, base, head): (Option<String>, Option<String>, Option<String>),
    limit: usize,
) -> Result<()> {
    let mut query: Vec<(&str, String)> = vec![("limit", limit.clamp(1, 100).to_string())];
    match state {
        "all" => {}
        "open" | "merged" | "closed" => query.push(("state", state.to_string())),
        other => bail!("unknown state {other:?}: use open, merged, closed or all"),
    }
    for (k, v) in [("author", author), ("base", base), ("head", head)] {
        if let Some(v) = v {
            query.push((k, v));
        }
    }
    let pairs: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let page: api::PullRequestPage = api
        .send(api.get(&api.repo_route("/pulls")?).query(&pairs))?
        .json()?;
    let rows: Vec<Vec<String>> = page
        .pulls
        .iter()
        .map(|p| {
            vec![
                format!("!{}", p.number),
                state_name(p.state, p.draft).to_string(),
                who(&p.author).to_string(),
                p.comments.to_string(),
                format!("{} -> {}", p.head, p.base),
                p.title.clone(),
            ]
        })
        .collect();
    table::show(
        &["NUMBER", "STATE", "AUTHOR", "COMMENTS", "BRANCHES", "TITLE"],
        &rows,
        "no pull requests",
    );
    if page.next_before.is_some() {
        eprintln!("more pull requests: raise --limit");
    }
    Ok(())
}

fn show(api: &Api, number: u64, commits: bool) -> Result<()> {
    let p: api::PullRequest = api.send(api.get(&pull_route(api, number, "")?))?.json()?;
    let s = &p.summary;
    println!("!{} {}", s.number, s.title);
    println!(
        "{} by {}: {} into {}",
        state_name(s.state, s.draft),
        who(&s.author),
        s.head,
        s.base
    );
    println!("opened {}", time::local(s.opened_at));
    if let (Some(at), Some(by)) = (s.merged_at, &s.merged_by) {
        let commit = p
            .merge_commit
            .as_deref()
            .map_or(String::new(), |c| format!(" as {}", short(c)));
        println!("merged {} by {}{commit}", time::local(at), who(by));
    } else if let Some(at) = s.closed_at {
        println!("closed {}", time::local(at));
    }
    println!(
        "{} commits, {} files changed, +{} -{}",
        p.commits, p.changed_files, p.additions, p.deletions
    );
    if let Some(outcome) = p.outcome {
        let text = match outcome {
            api::MergeOutcome::UpToDate => "the head is already in the base",
            api::MergeOutcome::FastForward => "can be merged by fast-forward",
            api::MergeOutcome::Merge => "can be merged with a merge commit",
            api::MergeOutcome::Conflicted => "has conflicts",
        };
        println!("mergeability: {text}");
    }
    for c in &p.conflicts {
        let mode = match c.mode {
            Some(api::Mode::Exclusive) => " (exclusive)",
            _ => "",
        };
        println!("  conflict  {}{mode}", c.path);
    }
    if !p.locks.is_empty() {
        let (header, shown) = lock_section(&p.locks, caller(api).as_ref());
        println!("{header}");
        println!("{}", lock_table(&shown));
    }
    show_review(&p.review);
    if !p.body.trim().is_empty() {
        println!("\n{}", p.body.trim_end());
    }
    if commits {
        let list: Vec<api::PullCommit> = api
            .send(api.get(&pull_route(api, number, "/commits")?))?
            .json()?;
        let rows: Vec<Vec<String>> = list
            .iter()
            .map(|c| {
                vec![
                    short(&c.id).to_string(),
                    who(&c.author).to_string(),
                    c.message.lines().next().unwrap_or_default().to_string(),
                ]
            })
            .collect();
        println!(
            "\n{}",
            table::shown(&["COMMIT", "AUTHOR", "MESSAGE"], &rows)
        );
    }
    let events: Vec<api::PullEvent> = api
        .send(
            api.get(&pull_route(api, number, "/events")?)
                .query(&[("limit", "100")]),
        )?
        .json()?;
    for e in events {
        let subject = e.subject.as_ref().map_or("", who);
        let what = match e.kind {
            api::PullEventKind::Comment => "commented".to_string(),
            api::PullEventKind::Merged => "merged".to_string(),
            api::PullEventKind::Closed => "closed".to_string(),
            api::PullEventKind::Reopened => "reopened".to_string(),
            api::PullEventKind::Reviewed => e
                .review_state
                .map_or("reviewed", review_state_name)
                .to_string(),
            api::PullEventKind::ReviewDismissed => format!("dismissed the review of {subject}"),
            api::PullEventKind::ReviewRequested => format!("requested a review from {subject}"),
            api::PullEventKind::ReviewRequestRemoved => {
                format!("withdrew the review request for {subject}")
            }
        };
        println!("\n{} {what} {}", who(&e.actor), time::local(e.at));
        if let Some(body) = e.body {
            print_body(&body);
        }
    }
    Ok(())
}

pub fn pr_command(backend: &dyn Backend, cmd: PrCommand) -> Result<()> {
    let api = backend.pyn_server("pr")?;
    match cmd {
        PrCommand::Create {
            title,
            body,
            body_file,
            draft,
            base,
            head,
        } => {
            let head = match head {
                Some(head) => Some(head),
                None => match &api.branch {
                    Some(here) if crate::branch::server_default(api)? != *here => {
                        Some(here.clone())
                    }
                    _ => None,
                },
            }
            .context(
                "name the branch to propose with --head (the workspace is on the default branch)",
            )?;
            let req = api::CreatePullRequest {
                title,
                body: text(body, body_file)?,
                draft: draft.then_some(true),
                base,
                head,
            };
            let p: api::PullRequest = api
                .send(
                    api.request(Method::POST, &api.repo_route("/pulls")?)
                        .json(&req),
                )?
                .json()?;
            println!(
                "opened !{} {} -> {}",
                p.summary.number, p.summary.head, p.summary.base
            );
        }
        PrCommand::List {
            state,
            author,
            base,
            head,
            limit,
        } => list(api, &state, (author, base, head), limit)?,
        PrCommand::Show { number, commits } => show(api, number, commits)?,
        PrCommand::Merge {
            number,
            no_ff,
            ff_only,
            message,
        } => {
            let req = api::MergePullRequest {
                fast_forward: if no_ff {
                    Some(api::MergeFastForward::Never)
                } else if ff_only {
                    Some(api::MergeFastForward::Only)
                } else {
                    None
                },
                message,
                ..Default::default()
            };
            let p: api::PullRequest = api
                .send(
                    api.request(Method::POST, &pull_route(api, number, "/merge")?)
                        .json(&req),
                )
                .map_err(|e| hint_draft(e, number))?
                .json()?;
            match p.merge_commit {
                Some(c) => println!("merged !{number} into {} as {}", p.summary.base, short(&c)),
                None => println!(
                    "merged !{number}: {} already held the commits",
                    p.summary.base
                ),
            }
        }
        PrCommand::Ready { number, undo } => {
            let req = api::UpdatePullRequest {
                draft: Some(undo),
                ..Default::default()
            };
            update(api, number, &req)?;
            if undo {
                println!("!{number} is a draft");
            } else {
                println!("!{number} is ready for review");
            }
        }
        PrCommand::Edit {
            number,
            title,
            body,
            body_file,
        } => {
            let req = api::UpdatePullRequest {
                title,
                body: text(body, body_file)?,
                draft: None,
            };
            if req.title.is_none() && req.body.is_none() {
                bail!("nothing to edit: give --title, --body or --body-file");
            }
            update(api, number, &req)?;
            println!("edited !{number}");
        }
        PrCommand::Close { number } => {
            api.send(api.request(Method::POST, &pull_route(api, number, "/close")?))?;
            println!("closed !{number}");
        }
        PrCommand::Reopen { number } => {
            api.send(api.request(Method::POST, &pull_route(api, number, "/reopen")?))?;
            println!("reopened !{number}");
        }
        PrCommand::Comment {
            number,
            body,
            body_file,
            path,
            line,
            side,
            reply,
        } => {
            let body =
                text(body, body_file)?.context("give the comment with --body or --body-file")?;
            if let Some(thread) = reply {
                api.send(
                    api.request(
                        Method::POST,
                        &pull_route(api, number, route("/threads/{}/replies", &[&thread]))?,
                    )
                    .json(&api::ReplyPullThread { body }),
                )?;
                println!("replied on !{number} thread {thread}");
            } else if let (Some(path), Some(line)) = (path, line) {
                let side = match side.as_str() {
                    "right" => api::DiffSide::Right,
                    "left" => api::DiffSide::Left,
                    other => bail!("unknown side {other:?}: use right or left"),
                };
                let req = api::CreatePullThread {
                    comment: api::PullLineComment {
                        path,
                        side,
                        line,
                        body,
                    },
                    commit: None,
                };
                let t: api::PullThread = api
                    .send(
                        api.request(Method::POST, &pull_route(api, number, "/threads")?)
                            .json(&req),
                    )?
                    .json()?;
                println!(
                    "commented on !{number} {}:{} (thread {})",
                    t.path, t.original_line, t.id
                );
            } else {
                api.send(
                    api.request(Method::POST, &pull_route(api, number, "/comments")?)
                        .json(&api::CommentPullRequest { body }),
                )?;
                println!("commented on !{number}");
            }
        }
        PrCommand::Review {
            number,
            approve,
            request_changes,
            comment: _,
            body,
            body_file,
        } => {
            let state = if approve {
                api::PullReviewState::Approve
            } else if request_changes {
                api::PullReviewState::RequestChanges
            } else {
                api::PullReviewState::Comment
            };
            let req = api::SubmitPullReview {
                state,
                body: text(body, body_file)?,
                commit: None,
                comments: Vec::new(),
            };
            let r: api::PullReview = api
                .send(
                    api.request(Method::POST, &pull_route(api, number, "/reviews")?)
                        .json(&req),
                )?
                .json()?;
            println!(
                "{} !{number} at {}",
                review_state_name(r.state),
                short(&r.commit)
            );
        }
        PrCommand::Reviews { number } => {
            let list: Vec<api::PullReview> = api
                .send(api.get(&pull_route(api, number, "/reviews")?))?
                .json()?;
            let rows: Vec<Vec<String>> = list
                .iter()
                .map(|r| {
                    let state = if r.dismissed.is_some() {
                        "dismissed"
                    } else {
                        review_state_name(r.state)
                    };
                    vec![
                        r.id.to_string(),
                        state.to_string(),
                        short(&r.commit).to_string(),
                        time::local(r.submitted_at),
                        who(&r.reviewer).to_string(),
                    ]
                })
                .collect();
            table::show(
                &["ID", "REVIEW", "COMMIT", "SUBMITTED", "REVIEWER"],
                &rows,
                "no reviews",
            );
        }
        PrCommand::Dismiss {
            number,
            review,
            message,
        } => {
            api.send(
                api.request(
                    Method::POST,
                    &pull_route(api, number, route("/reviews/{}/dismiss", &[&review]))?,
                )
                .json(&api::DismissPullReview { message }),
            )?;
            println!("dismissed review {review} on !{number}");
        }
        PrCommand::Threads { number } => threads(api, number)?,
        PrCommand::Resolve {
            number,
            thread,
            undo,
        } => {
            let verb = if undo { "unresolve" } else { "resolve" };
            api.send(api.request(
                Method::POST,
                &pull_route(api, number, route("/threads/{}/{}", &[&thread, &verb]))?,
            ))?;
            println!("{verb}d thread {thread} on !{number}");
        }
        PrCommand::Reviewers {
            number,
            users,
            remove,
        } => {
            let mut left: Vec<api::PullReviewRequest> = Vec::new();
            if remove {
                for u in &users {
                    left = api
                        .send(api.request(
                            Method::DELETE,
                            &pull_route(api, number, route("/reviewers/{}", &[&u]))?,
                        ))?
                        .json()?;
                }
            } else {
                left = api
                    .send(
                        api.request(Method::POST, &pull_route(api, number, "/reviewers")?)
                            .json(&api::RequestPullReviewers { reviewers: users }),
                    )?
                    .json()?;
            }
            let names: Vec<&str> = left.iter().map(|r| who(&r.reviewer)).collect();
            if names.is_empty() {
                println!("no reviews requested on !{number}");
            } else {
                println!("review requested on !{number} from {}", names.join(", "));
            }
        }
        PrCommand::Candidates {
            number,
            search,
            team,
        } => candidates(api, number, search, team)?,
        PrCommand::Rule {
            approvals,
            dismiss_stale,
            block_on_changes,
        } => rule(api, approvals, dismiss_stale, block_on_changes)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_ids_from_the_server_never_split_a_character() {
        assert_eq!(short("0123456789abcdef"), "0123456789");
        assert_eq!(short("abc"), "abc");
        assert_eq!(short("aéééééé"), "aéééééé");
    }

    fn lock(owner: &str) -> api::Lock {
        api::Lock {
            yours: None,
            agent: None,
            path: "Content/m.umap".into(),
            owner: Some(owner.into()),
            identity: None,
            acquired_at: Some(chrono::Utc::now()),
            expires_at: Some(chrono::Utc::now()),
            unmerged_changes: Vec::new(),
        }
    }

    fn me(permissions: &[&str]) -> api::Me {
        api::Me {
            user_id: "u1".into(),
            user: "alice".into(),
            permissions: permissions.iter().map(|p| p.to_string()).collect(),
            can_delete: false,
            outsider: false,
        }
    }

    #[test]
    fn others_locks_block_the_merge_and_a_force_unlock_holder_is_told_how_to_remove_them() {
        let theirs = [lock("bob"), lock("alice")];
        let (header, rows) = lock_section(&theirs, Some(&me(&["read", "checkin"])));
        assert!(header.contains("blocks the merge"), "{header}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].owner.as_deref(), Some("bob"));
        let (header, _) = lock_section(&theirs, Some(&me(&["checkin", "force_unlock"])));
        assert!(header.contains("pyn unlock --force"), "{header}");
        let (header, _) = lock_section(&theirs, None);
        assert!(header.contains("blocks the merge"), "signed out: {header}");
        let (header, rows) = lock_section(&theirs[1..], Some(&me(&["checkin"])));
        assert!(header.contains("does not block"), "{header}");
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn only_a_yes_confirms() {
        for (answer, yes) in [
            ("y\n", true),
            ("YES\n", true),
            ("\n", false),
            ("n\n", false),
            ("", false),
        ] {
            let mut out = Vec::new();
            assert_eq!(
                ask("Merge? ", &mut answer.as_bytes(), &mut out).unwrap(),
                yes,
                "{answer:?}"
            );
            assert_eq!(out, b"Merge? ");
        }
    }
}
