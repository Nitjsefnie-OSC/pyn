//! The text `log` and `show` print for a commit on either home: pretty formats, `%` placeholders and date styles.
//! A commit is a `pyn_object::Commit` with its id; a server home's `api::Commit` converts into one.

use std::collections::HashMap;
use std::io::IsTerminal;

use anyhow::{Result, bail};
use chrono::{DateTime, FixedOffset, Offset, Utc};
use pyn_gitwork::Mailmap;
use pyn_object::{Commit, ObjectId, Signature};
use pyn_proto as api;

use crate::date_mode::DateMode;
use crate::time;

/// The server renderer retains its existing abbreviation width.
const ABBREV: usize = 7;

/// Object-id rendering conventions selected by the repository's home.
pub enum IdFormat {
    Server,
    Git(pyn_gitwork::Abbreviations),
}

impl IdFormat {
    pub fn short(&self, id: &ObjectId) -> String {
        match self {
            Self::Server => id.to_hex().chars().take(ABBREV).collect(),
            Self::Git(a) => a.short(id),
        }
    }
}

/// `--abbrev[=<n>]` and `--no-abbrev`, which `log`, `show`, `diff` and `stash show` share.
#[derive(clap::Args, Debug, Default, Clone)]
pub struct AbbrevArgs {
    /// Minimum object-id width; a bare flag uses the configured default on a git home.
    #[arg(long, value_name = "N", num_args = 0..=1, require_equals = true, overrides_with_all = ["no_abbrev", "abbrev"])]
    abbrev: Option<Option<String>>,
    /// Show full object ids on a git home.
    #[arg(long, overrides_with = "abbrev")]
    no_abbrev: bool,
}

impl AbbrevArgs {
    /// The flag given, for a message naming it.
    pub fn given(&self) -> Option<&'static str> {
        [
            ("--abbrev", self.abbrev.is_some()),
            ("--no-abbrev", self.no_abbrev),
        ]
        .into_iter()
        .find(|(_, on)| *on)
        .map(|(f, _)| f)
    }

    /// Whether `--no-abbrev` is the last of the two flags.
    pub fn no_abbrev(&self) -> bool {
        self.no_abbrev
    }

    /// Git's revision parser reads a decimal prefix with strtoul, then clamps its unsigned-int width.
    pub fn abbreviation(&self) -> Option<usize> {
        if self.no_abbrev {
            Some(usize::MAX)
        } else {
            self.abbrev
                .as_ref()
                .and_then(|value| value.as_deref())
                .map(|value| {
                    let value = value.trim_start();
                    let (negative, value) = if let Some(rest) = value.strip_prefix('-') {
                        (true, rest)
                    } else {
                        (false, value.strip_prefix('+').unwrap_or(value))
                    };
                    let end = value.bytes().take_while(u8::is_ascii_digit).count();
                    let n = match value.get(..end).unwrap_or_default().parse::<u64>() {
                        Ok(n) if negative => n.wrapping_neg(),
                        Ok(n) => n,
                        Err(error) if *error.kind() == std::num::IntErrorKind::PosOverflow => {
                            u64::MAX
                        }
                        Err(_) => 0,
                    };
                    usize::try_from(n & u64::from(u32::MAX))
                        .unwrap_or(usize::MAX)
                        .max(4)
                })
        }
    }

    /// A no-abbreviation header request leaves patch metadata at its configured default.
    pub fn patch_abbreviation(&self) -> Option<usize> {
        if self.no_abbrev {
            None
        } else {
            self.abbreviation()
        }
    }
}

/// The format options `log` and `show` share.
#[derive(clap::Args, Debug, Default)]
pub struct FormatArgs {
    /// One line per commit: the abbreviated id and the subject.
    #[arg(long)]
    oneline: bool,
    /// `oneline`, `short`, `medium`, `full`, `fuller`, `raw`, or a template such as `%h %s`.
    #[arg(long, value_name = "FORMAT", require_equals = true)]
    format: Option<String>,
    /// Like `--format`; without a value it is `medium`.
    #[arg(
        long,
        value_name = "FORMAT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "medium"
    )]
    pretty: Option<String>,
    /// `default`, `iso`, `iso-strict`, `rfc`, `short`, `relative`, `unix` or `raw`.
    #[arg(long, value_name = "STYLE")]
    date: Option<String>,
    /// Abbreviate the id in the `commit` line, which is shown in full otherwise.
    #[arg(long, overrides_with = "no_abbrev_commit")]
    abbrev_commit: bool,
    #[arg(long, overrides_with = "abbrev_commit")]
    no_abbrev_commit: bool,
    /// Expand tabs in the message to multiples of N columns (8 without a value); the default for `medium`, `full` and `fuller`.
    #[arg(
        long,
        value_name = "N",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "8",
        overrides_with = "no_expand_tabs"
    )]
    expand_tabs: Option<usize>,
    #[arg(long, overrides_with = "expand_tabs")]
    no_expand_tabs: bool,
    /// Print mapped names and emails (per `.mailmap`) in the `Author:` and `Commit:` lines.
    #[arg(long, alias = "mailmap", overrides_with = "no_use_mailmap")]
    use_mailmap: bool,
    #[arg(long, alias = "no-mailmap", overrides_with = "use_mailmap")]
    no_use_mailmap: bool,
}

impl FormatArgs {
    /// The first option given, for a message naming it.
    pub fn first_given(&self) -> Option<&'static str> {
        [
            ("--oneline", self.oneline),
            ("--format", self.format.is_some()),
            ("--pretty", self.pretty.is_some()),
            ("--date", self.date.is_some()),
            ("--abbrev-commit", self.abbrev_commit),
            ("--expand-tabs", self.expand_tabs.is_some()),
            ("--no-expand-tabs", self.no_expand_tabs),
        ]
        .into_iter()
        .find(|(_, on)| *on)
        .map(|(f, _)| f)
    }

    /// The pretty format; `medium` when none is named. `--format` and `--pretty` win over `--oneline`.
    pub fn pretty(&self) -> Result<Pretty> {
        Ok(
            match (self.format.as_ref().or(self.pretty.as_ref()), self.oneline) {
                (Some(f), _) => Pretty::parse(f)?,
                (None, true) => Pretty::Oneline { abbrev: true },
                (None, false) => Pretty::Medium,
            },
        )
    }

    /// The mailmap flag given, which a pyn server cannot honor.
    pub fn mailmap_given(&self) -> Option<&'static str> {
        [
            ("--use-mailmap", self.use_mailmap),
            ("--no-use-mailmap", self.no_use_mailmap),
        ]
        .into_iter()
        .find(|(_, on)| *on)
        .map(|(f, _)| f)
    }

    /// Whether the person lines are mapped: the last of the flags, else `log.mailmap` (on by default).
    pub fn mapped_headers(&self, configured: bool) -> bool {
        if self.use_mailmap {
            true
        } else if self.no_use_mailmap {
            false
        } else {
            configured
        }
    }

    /// The date style: `--date`, else `configured` (`log.date`), else `default`.
    pub fn style_or(&self, configured: Option<&str>) -> Result<DateMode> {
        let terminal = std::io::stdout().is_terminal();
        // git reads `log.date` while loading config, so a bad value is fatal even under `--date`
        let configured = configured
            .map(|d| DateMode::parse(d, terminal))
            .transpose()?;
        match self.date.as_deref() {
            Some(d) => DateMode::parse(d, terminal),
            None => Ok(configured.unwrap_or_else(|| DateMode::plain(DateStyle::Default))),
        }
    }

    /// The format and date style, or `None` when no option asks for one.
    pub fn requested(&self) -> Result<Option<Rendering>> {
        match self.first_given() {
            Some(_) => self.rendering().map(Some),
            None => Ok(None),
        }
    }

    /// The format and date style, `medium` and `default` when no option names them.
    pub fn rendering(&self) -> Result<Rendering> {
        self.rendering_with(None)
    }

    /// As `rendering`, with `configured` (`log.date`) as the date style when `--date` is not given.
    pub fn rendering_with(&self, configured: Option<&str>) -> Result<Rendering> {
        let mut pretty = self.pretty()?;
        if self.oneline
            && let Pretty::Oneline { abbrev } = &mut pretty
        {
            *abbrev = true;
        }
        let tabs = match (self.expand_tabs, self.no_expand_tabs) {
            (_, true) => Some(0),
            (n, false) => n,
        };
        Ok(Rendering {
            pretty,
            style: self.style_or(configured)?,
            tabs,
            abbrev_commit: self.abbrev_commit,
        })
    }
}

/// A chosen format and date style.
pub struct Rendering {
    pub pretty: Pretty,
    pub style: DateMode,
    /// The tab width asked for; `None` leaves the format's default.
    pub tabs: Option<usize>,
    pub abbrev_commit: bool,
}

impl Rendering {
    /// The tab width that applies: 8 where the format indents the message by four spaces.
    pub fn tab_width(&self) -> usize {
        self.tabs.unwrap_or(match self.pretty {
            Pretty::Medium | Pretty::Full | Pretty::Fuller => 8,
            _ => 0,
        })
    }
}

/// The name to show for an account: its current name, with the one it was written under when they differ.
pub fn shown_name(written: &str, current: Option<&str>) -> String {
    match current {
        Some(now) if now != written => format!("{now} (written as {written})"),
        _ => written.to_string(),
    }
}

/// ` (verified)` or ` (unverified)` after a signed commit's id in a table; empty for an unsigned one.
pub fn signed_mark(v: Option<&api::SignatureVerification>) -> &'static str {
    match v.map(|v| v.state) {
        Some(api::VerificationState::Verified) => " (verified)",
        Some(api::VerificationState::Unverified) => " (unverified)",
        _ => "",
    }
}

/// The `Signature:` line `show --show-signature` prints on a pyn server; `None` for an unsigned commit.
pub fn signature_line(v: Option<&api::SignatureVerification>) -> Option<String> {
    let v = v?;
    let key = v
        .key_fingerprint
        .as_deref()
        .map(|k| format!(" with key {k}"))
        .unwrap_or_default();
    match v.state {
        api::VerificationState::Unsigned => None,
        api::VerificationState::Verified => Some(format!(
            "Signature: verified, signed by {}{key}",
            v.signer.as_deref().unwrap_or("?")
        )),
        api::VerificationState::Unverified => {
            let why = match v.reason {
                Some(api::UnverifiedReason::UnsupportedFormat) => {
                    "unsupported signature format or algorithm"
                }
                Some(api::UnverifiedReason::BadSignature) => "the signature does not match",
                Some(api::UnverifiedReason::UnknownKey) => {
                    "the key is not registered to an account"
                }
                Some(api::UnverifiedReason::EmailMismatch) => {
                    "the committer email is not a verified address of the key's account"
                }
                None => "unknown reason",
            };
            Some(format!("Signature: unverified ({why}){key}"))
        }
    }
}

/// An audit entry's actor, with the administrator who acted as it in an access session.
pub fn actor_with_admin(e: &api::AuditEntry) -> String {
    actor_as(
        &e.actor,
        e.actor_current.as_deref(),
        e.acting_admin.as_deref(),
    )
}

/// An actor's shown name, with the administrator who acted as it.
pub fn actor_as(actor: &str, current: Option<&str>, admin: Option<&str>) -> String {
    let who = shown_name(actor, current);
    match admin {
        Some(admin) => format!("{who} (as administrator {admin})"),
        None => who,
    }
}

fn person(p: &api::Person, time: i64) -> Signature {
    Signature {
        name: p.name.clone().into_bytes(),
        email: p.email.clone().into_bytes(),
        time,
        offset_minutes: p.offset_minutes,
    }
}

/// A server home's commit as the renderer's view of it, with its id.
pub fn from_api(c: &api::Commit) -> Result<(ObjectId, Commit)> {
    let ids = |hex: &str| ObjectId::parse(hex).map_err(anyhow::Error::from);
    let mut view = Commit {
        tree: ids(&c.tree)?,
        parents: c.parents.iter().map(|p| ids(p)).collect::<Result<_>>()?,
        author: person(&c.author, c.authored_at.unwrap_or(c.created_at).timestamp()),
        committer: person(&c.committer, c.created_at.timestamp()),
        extra_headers: Vec::new(),
        message: c.message.clone().into_bytes(),
    };
    view.author.name = shown_name(&c.author.name, c.author_current.as_deref()).into_bytes();
    Ok((ids(&c.id)?, view))
}

/// A server home's commit as `r` prints it, with its terminator; no ref names are known there.
pub fn render_api(r: &Rendering, c: &api::Commit) -> Result<String> {
    let (id, view) = from_api(c)?;
    let none = Decorations::new();
    let ctx = Context {
        style: r.style.clone(),
        now: chrono::Utc::now().timestamp(),
        decorations: &none,
        commit_color: None,
        tabs: r.tab_width(),
        abbrev_commit: r.abbrev_commit,
        mailmap: None,
        map_headers: false,
        abbreviations: &IdFormat::Server,
    };
    Ok(format!(
        "{}{}",
        render(&r.pretty, &ctx, &id, &view),
        r.pretty.terminator()
    ))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DateStyle {
    Default,
    Iso,
    IsoStrict,
    Rfc,
    Short,
    Relative,
    Unix,
    Raw,
}

impl DateStyle {
    pub fn format(self, who: &Signature, now: i64) -> String {
        let (secs, off) = (who.time, who.offset_minutes);
        match self {
            Self::Default => time::git_date(secs, off),
            Self::Iso => at(secs, off).format("%Y-%m-%d %H:%M:%S %z").to_string(),
            Self::IsoStrict if off == 0 => at(secs, off).format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            Self::IsoStrict => at(secs, off).format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            Self::Rfc => at(secs, off)
                .format("%a, %-d %b %Y %H:%M:%S %z")
                .to_string(),
            Self::Short => at(secs, off).format("%Y-%m-%d").to_string(),
            Self::Relative => relative(now.saturating_sub(secs)),
            Self::Unix => secs.to_string(),
            Self::Raw => format!("{secs} {}", at(secs, off).format("%z")),
        }
    }
}

fn at(secs: i64, offset_minutes: i32) -> DateTime<FixedOffset> {
    let zone = offset_minutes
        .checked_mul(60)
        .and_then(FixedOffset::east_opt)
        .unwrap_or_else(|| Utc.fix());
    DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .with_timezone(&zone)
}

fn plural(n: i64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `n units ago` with git's rounding thresholds.
pub fn relative(diff: i64) -> String {
    if diff < 0 {
        return "in the future".into();
    }
    if diff < 90 {
        return format!("{} ago", plural(diff, "second", "seconds"));
    }
    let minutes = diff.saturating_add(30) / 60;
    if minutes < 90 {
        return format!("{} ago", plural(minutes, "minute", "minutes"));
    }
    let hours = (minutes + 30) / 60;
    if hours < 36 {
        return format!("{} ago", plural(hours, "hour", "hours"));
    }
    let days = (hours + 12) / 24;
    if days < 14 {
        return format!("{} ago", plural(days, "day", "days"));
    }
    if days < 70 {
        return format!("{} ago", plural((days + 3) / 7, "week", "weeks"));
    }
    if days < 365 {
        return format!("{} ago", plural((days + 15) / 30, "month", "months"));
    }
    if days < 1825 {
        let months = (days * 12 * 2 + 365) / (365 * 2);
        let (years, rest) = (months / 12, months % 12);
        if rest > 0 {
            return format!(
                "{}, {} ago",
                plural(years, "year", "years"),
                plural(rest, "month", "months")
            );
        }
        return format!("{} ago", plural(years, "year", "years"));
    }
    format!("{} ago", plural((days + 183) / 365, "year", "years"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pretty {
    /// `--oneline` abbreviates the id, `--pretty=oneline` does not.
    Oneline {
        abbrev: bool,
    },
    Short,
    Medium,
    Full,
    Fuller,
    Raw,
    /// `terminated` is `tformat:` (and a bare template): a newline after each commit, not between them.
    User {
        template: String,
        terminated: bool,
    },
}

impl Pretty {
    pub fn parse(spec: &str) -> Result<Self> {
        if let Some(t) = spec.strip_prefix("tformat:") {
            return Ok(Self::user(t, true));
        }
        if let Some(t) = spec.strip_prefix("format:") {
            return Ok(Self::user(t, false));
        }
        Ok(match spec {
            "" => Self::user("", true),
            "oneline" => Self::Oneline { abbrev: false },
            "short" => Self::Short,
            "medium" => Self::Medium,
            "full" => Self::Full,
            "fuller" => Self::Fuller,
            "raw" => Self::Raw,
            t if t.contains('%') => Self::user(t, true),
            _ => bail!("invalid --pretty format: {spec}"),
        })
    }

    fn user(template: &str, terminated: bool) -> Self {
        Self::User {
            template: template.to_string(),
            terminated,
        }
    }

    /// Whether the entries are lines of their own with no blank line between them.
    pub fn terminated(&self) -> bool {
        matches!(
            self,
            Self::Oneline { .. }
                | Self::User {
                    terminated: true,
                    ..
                }
        )
    }

    /// What follows each entry's text: a newline for the line formats.
    pub fn terminator(&self) -> &'static str {
        match self {
            Self::Oneline { .. } => "\n",
            Self::User {
                template,
                terminated: true,
            } if !template.is_empty() => "\n",
            _ => "",
        }
    }

    /// Whether a diff is set off from the entry by a blank line.
    pub fn blank_before_diff(&self) -> bool {
        match self {
            Self::Oneline { .. } => false,
            Self::User { template, .. } => !template.is_empty(),
            _ => true,
        }
    }

    /// `--format=` with nothing in it: git prints no separator for a diff after it.
    pub fn empty_format(&self) -> bool {
        matches!(self, Self::User { template, .. } if template.is_empty())
    }

    pub fn uses_decorations(&self) -> bool {
        matches!(self, Self::User { template, .. } if template.contains("%d") || template.contains("%D"))
    }
}

/// Ref names by the commit they point at, in the order `%d` prints them.
pub type Decorations = HashMap<ObjectId, Vec<String>>;

pub struct Context<'a> {
    pub style: DateMode,
    pub now: i64,
    pub decorations: &'a Decorations,
    /// The escape sequence that paints a commit id, when output is colored.
    pub commit_color: Option<&'a str>,
    /// Tab width for the message; 0 keeps tabs.
    pub tabs: usize,
    pub abbrev_commit: bool,
    /// What `%aN`, `%aE`, `%aL` and the committer forms read; the unmapped names without one.
    pub mailmap: Option<&'a Mailmap>,
    /// Whether the `Author:` and `Commit:` lines print mapped identities.
    pub map_headers: bool,
    pub abbreviations: &'a IdFormat,
}

impl Context<'_> {
    /// `text` in the commit-line color, when output is colored.
    pub fn paint(&self, text: &str) -> String {
        match self.commit_color {
            Some(color) => format!("{color}{text}{}", crate::diff_color::RESET),
            None => text.to_string(),
        }
    }

    fn short(&self, id: &ObjectId) -> String {
        short(self.abbreviations, id)
    }
}

/// The id form every git-home rendering shares; the server's is `IdFormat::Server`.
pub(crate) fn short(abbreviations: &IdFormat, id: &ObjectId) -> String {
    abbreviations.short(id)
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn ident(who: &Signature) -> String {
    format!("{} <{}>", lossy(&who.name), lossy(&who.email))
}

fn person_line(ctx: &Context<'_>, who: &Signature) -> String {
    match ctx.mailmap.filter(|_| ctx.map_headers) {
        Some(map) => {
            let (name, email) = map.map(&who.name, &who.email);
            format!("{} <{}>", lossy(&name), lossy(&email))
        }
        None => ident(who),
    }
}

/// What git's blank-line rule strips: not Unicode whitespace.
const GIT_BLANK: [char; 4] = [' ', '\t', '\n', '\r'];

fn is_blank(line: &str) -> bool {
    line.trim_matches(GIT_BLANK).is_empty()
}

fn skip_blank_lines(text: &str) -> &str {
    let mut rest = text;
    while let Some((line, tail)) = rest.split_once('\n') {
        if !is_blank(line) {
            break;
        }
        rest = tail;
    }
    if is_blank(rest) { "" } else { rest }
}

/// The first paragraph joined on single spaces, and the text after the blank lines that follow it.
pub(crate) fn subject_and_body(message: &str) -> (String, &str) {
    let mut rest = skip_blank_lines(message);
    let mut subject = String::new();
    while !rest.is_empty() {
        let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
        if is_blank(line) {
            break;
        }
        if !subject.is_empty() {
            subject.push(' ');
        }
        subject.push_str(line.trim_end_matches(GIT_BLANK));
        rest = tail;
    }
    (subject, skip_blank_lines(rest))
}

/// An audit detail on one line: a multi-line commit message in it shrinks to its subject, keeping the `(push)` mark.
pub(crate) fn audit_detail_line(detail: &str) -> String {
    if !detail.contains('\n') {
        return detail.to_string();
    }
    let mut line = subject_and_body(detail).0;
    if detail.ends_with(" (push)") && !line.ends_with(" (push)") {
        line.push_str(" (push)");
    }
    line
}

/// An audit entry's detail on one line, with the times it names in local time (`expires_at` reads `expires ...`).
pub(crate) fn audit_detail(e: &api::AuditEntry) -> String {
    detail_with_times(&e.detail, &e.times)
}

/// Like `audit_detail`, from the detail and times alone.
pub(crate) fn detail_with_times(
    detail: &str,
    times: &std::collections::BTreeMap<String, chrono::DateTime<chrono::Utc>>,
) -> String {
    let mut line = time::localize(&audit_detail_line(detail));
    for (name, at) in times {
        let label = name.strip_suffix("_at").unwrap_or(name).replace('_', " ");
        let sep = if line.is_empty() { "" } else { "; " };
        line.push_str(&format!("{sep}{label} {}", time::local(*at)));
    }
    line
}

/// The message indented by four spaces, as `medium` prints it; `first_paragraph` stops at the first blank line.
fn expand_tabs(line: &str, width: usize) -> String {
    if width == 0 || !line.contains('\t') {
        return line.to_string();
    }
    let mut out = String::new();
    let mut column = 0;
    for ch in line.chars() {
        if ch == '\t' {
            let fill = width - column % width;
            out.push_str(&" ".repeat(fill));
            column += fill;
        } else {
            out.push(ch);
            column += 1;
        }
    }
    out
}

fn indented(message: &[u8], first_paragraph: bool, tabs: usize) -> String {
    let text = lossy(message);
    let mut lines: Vec<&str> = text.split('\n').collect();
    while lines.last().is_some_and(|l| is_blank(l)) {
        lines.pop();
    }
    let skip = lines.iter().take_while(|l| is_blank(l)).count();
    let mut out = String::new();
    for line in lines.iter().skip(skip) {
        if first_paragraph && is_blank(line) {
            break;
        }
        out.push_str("    ");
        out.push_str(expand_tabs(line.trim_end(), tabs).as_str());
        out.push('\n');
    }
    out
}

fn merge_line(c: &Commit, ctx: &Context<'_>) -> String {
    if c.parents.len() < 2 {
        return String::new();
    }
    let merged: Vec<String> = c.parents.iter().map(|id| ctx.short(id)).collect();
    format!("Merge: {}\n", merged.join(" "))
}

/// One commit as a format prints it, without the separator or terminator between commits.
pub fn render(pretty: &Pretty, ctx: &Context<'_>, id: &ObjectId, c: &Commit) -> String {
    let date = |who: &Signature| ctx.style.format(who, ctx.now);
    let paint = |text: String| match ctx.commit_color {
        Some(color) => format!("{color}{text}{}", crate::diff_color::RESET),
        None => text,
    };
    let shown = if ctx.abbrev_commit {
        ctx.short(id)
    } else {
        id.to_hex()
    };
    let head = format!(
        "{}\n{}",
        paint(format!("commit {shown}")),
        merge_line(c, ctx)
    );
    match pretty {
        Pretty::Oneline { abbrev } => {
            let (subject, _) = subject_and_body(&lossy(&c.message));
            let name = if *abbrev || ctx.abbrev_commit {
                ctx.short(id)
            } else {
                id.to_hex()
            };
            format!("{} {subject}", paint(name))
        }
        Pretty::Short => format!(
            "{head}Author: {}\n\n{}",
            person_line(ctx, &c.author),
            indented(&c.message, true, ctx.tabs)
        ),
        Pretty::Medium => format!(
            "{head}Author: {}\nDate:   {}\n\n{}",
            person_line(ctx, &c.author),
            date(&c.author),
            indented(&c.message, false, ctx.tabs)
        ),
        Pretty::Full => format!(
            "{head}Author: {}\nCommit: {}\n\n{}",
            person_line(ctx, &c.author),
            person_line(ctx, &c.committer),
            indented(&c.message, false, ctx.tabs)
        ),
        Pretty::Fuller => format!(
            "{head}Author:     {}\nAuthorDate: {}\nCommit:     {}\nCommitDate: {}\n\n{}",
            person_line(ctx, &c.author),
            date(&c.author),
            person_line(ctx, &c.committer),
            date(&c.committer),
            indented(&c.message, false, ctx.tabs)
        ),
        Pretty::Raw => {
            let mut out = format!("{}\ntree {}\n", paint(format!("commit {shown}")), c.tree);
            for p in &c.parents {
                out.push_str(&format!("parent {p}\n"));
            }
            let raw = |who: &Signature| {
                format!(
                    "{} {} {}",
                    ident(who),
                    who.time,
                    at(who.time, who.offset_minutes).format("%z")
                )
            };
            out.push_str(&format!(
                "author {}\ncommitter {}\n\n{}",
                raw(&c.author),
                raw(&c.committer),
                indented(&c.message, false, ctx.tabs)
            ));
            out
        }
        Pretty::User { template, .. } => expand(template, ctx, id, c),
    }
}

fn expand(template: &str, ctx: &Context<'_>, id: &ObjectId, c: &Commit) -> String {
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if ch != '%' {
            out.push(ch);
            i += 1;
            continue;
        }
        match placeholder(chars.get(i + 1..).unwrap_or_default(), ctx, id, c) {
            Some((text, used)) => {
                out.push_str(&text);
                i += 1 + used;
            }
            None => {
                out.push('%');
                i += 1;
            }
        }
    }
    out
}

/// The expansion of the placeholder at the start of `rest` and how many characters it used.
fn placeholder(
    rest: &[char],
    ctx: &Context<'_>,
    id: &ObjectId,
    c: &Commit,
) -> Option<(String, usize)> {
    let message = lossy(&c.message);
    let names = ctx.decorations.get(id);
    let one = |text: String| Some((text, 1));
    match *rest.first()? {
        '%' => one("%".into()),
        'n' => one("\n".into()),
        'H' => one(id.to_hex()),
        'h' => one(ctx.short(id)),
        'T' => one(c.tree.to_hex()),
        't' => one(ctx.short(&c.tree)),
        'P' => one(join(c.parents.iter().map(ObjectId::to_hex))),
        'p' => one(join(c.parents.iter().map(|id| ctx.short(id)))),
        's' => one(subject_and_body(&message).0),
        'b' => one(subject_and_body(&message).1.to_string()),
        'B' => one(message),
        'd' => one(names.map_or(String::new(), |n| format!(" ({})", n.join(", ")))),
        'D' => one(names.map_or(String::new(), |n| n.join(", "))),
        which @ ('a' | 'c') => {
            let who = if which == 'a' {
                &c.author
            } else {
                &c.committer
            };
            let (name, email) = match ctx.mailmap {
                Some(map) if matches!(rest.get(1), Some('N' | 'E' | 'L')) => {
                    map.map(&who.name, &who.email)
                }
                _ => (who.name.clone(), who.email.clone()),
            };
            let local = |email: &[u8]| lossy(email.split(|b| *b == b'@').next().unwrap_or(email));
            let text = match *rest.get(1)? {
                'n' | 'N' => lossy(&name),
                'e' | 'E' => lossy(&email),
                'l' | 'L' => local(&email),
                'd' => ctx.style.format(who, ctx.now),
                'D' => DateStyle::Rfc.format(who, ctx.now),
                'i' => DateStyle::Iso.format(who, ctx.now),
                'I' => DateStyle::IsoStrict.format(who, ctx.now),
                's' => DateStyle::Short.format(who, ctx.now),
                't' => DateStyle::Unix.format(who, ctx.now),
                'r' => DateStyle::Relative.format(who, ctx.now),
                _ => return None,
            };
            Some((text, 2))
        }
        'g' if matches!(rest.get(1), Some('d' | 'D' | 's' | 'n' | 'N' | 'e' | 'E')) => {
            Some((String::new(), 2))
        }
        _ => None,
    }
}

fn join(items: impl Iterator<Item = String>) -> String {
    items.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_git_blanks_end_a_paragraph() {
        assert_eq!(subject_and_body("見出し\u{3000}\n").0, "見出し\u{3000}");
        assert_eq!(subject_and_body("a\n\u{a0}\nb").0, "a \u{a0} b");
        assert_eq!(subject_and_body("a\n\x0c\nb").0, "a \x0c b");
    }

    #[test]
    fn extreme_commit_times_format_without_overflow() {
        assert_eq!(relative(i64::MAX), "292471208678 years ago");
        let who = |time| Signature {
            name: b"a".to_vec(),
            email: b"a@b".to_vec(),
            time,
            offset_minutes: 0,
        };
        assert_eq!(
            DateStyle::Relative.format(&who(i64::MIN), 0),
            "292471208678 years ago"
        );
        assert_eq!(
            DateStyle::Relative.format(&who(i64::MAX), -1),
            "in the future"
        );
    }

    #[test]
    fn a_signed_commit_is_marked_and_explained() {
        let v = |state, reason, signer: Option<&str>| api::SignatureVerification {
            state,
            reason,
            key_fingerprint: Some("SHA256:abc".into()),
            signer: signer.map(str::to_string),
        };
        let verified = v(api::VerificationState::Verified, None, Some("alice"));
        let unknown = v(
            api::VerificationState::Unverified,
            Some(api::UnverifiedReason::UnknownKey),
            None,
        );
        let unsigned = v(api::VerificationState::Unsigned, None, None);
        assert_eq!(signed_mark(Some(&verified)), " (verified)");
        assert_eq!(signed_mark(Some(&unknown)), " (unverified)");
        assert_eq!(signed_mark(Some(&unsigned)), "");
        assert_eq!(signed_mark(None), "");
        assert_eq!(
            signature_line(Some(&verified)).as_deref(),
            Some("Signature: verified, signed by alice with key SHA256:abc")
        );
        assert_eq!(
            signature_line(Some(&unknown)).as_deref(),
            Some(
                "Signature: unverified (the key is not registered to an account) with key SHA256:abc"
            )
        );
        assert_eq!(signature_line(Some(&unsigned)), None);
    }

    #[test]
    fn an_audit_actor_names_the_acting_administrator() {
        let mut e = api::AuditEntry {
            id: 1,
            at: chrono::DateTime::UNIX_EPOCH,
            actor: "alice".into(),
            actor_current: None,
            actor_public: None,
            acting_admin: None,
            action: "checkout".into(),
            path: None,
            detail: String::new(),
            times: Default::default(),
            hash: String::new(),
            previous: None,
            request_id: None,
            operation_id: None,
        };
        assert_eq!(actor_with_admin(&e), "alice");
        e.acting_admin = Some("root".into());
        assert_eq!(actor_with_admin(&e), "alice (as administrator root)");
    }

    #[test]
    fn relative_dates_round_like_git() {
        assert_eq!(relative(1), "1 second ago");
        assert_eq!(relative(89), "89 seconds ago");
        assert_eq!(relative(90), "2 minutes ago");
        assert_eq!(relative(3 * 3600), "3 hours ago");
        assert_eq!(relative(5 * 86_400), "5 days ago");
        assert_eq!(relative(21 * 86_400), "3 weeks ago");
        assert_eq!(relative(100 * 86_400), "3 months ago");
        assert_eq!(relative(400 * 86_400), "1 year, 1 month ago");
        assert_eq!(relative(730 * 86_400), "2 years ago");
        assert_eq!(relative(3650 * 86_400), "10 years ago");
        assert_eq!(relative(-5), "in the future");
    }

    #[test]
    fn pretty_names_and_templates_parse() {
        assert_eq!(
            Pretty::parse("oneline").unwrap(),
            Pretty::Oneline { abbrev: false }
        );
        assert!(Pretty::parse("%h").unwrap().terminated());
        assert!(!Pretty::parse("format:%h").unwrap().terminated());
        assert!(Pretty::parse("nonsense").is_err());
    }

    #[test]
    fn subject_joins_the_first_paragraph_and_body_follows_it() {
        let (s, b) = subject_and_body("\none\ntwo  \n\n\nbody\nmore\n");
        assert_eq!((s.as_str(), b), ("one two", "body\nmore\n"));
        assert_eq!(subject_and_body("only\n"), ("only".to_string(), ""));
    }

    #[test]
    fn a_renamed_author_shows_the_current_name_and_the_written_one() {
        assert_eq!(shown_name("alice", None), "alice");
        assert_eq!(shown_name("alice", Some("alice")), "alice");
        assert_eq!(
            shown_name("alice", Some("alicia")),
            "alicia (written as alice)"
        );
    }

    #[test]
    fn an_audit_detail_shows_its_named_times() {
        let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut e = api::AuditEntry {
            id: 1,
            at,
            actor: "alice".into(),
            actor_current: None,
            actor_public: None,
            acting_admin: None,
            action: "checkout".into(),
            path: None,
            detail: "locked".into(),
            times: [("expires_at".to_string(), at)].into(),
            hash: String::new(),
            previous: None,
            request_id: None,
            operation_id: None,
        };
        assert_eq!(
            audit_detail(&e),
            format!("locked; expires {}", time::local(at))
        );
        e.detail.clear();
        e.times = [("written_at".to_string(), at)].into();
        assert_eq!(audit_detail(&e), format!("written {}", time::local(at)));
    }

    #[test]
    fn audit_detail_shrinks_to_the_subject() {
        let long = "r1: Subject\n\nBody one\nBody two\n (push)";
        assert_eq!(audit_detail_line(long), "r1: Subject (push)");
        assert_eq!(audit_detail_line("r1: Subject\nmore"), "r1: Subject more");
        assert_eq!(
            audit_detail_line("r2: one line (push)"),
            "r2: one line (push)"
        );
    }

    #[test]
    fn message_indents_and_stops_at_a_paragraph_for_short() {
        let m = b"a\n\nb  \n\n";
        assert_eq!(indented(m, false, 0), "    a\n    \n    b\n");
        assert_eq!(indented(m, true, 0), "    a\n");
        assert_eq!(
            indented(b"a\n\tb\nxy\tz\n", false, 8),
            "    a\n            b\n    xy      z\n"
        );
    }

    #[test]
    fn date_styles_follow_git() {
        let who = Signature {
            name: b"n".to_vec(),
            email: b"e".to_vec(),
            time: 1_700_000_000,
            offset_minutes: 60,
        };
        let f = |s: DateStyle| s.format(&who, 0);
        assert_eq!(f(DateStyle::Iso), "2023-11-14 23:13:20 +0100");
        assert_eq!(f(DateStyle::IsoStrict), "2023-11-14T23:13:20+01:00");
        let utc = Signature {
            offset_minutes: 0,
            ..who.clone()
        };
        assert_eq!(DateStyle::IsoStrict.format(&utc, 0), "2023-11-14T22:13:20Z");
        assert_eq!(f(DateStyle::Rfc), "Tue, 14 Nov 2023 23:13:20 +0100");
        assert_eq!(f(DateStyle::Short), "2023-11-14");
        assert_eq!(f(DateStyle::Unix), "1700000000");
        assert_eq!(f(DateStyle::Raw), "1700000000 +0100");
    }
}
