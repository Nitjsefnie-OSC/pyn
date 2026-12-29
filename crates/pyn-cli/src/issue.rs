//! `pyn issue` and `pyn label` on a pyn server (docs/concepts/issues.md).

use std::io::IsTerminal;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use pyn_proto as api;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::agents::Coded;
use crate::backend::Backend;
use crate::client::{Api, HttpError};
use crate::paging::Pager;
use crate::pr::{ask, text};
use crate::route::{Route, route};
use crate::transport::{Call, Method, Reply};
use crate::{json_out, milestone, sanitize, table, time};

/// The largest page of the issue routes.
const PAGE: usize = 100;

#[derive(Subcommand)]
pub enum IssueCommand {
    /// List issues, newest first, or best matches first with `--search`.
    List {
        /// `open` (the default), `closed` or `all`.
        #[arg(short, long, default_value = "open")]
        state: String,
        /// Only this account's issues; `@me` for yours.
        #[arg(short = 'A', long)]
        author: Option<String>,
        /// Only issues assigned to this account; `@me` for yours.
        #[arg(short, long)]
        assignee: Option<String>,
        /// Only issues with this label.
        #[arg(short, long)]
        label: Option<String>,
        /// Only `epic`, `issue`, `task` or `bug`.
        #[arg(long = "type", value_name = "TYPE")]
        issue_type: Option<String>,
        /// Only issues in this milestone (number or title), `none` or `*` for any.
        #[arg(short, long)]
        milestone: Option<String>,
        /// Words to find in titles, descriptions and comments; best matches come first.
        #[arg(short = 'S', long)]
        search: Option<String>,
        /// The most issues to list.
        #[arg(short = 'L', long, default_value_t = 30)]
        limit: usize,
    },
    /// Show an issue: its state, labels, assignees, milestone, description, comments and timeline.
    #[command(visible_alias = "show")]
    View {
        #[arg(value_parser = number)]
        number: u64,
    },
    /// Open an issue.
    Create {
        #[arg(short, long)]
        title: String,
        /// The description.
        #[arg(short, long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the description from a file (`-` for standard input).
        #[arg(short = 'F', long)]
        body_file: Option<String>,
        /// `epic`, `issue` (the default), `task` or `bug`.
        #[arg(long = "type", value_name = "TYPE")]
        issue_type: Option<String>,
        /// Show it only to people with a role in the repository.
        #[arg(long)]
        internal: bool,
        /// Labels to put on it, comma-separated or repeated.
        #[arg(short, long = "label", value_delimiter = ',')]
        labels: Vec<String>,
        /// People to assign, comma-separated or repeated; `@me` for yourself.
        #[arg(short, long = "assignee", value_delimiter = ',')]
        assignees: Vec<String>,
        /// The milestone to put it in, by number or title.
        #[arg(short, long)]
        milestone: Option<String>,
    },
    /// Change an issue's text, type, visibility, labels, assignees or milestone.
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
        /// `epic`, `issue`, `task` or `bug`.
        #[arg(long = "type", value_name = "TYPE")]
        issue_type: Option<String>,
        /// Show it only to people with a role in the repository.
        #[arg(long, conflicts_with = "public")]
        internal: bool,
        /// Show an internal issue to everyone who can read the repository.
        #[arg(long)]
        public: bool,
        /// Labels to put on it, comma-separated or repeated.
        #[arg(long = "add-label", value_delimiter = ',')]
        add_labels: Vec<String>,
        /// Labels to take off it.
        #[arg(long = "remove-label", value_delimiter = ',')]
        remove_labels: Vec<String>,
        /// People to assign; `@me` for yourself.
        #[arg(long = "add-assignee", value_delimiter = ',')]
        add_assignees: Vec<String>,
        /// People to unassign.
        #[arg(long = "remove-assignee", value_delimiter = ',')]
        remove_assignees: Vec<String>,
        /// The milestone to move it into, by number or title.
        #[arg(short, long, conflicts_with = "remove_milestone")]
        milestone: Option<String>,
        /// Take it out of its milestone.
        #[arg(long)]
        remove_milestone: bool,
    },
    /// Close an issue.
    Close {
        #[arg(value_parser = number)]
        number: u64,
        /// `completed` (the default), `not planned` or `duplicate`.
        #[arg(short, long, value_parser = reason)]
        reason: Option<api::IssueCloseReason>,
        /// Add this comment.
        #[arg(short, long)]
        comment: Option<String>,
    },
    /// Reopen a closed issue.
    Reopen {
        #[arg(value_parser = number)]
        number: u64,
        /// Add this comment.
        #[arg(short, long)]
        comment: Option<String>,
    },
    /// Comment on an issue.
    Comment {
        #[arg(value_parser = number)]
        number: u64,
        #[arg(short, long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the comment from a file (`-` for standard input).
        #[arg(short = 'F', long)]
        body_file: Option<String>,
        /// Show it only to people with a role in the repository.
        #[arg(long)]
        internal: bool,
    },
}

#[derive(Subcommand)]
pub enum LabelCommand {
    /// List the repository's labels.
    List,
    /// Create a label.
    Create {
        name: String,
        /// Six hex digits, such as `d73a4a`.
        #[arg(short = 'c', long, default_value = "ededed")]
        label_color: String,
        #[arg(short, long)]
        description: Option<String>,
    },
    /// Rename a label, or change its color or description.
    Edit {
        name: String,
        /// The new name.
        #[arg(short, long = "name")]
        new_name: Option<String>,
        /// Six hex digits.
        #[arg(short = 'c', long)]
        label_color: Option<String>,
        #[arg(short, long)]
        description: Option<String>,
    },
    /// Delete a label and take it off every issue.
    Delete {
        name: String,
        /// Do not ask first.
        #[arg(long)]
        yes: bool,
    },
}

/// An issue number, with or without its `#`.
fn number(s: &str) -> Result<u64, String> {
    s.strip_prefix('#')
        .unwrap_or(s)
        .parse()
        .map_err(|_| format!("{s:?} is not an issue number"))
}

fn reason(s: &str) -> Result<api::IssueCloseReason, String> {
    match s {
        "completed" => Ok(api::IssueCloseReason::Completed),
        "not planned" | "not_planned" | "not-planned" => Ok(api::IssueCloseReason::NotPlanned),
        "duplicate" => Ok(api::IssueCloseReason::Duplicate),
        _ => Err("use completed, not planned or duplicate".into()),
    }
}

fn reason_name(r: api::IssueCloseReason) -> &'static str {
    match r {
        api::IssueCloseReason::Completed => "completed",
        api::IssueCloseReason::NotPlanned => "not planned",
        api::IssueCloseReason::Duplicate => "duplicate",
    }
}

pub(crate) fn state_name(s: api::IssueState) -> &'static str {
    match s {
        api::IssueState::Open => "open",
        api::IssueState::Closed => "closed",
    }
}

/// Sends an issue or label request; a server without these routes answers a bare 404.
fn send(api: &Api, call: Call) -> Result<Reply> {
    api.send(call).map_err(|e| match e.downcast_ref::<HttpError>() {
        Some(h) if h.status == 404 => Coded {
            code: "issues_unsupported",
            message: "this server does not have issues (it is older than the release that added them); upgrade it"
                .into(),
        }
        .into(),
        _ => e,
    })
}

fn get<T: DeserializeOwned>(api: &Api, call: Call) -> Result<T> {
    send(api, call)?.json()
}

fn issue_route(api: &Api, n: u64, tail: impl Into<Route>) -> Result<Route> {
    api.repo_route(route("/issues/{}", &[&n]).join(tail))
}

/// `@me` as the caller's account name.
fn account(api: &Api, name: String) -> Result<String> {
    if name != "@me" {
        return Ok(name);
    }
    let me: api::Me = api.send(api.get(&api.repo_route("/me")?))?.json()?;
    Ok(me.user)
}

fn accounts(api: &Api, names: Vec<String>) -> Result<Vec<String>> {
    names.into_iter().map(|n| account(api, n)).collect()
}

fn labels(api: &Api) -> Result<Vec<api::IssueLabel>> {
    get(api, api.get(&api.repo_route("/labels")?))
}

/// The label called `name` in any letter case, as the server compares them.
fn find_label<'a>(all: &'a [api::IssueLabel], name: &str) -> Result<&'a api::IssueLabel> {
    let wanted = name.to_lowercase();
    all.iter()
        .find(|l| l.name.to_lowercase() == wanted)
        .with_context(|| format!("no label {name:?}; see `pyn label list`"))
}

/// The ids of `add` and `remove`, looked up before anything changes.
fn label_ids(api: &Api, add: &[String], remove: &[String]) -> Result<(Vec<u64>, Vec<u64>)> {
    if add.is_empty() && remove.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let all = labels(api)?;
    let ids = |names: &[String]| {
        names
            .iter()
            .map(|n| find_label(&all, n).map(|l| l.id))
            .collect::<Result<Vec<_>>>()
    };
    Ok((ids(add)?, ids(remove)?))
}

/// What to put on and take off an issue.
struct Marks {
    add_labels: Vec<u64>,
    remove_labels: Vec<u64>,
    add_assignees: Vec<String>,
    remove_assignees: Vec<String>,
    /// A milestone to move into, or `Some(None)` to leave the one it is in.
    milestone: Option<Option<u64>>,
}

impl Marks {
    fn is_empty(&self) -> bool {
        self.add_labels.is_empty()
            && self.remove_labels.is_empty()
            && self.add_assignees.is_empty()
            && self.remove_assignees.is_empty()
            && self.milestone.is_none()
    }

    /// Applies each change, handing `changed` the issue as it is after each.
    fn apply(&self, api: &Api, n: u64, mut changed: impl FnMut(api::Issue)) -> Result<()> {
        let changes = (self.add_labels.iter())
            .map(|id| (Method::PUT, route("/labels/{}", &[id])))
            .chain(
                (self.remove_labels.iter()).map(|id| (Method::DELETE, route("/labels/{}", &[id]))),
            )
            .chain((self.add_assignees.iter()).map(|u| (Method::PUT, route("/assignees/{}", &[u]))))
            .chain(
                (self.remove_assignees.iter())
                    .map(|u| (Method::DELETE, route("/assignees/{}", &[u]))),
            )
            .chain(self.milestone.iter().map(|m| match m {
                Some(m) => (Method::PUT, route("/milestone/{}", &[m])),
                None => (Method::DELETE, route("/milestone", &[])),
            }));
        for (method, tail) in changes {
            changed(get(api, api.request(method, &issue_route(api, n, tail)?))?);
        }
        Ok(())
    }
}

/// `e` with the issue the command had already changed, if it had.
fn partly(e: anyhow::Error, message: String, issue: Option<api::Issue>) -> anyhow::Error {
    match issue {
        Some(issue) => e.context(json_out::Partly {
            message,
            issue: Box::new(issue),
        }),
        None => e.context(message),
    }
}

/// The items of an issue's comments or events, every page.
fn every<P: DeserializeOwned, T>(
    api: &Api,
    n: u64,
    tail: &'static str,
    split: impl Fn(P) -> (Vec<T>, Option<u64>),
) -> Result<Vec<T>> {
    let path = issue_route(api, n, tail)?;
    let mut all = Vec::new();
    let mut pager = Pager::new("issue");
    loop {
        let mut call = api.get(&path).query(&[("limit", PAGE)]);
        if let Some(after) = pager.cursor() {
            call = call.query(&[("after", after)]);
        }
        let (items, next) = split(get(api, call)?);
        let more = pager.advance(items.len(), next.map(|n| n.to_string()))?;
        all.extend(items);
        if !more {
            return Ok(all);
        }
    }
}

fn list(
    api: &Api,
    state: &str,
    filters: [(&'static str, Option<String>); 6],
    limit: usize,
) -> Result<()> {
    let mut query: Vec<(&str, String)> = Vec::new();
    match state {
        "all" => {}
        "open" | "closed" => query.push(("state", state.to_string())),
        other => bail!("unknown state {other:?}: use open, closed or all"),
    }
    if limit == 0 {
        bail!("--limit must be at least 1");
    }
    for (key, value) in filters {
        if let Some(value) = value {
            let value = match key {
                "author" | "assignee" => account(api, value)?,
                "milestone" => milestone::filter(api, value)?,
                _ => value,
            };
            query.push((key, value));
        }
    }
    let path = api.repo_route("/issues")?;
    let mut issues: Vec<api::IssueSummary> = Vec::new();
    let mut pager = Pager::new("issue");
    let (total, more) = loop {
        let size = (limit - issues.len()).min(PAGE);
        let mut call = api.get(&path).query(&[("limit", size)]);
        for (key, value) in &query {
            call = call.query(&[(*key, value)]);
        }
        if let Some(before) = pager.cursor() {
            call = call.query(&[("before", before)]);
        }
        let page: api::IssuePage = get(api, call)?;
        let next = page.next_before.map(|n| n.to_string());
        let more = pager.advance(page.issues.len(), next)?;
        issues.extend(page.issues);
        if !more || issues.len() >= limit {
            break (page.total, more);
        }
    };
    if json_out::on() {
        json_out::print(json!({ "issues": issues, "total": total }));
        return Ok(());
    }
    let rows: Vec<Vec<String>> = issues
        .iter()
        .map(|i| {
            vec![
                format!("#{}", i.number),
                state_name(i.state).to_string(),
                sanitize::text(&i.issue_type).into_owned(),
                sanitize::text(&i.author.user).into_owned(),
                i.comments.to_string(),
                if i.internal { "yes" } else { "" }.to_string(),
                sanitize::line(&names(&i.labels)),
                sanitize::line(&i.title),
            ]
        })
        .collect();
    table::show(
        &[
            "NUMBER", "STATE", "TYPE", "AUTHOR", "COMMENTS", "INTERNAL", "LABELS", "TITLE",
        ],
        &rows,
        "no issues",
    );
    if more {
        eprintln!("more issues: raise --limit");
    }
    Ok(())
}

fn names(labels: &[api::IssueLabel]) -> String {
    let names: Vec<&str> = labels.iter().map(|l| l.name.as_str()).collect();
    names.join(", ")
}

/// Indented, so that no line of it passes for the issue's own; a lone `\r` would overwrite the indent.
pub(crate) fn print_indented(body: &str) {
    let body = body.replace("\r\n", "\n").replace('\r', "\n");
    for line in sanitize::text(&body).trim_end().lines() {
        println!("    {line}");
    }
}

/// What a timeline event says after its actor.
fn event_text(e: &api::IssueEvent) -> String {
    let subject = e.subject.as_ref().map_or("", |s| s.user.as_str());
    let from = e.from.as_deref().unwrap_or_default();
    let to = e.to.as_deref().unwrap_or_default();
    match e.kind.as_str() {
        "closed" if !to.is_empty() => format!("closed as {}", to.replace('_', " ")),
        "retitled" => format!("changed the title from {from:?} to {to:?}"),
        "retyped" => format!("changed the type from {from} to {to}"),
        "visibility_changed" => format!("changed the visibility from {from} to {to}"),
        "labeled" => format!("added the label {to}"),
        "unlabeled" => format!("removed the label {from}"),
        "assigned" => format!("assigned {subject}"),
        "unassigned" => format!("unassigned {subject}"),
        "milestoned" => format!("added this to the milestone {to}"),
        "demilestoned" => format!("removed this from the milestone {from}"),
        "comment_deleted" => "deleted a comment".to_string(),
        "body_edited" => "edited the description".to_string(),
        other => other.replace('_', " "),
    }
}

fn view(api: &Api, n: u64) -> Result<()> {
    let issue: api::Issue = get(api, api.get(&issue_route(api, n, "")?))?;
    let comments = every(api, n, "/comments", |p: api::IssueCommentPage| {
        (p.comments, p.next_after)
    })?;
    let events = every(api, n, "/events", |p: api::IssueEventPage| {
        (p.events, p.next_after)
    })?;
    if json_out::on() {
        json_out::print(json!({ "issue": issue, "comments": comments, "events": events }));
        return Ok(());
    }
    let s = &issue.summary;
    println!("#{} {}", s.number, sanitize::line(&s.title));
    println!(
        "{} {} by {}{}",
        state_name(s.state),
        sanitize::text(&s.issue_type),
        sanitize::text(&s.author.user),
        if s.internal { " (internal)" } else { "" }
    );
    println!("opened {}", time::local(s.created_at));
    if let Some(at) = s.closed_at {
        let by = s.closed_by.as_ref().map_or(String::new(), |b| {
            format!(" by {}", sanitize::text(&b.user))
        });
        let why = s
            .state_reason
            .map_or(String::new(), |r| format!(" as {}", reason_name(r)));
        println!("closed {}{by}{why}", time::local(at));
    }
    if !s.labels.is_empty() {
        println!("labels: {}", sanitize::line(&names(&s.labels)));
    }
    if !s.assignees.is_empty() {
        let who: Vec<&str> = s.assignees.iter().map(|a| a.user.as_str()).collect();
        println!("assignees: {}", sanitize::line(&who.join(", ")));
    }
    if let Some(m) = &s.milestone {
        println!("milestone: {}", sanitize::line(&m.title));
    }
    if !issue.body.trim().is_empty() {
        println!();
        print_indented(&issue.body);
    }
    // Comments and events in the order they happened.
    let mut entries: Vec<_> = comments
        .iter()
        .map(|c| {
            let mark = if c.internal { " (internal)" } else { "" };
            let edited = if c.edited_at.is_some() {
                " (edited)"
            } else {
                ""
            };
            let head = format!("{} commented", c.author.user);
            (c.created_at, head, format!("{edited}{mark}"), Some(&c.body))
        })
        .chain(events.iter().map(|e| {
            let head = format!("{} {}", e.actor.user, event_text(e));
            (e.at, head, String::new(), None)
        }))
        .collect();
    entries.sort_by_key(|e| e.0);
    for (at, head, tail, body) in entries {
        println!("\n{} {}{tail}", sanitize::line(&head), time::local(at));
        if let Some(body) = body {
            print_indented(body);
        }
    }
    Ok(())
}

fn post_comment(api: &Api, n: u64, body: String, internal: bool) -> Result<api::IssueComment> {
    let req = api::CreateIssueComment {
        body,
        internal: internal.then_some(true),
    };
    get(
        api,
        api.request(Method::POST, &issue_route(api, n, "/comments")?)
            .json(&req),
    )
}

/// Prints the issue with `--json`, `line` without.
fn done(issue: &api::Issue, line: String) {
    if json_out::on() {
        json_out::print_as("issue", issue);
    } else {
        println!("{line}");
    }
}

fn set_state(
    api: &Api,
    n: u64,
    close: Option<api::CloseIssue>,
    comment: Option<String>,
) -> Result<()> {
    let verb = if close.is_some() { "close" } else { "reopen" };
    let call = api.request(Method::POST, &issue_route(api, n, route("/{}", &[&verb]))?);
    let call = match &close {
        Some(body) => call.json(body),
        None => call,
    };
    let mut issue: api::Issue = get(api, call)?;
    let past = if close.is_some() {
        "closed"
    } else {
        "reopened"
    };
    if let Some(comment) = comment {
        if let Err(e) = post_comment(api, n, comment, false) {
            let message = format!("#{n} was {past}, but the comment was not added");
            return Err(partly(e, message, Some(issue)));
        }
        issue.summary.comments += 1;
    }
    done(&issue, format!("{past} #{n}"));
    Ok(())
}

pub fn issue_command(backend: &dyn Backend, cmd: IssueCommand) -> Result<()> {
    let api = backend.pyn_server("issue")?;
    match cmd {
        IssueCommand::List {
            state,
            author,
            assignee,
            label,
            issue_type,
            milestone,
            search,
            limit,
        } => {
            let filters = [
                ("author", author),
                ("assignee", assignee),
                ("label", label),
                ("type", issue_type),
                ("milestone", milestone),
                ("q", search),
            ];
            list(api, &state, filters, limit)?;
        }
        IssueCommand::View { number } => view(api, number)?,
        IssueCommand::Create {
            title,
            body,
            body_file,
            issue_type,
            internal,
            labels,
            assignees,
            milestone,
        } => {
            let req = api::CreateIssue {
                title,
                body: text(body, body_file)?,
                issue_type,
                internal: internal.then_some(true),
            };
            let (add_labels, _) = label_ids(api, &labels, &[])?;
            let marks = Marks {
                add_labels,
                remove_labels: Vec::new(),
                add_assignees: accounts(api, assignees)?,
                remove_assignees: Vec::new(),
                milestone: milestone::number_of(api, milestone)?.map(Some),
            };
            let mut issue: api::Issue = get(
                api,
                api.request(Method::POST, &api.repo_route("/issues")?)
                    .json(&req),
            )?;
            let n = issue.summary.number;
            if let Err(e) = marks.apply(api, n, |marked| issue = marked) {
                let message =
                    format!("#{n} was opened, but not every label, assignee and milestone was set");
                return Err(partly(e, message, Some(issue)));
            }
            done(&issue, format!("opened #{n}"));
        }
        IssueCommand::Edit {
            number: n,
            title,
            body,
            body_file,
            issue_type,
            internal,
            public,
            add_labels,
            remove_labels,
            add_assignees,
            remove_assignees,
            milestone,
            remove_milestone,
        } => {
            let req = api::UpdateIssue {
                title,
                body: text(body, body_file)?,
                issue_type,
                internal: (internal || public).then_some(internal),
            };
            let (add_labels, remove_labels) = label_ids(api, &add_labels, &remove_labels)?;
            let marks = Marks {
                add_labels,
                remove_labels,
                add_assignees: accounts(api, add_assignees)?,
                remove_assignees: accounts(api, remove_assignees)?,
                milestone: match milestone::number_of(api, milestone)? {
                    Some(number) => Some(Some(number)),
                    None if remove_milestone => {
                        milestone::require(api)?;
                        Some(None)
                    }
                    None => None,
                },
            };
            let changes_fields = req
                != api::UpdateIssue {
                    title: None,
                    body: None,
                    issue_type: None,
                    internal: None,
                };
            if !changes_fields && marks.is_empty() {
                bail!(
                    "nothing to edit: give a field, a label, an assignee or a milestone to change"
                );
            }
            let mut issue: Option<api::Issue> = None;
            if changes_fields {
                issue = Some(get(
                    api,
                    api.request(Method::PATCH, &issue_route(api, n, "")?)
                        .json(&req),
                )?);
            }
            if let Err(e) = marks.apply(api, n, |marked| issue = Some(marked)) {
                let message =
                    format!("not every label, assignee and milestone of #{n} was changed");
                return Err(partly(e, message, issue));
            }
            let issue = issue.context("nothing was changed")?;
            done(&issue, format!("edited #{n}"));
        }
        IssueCommand::Close {
            number,
            reason,
            comment,
        } => set_state(api, number, Some(api::CloseIssue { reason }), comment)?,
        IssueCommand::Reopen { number, comment } => set_state(api, number, None, comment)?,
        IssueCommand::Comment {
            number,
            body,
            body_file,
            internal,
        } => {
            let body =
                text(body, body_file)?.context("give the comment with --body or --body-file")?;
            let comment = post_comment(api, number, body, internal)?;
            if json_out::on() {
                json_out::print_as("comment", &comment);
            } else {
                println!("commented on #{number}");
            }
        }
    }
    Ok(())
}

/// Asks `question` about deleting a `what`, which needs a terminal.
pub(crate) fn confirm_delete(what: &str, question: &str) -> Result<bool> {
    let input = std::io::stdin();
    if !input.is_terminal() {
        bail!("pass --yes to delete a {what} without a terminal");
    }
    ask(
        &format!("{question} [y/N] "),
        &mut input.lock(),
        &mut std::io::stderr(),
    )
}

pub fn label_command(backend: &dyn Backend, cmd: LabelCommand) -> Result<()> {
    let api = backend.pyn_server("label")?;
    let shown = |label: api::IssueLabel, verb: &str| {
        if json_out::on() {
            json_out::print_as("label", &label);
        } else {
            println!("{verb} label {}", sanitize::text(&label.name));
        }
    };
    let hex = |c: String| c.strip_prefix('#').map(str::to_string).unwrap_or(c);
    match cmd {
        LabelCommand::List => {
            let all = labels(api)?;
            if json_out::on() {
                json_out::print(json!({ "labels": all }));
                return Ok(());
            }
            let rows: Vec<Vec<String>> = all
                .iter()
                .map(|l| {
                    [&l.name, &l.color, &l.description]
                        .map(|s| sanitize::text(s).into_owned())
                        .to_vec()
                })
                .collect();
            table::show(&["NAME", "COLOR", "DESCRIPTION"], &rows, "no labels");
        }
        LabelCommand::Create {
            name,
            label_color,
            description,
        } => {
            let req = api::CreateIssueLabel {
                name,
                color: hex(label_color),
                description,
            };
            let path = api.repo_route("/labels")?;
            shown(
                get(api, api.request(Method::POST, &path).json(&req))?,
                "created",
            );
        }
        LabelCommand::Edit {
            name,
            new_name,
            label_color,
            description,
        } => {
            if new_name.is_none() && label_color.is_none() && description.is_none() {
                bail!("nothing to edit: give --name, --label-color or --description");
            }
            let id = find_label(&labels(api)?, &name)?.id;
            let req = api::UpdateIssueLabel {
                name: new_name,
                color: label_color.map(hex),
                description,
            };
            let path = api.repo_route(route("/labels/{}", &[&id]))?;
            shown(
                get(api, api.request(Method::PATCH, &path).json(&req))?,
                "edited",
            );
        }
        LabelCommand::Delete { name, yes } => {
            let all = labels(api)?;
            let label = find_label(&all, &name)?;
            let question = format!("Delete the label {:?} from every issue?", label.name);
            if !yes && !confirm_delete("label", &question)? {
                bail!("the label was not deleted");
            }
            let path = api.repo_route(route("/labels/{}", &[&label.id]))?;
            send(api, api.request(Method::DELETE, &path))?;
            if json_out::on() {
                json_out::print(json!({ "deleted": label.name }));
            } else {
                println!("deleted label {}", sanitize::text(&label.name));
            }
        }
    }
    Ok(())
}
