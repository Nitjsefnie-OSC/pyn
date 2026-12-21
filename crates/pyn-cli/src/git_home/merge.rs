//! `pyn merge` on a git repository: fast-forward, a merge commit with two parents, or a merge left in progress with
//! unmerged index entries and `MERGE_HEAD`, `MERGE_MSG` and `MERGE_MODE` written as git writes them, so either tool
//! can finish or abort it.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use pyn_git::IndexEntry;
use pyn_gitwork::{Entry, Head, Kind, Pathspec};
use pyn_object::{Commit, Kind as ObjectKind, ObjectId};

use super::commands::add_changes;
use super::merge_options::{self as options, Cleanup};
use super::stage::{
    Entries, clear_merge_state, entries_of, identity, index_of, merge_heads, put_entry, raw_mode,
    refuse_in_progress, remove_entry, write_tree,
};
use super::strategy::{BadOption, Strategy, Which, shift_tree};
use super::treemerge::{
    Conflicting, Labels, Merge, Resolved, Worktree, merge_trees_with, result_tree,
};
use super::virtual_base::{VIRTUAL_LABEL, virtual_tree};
use super::worktree::{
    Blocked, Mode, blocking_path, check_collisions, check_writes, move_tree, remove_entry_file,
    within, write_bytes, write_entry,
};
use super::{GitHome, Refused, convert, path_string};
use crate::commit_format::{Context, DateStyle, Pretty, render};
use crate::date_mode::DateMode;
use crate::diff::{self, Tree};
use crate::diffstat;
use crate::merging::MergeArgs;

pub(super) mod octopus;

/// Set by `pyn pull -q`: the informational lines below are not printed.
/// The reflog action when a command other than `merge` runs the merge (`pull ...`).
pub(super) static ACTION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn action(spec: &str) -> String {
    ACTION
        .get()
        .cloned()
        .unwrap_or_else(|| format!("merge {spec}"))
}

pub(super) static QUIET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The exit status when local changes block a fast-forward: 2 for `merge`, 1 for `pull`.
pub(super) static BLOCKED_STATUS: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(2);

fn blocked_status() -> i32 {
    BLOCKED_STATUS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The stash `--autostash` made, until the merge ends or stops.
static AUTOSTASH: std::sync::Mutex<Option<ObjectId>> = std::sync::Mutex::new(None);

/// Puts the autostash back when the merge is over, or holds it while a merge or squash waits to be concluded.
fn settle(git: &GitHome) {
    let Some(stash) = AUTOSTASH.lock().ok().and_then(|mut s| s.take()) else {
        return;
    };
    let dir = git.repo.git().git_dir();
    if dir.join("MERGE_HEAD").exists() || dir.join("SQUASH_MSG").exists() {
        options::hold_autostash(git, &stash);
    } else {
        options::restore_autostash(git, &stash);
    }
}

/// Ends the command with `status` after settling the autostash.
fn leave(git: &GitHome, status: i32) -> ! {
    settle(git);
    std::process::exit(status);
}

fn say(text: &str) {
    if !QUIET.load(std::sync::atomic::Ordering::Relaxed) {
        println!("{text}");
    }
}
const MERGE_HOOKS: [&str; 4] = [
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-merge",
];

/// How git names what is being merged in a message: `branch 'x'`, `tag 'x'`, `commit 'x'`.
fn describe(git: &GitHome, spec: &str) -> String {
    let refs = git.repo.refs();
    let exists = |name: &str| {
        pyn_git::check_ref_name(name).is_ok() && matches!(refs.resolve(name), Ok(Some(_)))
    };
    for (prefix, what) in [
        ("refs/tags/", "tag"),
        ("refs/heads/", "branch"),
        ("refs/remotes/", "remote-tracking branch"),
    ] {
        if let Some(short) = spec.strip_prefix(prefix)
            && exists(spec)
        {
            return format!("{what} '{short}'");
        }
        if exists(&format!("{prefix}{spec}")) {
            return format!("{what} '{spec}'");
        }
    }
    match early_part(spec) {
        Some(branch) if exists(&format!("refs/heads/{branch}")) => {
            let same = git.repo.resolve(spec).ok() == git.repo.resolve(branch).ok();
            format!(
                "branch '{branch}'{}",
                if same { "" } else { " (early part)" }
            )
        }
        _ => format!("commit '{spec}'"),
    }
}

/// `side` of `side^^` or `side~3`.
fn early_part(spec: &str) -> Option<&str> {
    let head = spec.trim_end_matches('^');
    if head.len() < spec.len() {
        return Some(head);
    }
    let (head, n) = spec.rsplit_once('~')?;
    n.bytes().all(|b| b.is_ascii_digit()).then_some(head)
}

/// The message of the annotated tag a merge names, which git appends to the merge message.
fn tag_message(git: &GitHome, spec: &str) -> Option<String> {
    let name = format!("refs/tags/{spec}");
    if pyn_git::check_ref_name(&name).is_err() {
        return None;
    }
    let id = git.repo.refs().resolve(&name).ok()??;
    tag_object_message(git, &id)
}

/// The message of the annotated tag object `id`, if it is one.
pub(super) fn tag_object_message(git: &GitHome, id: &ObjectId) -> Option<String> {
    let object = git.repo.objects().read(id).ok()?;
    if object.kind != ObjectKind::Tag {
        return None;
    }
    let tag = pyn_object::Tag::parse(git.repo.algorithm(), &object.data).ok()?;
    Some(String::from_utf8_lossy(&tag.message).trim_end().to_string())
}

pub(super) fn default_message(git: &GitHome, what: &str) -> Result<String> {
    default_message_as(git, what, None)
}

fn default_message_as(git: &GitHome, what: &str, into_name: Option<&str>) -> Result<String> {
    let branch = match git.repo.head()? {
        Head::Branch { name, .. } => Some(name),
        Head::Detached(_) => None,
    };
    let into = options::destination(git, into_name, branch.as_deref());
    Ok(format!("Merge {what}{into}"))
}

pub(super) fn write_state(git: &GitHome, name: &str, text: &str) -> Result<()> {
    let path = git.repo.git().git_dir().join(name);
    std::fs::write(&path, text).map_err(|e| anyhow!("writing {}: {e}", path.display()))
}

/// `ORIG_HEAD` is where `HEAD` was before a merge, as git leaves it for `git reset --merge`.
pub(super) fn write_orig_head(git: &GitHome, id: &ObjectId) -> Result<()> {
    write_orig_head_as(git, id, None)
}

/// Writes `ORIG_HEAD`, logging it as git does when it already has a reflog or `core.logAllRefUpdates` is `always`.
pub(super) fn write_orig_head_as(git: &GitHome, id: &ObjectId, action: Option<&str>) -> Result<()> {
    let old = git.repo.refs().resolve("ORIG_HEAD")?;
    let update = pyn_git::RefUpdate {
        name: "ORIG_HEAD".into(),
        old: None,
        new: Some(*id),
    };
    git.repo.refs().transaction(&[update], || {
        write_state(git, "ORIG_HEAD", &format!("{id}\n"))
    })?;
    let message = match action {
        Some(a) => format!("{a}: updating ORIG_HEAD"),
        None => "updating ORIG_HEAD".to_string(),
    };
    git.log_ref("ORIG_HEAD", old.as_ref(), id, &message, false)
}

pub fn merge(git: &GitHome, args: MergeArgs) -> Result<()> {
    let result = start(git, args);
    settle(git);
    result
}

fn start(git: &GitHome, mut args: MergeArgs) -> Result<()> {
    git.repo.validate_diff_ignore_submodules()?;
    if args.preview {
        return Err(crate::backend::NeedsPynServer {
            feature: "merge --preview".into(),
        }
        .into());
    }
    if args.abort {
        return abort(git);
    }
    if args.quit {
        return options::quit(git);
    }
    if args.continue_merge {
        if merge_heads(git)?.is_empty() {
            bail!("There is no merge in progress (MERGE_HEAD missing).");
        }
        return super::commit::commit(
            git,
            &super::commit::CommitOptions {
                messages: args.message.clone(),
                ..Default::default()
            },
        );
    }
    let Some(spec) = args.source.clone() else {
        bail!("no merge target given; name a branch or a commit");
    };
    if args.squash && args.no_ff {
        bail!("options '--squash' and '--no-ff.' cannot be used together");
    }
    options::apply_ff_setting(git, &mut args);
    args.edit = wants_edit(&args);
    args.no_edit = !args.edit;
    options::check_flags(git, &args);
    if args.quiet {
        QUIET.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let several = !args.more_sources.is_empty();
    let named = !several || !args.strategy.is_empty();
    let mut strategies = if named {
        Strategy::parse_all(&strategy_names(git, &args, false), &args.strategy_option)
    } else {
        Vec::new()
    };
    let opened = git.open_index()?;
    refuse_unfinished(git, &opened);
    refuse_in_progress(git)?;
    let head = git.repo.head()?;
    let specs: Vec<String> = std::iter::once(spec)
        .chain(args.more_sources.iter().cloned())
        .collect();
    let mut given: Vec<(String, ObjectId)> = Vec::new();
    for spec in &specs {
        let id = git
            .repo
            .resolve(spec)
            .map_err(|_| Refused(format!("{spec} - not something we can merge")))?;
        if options::wants_signature_check(git, &args) {
            options::verify_signature(git, &id);
        }
        given.push((spec.clone(), id));
    }
    let Some(ours) = head.id() else {
        if several {
            bail!("Can merge only exactly one commit into empty head");
        }
        if args.squash {
            bail!("Squash commit into empty head not supported yet");
        }
        let (Some((_, id)), Some(spec)) = (given.first(), specs.first()) else {
            bail!("nothing to merge");
        };
        return fast_forward(git, &opened, None, id, spec, &args);
    };
    let kept = octopus::reduce(git, &ours, &given)?;
    let Some((first_spec, first_id)) = kept.first().cloned() else {
        write_orig_head(git, &ours)?;
        say(if args.squash {
            "Already up to date. (nothing to squash)"
        } else {
            "Already up to date."
        });
        return Ok(());
    };
    let joined = kept
        .iter()
        .map(|(s, _)| s.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let what = if kept.len() > 1 {
        octopus::describe_all(
            git,
            &kept.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>(),
        )
    } else {
        describe(git, &first_spec)
    };
    if !named {
        let names = strategy_names(git, &args, kept.len() > 1);
        strategies = Strategy::parse_all(&names, &args.strategy_option);
    }
    if strategies.iter().any(|s| s.kind.no_fast_forward()) {
        (args.no_ff, args.ff_only) = (true, false);
    }
    let can_ff = kept.len() == 1 && git.is_ancestor(&ours, &first_id)?;
    let opened = if options::wants_autostash(git, &args) {
        let made = options::create_autostash(git)?;
        if let Ok(mut held) = AUTOSTASH.lock() {
            *held = made;
        }
        git.open_index()?
    } else {
        opened
    };
    if can_ff && !args.no_ff {
        return fast_forward(git, &opened, Some(ours), &first_id, &joined, &args);
    }
    if args.ff_only {
        write_orig_head(git, &ours)?;
        bail!("Not possible to fast-forward, aborting.");
    }
    true_merge(
        git,
        &args,
        &opened,
        (ours, &kept, &given),
        (&joined, &what),
        &strategies,
    )
}

/// `-s`, else `pull.octopus` (several heads) or `pull.twohead`, else git's default strategy.
fn strategy_names(git: &GitHome, args: &MergeArgs, several: bool) -> Vec<String> {
    if !args.strategy.is_empty() {
        return args.strategy.clone();
    }
    let key = if several {
        "pull.octopus"
    } else {
        "pull.twohead"
    };
    match git.repo.config().get(key) {
        Some(names) => names.split_whitespace().map(str::to_string).collect(),
        None if several => vec!["octopus".to_string()],
        None => Vec::new(),
    }
}

/// `SQUASH_MSG`: the commits `theirs` brings in, newest first, as `log` prints them.
fn squash_message(git: &GitHome, ours: &ObjectId, theirs: &[ObjectId]) -> Result<String> {
    let mut text = String::from("Squashed commit of the following:\n");
    let abbreviations = crate::commit_format::IdFormat::Git(git.repo.abbreviations(None)?);
    let ctx = Context {
        style: DateMode::plain(DateStyle::Default),
        now: 0,
        decorations: &Default::default(),
        commit_color: None,
        tabs: 8,
        abbrev_commit: false,
        mailmap: None,
        map_headers: false,
        abbreviations: &abbreviations,
    };
    let mut walk = git
        .repo
        .log_hiding(theirs, git.reachable(ours)?, Pathspec::default())?;
    while let Some(entry) = walk.next_entry()? {
        text.push('\n');
        text.push_str(&render(&Pretty::Medium, &ctx, &entry.id, &entry.commit));
    }
    Ok(text)
}

/// Whether the merge message opens in the editor: the flags, then an explicit `-m` (no), `GIT_MERGE_AUTOEDIT`, a terminal.
fn wants_edit(args: &MergeArgs) -> bool {
    use std::io::IsTerminal;
    if args.edit || args.no_edit {
        return args.edit;
    }
    if (!args.message.is_empty() || !args.file.is_empty() || args.message_emptied)
        && !args.generated_message
    {
        return false;
    }
    if let Ok(value) = std::env::var("GIT_MERGE_AUTOEDIT") {
        let Some(on) = super::decorate::maybe_bool(&value) else {
            eprintln!("fatal: Bad value '{value}' in environment 'GIT_MERGE_AUTOEDIT'");
            std::process::exit(128);
        };
        return on;
    }
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

const EDITOR_COMMENT: &str = "# Please enter a commit message to explain why this merge is necessary,\n# especially if it merges an updated upstream into a topic branch.\n#\n# Lines starting with '#' will be ignored, and an empty message aborts\n# the commit.\n";

/// Git's refusals to start a merge on unmerged paths or over a merge or cherry-pick not yet concluded.
fn refuse_unfinished(git: &GitHome, opened: &super::stage::OpenIndex) {
    let unmerged: Vec<&[u8]> = opened
        .index
        .entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| e.path.as_slice())
        .collect();
    if !unmerged.is_empty() {
        eprintln!("error: Merging is not possible because you have unmerged files.");
        eprintln!("hint: Fix them up in the work tree, and then use 'git add/rm <file>'");
        eprintln!("hint: as appropriate to mark resolution and make a commit.");
        eprintln!("fatal: Exiting because of an unresolved conflict.");
        std::process::exit(128);
    }
    let dir = git.repo.git().git_dir();
    for (file, what) in [("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick")] {
        if dir.join(file).exists() {
            eprintln!(
                "fatal: You have not concluded your {what} ({file} exists).\nPlease, commit your changes before you merge."
            );
            std::process::exit(128);
        }
    }
}

/// Checks `theirs` out onto an unborn branch and points the branch at it, without a word, as `git pull` does.
pub(super) fn initial_checkout(git: &GitHome, theirs: &ObjectId, action: &str) -> Result<()> {
    let opened = git.open_index()?;
    let tree = git.repo.commit(theirs)?.tree;
    if let Err(blocked) = move_tree(git, &opened, None, Some(&tree), Mode::Safe)? {
        blocked.report("merge", "merge", blocked_status());
    }
    git.move_head(theirs, action)
}

/// Prints git's diffstat for a merge or fast-forward unless `-n`, `merge.stat=false` or `-q` says not to.
fn show_stat(
    git: &GitHome,
    args: &MergeArgs,
    old: Option<&ObjectId>,
    new: &ObjectId,
) -> Result<()> {
    let config = git.config();
    let setting = ["merge.stat", "merge.diffstat"].iter().find_map(|k| {
        let v = config.get(k)?;
        let compact = v.eq_ignore_ascii_case("compact");
        Some((
            compact,
            compact || config.get_bool(k).ok().flatten().unwrap_or(true),
        ))
    });
    let (compact, enabled) = match (args.stat, args.no_stat) {
        (true, _) => (false, true),
        (_, true) => (false, false),
        _ => setting.unwrap_or((false, true)),
    };
    if !enabled || QUIET.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let (mut before, mut after) = (Tree::new(), Tree::new());
    let changes = git.repo.diff_trees(old, Some(new), &Pathspec::default())?;
    add_changes(git, &mut before, &mut after, &changes)?;
    let graph = config
        .get("diff.statgraphwidth")
        .and_then(|w| w.parse::<usize>().ok());
    let text = diff::merge_stat(
        git,
        &before,
        &after,
        (diffstat::terminal_width(), graph),
        compact,
    )?;
    print!("{text}");
    Ok(())
}

fn fast_forward(
    git: &GitHome,
    opened: &super::stage::OpenIndex,
    ours: Option<ObjectId>,
    theirs: &ObjectId,
    spec: &str,
    args: &MergeArgs,
) -> Result<()> {
    let old_tree = match &ours {
        Some(c) => Some(git.repo.commit(c)?.tree),
        None => None,
    };
    let new_tree = git.repo.commit(theirs)?.tree;
    if let Some(ours) = &ours {
        say(&format!(
            "Updating {}..{}",
            git.repo.abbreviate(ours)?,
            git.repo.abbreviate(theirs)?
        ));
    }
    let mode = if args.no_overwrite_ignore {
        Mode::KeepIgnored
    } else {
        Mode::Safe
    };
    if let Err(blocked) = move_tree(git, opened, old_tree.as_ref(), Some(&new_tree), mode)? {
        if let Some(ours) = &ours {
            write_orig_head(git, ours)?;
        }
        blocked.print("merge", "merge");
        eprintln!("Aborting");
        leave(git, 1);
    }
    if let Some(ours) = &ours {
        write_orig_head(git, ours)?;
    }
    if args.squash {
        let Some(ours) = ours else {
            bail!("a squash needs a commit to merge into");
        };
        say("Fast-forward");
        write_state(git, "SQUASH_MSG", &squash_message(git, &ours, &[*theirs])?)?;
        say("Squash commit -- not updating HEAD");
        show_stat(git, args, old_tree.as_ref(), &new_tree)?;
        git.warn_if_hooks_off(&MERGE_HOOKS);
        git.run_hook("post-merge", &["1".to_string()], None, &[])?;
        return Ok(());
    }
    git.move_head(theirs, &format!("{}: Fast-forward", action(spec)))?;
    say("Fast-forward");
    if ours.is_some() {
        show_stat(git, args, old_tree.as_ref(), &new_tree)?;
    }
    git.warn_if_hooks_off(&MERGE_HOOKS);
    git.run_hook("post-merge", &["0".to_string()], None, &[])?;
    Ok(())
}

/// The paths whose index entry differs from `HEAD`'s tree, sorted.
fn index_changes(
    git: &GitHome,
    opened: &super::stage::OpenIndex,
    ours_tree: Option<&ObjectId>,
) -> Result<Vec<Vec<u8>>> {
    let head_leaves = git.repo.flatten(ours_tree, &Pathspec::default())?;
    let index_leaves = git.repo.index_leaves(&opened.index);
    let mut changed: Vec<Vec<u8>> = head_leaves
        .keys()
        .chain(index_leaves.keys())
        .filter(|p| head_leaves.get(*p) != index_leaves.get(*p))
        .cloned()
        .collect();
    changed.sort();
    changed.dedup();
    Ok(changed)
}

/// Ends a merge a strategy could not start, as git does: `ORIG_HEAD` is kept and nothing else changes.
fn fail_start(
    git: &GitHome,
    ours: &ObjectId,
    spec: &str,
    kind: Which,
    index_differs: bool,
) -> Result<Tried> {
    write_orig_head(git, ours)?;
    if index_differs {
        git.log_ref(
            "HEAD",
            Some(ours),
            ours,
            &format!("{}: updating HEAD", action(spec)),
            false,
        )?;
    }
    eprintln!("Merge with strategy {} failed.", kind.name());
    Ok(Tried::Failed)
}

/// One strategy's attempt: it failed (already reported), or reached a merge to conclude.
enum Tried {
    Failed,
    Done(Box<Done>),
}

struct Done {
    kind: Which,
    how: Concluding,
    conflicted: Vec<Vec<u8>>,
    unmerged: usize,
    /// The merge and the index it produced; `ours` has neither.
    landed: Option<(Merge, pyn_git::Index)>,
}

impl Done {
    fn conclude(self, finish: &Finish) -> Result<()> {
        let Self {
            kind,
            how,
            conflicted,
            landed,
            ..
        } = self;
        let Some((merged, index)) = landed else {
            return finish.conclude(conflicted, None, &how, || Ok(finish.ours_tree));
        };
        let args = finish.args;
        let stops =
            !conflicted.is_empty() || args.no_commit || args.squash || finish.message_stage();
        let auto_merge = if kind.writes_auto_merge() && stops {
            Some(result_tree(finish.git, &merged)?)
        } else {
            None
        };
        finish.conclude(conflicted, auto_merge, &how, || {
            write_tree(finish.git, &index)
        })
    }
}

/// A head as named on the command line.
type Named = (String, ObjectId);

/// What every attempt of one merge shares.
struct Merging<'a> {
    finish: &'a Finish<'a>,
    opened: &'a super::stage::OpenIndex,
    bases: &'a [ObjectId],
    /// Git tries the in-index merge only when no strategy is a tree merge.
    trivial_allowed: bool,
    /// The in-index attempt is reported once, however many strategies are tried.
    reported: std::cell::Cell<bool>,
}

fn true_merge(
    git: &GitHome,
    args: &MergeArgs,
    opened: &super::stage::OpenIndex,
    (ours, kept, given): (ObjectId, &[Named], &[Named]),
    (spec, what): (&str, &str),
    strategies: &[Strategy],
) -> Result<()> {
    let (Some(&(_, theirs)), Some((label, _))) = (kept.first(), kept.last()) else {
        bail!("nothing to merge");
    };
    let bases = if kept.len() > 1 {
        Vec::new()
    } else {
        git.merge_bases(&ours, &theirs)?
    };
    if bases.is_empty() && kept.len() == 1 && !args.allow_unrelated_histories {
        write_orig_head(git, &ours)?;
        bail!("refusing to merge unrelated histories");
    }
    if strategies.iter().any(|s| s.kind.is_tree_merge()) {
        options::check_verbosity(git, &ours);
    }
    let ours_tree = git.repo.commit(&ours)?.tree;
    let finish = Finish {
        git,
        args,
        ours,
        theirs,
        spec,
        what,
        ours_tree,
        label,
        kept,
        given,
        drop_ours: octopus::drops_head(git, args, &ours, kept)?,
    };
    let merging = Merging {
        finish: &finish,
        opened,
        bases: &bases,
        trivial_allowed: strategies.iter().all(|s| s.kind.tries_trivial()),
        reported: std::cell::Cell::new(false),
    };
    if let [only] = strategies {
        return match merging.attempt(only, Run::Apply)? {
            Tried::Failed => leave(git, 2),
            Tried::Done(done) => done.conclude(&finish),
        };
    }
    // Git's rule: the first clean merge wins, else the fewest unmerged entries, ties to the one tried later.
    let mut best: Option<(usize, usize)> = None;
    for (i, strategy) in strategies.iter().enumerate() {
        if i > 0 {
            println!("Rewinding the tree to pristine...");
        }
        println!("Trying merge strategy {}...", strategy.kind.name());
        let Tried::Done(done) = merging.attempt(strategy, Run::Rehearse)? else {
            continue;
        };
        if done.conflicted.is_empty() {
            return merging.land(strategy, Run::Silent)?.conclude(&finish);
        }
        let count = done.unmerged + done.conflicted.len();
        if best.is_none_or(|(_, kept)| count <= kept) {
            best = Some((i, count));
        }
    }
    let Some((i, strategy)) = best.and_then(|(i, _)| Some((i, strategies.get(i)?))) else {
        eprintln!("No merge strategy handled the merge.");
        leave(git, 2);
    };
    if i + 1 == strategies.len() {
        return merging.land(strategy, Run::Silent)?.conclude(&finish);
    }
    println!("Rewinding the tree to pristine...");
    println!(
        "Using the {} strategy to prepare resolving by hand.",
        strategy.kind.name()
    );
    merging.land(strategy, Run::Apply)?.conclude(&finish)
}

impl Merging<'_> {
    /// Runs an attempt that a rehearsal already showed can land.
    fn land(&self, strategy: &Strategy, run: Run) -> Result<Done> {
        match self.attempt(strategy, run)? {
            Tried::Done(done) => Ok(*done),
            Tried::Failed => Err(anyhow!("a merge that went through before was refused")),
        }
    }

    fn attempt(&self, strategy: &Strategy, run: Run) -> Result<Tried> {
        let Finish {
            git,
            args,
            ours,
            theirs,
            spec,
            ours_tree,
            ..
        } = self.finish;
        let (git, opened, bases) = (*git, self.opened, self.bases);
        let (ours, spec, ours_tree) = (*ours, *spec, *ours_tree);
        let kind = strategy.kind;
        if self.finish.kept.len() > 1 && kind != Which::Ours {
            return octopus::attempt(self, strategy, run);
        }
        let tree_of = |c: &ObjectId| -> Result<ObjectId> { Ok(git.repo.commit(c)?.tree) };
        if kind == Which::Ours {
            if !index_changes(git, opened, Some(&ours_tree))?.is_empty() {
                return fail_start(git, &ours, spec, kind, true);
            }
            write_orig_head(git, &ours)?;
            return Ok(Tried::Done(Box::new(Done {
                kind,
                how: Concluding::Strategy(kind),
                conflicted: Vec::new(),
                unmerged: 0,
                landed: None,
            })));
        }
        let mut theirs_tree = tree_of(theirs)?;
        let settings = if kind.is_tree_merge() {
            match strategy.settings() {
                Ok(mut settings) => {
                    settings.resolve_renames(git);
                    settings
                }
                Err(BadOption::Unknown(opt)) => {
                    write_orig_head(git, &ours)?;
                    eprintln!("fatal: unknown strategy option: -X{opt}");
                    leave(git, 128);
                }
            }
        } else {
            Default::default()
        };
        if let Some(prefix) = &settings.shift {
            theirs_tree = shift_tree(git, &ours_tree, &theirs_tree, prefix)?;
        }
        let (mut base_tree, base_label) = match bases {
            [] => {
                if !kind.is_tree_merge() || settings.shift.is_some() {
                    bail!(
                        "the strategy '{}' with unrelated histories is not built, and nothing was changed",
                        kind.name()
                    );
                }
                (None, "empty tree".to_string())
            }
            [one] => (Some(tree_of(one)?), git.repo.abbreviate(one)?),
            many => {
                if !kind.is_tree_merge() {
                    bail!(
                        "the strategy '{}' with more than one merge base is not built, and nothing was changed",
                        kind.name()
                    );
                }
                if settings.shift.is_some() {
                    bail!(
                        "a subtree merge of histories with more than one merge base is not built, and nothing was changed"
                    );
                }
                (
                    Some(virtual_tree(git, many, &settings, 0)?),
                    VIRTUAL_LABEL.to_string(),
                )
            }
        };
        if let (Some(prefix), Some(base)) = (&settings.shift, &base_tree) {
            base_tree = Some(shift_tree(git, &ours_tree, base, prefix)?);
        }
        let incoming =
            git.repo
                .diff_trees(base_tree.as_ref(), Some(&theirs_tree), &Pathspec::default())?;
        convert::refuse_unsupported(
            git,
            incoming
                .iter()
                .filter_map(|c| c.new.map(|e| (c.path.as_slice(), e.mode))),
        )?;
        let merged = merge_trees_with(
            git,
            [base_tree.as_ref(), Some(&ours_tree), Some(&theirs_tree)],
            &Labels {
                ours: "HEAD",
                theirs: self.finish.label,
                base: &base_label,
            },
            &settings,
            kind.is_tree_merge(),
        )?;
        let mut how = Concluding::Strategy(kind);
        if kind.tries_trivial() && self.trivial_allowed && !args.no_commit {
            let changed = index_changes(git, opened, Some(&ours_tree))?;
            if !changed.is_empty() {
                write_orig_head(git, &ours)?;
                let names: Vec<String> = changed.iter().map(|p| path_string(p)).collect();
                eprintln!(
                    "error: Your local changes to the following files would be overwritten by merge:\n  {}",
                    names.join(" ")
                );
                return Ok(Tried::Failed);
            }
            let talk = run != Run::Silent && !self.reported.replace(true);
            if talk {
                println!("Trying really trivial in-index merge...");
            }
            if merged.trivial {
                if talk {
                    println!("Wonderful.");
                }
                how = Concluding::InIndex;
            } else if talk {
                println!("Nope.");
            }
        }
        if matches!(how, Concluding::Strategy(_))
            && (kind == Which::Octopus || (kind == Which::Resolve && strategy.has_options()))
        {
            if let (Which::Resolve, Some(opt)) = (kind, strategy.first_option()) {
                eprintln!("error: unknown option `{opt}'");
            }
            return fail_start(git, &ours, spec, kind, false);
        }
        let landing = Landing {
            theirs: self.finish.label,
            orig_head: Some(ours),
            strict_index: true,
            quiet_when_clean: false,
            stages_at_origin: false,
        };
        let applied = match apply_merge_as(git, opened, Some(&ours_tree), &merged, &landing, run)? {
            Ok(applied) => applied,
            Err(refusal) => return refuse_apply(git, &ours, spec, kind, refusal),
        };
        Ok(Tried::Done(Box::new(Done {
            kind,
            how,
            conflicted: applied.conflicted,
            unmerged: applied.unmerged,
            landed: Some((merged, applied.index)),
        })))
    }
}

/// Reports a merge that could not touch the work tree or index, keeping `ORIG_HEAD`.
fn refuse_apply(
    git: &GitHome,
    ours: &ObjectId,
    spec: &str,
    kind: Which,
    refusal: Refusal,
) -> Result<Tried> {
    write_orig_head(git, ours)?;
    if refusal.index_differs {
        git.log_ref(
            "HEAD",
            Some(ours),
            ours,
            &format!("{}: updating HEAD", action(spec)),
            false,
        )?;
    }
    if refusal.index_check {
        let names: Vec<String> = refusal
            .blocked
            .local
            .iter()
            .map(|p| path_string(p))
            .collect();
        eprintln!(
            "error: Your local changes to the following files would be overwritten by merge:\n  {}",
            names.join(" ")
        );
    } else {
        refusal.blocked.print("merge", "merge");
        eprintln!("Aborting");
    }
    eprintln!("Merge with strategy {} failed.", kind.name());
    Ok(Tried::Failed)
}

/// How a merge that did not conflict is described: by its strategy, or as the plain in-index merge.
enum Concluding {
    Strategy(Which),
    InIndex,
}

impl Finish<'_> {
    /// Whether the message goes through the editor or a message hook, any of which can stop the merge.
    fn message_stage(&self) -> bool {
        let (git, args) = (self.git, self.args);
        let wanted = |h: &str| git.hook_present(h);
        args.edit
            || wanted("prepare-commit-msg")
            || (!args.no_verify && (wanted("pre-merge-commit") || wanted("commit-msg")))
    }

    /// Runs the merge commit's hooks and editor over `MERGE_MSG`; a veto or an empty message leaves the merge in progress.
    fn message_hooks(&self, message: &str, mode: &str) -> Result<String> {
        let (git, args) = (self.git, self.args);
        git.warn_if_hooks_off(&MERGE_HOOKS);
        let verify = !args.no_verify;
        let empty = options::is_empty(message.as_bytes(), options::cleanup_mode(args));
        if !self.message_stage() && !empty {
            return Ok(message.to_string());
        }
        write_state(git, "MERGE_HEAD", &self.merge_heads())?;
        write_state(git, "MERGE_MSG", message)?;
        write_state(git, "MERGE_MODE", mode)?;
        let mut env = vec![("GIT_INDEX_FILE", git.hook_index())];
        if !args.edit {
            env.push(("GIT_EDITOR", ":".to_string()));
        }
        let path = git.repo.git().git_dir().join("MERGE_MSG");
        let file = git.hook_path(&path);
        let abort = |reason: Option<String>| -> ! {
            // git leaves the message as generated, whatever the hooks and editor did to it
            let kept = if message.is_empty() { "\n" } else { message };
            let _ = write_state(git, "MERGE_MSG", kept);
            if let Some(reason) = reason {
                eprintln!("error: {reason}");
            }
            eprintln!("Not committing merge; use 'pyn commit' to complete the merge.");
            leave(git, 1);
        };
        if verify && git.vetoed("pre-merge-commit", &[], &env)? {
            abort(None);
        }
        let cleanup = options::cleanup_mode(args);
        if args.edit && cleanup == Cleanup::Strip {
            write_state(git, "MERGE_MSG", &format!("{message}{EDITOR_COMMENT}"))?;
        } else if args.edit && cleanup == Cleanup::Scissors {
            let cut = format!("{}\n{}", options::CUT_LINE, options::CUT_NOTE);
            write_state(git, "MERGE_MSG", &format!("{message}\n{cut}"))?;
        }
        if git.vetoed(
            "prepare-commit-msg",
            &[file.clone(), "merge".to_string()],
            &env,
        )? {
            abort(None);
        }
        if args.edit
            && let Err(e) = super::editor::run(git, super::editor::Which::Message, &path)
        {
            abort(Some(e.to_string()));
        }
        if verify && git.vetoed("commit-msg", &[file], &env)? {
            abort(None);
        }
        let text = std::fs::read(&path)?;
        let cleaned = match (args.edit, cleanup) {
            (true, Cleanup::Strip) => super::editor::edited_message(&text),
            (true, _) => {
                let kept = options::cleaned(text, cleanup);
                (kept.iter().any(|b| !b.is_ascii_whitespace())).then_some(kept)
            }
            (false, _) => {
                (!options::is_empty(&text, cleanup)).then(|| options::cleaned(text, cleanup))
            }
        };
        match cleaned {
            Some(text) => Ok(String::from_utf8_lossy(&text).into_owned()),
            None => abort(Some("Empty commit message.".into())),
        }
    }
}

/// What a merge needs to end: stop for conflicts or `--no-commit`, or make the merge commit.
struct Finish<'a> {
    git: &'a GitHome,
    args: &'a MergeArgs,
    ours: ObjectId,
    theirs: ObjectId,
    spec: &'a str,
    what: &'a str,
    ours_tree: ObjectId,
    /// What the incoming side is called in conflict reports.
    label: &'a str,
    /// The heads that become parents, and every head named (a pull may name one commit twice).
    kept: &'a [Named],
    given: &'a [Named],
    /// `HEAD` is an ancestor of a head and the merge may fast-forward, so it is no parent.
    drop_ours: bool,
}

impl Finish<'_> {
    fn heads(&self) -> Vec<ObjectId> {
        self.kept.iter().map(|(_, id)| *id).collect()
    }

    fn merge_heads(&self) -> String {
        self.heads().iter().map(|id| format!("{id}\n")).collect()
    }

    /// The shortlog heading for one head: the pull's, else git's name for the ref.
    fn log_label(&self, spec: &str) -> String {
        let what = if self.given.len() > 1 {
            describe(self.git, spec)
        } else {
            self.what.to_string()
        };
        match what.as_str() {
            _ if self.args.log_label.is_some() => self.args.log_label.clone().unwrap_or_default(),
            w if w.ends_with("(early part)") => w.trim_start_matches("branch ").to_string(),
            w if w.starts_with("branch '") || w.starts_with("remote-tracking branch '") => {
                let named = w.split('\'').nth(1).unwrap_or(spec);
                if spec.starts_with("refs/") {
                    spec.to_string()
                } else {
                    named.to_string()
                }
            }
            w => w.to_string(),
        }
    }

    fn parents(&self) -> Vec<ObjectId> {
        let rest = self.heads();
        if self.drop_ours {
            rest
        } else {
            std::iter::once(self.ours).chain(rest).collect()
        }
    }

    /// The message before hooks and the editor: `-m` or `-F`, else the generated title, then the `--log` shortlog.
    fn initial_message(&self) -> Result<String> {
        let (git, args) = (self.git, self.args);
        let mut text = match options::given_message(args)? {
            Some(raw) => raw,
            None => {
                let title = default_message_as(git, self.what, args.into_name.as_deref())?;
                let made = match tag_message(git, self.spec) {
                    Some(tag) if self.what.starts_with("tag ") => format!("{title}\n\n{tag}\n"),
                    _ => format!("{title}\n"),
                };
                match options::cleanup_mode(args) {
                    Cleanup::Verbatim => made.trim_end_matches('\n').as_bytes().to_vec(),
                    _ => made.into_bytes(),
                }
            }
        };
        let limit = options::log_limit(git, args);
        if limit > 0 {
            let mut seen: Vec<ObjectId> = Vec::new();
            for (i, (spec, id)) in self.given.iter().enumerate() {
                let dropped = !self.kept.iter().any(|(_, k)| k == id);
                let again = args.log_labels.is_empty() && seen.contains(id);
                if dropped || again {
                    continue;
                }
                seen.push(*id);
                let label = match args.log_labels.get(i).cloned().flatten() {
                    Some(label) => label,
                    None => self.log_label(spec),
                };
                let log = options::shortlog(git, &self.ours, id, &label, limit)?;
                if !log.is_empty() {
                    if text.last() != Some(&b'\n') {
                        text.push(b'\n');
                    }
                    text.push(b'\n');
                    text.extend_from_slice(log.as_bytes());
                }
            }
        }
        let mode = options::cleanup_mode(args);
        let editing = args.edit && mode == Cleanup::Strip;
        let text = if editing {
            options::cleaned(text, Cleanup::Whitespace)
        } else {
            options::cleaned(text, mode)
        };
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    /// A message given with `-m` or `-F` goes into `MERGE_MSG` uncleaned and followed by a newline, as git does.
    fn conflict_message(&self, cleaned: &str) -> Result<String> {
        let args = self.args;
        if args.edit || options::log_limit(self.git, args) > 0 {
            return Ok(cleaned.to_string());
        }
        Ok(match options::given_message(args)? {
            Some(raw) => format!("{}\n", String::from_utf8_lossy(&raw)),
            None => cleaned.to_string(),
        })
    }

    fn conclude(
        &self,
        conflicted: Vec<Vec<u8>>,
        auto_merge: Option<ObjectId>,
        how: &Concluding,
        tree: impl FnOnce() -> Result<ObjectId>,
    ) -> Result<()> {
        let Self {
            git,
            args,
            ours,
            spec,
            ours_tree,
            ..
        } = self;
        let message = self.initial_message()?;
        let mode = if args.no_ff { "no-ff" } else { "" };
        if let Some(id) = auto_merge {
            write_state(git, "AUTO_MERGE", &format!("{id}\n"))?;
        }
        if args.squash {
            write_state(
                git,
                "SQUASH_MSG",
                &squash_message(git, ours, &self.heads())?,
            )?;
            if !conflicted.is_empty() {
                let mut text = String::from("\n# Conflicts:\n");
                for p in &conflicted {
                    text.push_str(&format!("#\t{}\n", path_string(p)));
                }
                write_state(git, "MERGE_MSG", &text)?;
                println!("Squash commit -- not updating HEAD");
                println!("Automatic merge failed; fix conflicts and then commit the result.");
                leave(git, 1);
            }
            eprintln!("Automatic merge went well; stopped before committing as requested");
            println!("Squash commit -- not updating HEAD");
            git.warn_if_hooks_off(&MERGE_HOOKS);
            git.run_hook("post-merge", &["1".to_string()], None, &[])?;
            return Ok(());
        }
        if !conflicted.is_empty() {
            let mut text = format!("{}\n# Conflicts:\n", self.conflict_message(&message)?);
            for p in &conflicted {
                text.push_str(&format!("#\t{}\n", path_string(p)));
            }
            write_state(git, "MERGE_HEAD", &self.merge_heads())?;
            write_state(git, "MERGE_MSG", &text)?;
            write_state(git, "MERGE_MODE", mode)?;
            println!("Automatic merge failed; fix conflicts and then commit the result.");
            leave(git, 1);
        }
        if args.no_commit {
            write_state(git, "MERGE_HEAD", &self.merge_heads())?;
            write_state(git, "MERGE_MSG", &message)?;
            write_state(git, "MERGE_MODE", mode)?;
            println!("Automatic merge went well; stopped before committing as requested");
            return Ok(());
        }
        let message = if args.signoff {
            let me = identity(git, "committer")?;
            let signed = super::commit::append_signoff(message.into_bytes(), &me.name, &me.email);
            String::from_utf8_lossy(&signed).into_owned()
        } else {
            message
        };
        let message = self.message_hooks(&message, mode)?;
        let tree = tree()?;
        let mut record = Commit {
            tree,
            parents: self.parents(),
            author: identity(git, "author")?,
            committer: identity(git, "committer")?,
            extra_headers: Vec::new(),
            message: message.clone().into_bytes(),
        };
        if let Err(e) = super::signing::sign_commit(git, &args.sign, &mut record) {
            // As git does, leave the merge to conclude with `pyn commit` once signing works.
            write_state(git, "MERGE_HEAD", &self.merge_heads())?;
            write_state(git, "MERGE_MSG", &message)?;
            write_state(git, "MERGE_MODE", mode)?;
            return Err(e);
        }
        let id = git
            .repo
            .objects()
            .write(ObjectKind::Commit, &record.encode(git.algorithm())?)?;
        let summary = match how {
            Concluding::Strategy(kind) => format!("Merge made by the '{}' strategy.", kind.name()),
            Concluding::InIndex => "In-index merge".to_string(),
        };
        git.move_head(&id, &format!("{}: {summary}", action(spec)))?;
        clear_merge_state(git);
        say(&summary);
        show_stat(git, args, Some(ours_tree), &tree)?;
        git.warn_if_hooks_off(&MERGE_HOOKS);
        git.run_hook("post-merge", &["0".to_string()], None, &[])?;
        Ok(())
    }
}

/// How a tree merge reaches the index and work tree.
pub(super) struct Landing<'a> {
    /// The label of the incoming side in conflict reports.
    pub theirs: &'a str,
    /// Saved as `ORIG_HEAD` once the merge is allowed to go on.
    pub orig_head: Option<ObjectId>,
    /// A merge needs the whole index to equal `HEAD`; a pick only the paths it touches.
    pub strict_index: bool,
    /// A clean merge prints nothing (a rebase); a conflicted one lists the line-merged paths.
    pub quiet_when_clean: bool,
    /// A file moved aside for a folder keeps its unmerged stages at its own path, as `am --3way` leaves it.
    pub stages_at_origin: bool,
}

pub(super) struct Applied {
    pub index: pyn_git::Index,
    pub conflicted: Vec<Vec<u8>>,
    /// Unmerged index entries (stages) the conflicts left.
    pub unmerged: usize,
}

/// What `apply_merge_as` does with a merge.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Run {
    /// Report and write.
    Apply,
    /// Report only, to try one of several strategies: nothing is written.
    Rehearse,
    /// Write what a rehearsal already reported.
    Silent,
}

/// A merge that could not touch the work tree and index; nothing was changed.
pub(super) struct Refusal {
    pub blocked: Blocked,
    /// The index differed from `HEAD` before the merge.
    pub index_differs: bool,
    /// The refusal is the merge strategy's own check that the index equals `HEAD`, not the work tree check.
    pub index_check: bool,
}

/// Writes the merged paths to the work tree and index, leaving conflicts as unmerged entries, or refuses.
pub(super) fn apply_merge(
    git: &GitHome,
    opened: &super::stage::OpenIndex,
    ours_tree: Option<&ObjectId>,
    merged: &Merge,
    landing: &Landing,
) -> Result<std::result::Result<Applied, Refusal>> {
    apply_merge_as(git, opened, ours_tree, merged, landing, Run::Apply)
}

pub(super) fn apply_merge_as(
    git: &GitHome,
    opened: &super::stage::OpenIndex,
    ours_tree: Option<&ObjectId>,
    merged: &Merge,
    landing: &Landing,
    run: Run,
) -> Result<std::result::Result<Applied, Refusal>> {
    let (talk, write) = (run != Run::Silent, run != Run::Rehearse);
    let cone = super::sparse::Cone::of(git, &opened.index)?;
    let wanted = || {
        merged
            .paths
            .keys()
            .filter(|p| !pyn_gitwork::is_local_state(p))
    };
    check_writes(git, wanted())?;
    let kept = merged
        .paths
        .iter()
        .filter(|(p, r)| !matches!(r, Resolved::Take(None)) && !pyn_gitwork::is_local_state(p))
        .map(|(p, _)| p);
    check_collisions(git, kept)?;
    let head_leaves = git.repo.flatten(ours_tree, &Pathspec::default())?;

    let mut blocked = Blocked::default();
    let index_leaves = git.repo.index_leaves(&opened.index);
    let differing = index_changes(git, opened, ours_tree)?;
    let index_differs = !differing.is_empty();
    if landing.strict_index && index_differs {
        blocked.local = differing;
        return Ok(Err(Refusal {
            blocked,
            index_differs,
            index_check: true,
        }));
    }
    let dirty = git.repo.unstaged_changes_to_keep(&opened.index)?;
    let ignores = super::stage::Ignores {
        ignore: git.repo.ignore()?,
    };
    let removed: std::collections::HashSet<&[u8]> = merged
        .paths
        .iter()
        .filter(|(p, r)| {
            let gone = match r {
                Resolved::Take(e) => e.is_none(),
                Resolved::Conflict(c) => matches!(c.worktree, Worktree::Absent),
            };
            gone && head_leaves.contains_key(*p)
        })
        .map(|(p, _)| p.as_slice())
        .collect();
    for (path, resolved) in &merged.paths {
        let here = head_leaves.get(path);
        let touches_tree = match resolved {
            Resolved::Take(e) => e.as_ref() != here,
            Resolved::Conflict(c) => match c.worktree {
                Worktree::Keep => false,
                Worktree::Absent => here.is_some(),
                Worktree::Write { .. } => true,
            },
        };
        if !touches_tree {
            continue;
        }
        if !landing.strict_index && index_leaves.get(path) != here {
            blocked.local.push(path.clone());
            continue;
        }
        match here {
            Some(_) if matches!(dirty.get(path), Some(Kind::Modified | Kind::TypeChange)) => {
                blocked.local.push(path.clone());
            }
            None => {
                if let Some(way) = blocking_path(git, &ignores, path, &removed)? {
                    blocked.add_way(git.repo.root()?, way);
                }
            }
            _ => {}
        }
    }
    let local = blocked.local.clone();
    for list in [&mut blocked.untracked, &mut blocked.directories] {
        list.sort();
        list.retain(|u| !local.iter().any(|l| within(l, u)));
    }
    if !blocked.local.is_empty() || !blocked.untracked.is_empty() || !blocked.directories.is_empty()
    {
        blocked.local.sort();
        blocked.local.dedup();
        return Ok(Err(Refusal {
            blocked,
            index_differs,
            index_check: false,
        }));
    }
    if let Some(orig) = &landing.orig_head
        && write
    {
        write_orig_head(git, orig)?;
    }
    let mut entries: Entries = entries_of(&opened.index);
    if write {
        for (path, resolved) in &merged.paths {
            if let Resolved::Conflict(c) = resolved
                && matches!(c.worktree, Worktree::Absent)
                && !cone.out(path)
            {
                remove_entry_file(git, path)?;
            }
        }
    }
    let mut conflicted: Vec<Vec<u8>> = Vec::new();
    let mut unmerged = 0;
    let notes = !landing.quiet_when_clean
        || merged
            .paths
            .values()
            .any(|r| matches!(r, Resolved::Conflict(_)));
    // Removals first, so a case-only rename does not delete the file it just wrote.
    let gone = |r: &Resolved| matches!(r, Resolved::Take(None));
    let ordered = (merged.paths.iter().filter(|(_, r)| gone(r)))
        .chain(merged.paths.iter().filter(|(_, r)| !gone(r)));
    for (path, resolved) in ordered {
        if talk && notes && merged.line_merged.contains(path) {
            say(&format!("Auto-merging {}", path_string(path)));
        }
        for line in merged.updates.get(path).into_iter().flatten() {
            if talk {
                println!("{line}");
            }
        }
        match resolved {
            Resolved::Take(Some(entry)) => {
                if write && head_leaves.get(path) != Some(entry) {
                    if cone.out(path) {
                        let mut e = IndexEntry::new(path.clone(), raw_mode(entry.mode), entry.id);
                        e.skip_worktree = true;
                        put_entry(&mut entries, e);
                    } else {
                        put_entry(&mut entries, write_entry(git, path, entry)?);
                    }
                }
            }
            Resolved::Take(None) => {
                if write && head_leaves.contains_key(path) {
                    if !cone.out(path) {
                        remove_entry_file(git, path)?;
                    }
                    remove_entry(&mut entries, path);
                }
            }
            Resolved::Conflict(c) => {
                conflicted.push(path.clone());
                for line in c.notes.iter().filter(|_| talk) {
                    println!("{line}");
                }
                if let Some(from) = c.moved_from.as_ref().filter(|_| talk) {
                    let (label, side) = (
                        path_string(from),
                        if c.ours.is_some() {
                            "HEAD"
                        } else {
                            landing.theirs
                        },
                    );
                    println!(
                        "CONFLICT (file/directory): directory in the way of {label} from {side}; moving it to {} instead.",
                        path_string(path)
                    );
                }
                if talk {
                    report_conflict(
                        path,
                        c.kind,
                        landing.theirs,
                        c.ours.is_some() && c.theirs.is_some(),
                    )?;
                }
                if write {
                    if let Worktree::Write { mode, bytes } = &c.worktree {
                        write_bytes(git, path, *mode, bytes)?;
                    } else if cone.out(path)
                        && !matches!(c.worktree, Worktree::Absent)
                        && let Some(ours) = &c.ours
                    {
                        write_entry(git, path, ours)?;
                    }
                }
                let at = match &c.moved_from {
                    Some(from) if landing.stages_at_origin => from,
                    _ => path,
                };
                remove_entry(&mut entries, path);
                for (stage, side) in [(1u8, &c.base), (2, &c.ours), (3, &c.theirs)] {
                    if let Some(e) = side {
                        unmerged += 1;
                        let mut entry = IndexEntry::new(at.clone(), raw_mode(e.mode), e.id);
                        entry.stage = stage;
                        entries.insert((at.clone(), stage), entry);
                    }
                }
            }
        }
    }
    let index = index_of(opened.index.version, entries);
    if write {
        git.save_index(opened, &index)?;
    }
    Ok(Ok(Applied {
        index,
        conflicted,
        unmerged,
    }))
}

fn report_conflict(path: &[u8], kind: Conflicting, theirs: &str, both: bool) -> Result<()> {
    let name = path_string(path);
    match kind {
        Conflicting::Content | Conflicting::Binary if both => {
            if kind == Conflicting::Binary {
                println!("warning: Cannot merge binary files: {name} (HEAD vs. {theirs})");
            }
            println!("CONFLICT (content): Merge conflict in {name}");
        }
        Conflicting::AddAdd => println!("CONFLICT (add/add): Merge conflict in {name}"),
        Conflicting::ModifyDelete { ours_deleted } => {
            let (deleted, kept) = if ours_deleted {
                ("HEAD", theirs)
            } else {
                (theirs, "HEAD")
            };
            println!(
                "CONFLICT (modify/delete): {name} deleted in {deleted} and modified in {kept}.  Version {kept} of {name} left in tree."
            );
        }
        Conflicting::FileDirectory | Conflicting::Renamed => {}
        _ => println!("CONFLICT (content): Merge conflict in {name}"),
    }
    Ok(())
}

/// `pyn merge --abort`: puts back what the merge changed and keeps other local changes, as `git merge --abort`.
fn abort(git: &GitHome) -> Result<()> {
    if merge_heads(git)?.is_empty() {
        bail!("There is no merge to abort (MERGE_HEAD missing).");
    }
    let Some(head) = git.repo.head_commit()? else {
        bail!("could not resolve HEAD");
    };
    let tree = git.repo.commit(&head)?.tree;
    let committed: BTreeMap<Vec<u8>, Entry> =
        git.repo.flatten(Some(&tree), &Pathspec::default())?;
    let opened = git.open_index()?;
    let cone = super::sparse::Cone::of(git, &opened.index)?;
    let mut entries: Entries = entries_of(&opened.index);
    let leaves = git.repo.index_leaves(&opened.index);
    let dirty = git.repo.unstaged_changes_to_keep(&opened.index)?;
    let unmerged: std::collections::BTreeSet<Vec<u8>> = opened
        .index
        .entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| e.path.clone())
        .collect();
    let mut redo: Vec<Vec<u8>> = Vec::new();
    let mut stale: Vec<Vec<u8>> = Vec::new();
    let paths: std::collections::BTreeSet<&Vec<u8>> = committed
        .keys()
        .chain(leaves.keys())
        .chain(unmerged.iter())
        .collect();
    for path in paths {
        if unmerged.contains(path) {
            redo.push(path.clone());
        } else if committed.get(path) != leaves.get(path) {
            if matches!(dirty.get(path), Some(Kind::Modified | Kind::TypeChange)) {
                stale.push(path.clone());
            } else {
                redo.push(path.clone());
            }
        }
    }
    if !stale.is_empty() {
        let names: Vec<String> = stale.iter().map(|p| path_string(p)).collect();
        bail!(
            "Entry '{}' not uptodate. Cannot merge; could not reset the index to HEAD",
            names.join("', '")
        );
    }
    check_writes(git, &redo)?;
    convert::refuse_unsupported(
        git,
        redo.iter()
            .filter_map(|p| committed.get(p).map(|e| (p.as_slice(), e.mode))),
    )?;
    // Removals first, so a folder is gone before the file that replaces it is written.
    redo.sort_by_key(|p| committed.contains_key(p));
    for path in &redo {
        remove_entry(&mut entries, path);
        let out = cone.out(path);
        match committed.get(path) {
            Some(entry) if out => {
                let mut e = IndexEntry::new(path.clone(), raw_mode(entry.mode), entry.id);
                e.skip_worktree = true;
                put_entry(&mut entries, e);
            }
            Some(entry) => put_entry(&mut entries, write_entry(git, path, entry)?),
            None if out => {}
            None => remove_entry_file(git, path)?,
        }
    }
    git.save_index(&opened, &index_of(opened.index.version, entries))?;
    clear_merge_state(git);
    git.log_ref("HEAD", Some(&head), &head, "reset: moving to HEAD", false)?;
    options::apply_held_autostash(git);
    Ok(())
}
