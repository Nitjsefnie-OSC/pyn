//! `pyn merge` on a pyn server (docs/concepts/merging.md): the merge in progress, its conflicts and its completion.
//!
//! The server is stateless between a preview and the write, so a merge in progress is only this workspace's record,
//! `.pyn/local_only/state/merge.toml`. Nothing is sent until `pyn commit` completes the merge with the resolutions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::transport::Method;
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clap::{Arg, ArgGroup, Args};
use pyn_merge::{Outcome, merge_text, render_markers};
use pyn_proto as api;
use serde::{Deserialize, Serialize};

use crate::autostash;
use crate::backend::Backend;
use crate::branch;
use crate::client::Api;
use crate::incoming::{self, Seen};
use crate::local_store::LocalStore;
use crate::localfile;
use crate::lock_view::LockView;
use crate::snapshot::short;
use crate::spelling::Names;
use crate::staging::{self, Index};
use crate::stranded;
use crate::sync::{self, mode_name};
use crate::time;
use crate::workspace::{FileState, Workspace, hash_of, set_read_only};

pub(crate) const STATE_VERSION: u32 = 1;

/// One `-m` text or `-F` file of a merge message.
#[derive(Debug, Clone)]
pub enum MessagePart {
    Text(String),
    File(String),
}

/// The actions on a merge in progress.
const IN_PROGRESS: [&str; 3] = ["abort", "continue_merge", "quit"];

/// As in git, an action on the merge in progress takes no other option or argument.
fn actions_stand_alone(arg: Arg) -> Arg {
    if IN_PROGRESS.contains(&arg.get_id().as_str()) {
        arg
    } else {
        arg.conflicts_with("control")
    }
}

/// Merge a branch (or commit) into the workspace's branch.
#[derive(Debug, Args, Default)]
#[command(group(ArgGroup::new("control").args(IN_PROGRESS)), mut_args(actions_stand_alone))]
pub struct MergeArgs {
    /// The branch, or commit, to merge into the current branch.
    pub(crate) source: Option<String>,
    /// More branches or commits merged together with the first, as one octopus merge (a git repository only).
    #[arg(requires = "source")]
    pub(crate) more_sources: Vec<String>,
    /// The merge commit's message; repeat for more paragraphs.
    #[arg(short = 'm', long = "message")]
    pub(crate) message: Vec<String>,
    /// Forget the `-m` and `-F` text given so far; with some given, the message is then empty and the merge stops.
    #[arg(long)]
    pub(crate) no_message: bool,
    /// A `-m` or `-F` came before a `--no-message`, so the message is empty rather than the default.
    #[arg(skip)]
    pub(crate) message_emptied: bool,
    /// Make a merge commit even when the branch could fast-forward.
    #[arg(long, overrides_with_all = ["ff_only", "ff"])]
    pub(crate) no_ff: bool,
    /// Refuse to merge unless the branch can fast-forward.
    #[arg(long, overrides_with_all = ["no_ff", "ff"])]
    pub(crate) ff_only: bool,
    /// Fast-forward when possible, whatever `merge.ff` says (a git repository only).
    #[arg(long, overrides_with_all = ["no_ff", "ff_only"])]
    pub(crate) ff: bool,
    /// Perform the merge but stop before committing it.
    #[arg(long, overrides_with = "commit")]
    pub(crate) no_commit: bool,
    /// Commit the merge (the default; a git repository only).
    #[arg(long, overrides_with = "no_commit")]
    pub(crate) commit: bool,
    /// Put the merged changes in the index and work tree without a commit or a merge record (a git repository only).
    #[arg(long, overrides_with = "no_squash")]
    pub(crate) squash: bool,
    /// Make the usual merge (the default).
    #[arg(long, overrides_with = "squash")]
    pub(crate) no_squash: bool,
    /// Give up a merge in progress and put the files back.
    #[arg(long)]
    pub(crate) abort: bool,
    /// Conclude a merge in progress, as `pyn commit` does.
    #[arg(long = "continue")]
    pub(crate) continue_merge: bool,
    /// Show what would merge and what would conflict, and change nothing (a pyn server only).
    #[arg(long)]
    pub(crate) preview: bool,
    /// Print the diffstat after the merge (git's default; `merge.stat` turns it off).
    #[arg(long, alias = "summary", overrides_with = "no_stat")]
    pub(crate) stat: bool,
    /// Print no diffstat after the merge.
    #[arg(short = 'n', long, alias = "no-summary", overrides_with = "stat")]
    pub(crate) no_stat: bool,
    /// The merge strategy (a git repository only): ort, recursive, resolve, octopus, ours or subtree.
    #[arg(short = 's', long = "strategy", value_name = "STRATEGY")]
    pub(crate) strategy: Vec<String>,
    /// Accepted; git keeps the strategies named before it (a git repository only).
    #[arg(long)]
    pub(crate) no_strategy: bool,
    /// An option for the strategy, such as `ours` or `theirs` (a git repository only).
    #[arg(
        short = 'X',
        long = "strategy-option",
        value_name = "OPTION",
        overrides_with = "no_strategy_option"
    )]
    pub(crate) strategy_option: Vec<String>,
    /// Forget the strategy options given so far (a git repository only).
    #[arg(long, overrides_with = "strategy_option")]
    pub(crate) no_strategy_option: bool,
    /// Edit the merge message in the editor (a git repository only); the default for an interactive merge without `-m`.
    #[arg(short = 'e', long, overrides_with = "no_edit")]
    pub(crate) edit: bool,
    /// Accept the merge message without opening the editor.
    #[arg(long, overrides_with = "edit")]
    pub(crate) no_edit: bool,
    /// The message was generated by `pull`, so it does not count as `-m` for the editor default.
    #[arg(skip)]
    pub(crate) generated_message: bool,
    /// The shortlog heading a pull chose, as `'main' of <url>`.
    #[arg(skip)]
    pub(crate) log_label: Option<String>,
    /// The shortlog heading of each head of a pull of several refs, in order.
    #[arg(skip)]
    pub(crate) log_labels: Vec<Option<String>>,
    /// Skip the `pre-merge-commit` and `commit-msg` hooks (a git repository only).
    #[arg(long, overrides_with = "verify")]
    pub(crate) no_verify: bool,
    /// Run those hooks (the default).
    #[arg(long, overrides_with = "no_verify")]
    pub(crate) verify: bool,
    #[command(flatten)]
    pub(crate) sign: crate::git_home::SignFlag,
    /// Add a `Signed-off-by` trailer to the merge commit (a git repository only).
    #[arg(long, overrides_with = "no_signoff")]
    pub(crate) signoff: bool,
    /// Add no trailer (the default).
    #[arg(long, overrides_with = "signoff")]
    pub(crate) no_signoff: bool,
    /// Add at most `<n>` shortlog entries of the merged commits to the message (a git repository only).
    #[arg(long, value_name = "N", num_args = 0..=1, require_equals = true, default_missing_value = "", overrides_with = "no_log")]
    pub(crate) log: Option<String>,
    /// Add no shortlog.
    #[arg(long, overrides_with = "log")]
    pub(crate) no_log: bool,
    /// Read the merge message from a file; repeatable, ordered with `-m` (a git repository only).
    #[arg(short = 'F', long, value_name = "FILE")]
    pub(crate) file: Vec<String>,
    /// `-m` and `-F` in command-line order; empty when the arguments did not come from the command line.
    #[arg(skip)]
    pub(crate) message_parts: Vec<MessagePart>,
    /// How the message is cleaned up: strip, whitespace, verbatim, scissors or default (a git repository only).
    #[arg(long, value_name = "MODE", overrides_with = "no_cleanup")]
    pub(crate) cleanup: Option<String>,
    /// Use the default cleanup again (a git repository only).
    #[arg(long, overrides_with = "cleanup")]
    pub(crate) no_cleanup: bool,
    /// Accepted; pyn has no rerere, so nothing is staged for it (a git repository only).
    #[arg(long, overrides_with = "no_rerere_autoupdate")]
    pub(crate) rerere_autoupdate: bool,
    /// Do not stage rerere resolutions (the default).
    #[arg(long, overrides_with = "rerere_autoupdate")]
    pub(crate) no_rerere_autoupdate: bool,
    /// Let a fast-forward overwrite an ignored file in its way (the default).
    #[arg(long, overrides_with = "no_overwrite_ignore")]
    pub(crate) overwrite_ignore: bool,
    /// Refuse a fast-forward that would overwrite an ignored file.
    #[arg(long, overrides_with = "overwrite_ignore")]
    pub(crate) no_overwrite_ignore: bool,
    /// Name the branch merged into in the message instead of the real one (a git repository only).
    #[arg(long, value_name = "NAME", overrides_with = "no_into_name")]
    pub(crate) into_name: Option<String>,
    /// Name the real branch again (a git repository only).
    #[arg(long, overrides_with = "into_name")]
    pub(crate) no_into_name: bool,
    /// Merge histories that share no commit (a git repository only).
    #[arg(long, overrides_with = "no_allow_unrelated_histories")]
    pub(crate) allow_unrelated_histories: bool,
    /// Refuse unrelated histories (the default).
    #[arg(long, overrides_with = "allow_unrelated_histories")]
    pub(crate) no_allow_unrelated_histories: bool,
    /// Stash local changes before the merge and apply them after (a git repository only).
    #[arg(long, overrides_with = "no_autostash")]
    pub(crate) autostash: bool,
    /// Do not stash (the default, unless `merge.autoStash` says so).
    #[arg(long, overrides_with = "autostash")]
    pub(crate) no_autostash: bool,
    /// Require a valid signature on the merged commit (a git repository only).
    #[arg(long, overrides_with = "no_verify_signatures")]
    pub(crate) verify_signatures: bool,
    /// Do not check signatures (the default, unless `merge.verifySignatures` says so).
    #[arg(long, overrides_with = "verify_signatures")]
    pub(crate) no_verify_signatures: bool,
    /// Forget a merge in progress without touching the index or work tree (a git repository only).
    #[arg(long)]
    pub(crate) quit: bool,
    /// Print fewer messages (a git repository only).
    #[arg(short = 'q', long, overrides_with = "verbose")]
    pub(crate) quiet: bool,
    /// Print more messages; accepted, there are none more (a git repository only).
    #[arg(short = 'v', long, overrides_with = "quiet")]
    pub(crate) verbose: bool,
    /// Accepted for compatibility; pyn prints no progress meter.
    #[arg(long, overrides_with = "no_progress")]
    pub(crate) progress: bool,
    /// Accepted for compatibility.
    #[arg(long, overrides_with = "progress")]
    pub(crate) no_progress: bool,
}

impl MergeArgs {
    /// Records `-m` and `-F` in the order they were given.
    pub(crate) fn order_message_parts(&mut self, matches: &clap::ArgMatches) {
        let mut parts: Vec<(usize, MessagePart)> = Vec::new();
        for (id, make) in [
            ("message", MessagePart::Text as fn(String) -> MessagePart),
            ("file", MessagePart::File),
        ] {
            let (Some(indices), Some(values)) =
                (matches.indices_of(id), matches.get_many::<String>(id))
            else {
                continue;
            };
            parts.extend(indices.zip(values).map(|(i, v)| (i, make(v.clone()))));
        }
        parts.sort_by_key(|(i, _)| *i);
        if matches.get_flag("no_message")
            && let Some(cut) = matches.indices_of("no_message").and_then(Iterator::max)
        {
            self.message_emptied = parts.iter().any(|(i, _)| *i < cut);
            parts.retain(|(i, _)| *i > cut);
            self.message.clear();
            self.file.clear();
            for (_, part) in &parts {
                match part {
                    MessagePart::Text(t) => self.message.push(t.clone()),
                    MessagePart::File(f) => self.file.push(f.clone()),
                }
            }
        }
        self.message_parts = parts.into_iter().map(|(_, p)| p).collect();
    }

    /// The first option only a git repository takes, for the refusal on a pyn server.
    fn git_only(&self) -> Option<&'static str> {
        [
            ("--ff", self.ff),
            ("--commit", self.commit),
            ("--signoff", self.signoff),
            ("--no-signoff", self.no_signoff),
            ("--log", self.log.is_some()),
            ("--no-log", self.no_log),
            ("--file", !self.file.is_empty()),
            ("--cleanup", self.cleanup.is_some()),
            ("--no-cleanup", self.no_cleanup),
            ("--no-message", self.no_message),
            ("--no-strategy", self.no_strategy),
            ("--no-strategy-option", self.no_strategy_option),
            ("--rerere-autoupdate", self.rerere_autoupdate),
            ("--no-rerere-autoupdate", self.no_rerere_autoupdate),
            ("--overwrite-ignore", self.overwrite_ignore),
            ("--no-overwrite-ignore", self.no_overwrite_ignore),
            ("--no-into-name", self.no_into_name),
            ("--into-name", self.into_name.is_some()),
            (
                "--allow-unrelated-histories",
                self.allow_unrelated_histories,
            ),
            (
                "--no-allow-unrelated-histories",
                self.no_allow_unrelated_histories,
            ),
            ("--verify-signatures", self.verify_signatures),
            ("--no-verify-signatures", self.no_verify_signatures),
            ("--quit", self.quit),
            ("--quiet", self.quiet),
            ("--verbose", self.verbose),
            ("--progress", self.progress),
            ("--no-progress", self.no_progress),
        ]
        .into_iter()
        .find_map(|(flag, on)| on.then_some(flag))
    }
}

/// One side of a conflicted path, as the workspace needs it to take that side later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SideNote {
    revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    file_mode: api::FileMode,
}

/// A path the merge touches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Touched {
    pub(crate) mode: String,
    /// Why the path is unmerged until it is staged; `None` for a path that merged cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) conflict: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ours: Option<SideNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) theirs: Option<SideNote>,
    /// The branch's revision of an exclusive path, which a lock must be based on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) line_head: Option<u64>,
    /// The merge deletes the path.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) removed: bool,
    /// What a server merge wrote for a path that merged cleanly, to tell a later edit from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) written: Option<Version>,
}

/// The content id and mode of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Version {
    pub(crate) content: String,
    pub(crate) file_mode: api::FileMode,
}

/// The merge in progress.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct MergeState {
    pub(crate) version: u32,
    /// The branch being merged into: the workspace's.
    pub(crate) branch: String,
    /// What the person named, for messages.
    pub(crate) source: String,
    pub(crate) source_commit: String,
    pub(crate) target_commit: String,
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) no_ff: bool,
    pub(crate) paths: BTreeMap<String, Touched>,
    /// A pull that stopped on conflicts in a workspace with local commits, which is concluded without the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) local: Option<crate::local_merge::LocalOp>,
}

pub(crate) fn state_path(ws: &Workspace) -> PathBuf {
    ws.dir.join("local_only").join("state").join("merge.toml")
}

pub(crate) fn load(ws: &Workspace) -> Result<Option<MergeState>> {
    match std::fs::read_to_string(state_path(ws)) {
        Ok(text) => {
            let state: MergeState = toml::from_str(&text).with_context(|| {
                format!(
                    "{} is damaged, so the merge or rebase it records can be neither finished nor given up; the branch \
                     and the files are as it left them: delete it, then commit what you resolved or go back to the last \
                     commit with `pyn reset --hard`",
                    state_path(ws).display()
                )
            })?;
            if state.version > STATE_VERSION {
                bail!("the merge state is newer than this pyn understands");
            }
            Ok(Some(state))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The commit being merged in, while a merge (not a rebase or cherry-pick) is unfinished and the store holds it.
pub(crate) fn merge_parent(
    ws: &Workspace,
    algorithm: pyn_object::Algorithm,
) -> Option<pyn_object::ObjectId> {
    let state = load(ws).ok().flatten()?;
    if state.local.as_ref().is_some_and(|l| !l.merges()) {
        return None;
    }
    pyn_object::ObjectId::from_hex(algorithm, &state.source_commit).ok()
}

/// Whether the record at `path` is of a rebase, during which the branch counts as unmoved.
pub(crate) fn rebasing_at(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<MergeState>(&text).ok())
        .and_then(|state| state.local)
        .is_some_and(|op| op.rebases())
}

pub(crate) fn save(ws: &Workspace, state: &MergeState) -> Result<()> {
    let path = state_path(ws);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::platform::write_whole(&path, toml::to_string_pretty(state)?.as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

/// Makes the merge in progress one of the branch `to` when it is one of `from`, which has that name now.
pub(crate) fn rename_branch(ws: &Workspace, from: &str, to: &str) -> Result<()> {
    match load(ws)? {
        Some(mut state) if state.branch == from => {
            state.branch = to.to_string();
            save(ws, &state)
        }
        _ => Ok(()),
    }
}

pub(crate) fn clear(ws: &Workspace) -> Result<()> {
    match std::fs::remove_file(state_path(ws)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Whether the workspace is in the middle of a merge.
pub fn in_progress(ws: &Workspace) -> bool {
    state_path(ws).exists()
}

/// Whether the merge in progress is a rebase stopped on `edit`, `break` or `exec`, where `pyn commit` makes an ordinary
/// commit.
pub fn is_paused(ws: &Workspace) -> bool {
    load(ws)
        .ok()
        .flatten()
        .and_then(|s| s.local)
        .is_some_and(|l| l.paused())
}

/// Refuses an abort that would drop an edit, staged or not, made after the merge to a file it brought in cleanly. Content
/// in `versions` (the merge's and the one before it) is no edit, and a conflicted file is reset, as in git.
pub(crate) fn refuse_edits_after(
    ws: &Workspace,
    state: &MergeState,
    versions: impl Fn(&str, &Touched) -> Result<Vec<Version>>,
) -> Result<()> {
    let index = Index::load(ws)?;
    let names = Names::of(ws, &ws.load_state()?, &index)?;
    let mut edited = Vec::new();
    for (path, touched) in &state.paths {
        if touched.conflict.is_some() || touched.removed {
            continue;
        }
        let own = versions(path, touched)?;
        let seen = names.seen(ws, path)?;
        let changed = seen.exists() && !own.iter().any(|v| seen.is(v.file_mode, &v.content));
        let staged = index.entries.get(path).is_some_and(|s| {
            !s.deleted
                && !own.iter().any(|v| {
                    v.content == s.hash && !localfile::mode_differs(v.file_mode, s.file_mode)
                })
        });
        if changed || staged {
            edited.push(path.as_str());
        }
    }
    if edited.is_empty() {
        return Ok(());
    }
    bail!(
        "the following files were edited after the merge and the abort would lose the edits:\n\t{}\n\
         conclude the merge with `pyn commit` to keep them, or copy them away and put the merged files back with \
         `pyn restore --staged` and `pyn checkout -- <path>`, then run the abort again; nothing was changed",
        edited.join("\n\t")
    )
}

/// Refuses a command that cannot run while a merge is unfinished.
pub fn refuse_during_merge(ws: &Workspace, what: &str) -> Result<()> {
    if in_progress(ws) {
        if let Some(op) = load(ws)?.and_then(|s| s.local) {
            bail!(
                "you have not concluded your {}, so `pyn {what}` cannot run; {}",
                op.name(),
                op.how_to_end()
            );
        }
        bail!(
            "you have not concluded your merge, so `pyn {what}` cannot run; \
             conclude it with `pyn commit` or give it up with `pyn merge --abort`"
        );
    }
    if autostash::interrupted(ws) {
        bail!("{}", autostash::WAITING);
    }
    Ok(())
}

/// The paths the merge in progress still has unmerged: conflicted and not staged since.
pub fn unmerged(ws: &Workspace) -> Result<BTreeMap<String, String>> {
    let mut out = crate::unmerged::recorded(ws)?;
    let Some(state) = load(ws)? else {
        return Ok(out);
    };
    let index = Index::load(ws)?;
    out.extend(
        state
            .paths
            .into_iter()
            .filter(|(p, t)| t.conflict.is_some() && !index.entries.contains_key(p))
            .filter_map(|(p, t)| t.conflict.map(|c| (p, c))),
    );
    Ok(out)
}

/// The conflicted paths of the merge in progress, staged or not; `add` stages them even when they look unchanged.
pub fn conflicted(ws: &Workspace) -> BTreeSet<String> {
    load(ws)
        .ok()
        .flatten()
        .map(|s| {
            s.paths
                .into_iter()
                .filter(|(_, t)| t.conflict.is_some())
                .map(|(p, _)| p)
                .collect()
        })
        .unwrap_or_default()
}

/// The paths the merge in progress deletes.
pub fn removed_by_merge(ws: &Workspace) -> BTreeSet<String> {
    load(ws)
        .ok()
        .flatten()
        .map(|s| {
            s.paths
                .into_iter()
                .filter(|(_, t)| t.removed)
                .map(|(p, _)| p)
                .collect()
        })
        .unwrap_or_default()
}

/// The paths a merge in progress touched cleanly, which `status` marks as merged.
pub fn merged_cleanly(ws: &Workspace) -> BTreeSet<String> {
    load(ws)
        .ok()
        .flatten()
        .map(|s| {
            s.paths
                .into_iter()
                .filter(|(_, t)| t.conflict.is_none())
                .map(|(p, _)| p)
                .collect()
        })
        .unwrap_or_default()
}

/// The text `status` prints above its table while a merge is in progress.
pub fn status_header(ws: &Workspace) -> Result<Option<String>> {
    let Some(state) = load(ws)? else {
        return Ok(autostash::interrupted(ws).then(|| format!("{}\n", autostash::WAITING)));
    };
    let pending = unmerged(ws)?.len();
    let mut text = if state.local.as_ref().is_some_and(|l| l.paused()) {
        String::new()
    } else if pending > 0 {
        format!(
            "You have unmerged paths ({} of {}).\n  (fix conflicts, stage each with \"pyn add <path>\", then run \"pyn commit\")\n",
            pending,
            state
                .paths
                .values()
                .filter(|t| t.conflict.is_some())
                .count()
        )
    } else {
        "All conflicts are fixed but you are still merging.\n  (use \"pyn commit\" to conclude the merge)\n".to_string()
    };
    if let Some(op) = &state.local {
        text.push_str(&op.header());
    } else {
        text.push_str("  (use \"pyn merge --abort\" to abort the merge)\n");
    }
    Ok(Some(text))
}

fn request(source: &str, target: &str, fast_forward: api::MergeFastForward) -> api::MergeRequest {
    api::MergeRequest {
        source: source.to_string(),
        target: Some(target.to_string()),
        fast_forward: Some(fast_forward),
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    }
}

fn post(api: &Api, tail: &'static str, body: &api::MergeRequest) -> Result<api::MergeReport> {
    api.send(api.request(Method::POST, &api.repo_route(tail)?).json(body))?
        .json()
}

fn conflict_label(kind: api::MergeConflictKind) -> &'static str {
    match kind {
        api::MergeConflictKind::Content | api::MergeConflictKind::Binary => "content",
        api::MergeConflictKind::BothAdded => "add/add",
        api::MergeConflictKind::DeleteModify => "modify/delete",
        api::MergeConflictKind::FileMode => "file mode",
        api::MergeConflictKind::ExclusiveConversion => "exclusive conversion",
    }
}

fn unmerged_label(kind: api::MergeConflictKind) -> &'static str {
    match kind {
        api::MergeConflictKind::BothAdded => "both added",
        api::MergeConflictKind::DeleteModify => "deleted on one side",
        api::MergeConflictKind::ExclusiveConversion => "converted to exclusive",
        _ => "both modified",
    }
}

fn preview_rows(report: &api::MergeReport, gone: &BTreeSet<String>) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = report
        .changes
        .iter()
        .map(|c| {
            let how = if c.inputs.is_none() {
                "changed"
            } else {
                "merged"
            };
            vec![how.to_string(), c.path.clone()]
        })
        .collect();
    rows.extend(gone.iter().map(|p| vec!["removed".to_string(), p.clone()]));
    rows.extend(report.conflicts.iter().map(|c| {
        vec![
            format!("conflict ({})", conflict_label(c.kind)),
            c.path.clone(),
        ]
    }));
    rows.extend(report.submodules.iter().map(|s| {
        let how = match s.new {
            None => "removed submodule",
            Some(_) => "submodule",
        };
        vec![how.to_string(), s.path.clone()]
    }));
    rows
}

fn print_preview(report: &api::MergeReport, source: &str, gone: &BTreeSet<String>) {
    println!("Merging {source} into {}", report.target);
    match report.outcome {
        api::MergeOutcome::UpToDate => println!("Already up to date."),
        api::MergeOutcome::FastForward => println!("Fast-forward"),
        api::MergeOutcome::Merge => println!("Merge commit"),
        api::MergeOutcome::Conflicted => println!("Conflicts"),
    }
    if report.virtual_base {
        println!("The histories cross-merged; the merge is made against a virtual base.");
    }
    let rows = preview_rows(report, gone);
    if !rows.is_empty() {
        println!("{}", crate::table::shown(&["RESULT", "PATH"], &rows));
    }
    for story in report.conflicts.iter().filter_map(conversion_story) {
        println!("{story}");
    }
}

/// The paths the commit `before` has and `after` does not: what moving between them removes.
fn dropped(
    backend: &dyn Backend,
    before: Option<&str>,
    after: &[api::SnapshotEntry],
) -> Result<BTreeSet<String>> {
    let Some(before) = before.filter(|c| !c.is_empty()) else {
        return Ok(BTreeSet::new());
    };
    let kept: BTreeSet<&str> = after.iter().map(|e| e.path.as_str()).collect();
    let (_, snap) = backend.snapshot(Some(before))?;
    Ok(snap
        .into_iter()
        .map(|e| e.path)
        .filter(|p| !kept.contains(p.as_str()))
        .collect())
}

/// Removes the workspace's copies of the paths a merge deleted, leaving and naming those with local changes; it is about
/// to write `written`.
fn drop_files<'a>(
    ws: &Workspace,
    gone: &BTreeSet<String>,
    written: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    let mut state = ws.load_state()?;
    let names = Names::of(ws, &state, &Index::load(ws)?)?;
    names.respell_folders(ws, &gone.iter().map(String::as_str).collect(), written);
    for path in gone {
        let Some(known) = state.get(path) else {
            continue;
        };
        if ws.has(path) {
            let target = ws.dest(path)?;
            let (file_mode, bytes) = localfile::read(&target)?;
            if known.changed(file_mode, &bytes) {
                println!("skipped {path}: local changes; the merge deleted it");
                continue;
            }
            set_read_only(&target, false)?;
            std::fs::remove_file(&target).with_context(|| format!("removing {path}"))?;
            branch::remove_empty_parents(ws, path);
        }
        state.remove(path);
    }
    ws.save_state(&state)
}

/// Refuses a merge that would overwrite or delete local work; `gone` is what it is already known to delete.
fn clean_or_bail(ws: &Workspace, report: &api::MergeReport, gone: &BTreeSet<String>) -> Result<()> {
    let state = ws.load_state()?;
    let mut blocked = Vec::new();
    let touched = report
        .changes
        .iter()
        .map(|c| &c.path)
        .chain(report.conflicts.iter().map(|c| &c.path));
    let removed: BTreeSet<&str> = gone
        .iter()
        .filter(|p| state.contains_key(*p))
        .map(String::as_str)
        .collect();
    ws.check_replacing(
        touched.clone().chain(gone).map(String::as_str),
        touched.clone().map(String::as_str),
        &removed,
    )?;
    let after = state.keys().filter(|p| !gone.contains(*p));
    ws.check_collisions(after.chain(touched.clone()))?;
    let names = Names::of(ws, &state, &Index::load(ws)?)?;
    for path in gone {
        let abs = ws.abs(path);
        if let Some(known) = state.get(path).filter(|_| ws.has(path)) {
            let (file_mode, bytes) = localfile::read(&abs)?;
            if known.changed(file_mode, &bytes) {
                blocked.push(format!("\t{path}"));
            }
        }
    }
    for path in touched {
        let abs = ws.abs(path);
        match state.get(path) {
            Some(known) if ws.has(path) => {
                let (file_mode, bytes) = localfile::read(&abs)?;
                if known.changed(file_mode, &bytes) {
                    blocked.push(format!("\t{path}"));
                }
            }
            Some(_) => blocked.push(format!("\t{path}")),
            None if names.has(ws, path) => blocked.push(format!("\t{path}")),
            None => {}
        }
    }
    if blocked.is_empty() {
        return Ok(());
    }
    bail!(
        "your local changes to the following files would be overwritten by merge:\n{}\n\
         commit them, or put them back with `pyn checkout -- <path>`, before you merge; nothing was changed",
        blocked.join("\n")
    );
}

pub fn merge_command(backend: &dyn Backend, ws: Option<&Workspace>, args: MergeArgs) -> Result<()> {
    let api = backend.pyn_server("merge")?;
    let ws = ws.context("`pyn merge` works inside a workspace; run `pyn clone` first")?;
    if args.stat || args.no_stat {
        bail!("`pyn merge --stat` and `-n` need a git repository; a pyn server prints no diffstat");
    }
    if !args.strategy.is_empty() || !args.strategy_option.is_empty() {
        crate::usage_error(
            "`pyn merge -s` and `-X` need a git repository; a pyn server merges by its own rules",
        );
    }
    if args.squash {
        crate::usage_error("`pyn merge --squash` needs a git repository");
    }
    if let Some(flag) = args.git_only() {
        crate::usage_error(&format!("`pyn merge {flag}` needs a git repository"));
    }
    if args.edit {
        crate::usage_error(
            "`pyn merge --edit` needs a git repository; a pyn server opens no editor",
        );
    }
    if let Some(flag) = args.sign.first_given() {
        crate::usage_error(&format!(
            "`pyn merge {flag}` needs a git repository; a pyn server's commits are not signed"
        ));
    }
    if args.abort {
        return abort(backend, api, ws);
    }
    if args.continue_merge {
        return finish(backend, api, ws, None, false);
    }
    if in_progress(ws) {
        bail!(
            "you have not concluded your merge; conclude it with `pyn commit`, \
             or give it up with `pyn merge --abort`"
        );
    }
    refuse_during_merge(ws, "merge")?;
    let Some(spec) = args.source.clone() else {
        bail!("specify a branch to merge; see `pyn branch`");
    };
    let here = branch::name(Some(ws));
    let local = LocalStore::open(ws);
    let aside = match &local {
        Some(store) => {
            let flags = (args.autostash, args.no_autostash);
            autostash::wanted(store, flags, "merge.autoStash")?
        }
        None if args.autostash || args.no_autostash => {
            crate::usage_error("`pyn merge --autostash` needs the local store")
        }
        None => false,
    };
    let index = Index::load(ws)?;
    if !index.entries.is_empty() && !aside {
        bail!(
            "you have staged changes; commit or stash them, or take them out with `pyn restore --staged`, before you \
             merge"
        );
    }
    if !args.more_sources.is_empty() {
        bail!("a pyn server merges one branch at a time; name one");
    }
    if ws.settings().local_store_on() {
        let merged = crate::local_branch_merge::run(backend, api, ws, &args, aside);
        return match local.filter(|_| aside) {
            Some(store) => autostash::settle(merged, autostash::put_back(backend, ws, &store)),
            None => merged,
        };
    }
    let source = branch::start_point(backend, api, &spec)?;
    let fast_forward = if args.no_ff {
        api::MergeFastForward::Never
    } else if args.ff_only {
        api::MergeFastForward::Only
    } else {
        api::MergeFastForward::Allow
    };
    let report = post(
        api,
        "/merge/preview",
        &request(&source, &here, fast_forward),
    )?;
    // A server that does not list removals still lets a fast-forward's be read from the two commits.
    let gone: BTreeSet<String> = match (&report.removed, report.outcome) {
        (Some(removed), _) => removed.iter().cloned().collect(),
        (None, api::MergeOutcome::FastForward) => {
            let (_, snap) = backend.snapshot(Some(&report.source))?;
            dropped(backend, report.target_commit.as_deref(), &snap)?
        }
        (None, _) => BTreeSet::new(),
    };
    if args.preview {
        print_preview(&report, &spec, &gone);
        return Ok(());
    }
    if report.outcome == api::MergeOutcome::UpToDate {
        println!("Already up to date.");
        return Ok(());
    }
    clean_or_bail(ws, &report, &gone)?;
    let message = if args.message.is_empty() {
        format!("Merge branch '{spec}' into {here}")
    } else {
        args.message.join("\n\n")
    };
    let pinned = |message: Option<String>| api::MergeRequest {
        source: report.source.clone(),
        message,
        expect_target: report.target_commit.clone(),
        ..request(&report.source, &here, fast_forward)
    };
    match report.outcome {
        api::MergeOutcome::UpToDate => Ok(()),
        api::MergeOutcome::FastForward => {
            let done = post(api, "/merge", &pinned(None))?;
            let commit = done.commit.clone().unwrap_or_default();
            land(backend, api, ws, &commit, &report)?;
            println!(
                "Updating {}..{}\nFast-forward",
                report.target_commit.as_deref().map_or("", short),
                short(&commit)
            );
            let listed: BTreeSet<&String> = report
                .changes
                .iter()
                .map(|c| &c.path)
                .chain(report.submodules.iter().map(|s| &s.path))
                .chain(&gone)
                .collect();
            for path in listed {
                println!(" {path}");
            }
            stranded::print(
                "The merged policy left shared versions on other branches that can no longer merge:",
                &done.stranded,
            );
            Ok(())
        }
        api::MergeOutcome::Merge if !args.no_commit => {
            let done = post(api, "/merge", &pinned(Some(message)))?;
            let commit = done.commit.clone().unwrap_or_default();
            for c in report.changes.iter().filter(|c| c.inputs.is_some()) {
                println!("Auto-merging {}", c.path);
            }
            land(backend, api, ws, &commit, &report)?;
            println!("Merge made; {} is now at {}.", here, short(&commit));
            stranded::print(
                "The merged policy left shared versions on other branches that can no longer merge:",
                &done.stranded,
            );
            Ok(())
        }
        api::MergeOutcome::Merge | api::MergeOutcome::Conflicted => begin(
            backend, api, ws, &report, &gone, &spec, &here, message, args.no_ff,
        ),
    }
}

/// Brings the workspace to the commit a merge or fast-forward just made, for the paths it changed.
fn land(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    commit: &str,
    report: &api::MergeReport,
) -> Result<()> {
    let (_, snap) = backend.snapshot(Some(commit))?;
    let gone = dropped(backend, report.target_commit.as_deref(), &snap)?;
    let touched: BTreeSet<&str> = report
        .changes
        .iter()
        .map(|c| c.path.as_str())
        .chain(report.conflicts.iter().map(|c| c.path.as_str()))
        .collect();
    drop_files(ws, &gone, touched.iter().copied())?;
    let edited = adopt(backend, api, ws, &snap, &touched, &BTreeMap::new())?;
    crate::local_store::refresh(backend, ws)?;
    left_behind(&edited)
}

/// Fails over files that changed while a merge ran and so are still the old revision with an edit.
fn left_behind(edited: &[String]) -> Result<()> {
    if edited.is_empty() {
        return Ok(());
    }
    bail!(
        "the merge is done, but the following files were changed while it ran and still are edits of the revision before \
         it:\n\t{}\nput them back with `pyn checkout -- <path>` or copy them away, then run `pyn update`",
        edited.join("\n\t")
    )
}

/// Records each touched path, and any whose revision alone moved, at the commit's revision. The content is fetched unless
/// the file has it or is an edit of it (`written` is what the merge put there); edits of anything else are left and returned.
fn adopt(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    snap: &[api::SnapshotEntry],
    touched: &BTreeSet<&str>,
    written: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let locks = api.list_locks()?;
    let me = backend.whoami()?;
    let mut state = ws.load_state()?;
    let moved = |e: &api::SnapshotEntry| {
        state
            .get(&e.path)
            .is_some_and(|k| k.revision != e.revision && k.hash == e.content)
    };
    let mut edited = Vec::new();
    let adopted: Vec<&api::SnapshotEntry> = snap
        .iter()
        .filter(|e| touched.contains(e.path.as_str()) || moved(e))
        .collect();
    for entry in adopted {
        let abs = ws.abs(&entry.path);
        let seen = Seen::at(ws, &entry.path)?;
        let before = state.get(&entry.path);
        let clean = !seen.exists() || seen.recorded(ws, &entry.path, before)?;
        let built_on = written
            .get(&entry.path)
            .or(before.filter(|k| !k.legacy).map(|k| &k.hash));
        let holds = seen.exists()
            && (seen.is(entry.file_mode, &entry.content)
                || (!clean && built_on == Some(&entry.content)));
        if !holds && !clean {
            edited.push(entry.path.clone());
            continue;
        }
        let file = api::FileEntry {
            path: entry.path.clone(),
            mode: entry.mode,
            revision: entry.revision,
            content: Some(entry.content.clone()),
            file_mode: entry.file_mode,
            lock: locks.iter().find(|l| l.path == entry.path).cloned(),
        };
        let known = if holds {
            set_read_only(&abs, sync::wants_read_only(ws, &file, &me))?;
            FileState {
                revision: entry.revision,
                hash: entry.content.clone(),
                legacy: false,
                mode: mode_name(entry.mode).to_string(),
                file_mode: entry.file_mode,
                base: None,
                exclusive_hash: None,
            }
        } else {
            sync::fetch(backend, ws, &file, (entry.revision, &seen), &me)?
        };
        state.insert(entry.path.clone(), known);
    }
    ws.save_state(&state)?;
    Ok(edited)
}

/// Writes the merge into the working tree and records it, for a merge that has conflicts or that stops before committing.
#[allow(clippy::too_many_arguments)]
fn begin(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    report: &api::MergeReport,
    gone: &BTreeSet<String>,
    spec: &str,
    here: &str,
    message: String,
    no_ff: bool,
) -> Result<()> {
    let locks = api.list_locks()?;
    let me = backend.whoami()?;
    let known = ws.load_state()?;
    let mut paths = BTreeMap::new();
    for path in gone {
        let Some(file) = known.get(path) else {
            continue;
        };
        paths.insert(
            path.clone(),
            Touched {
                mode: file.mode.clone(),
                conflict: None,
                ours: None,
                theirs: None,
                line_head: None,
                removed: true,
                written: None,
            },
        );
    }
    let changed = report.changes.iter().map(|c| c.path.as_str());
    drop_files(
        ws,
        gone,
        changed.chain(report.conflicts.iter().map(|c| c.path.as_str())),
    )?;
    let mut state = ws.load_state()?;
    let mut written = Vec::new();
    for c in &report.changes {
        if c.inputs.is_some() {
            println!("Auto-merging {}", c.path);
        }
        write_change(backend, ws, c, &locks, &me, &mut state)
            .map_err(|e| half_done(e, &known, gone, &written))?;
        written.push(c.path.as_str());
        let written = Some(Version {
            content: c.content.clone(),
            file_mode: c.file_mode,
        });
        paths.insert(
            c.path.clone(),
            Touched {
                mode: mode_name(c.mode).to_string(),
                conflict: None,
                ours: None,
                theirs: None,
                line_head: None,
                removed: false,
                written,
            },
        );
    }
    for c in &report.conflicts {
        let target = report.target_commit.as_deref();
        write_conflict(backend, ws, c, (spec, target), &locks, &me, &mut state)
            .map_err(|e| half_done(e, &known, gone, &written))?;
        written.push(c.path.as_str());
        let side = |s: &Option<api::MergeSide>| {
            s.as_ref().map(|s| SideNote {
                revision: s.revision,
                content: Some(s.content.clone()),
                file_mode: s.file_mode,
            })
        };
        let line_head = c.inputs.ours.as_ref().and_then(|s| s.revision);
        paths.insert(
            c.path.clone(),
            Touched {
                mode: mode_name(c.mode).to_string(),
                conflict: Some(unmerged_label(c.kind).to_string()),
                ours: side(&c.inputs.ours),
                theirs: side(&c.inputs.theirs),
                line_head: (c.mode == api::Mode::Exclusive)
                    .then_some(line_head)
                    .flatten(),
                removed: false,
                written: None,
            },
        );
    }
    ws.save_state(&state)?;
    save(
        ws,
        &MergeState {
            version: STATE_VERSION,
            branch: here.to_string(),
            source: spec.to_string(),
            source_commit: report.source.clone(),
            target_commit: report.target_commit.clone().unwrap_or_default(),
            message,
            no_ff,
            paths,
            local: None,
        },
    )?;
    if report.conflicts.is_empty() {
        println!(
            "Automatic merge went well; stopped before committing as requested.\n\
             Conclude it with `pyn commit`, or give it up with `pyn merge --abort`."
        );
        return Ok(());
    }
    for c in &report.conflicts {
        if c.kind == api::MergeConflictKind::Binary {
            println!(
                "warning: cannot merge binary files: {} (HEAD vs. {spec})",
                c.path
            );
        }
        println!(
            "CONFLICT ({}): Merge conflict in {}",
            conflict_label(c.kind),
            c.path
        );
        if c.kind == api::MergeConflictKind::ExclusiveConversion {
            println!("{}", conversion_hint(c));
        }
        if c.kind == api::MergeConflictKind::Binary && c.mode == api::Mode::Exclusive {
            println!("{}", divergence_hint(c));
        }
    }
    println!(
        "Automatic merge failed; fix conflicts, stage each with `pyn add <path>`, then run `pyn commit`.\n\
         To keep the version of a file on one side, use `pyn checkout --ours|--theirs -- <path>`."
    );
    crate::workspace_lock::exit(1);
}

/// A failure of a merge that had `written` some files already, or removed those in `gone`, and is recorded nowhere: how
/// to take that back.
fn half_done(
    e: anyhow::Error,
    before: &BTreeMap<String, FileState>,
    gone: &BTreeSet<String>,
    written: &[&str],
) -> anyhow::Error {
    let (changed, added): (Vec<&str>, Vec<&str>) =
        written.iter().partition(|p| before.contains_key(**p));
    let removed: Vec<&str> = (gone.iter().map(String::as_str))
        .filter(|p| before.contains_key(*p))
        .collect();
    let mut steps = Vec::new();
    for (how, paths) in [
        ("`pyn checkout --yes --` these", changed),
        ("delete these", added),
        ("`pyn update` these", removed),
    ] {
        if !paths.is_empty() {
            steps.push(format!("{how}:\n\t{}", paths.join("\n\t")));
        }
    }
    if steps.is_empty() {
        return e;
    }
    let text = format!(
        "{e:#}\nthe merge stopped part way and is not in progress; to take back what it did,\n{}\nthen merge again",
        steps.join("\n")
    );
    match e.is::<crate::local_sync::Rejected>() {
        true => crate::local_sync::Rejected(text).into(),
        false => anyhow::anyhow!(text),
    }
}

fn conversion_story(c: &api::MergeConflict) -> Option<String> {
    let n = c.conversion.as_ref()?;
    let policy = n
        .policy_revision
        .map_or(String::new(), |p| format!(" by policy r{p}"));
    Some(format!(
        "  {} became exclusive at r{}{policy}, made by {} on {}; the shared version {} by {} on {} was stranded.",
        c.path,
        n.revision,
        n.by,
        time::local(n.at),
        n.diverged_revision.map_or_else(
            || {
                let commit = n.diverged_commit.as_deref().unwrap_or_default();
                crate::snapshot::short(commit).to_string()
            },
            |r| format!("r{r}"),
        ),
        n.diverged_by,
        time::local(n.diverged_at),
    ))
}

fn divergence_hint(c: &api::MergeConflict) -> String {
    let base = c
        .inputs
        .ours
        .as_ref()
        .and_then(|s| s.revision)
        .map_or(String::new(), |h| format!(" --base {h}"));
    format!(
        "  {} is exclusive and each branch has its own revision of it; choose one, take the lock (`pyn lock{base} {}`) and commit.",
        c.path, c.path
    )
}

fn conversion_hint(c: &api::MergeConflict) -> String {
    let head = c
        .inputs
        .ours
        .as_ref()
        .and_then(|s| s.revision)
        .map_or(String::new(), |h| format!(" --base {h}"));
    let story = conversion_story(c).map_or(String::new(), |s| format!("{s}\n"));
    format!(
        "{story}  {} is exclusive now and was changed on a branch that kept it shared; choose its next revision. \
         To keep a version that is not the newest, take the lock first: `pyn lock{head} {}`.",
        c.path, c.path
    )
}

fn side_bytes(backend: &dyn Backend, path: &str, side: &Option<api::MergeSide>) -> Result<Vec<u8>> {
    match side {
        Some(s) => match s.revision {
            Some(r) => backend.content(path, r, None),
            None => backend
                .held_blob(&s.content)
                .map_or_else(|| backend.object(&s.content), Ok),
        },
        None => Ok(Vec::new()),
    }
}

fn base_bytes(backend: &dyn Backend, path: &str, inputs: &api::MergeInputs) -> Result<Vec<u8>> {
    match (&inputs.base_inline, &inputs.base) {
        (Some(inline), _) => STANDARD
            .decode(inline)
            .context("the server sent a base that is not base64"),
        (None, base) => side_bytes(backend, path, base),
    }
}

/// Writes `bytes` as the file at `path` with `file_mode`.
fn put_file(ws: &Workspace, path: &str, bytes: &[u8], file_mode: api::FileMode) -> Result<()> {
    let abs = ws.write_file(path, bytes)?;
    localfile::apply(&abs, path, file_mode)
}

/// What is at `path`, refused when it is not the file the workspace records: the check before the merge found no edit.
fn unedited(ws: &Workspace, path: &str, known: Option<&FileState>) -> Result<Seen> {
    let seen = Seen::at(ws, path)?;
    if seen.exists() && !seen.recorded(ws, path, known)? {
        return Err(crate::local_sync::Rejected(format!(
            "{path} was changed by something else while this ran; it was left as it is and the rest was not finished"
        ))
        .into());
    }
    Ok(seen)
}

/// A cleanly merged path in the working tree: the revision that holds the result, or the text merged here.
fn write_change(
    backend: &dyn Backend,
    ws: &Workspace,
    change: &api::MergeChange,
    locks: &[api::Lock],
    me: &str,
    state: &mut BTreeMap<String, FileState>,
) -> Result<()> {
    let lock = locks.iter().find(|l| l.path == change.path).cloned();
    let seen = unedited(ws, &change.path, state.get(&change.path))?;
    // With no inputs one version holds the result: its revision, or for a shared file its content.
    if change.revision.is_some() || change.inputs.is_none() {
        let revision = change.revision;
        let entry = api::FileEntry {
            path: change.path.clone(),
            mode: change.mode,
            revision,
            content: Some(change.content.clone()),
            file_mode: change.file_mode,
            lock,
        };
        let fetched = sync::fetch(backend, ws, &entry, (revision, &seen), me)?;
        state.entry(change.path.clone()).or_insert(fetched);
        return Ok(());
    }
    let inputs = change
        .inputs
        .as_ref()
        .with_context(|| format!("the server gave no way to merge {}", change.path))?;
    let base = base_bytes(backend, &change.path, inputs)?;
    let ours = side_bytes(backend, &change.path, &inputs.ours)?;
    let theirs = side_bytes(backend, &change.path, &inputs.theirs)?;
    let Outcome::Clean(merged) = merge_text(&base, &ours, &theirs) else {
        bail!("{} merged on the server but not here", change.path);
    };
    if hash_of(&merged) != change.content {
        bail!(
            "merging {} here gave different content than the server's; update pyn and try again",
            change.path
        );
    }
    seen.check(ws, &change.path)?;
    put_file(ws, &change.path, &merged, change.file_mode)?;
    set_read_only(
        &ws.dest(&change.path)?,
        change.mode == api::Mode::Exclusive
            && lock.is_none_or(|l| !l.held_by(me))
            && ws.exclusive_read_only(),
    )
}

/// A conflicted path in the working tree: conflict markers for text, otherwise our version.
fn write_conflict(
    backend: &dyn Backend,
    ws: &Workspace,
    conflict: &api::MergeConflict,
    (spec, target): (&str, Option<&str>),
    locks: &[api::Lock],
    me: &str,
    state: &mut BTreeMap<String, FileState>,
) -> Result<()> {
    let path = &conflict.path;
    let inputs = &conflict.inputs;
    let Some(ours) = &inputs.ours else {
        return Ok(());
    };
    let seen = unedited(ws, path, state.get(path))?;
    let ours_bytes = side_bytes(backend, path, &inputs.ours)?;
    let mut written = ours_bytes.clone();
    if matches!(
        conflict.kind,
        api::MergeConflictKind::Content | api::MergeConflictKind::BothAdded
    ) {
        let base = base_bytes(backend, path, inputs)?;
        let theirs = side_bytes(backend, path, &inputs.theirs)?;
        if let Outcome::Conflicted(chunks) = merge_text(&base, &ours_bytes, &theirs) {
            let base_label = if inputs.base_inline.is_some() {
                "merged common ancestors"
            } else {
                "base"
            };
            written = render_markers(&chunks, "HEAD", base_label, spec);
        }
    }
    seen.check(ws, path)?;
    put_file(ws, path, &written, ours.file_mode)?;
    let lock = locks.iter().find(|l| &l.path == path);
    set_read_only(
        &ws.dest(path)?,
        conflict.mode == api::Mode::Exclusive
            && lock.is_none_or(|l| !l.held_by(me))
            && ws.exclusive_read_only(),
    )?;
    state.insert(
        path.clone(),
        FileState {
            revision: ours.revision,
            hash: ours.content.clone(),
            legacy: false,
            mode: mode_name(conflict.mode).to_string(),
            file_mode: ours.file_mode,
            // A version without a number is named by the commit a lock is then taken against.
            base: target.filter(|_| ours.revision.is_none()).map(|commit| {
                crate::workspace::BaseCommit {
                    commit: commit.to_string(),
                    hash: ours.content.clone(),
                }
            }),
            exclusive_hash: None,
        },
    );
    Ok(())
}

/// Takes one side of a conflicted path into the working tree, as `pyn checkout --ours|--theirs -- <path>`.
pub fn take_side(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    theirs: bool,
    paths: &[String],
) -> Result<()> {
    let Some(state) = load(ws)? else {
        bail!("`--ours` and `--theirs` need a merge in progress");
    };
    if state.local.is_some() {
        return crate::local_merge::take_side(backend, ws, theirs, paths);
    }
    let locks = api.list_locks()?;
    let me = backend.whoami()?;
    for path in paths {
        let Some(touched) = state.paths.get(path).filter(|t| t.conflict.is_some()) else {
            bail!("{path} is not unmerged");
        };
        let side = if theirs {
            &touched.theirs
        } else {
            &touched.ours
        };
        let Some(side) = side else {
            bail!("{path} does not exist on that side of the merge");
        };
        let mode = if touched.mode == "exclusive" {
            api::Mode::Exclusive
        } else {
            api::Mode::Shared
        };
        let entry = api::FileEntry {
            path: path.clone(),
            mode,
            revision: side.revision,
            content: side.content.clone(),
            file_mode: side.file_mode,
            lock: locks.iter().find(|l| &l.path == path).cloned(),
        };
        let seen = Seen::at(ws, path)?;
        sync::fetch(backend, ws, &entry, (side.revision, &seen), &me)?;
    }
    Ok(())
}

fn abort(backend: &dyn Backend, api: &Api, ws: &Workspace) -> Result<()> {
    let Some(state) = load(ws)? else {
        bail!("there is no merge to abort");
    };
    if state.local.is_some() {
        return crate::local_merge::abort(backend, ws);
    }
    let (_, snap) = backend.snapshot(Some(&state.target_commit))?;
    let wanted: BTreeMap<&str, &api::SnapshotEntry> =
        snap.iter().map(|e| (e.path.as_str(), e)).collect();
    refuse_edits_after(ws, &state, |path, touched| {
        let before = wanted.get(path).map(|e| Version {
            content: e.content.clone(),
            file_mode: e.file_mode,
        });
        Ok(touched.written.clone().into_iter().chain(before).collect())
    })?;
    let mut files = ws.load_state()?;
    let names = Names::of(ws, &files, &Index::load(ws)?)?;
    let mut seen: Vec<(&String, Seen)> = (state.paths.keys())
        .map(|p| Ok((p, names.seen(ws, p)?)))
        .collect::<Result<_>>()?;
    // Removals first, as a file can be of a path that comes back in another case.
    seen.sort_by_key(|(p, _)| wanted.contains_key(p.as_str()));
    let locks = api.list_locks()?;
    let me = backend.whoami()?;
    let (restored, added): (BTreeSet<&str>, BTreeSet<&str>) = state
        .paths
        .keys()
        .map(String::as_str)
        .partition(|p| wanted.contains_key(p));
    ws.check_replacing(
        state.paths.keys().map(String::as_str),
        restored.iter().copied(),
        &added,
    )
    // git ends an abort over a file in the way with 128.
    .map_err(|e| match e.downcast::<crate::local_sync::Declined>() {
        Ok(d) => anyhow::anyhow!(d.0),
        Err(e) => e,
    })?;
    ws.check_collisions(wanted.keys().copied())?;
    let untracked: Vec<&str> = restored
        .into_iter()
        .filter(|p| !files.contains_key(*p) && names.has(ws, p))
        .collect();
    if !untracked.is_empty() {
        bail!(
            "the following untracked files would be overwritten by the abort:\n\t{}\n\
             move them away and run the command again; nothing was changed",
            untracked.join("\n\t")
        );
    }
    names.respell_folders(
        ws,
        &added,
        seen.iter()
            .map(|(p, _)| p.as_str())
            .filter(|p| wanted.contains_key(p)),
    );
    for (path, seen) in seen {
        match wanted.get(path.as_str()) {
            Some(entry) => {
                let file = api::FileEntry {
                    path: path.clone(),
                    mode: entry.mode,
                    revision: entry.revision,
                    content: Some(entry.content.clone()),
                    file_mode: entry.file_mode,
                    lock: locks.iter().find(|l| &l.path == path).cloned(),
                };
                files.insert(
                    path.clone(),
                    sync::fetch(backend, ws, &file, (entry.revision, &seen), &me)?,
                );
            }
            None => {
                incoming::remove(ws, path, &seen)?;
                files.remove(path);
            }
        }
    }
    ws.save_state(&files)?;
    let mut index = Index::load(ws)?;
    index.entries.retain(|p, _| !state.paths.contains_key(p));
    index.save(ws)?;
    clear(ws)
}

/// Concludes the merge in progress with the staged resolutions, as `pyn commit` does; `message` overrides the recorded one.
pub fn finish(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    message: Option<String>,
    allow_empty: bool,
) -> Result<()> {
    let Some(state) = load(ws)? else {
        bail!("there is no merge in progress");
    };
    if state.local.is_some() {
        return crate::local_merge::finish(backend, ws, message, allow_empty);
    }
    let index = Index::load(ws)?;
    check_resolved(&state, &index)?;
    if !state.target_commit.is_empty() {
        crate::edit_base::refuse_merge(backend, ws, &state.target_commit, |p| {
            state.paths.get(p).is_some_and(|t| t.conflict.is_some())
        })?;
    }
    let mut resolutions = Vec::new();
    for (path, staged) in &index.entries {
        if staged.deleted {
            bail!("{path} is staged as deleted; a merge cannot be concluded by deleting a file");
        }
        resolutions.push(api::MergeResolution {
            path: path.clone(),
            content: staged.hash.clone(),
            file_mode: Some(staged.file_mode),
        });
    }
    let staged: Vec<_> = index.entries.iter().collect();
    staging::upload_staged(backend, ws, &staged)?;
    let body = api::MergeRequest {
        source: state.source_commit.clone(),
        target: Some(state.branch.clone()),
        fast_forward: Some(api::MergeFastForward::Never),
        message: Some(message.unwrap_or_else(|| state.message.clone())),
        expect_target: Some(state.target_commit.clone()),
        resolutions,
    };
    let done = post(api, "/merge", &body).map_err(|e| lock_hint(e, &state))?;
    let commit = done.commit.clone().context("the server wrote no commit")?;
    let (_, snap) = backend.snapshot(Some(&commit))?;
    let gone = dropped(backend, Some(&state.target_commit), &snap)?;
    drop_files(ws, &gone, snap.iter().map(|e| e.path.as_str()))?;
    let touched: BTreeSet<&str> = state.paths.keys().map(String::as_str).collect();
    // What a path's file was before any later edit: the staged resolution, else what the merge wrote.
    let written: BTreeMap<String, String> = state
        .paths
        .iter()
        .filter_map(|(p, t)| {
            let staged = index.entries.get(p).map(|s| s.hash.clone());
            let merged = t.written.as_ref().map(|v| v.content.clone());
            Some((p.clone(), staged.or(merged)?))
        })
        .collect();
    let edited = adopt(backend, api, ws, &snap, &touched, &written)?;
    crate::local_store::refresh(backend, ws)?;
    Index::default().save(ws)?;
    clear(ws)?;
    left_behind(&edited)?;
    crate::quiet::say!("Merge made; {} is now at {}.", state.branch, short(&commit));
    stranded::print(
        "The merged policy left shared versions on other branches that can no longer merge:",
        &done.stranded,
    );
    Ok(())
}

/// Refuses to conclude while a conflicted path is unstaged or a staged path is not part of the merge.
pub(crate) fn check_resolved(state: &MergeState, index: &Index) -> Result<()> {
    let unresolved: Vec<&String> = state
        .paths
        .iter()
        .filter(|(p, t)| t.conflict.is_some() && !index.entries.contains_key(*p))
        .map(|(p, _)| p)
        .collect();
    if !unresolved.is_empty() {
        let list: Vec<String> = unresolved.iter().map(|p| format!("\t{p}")).collect();
        bail!(
            "committing is not possible because you have unmerged files:\n{}\n\
             fix them, stage them with `pyn add <path>`, then commit",
            list.join("\n")
        );
    }
    if let Some(stray) = index.entries.keys().find(|p| !state.paths.contains_key(*p)) {
        bail!(
            "{stray} is staged but is not part of the merge; take it out with `pyn restore --staged {stray}` \
             and commit it separately"
        );
    }
    Ok(())
}

/// Whether the merge in progress is a pull of a workspace with local commits.
pub fn is_local(ws: &Workspace) -> bool {
    load(ws).ok().flatten().is_some_and(|s| s.local.is_some())
}

/// Explains what to do when the server wants the lock of a path resolved to a different version than the newest.
fn lock_hint(err: anyhow::Error, state: &MergeState) -> anyhow::Error {
    let Some(e) = err.downcast_ref::<crate::client::ApiError>() else {
        return err;
    };
    match e.code.as_str() {
        "lock_required" | "lock_held" | "stale_base" => {
            let hints: Vec<String> = state
                .paths
                .iter()
                .filter(|(_, t)| t.conflict.is_some() && t.mode == "exclusive")
                .map(|(p, t)| {
                    let base = t
                        .line_head
                        .map_or(String::new(), |h| format!(" --base {h}"));
                    format!("\t`pyn lock{base} {p}`")
                })
                .collect();
            anyhow::anyhow!(
                "{err}\nA resolution that is not the newest version of an exclusive path needs its lock; take it with:\n{}\nthen commit again",
                hints.join("\n")
            )
        }
        "merge_stale" => anyhow::anyhow!(
            "{err}\nthe branch moved since the merge started; give it up with `pyn merge --abort` and merge again"
        ),
        _ => err,
    }
}

/// Whether the file at `path` still has the conflict markers a merge wrote.
pub fn has_markers(path: &Path) -> bool {
    std::fs::read(path).is_ok_and(|b| {
        let text = String::from_utf8_lossy(&b);
        text.lines().any(|l| l.starts_with("<<<<<<< "))
            && text.lines().any(|l| l.starts_with(">>>>>>> "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_submodule_change_is_never_read_as_nothing() {
        let report: api::MergeReport = serde_json::from_value(serde_json::json!({
            "target": "main", "target_commit": null, "source": "s", "bases": [], "virtual_base": false,
            "outcome": "merge", "changes": [], "conflicts": [], "commit": null,
            "submodules": [
                {"path": "lib", "old": "1", "new": "2"},
                {"path": "old", "old": "1"},
            ],
        }))
        .unwrap();
        let rows = preview_rows(&report, &BTreeSet::new());
        assert_eq!(rows, [["submodule", "lib"], ["removed submodule", "old"]]);
    }

    #[test]
    fn markers_are_recognised_only_when_both_ends_are_there() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a");
        std::fs::write(&f, "x\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> topic\n").unwrap();
        assert!(has_markers(&f));
        std::fs::write(&f, "<<<<<<< HEAD only\n").unwrap();
        assert!(!has_markers(&f));
    }

    #[test]
    fn the_state_round_trips_through_toml() {
        let mut paths = BTreeMap::new();
        paths.insert(
            "Source/a.cpp".to_string(),
            Touched {
                mode: "shared".into(),
                conflict: Some("both modified".into()),
                ours: Some(SideNote {
                    revision: Some(3),
                    content: None,
                    file_mode: api::FileMode::Regular,
                }),
                theirs: None,
                line_head: None,
                removed: false,
                written: None,
            },
        );
        let state = MergeState {
            version: STATE_VERSION,
            branch: "main".into(),
            source: "topic".into(),
            source_commit: "ab".repeat(32),
            target_commit: "cd".repeat(32),
            message: "Merge".into(),
            no_ff: false,
            paths,
            local: None,
        };
        let text = toml::to_string_pretty(&state).unwrap();
        let back: MergeState = toml::from_str(&text).unwrap();
        assert_eq!(back.paths, state.paths);
        assert_eq!(back.source_commit, state.source_commit);
    }
}
