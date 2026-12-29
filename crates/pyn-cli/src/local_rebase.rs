//! `pyn rebase` in a `local_store` workspace: reorders, rewords, edits, squashes and drops the unpublished local
//! commits (docs/concepts/commits.md). The replay and its record are `local_merge`'s; the sheet is the git home's.

use std::collections::HashSet;

use anyhow::{Context, Result, anyhow, bail};
use pyn_git::Expect;
use pyn_gitwork::Pathspec;
use pyn_object::ObjectId;

use crate::backend::Backend;
use crate::git_home::RebaseArgs;
use crate::git_home::editor::{self, Which};
use crate::git_home::todo::{self, Cmd, Commits, Flag, Item};
use crate::local_branches::DETACHED;
use crate::local_commit::signature;
use crate::local_merge::{self, Move, Op, Rewrite};
use crate::local_pick::{ancestors, walk};
use crate::local_refs::Reason;
use crate::local_store::LocalStore;
use crate::local_switch::Target;
use crate::local_sync::Rejected;
use crate::merging;
use crate::snapshot::short;
use crate::workspace::Workspace;
use crate::{autostash, branch, forwarded, local_switch, local_tags};

/// Names commits of the local store for the sheet: a hash, `HEAD~N` or a branch.
struct Named<'a> {
    store: &'a LocalStore,
    branch: String,
}

impl Commits for Named<'_> {
    fn find(&self, spec: &str) -> Option<ObjectId> {
        let id = local_tags::resolve_target(self.store, &self.branch, spec).ok()?;
        self.store.repo().commit(&id).ok().map(|_| id)
    }

    fn subject(&self, id: &ObjectId) -> Result<String> {
        let commit = self.store.repo().commit(id)?;
        Ok(crate::commit_format::subject_and_body(&String::from_utf8_lossy(&commit.message)).0)
    }

    fn label(&self, id: &ObjectId) -> Result<String> {
        self.subject(id)
    }

    fn is_empty(&self, _: &ObjectId) -> Result<bool> {
        Ok(false)
    }
}

fn state_dir(ws: &Workspace) -> std::path::PathBuf {
    ws.dir.join("local_only").join("state")
}

/// The message made in the editor from `initial` (empty for a new commit) above `comment`; `None` when nothing is left.
pub(crate) fn edit_commit_message(
    ws: &Workspace,
    initial: &str,
    comment: &str,
) -> Result<Option<String>> {
    let mut text = format!("{initial}\n");
    text.push_str(
        "# Please enter the commit message for your changes. Lines starting\n# with '#' will be ignored, and an empty message aborts the commit.\n",
    );
    text.push_str(comment);
    let dir = ws.dir.join("local_only");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("COMMIT_EDITMSG");
    std::fs::write(&path, &text)?;
    let command = editor::command_from(Which::Message, editor::pyn_setting(ws)?, &|_| None)?;
    let ran = editor::run_command(&command, &ws.root, &path);
    let edited = std::fs::read(&path);
    let _ = std::fs::remove_file(&path);
    ran?;
    Ok(editor::edited_message(&edited?).map(|m| {
        String::from_utf8_lossy(&m)
            .trim_end_matches('\n')
            .to_string()
    }))
}

/// The message the person makes of `message` in their editor; an empty result aborts.
pub(crate) fn edit_message(ws: &Workspace, message: &[u8]) -> Result<Vec<u8>> {
    let mut text = message.to_vec();
    if !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(
        b"\n# Please enter the commit message for your changes. Lines starting\n# with '#' will be ignored, and an empty message aborts the commit.\n",
    );
    let path = state_dir(ws).join("rebase-message");
    std::fs::create_dir_all(state_dir(ws))?;
    std::fs::write(&path, &text)?;
    let command = editor::command_from(Which::Message, editor::pyn_setting(ws)?, &|_| None)?;
    editor::run_command(&command, &ws.root, &path)?;
    let edited = std::fs::read(&path)?;
    let _ = std::fs::remove_file(&path);
    editor::edited_message(&edited)
        .ok_or_else(|| anyhow!("Aborting commit due to empty commit message."))
}

fn edit_sheet(ws: &Workspace, text: &str) -> Result<String> {
    std::fs::create_dir_all(state_dir(ws))?;
    let path = state_dir(ws).join("rebase-todo");
    std::fs::write(&path, text)?;
    let command = editor::command_from(Which::Sequence, editor::pyn_setting(ws)?, &|_| None)?;
    let ran = editor::run_command(&command, &ws.root, &path);
    let edited = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    ran?;
    Ok(edited?)
}

fn refuse_unbuilt(args: &RebaseArgs) -> Result<()> {
    let given = [
        (
            "--rebase-merges",
            args.rebase_merges.is_some(),
            "a workspace cannot rebase a merge",
        ),
        (
            "--root",
            args.root,
            "a workspace rebases onto an upstream, not from the root",
        ),
        (
            "--fork-point",
            args.fork_point,
            "it rebases onto the upstream as it is now",
        ),
        (
            "--update-refs",
            args.update_refs,
            "other branches are not moved",
        ),
    ];
    if let Some((flag, _, why)) = given.iter().find(|(_, on, _)| *on) {
        bail!("`pyn rebase {flag}` is not available in a workspace: {why}");
    }
    if args.strategy.is_some() || !args.strategy_option.is_empty() {
        bail!("`pyn rebase -s` and `-X` are not available in a workspace: it merges one way");
    }
    if let Some(flag) = args.sign.first_given() {
        bail!("`pyn rebase {flag}` is not available in a workspace: its commits are not signed");
    }
    Ok(())
}

/// Which commits the commands of a sheet may name: unpublished ones (with no server, all of them), and no merges.
struct Guard<'a> {
    store: &'a LocalStore,
    published: Option<ObjectId>,
    already: HashSet<ObjectId>,
}

impl<'a> Guard<'a> {
    fn new(store: &'a LocalStore, published: Option<ObjectId>) -> Result<Self> {
        Ok(Guard {
            store,
            published,
            already: store.ancestors(published)?,
        })
    }

    fn usable(&self, id: &ObjectId, subject: &str) -> Result<()> {
        if let Some(published) = self.published.filter(|_| self.already.contains(id)) {
            bail!(
                "commit {} ({subject}) is already published; `pyn rebase` rewrites only local commits, so name an upstream at or after the published tip {}; nothing was changed",
                short(&id.to_hex()),
                short(&published.to_hex())
            );
        }
        if self.store.repo().commit(id)?.parents.len() > 1 {
            bail!(
                "commit {} ({subject}) is a merge, which a workspace cannot rebase; nothing was changed",
                short(&id.to_hex())
            );
        }
        Ok(())
    }

    /// The commands of a sheet the replay can run; anything else is refused before anything changes.
    fn moves(&self, names: &Named<'_>, items: Vec<Item>) -> Result<Vec<Move>> {
        let mut moves = Vec::new();
        for item in items {
            if item.cmd == Cmd::Fixup && item.flag != Flag::None {
                bail!(
                    "`fixup -C` and `fixup -c` are not available in a workspace; nothing was changed"
                );
            }
            match item.cmd {
                Cmd::Noop | Cmd::Drop | Cmd::Comment => {}
                Cmd::Exec | Cmd::Break => moves.push(item),
                Cmd::Label | Cmd::Reset | Cmd::Merge | Cmd::UpdateRef => bail!(
                    "'{}' is not available in a workspace; use pick, reword, edit, squash, fixup, drop, exec or break; nothing was changed",
                    item.cmd.word()
                ),
                _ => {
                    let id = item.id.ok_or_else(|| {
                        anyhow!("a command without a commit; nothing was changed")
                    })?;
                    self.usable(&id, &names.subject(&id)?)?;
                    moves.push(item);
                }
            }
        }
        Ok(moves)
    }
}

fn edit_todo(ws: &Workspace, store: &LocalStore) -> Result<()> {
    local_merge::edit_todo(ws, |branch, todo| {
        let published = store.compared_to(branch)?;
        if published.is_none() && !store.standalone() {
            bail!("the rebase has no published tip");
        }
        let names = Named {
            store,
            branch: branch.to_string(),
        };
        let mut text = todo::sheet(&names, todo, true)?;
        text.push_str(&todo::edit_help(false));
        let edited = edit_sheet(ws, &text)?;
        let items = todo::parse(&names, &todo::stripspace(&edited), true)
            .map_err(|errors| anyhow!("{}\nnothing was changed", errors.join("\n")))?;
        Guard::new(store, published)?.moves(&names, items)
    })
}

pub fn rebase(backend: &dyn Backend, ws: &Workspace, args: &RebaseArgs) -> Result<()> {
    args.refuse_unsupported();
    refuse_unbuilt(args)?;
    let Some(store) = LocalStore::open(ws) else {
        bail!(
            "`pyn rebase` works on the local commits of a workspace that keeps them; `pyn migrate` converts an older one"
        );
    };
    if args.abort || args.continue_rebase || args.skip || args.quit || args.edit_todo {
        if autostash::waiting(ws) && args.abort {
            return autostash::put_back(backend, ws, &store);
        }
        if autostash::waiting(ws) && args.quit {
            return autostash::ended(ws, autostash::keep(ws, &store));
        }
        local_merge::require_op(ws, Op::Rewrite)?;
        return if args.abort {
            local_merge::abort(backend, ws)
        } else if args.quit {
            local_merge::quit(ws)
        } else if args.edit_todo {
            edit_todo(ws, &store)
        } else if args.skip {
            local_merge::skip(backend, ws)
        } else {
            local_merge::finish(backend, ws, None, false)
        };
    }
    merging::refuse_during_merge(ws, "rebase")?;
    if autostash::wanted(
        &store,
        (args.autostash, args.no_autostash),
        "rebase.autoStash",
    )? {
        autostash::put_aside(backend, ws, &store)?;
    } else if let Some(why) = autostash::unclean(ws)? {
        return Err(Rejected(format!("error: cannot rebase: {why}")).into());
    }
    let result = start(backend, ws, &store, args);
    // Nothing to replay, or a refusal; a run that ended or stopped has seen to it.
    autostash::settle(result, autostash::put_back(backend, ws, &store))
}

/// A rebase with nothing to replay: the branch moves to the new base, as `pyn merge` fast-forwards.
fn move_to(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    branch: &str,
    (tip, base): (ObjectId, ObjectId),
    source: Option<&String>,
) -> Result<()> {
    let incoming = store
        .repo()
        .flatten_work(store.tree_of(Some(base))?.as_ref(), &Pathspec::default())?;
    pyn_gitwork::check_paths(incoming.keys().map(Vec::as_slice))?;
    ws.check_collisions(incoming.keys())?;
    local_switch::bring_to(backend, ws, store, (Some(tip), &base))?;
    let earlier = forwarded::standing(store, branch);
    let (from, onto) = (source.map_or("HEAD", String::as_str), base.to_hex());
    let mut moves = vec![(base, format!("rebase (start): checkout {from}"))];
    if branch != DETACHED {
        let back = format!("rebase (finish): returning to refs/heads/{branch}");
        moves.push((base, back));
    }
    let reason = Reason::head_only(moves).with_own(
        tip,
        vec![(
            base,
            format!("rebase (finish): refs/heads/{branch} onto {onto}"),
        )],
    );
    store.move_branch((branch, "rebasing"), Expect::Id(tip), &base, reason)?;
    if source.is_some() && ancestors(store.repo(), &base)?.contains(&tip) {
        forwarded::note(store, branch, (&tip, &base), earlier)?;
    }
    println!("Successfully rebased and updated refs/heads/{branch}.");
    Ok(())
}

/// Switches to the branch to rebase, once nothing is left that could refuse the rebase.
fn enter(backend: &dyn Backend, ws: &Workspace, branch: &str) -> Result<()> {
    if branch::name(Some(ws)) == branch {
        return Ok(());
    }
    let switch = branch::SwitchArgs {
        start: Some(branch.to_string()),
        create: None,
        force_create: None,
        orphan: None,
        force: false,
        detach: false,
        recurse_submodules: false,
        no_recurse_submodules: false,
        guess: false,
        no_guess: false,
        quiet: false,
        track: branch::TrackArgs::default(),
    };
    branch::switch_command(backend, Some(ws), switch)
}

/// The branch that `typed` names and its tip, found without switching to it, and whether only the server has it yet.
fn locate(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    typed: &str,
) -> Result<(String, ObjectId, bool)> {
    let here = branch::name(Some(ws));
    if typed != here && store.exact_tip(typed)?.is_none() {
        let name = match typed {
            "-" => branch::previous(ws).context("no previous branch to switch to")?,
            _ => local_switch::before(store, typed.to_string()),
        };
        let api = backend.pyn_server("rebase")?;
        return match local_switch::find_target(backend, api, ws, store, &name)? {
            Some((name, Target::Local(tip))) => Ok((name, tip, false)),
            Some((name, Target::Remote(tip))) => Ok((name, tip, true)),
            _ => bail!("no such branch: '{typed}'; nothing was changed"),
        };
    }
    match store.tip(typed)? {
        Some(tip) => Ok((typed.to_string(), tip, false)),
        None => bail!("branch '{typed}' has no local commits"),
    }
}

/// Plans the rebase and runs it.
fn start(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    args: &RebaseArgs,
) -> Result<()> {
    let here = branch::name(Some(ws));
    let typed = args.branch.as_ref().unwrap_or(&here);
    let (branch, tip, only_on_server) = locate(backend, ws, store, typed)?;
    if branch != here {
        crate::work_trees::refuse_switch(ws, &branch)?;
    }
    let published = match only_on_server {
        true => Some(tip),
        false => store.compared_to(&branch)?,
    };
    if published.is_none() && !store.standalone() {
        bail!("branch '{branch}' has not been fetched yet; run `pyn fetch` first");
    }
    let names = Named {
        store,
        branch: branch.clone(),
    };
    let named = |spec: &Option<String>, what: &str, default: Option<ObjectId>| match spec {
        Some(s) => names
            .find(s)
            .ok_or_else(|| anyhow!("{what} '{s}'; nothing was changed")),
        None => default.context(
            "no server branch to rebase onto; name a branch or commit: `pyn rebase <upstream>`",
        ),
    };
    let upstream = named(&args.upstream, "invalid upstream", published)?;
    let base = named(
        &args.onto,
        "does not point to a valid commit",
        Some(upstream),
    )?;
    let repo = store.repo();
    let guard = Guard::new(store, published)?;
    let range = walk(repo, &[tip], ancestors(repo, &upstream)?)?;
    for id in &range {
        guard.usable(id, &names.subject(id)?)?;
    }
    if let Some(published) = published
        && !ancestors(repo, &base)?.contains(&published)
    {
        bail!(
            "the new base does not contain the published tip {}, so the result could not be pushed; nothing was changed",
            short(&published.to_hex())
        );
    }
    let sheet_run = args.interactive || args.autosquash || !args.exec.is_empty();
    if range.is_empty() {
        enter(backend, ws, &branch)?;
        if base == tip {
            println!("Current branch {branch} is up to date.");
            return Ok(());
        }
        let source = args.onto.as_ref().or(args.upstream.as_ref());
        return move_to(backend, ws, store, &branch, (tip, base), source);
    }
    if !sheet_run && args.onto.is_none() && ancestors(repo, &tip)?.contains(&upstream) {
        if !args.no_ff {
            enter(backend, ws, &branch)?;
            println!("Current branch {branch} is up to date.");
            return Ok(());
        }
        println!("Current branch {branch} is up to date, rebase forced.");
    }
    let who = signature(backend, Some(ws))?;
    let mut items: Vec<Item> = range.into_iter().map(Item::pick).collect();
    if args.autosquash && !args.no_autosquash {
        items = todo::autosquash(&names, items, false)?;
    }
    if !args.exec.is_empty() {
        items = todo::with_exec(items, &args.exec);
    }
    if args.interactive {
        let (upstream, tip) = (upstream.to_hex(), tip.to_hex());
        let span = format!(
            "{}..{}",
            upstream.get(..7).unwrap_or(&upstream),
            tip.get(..7).unwrap_or(&tip)
        );
        let text = todo::editor_text(&names, &items, &span, &base)?;
        let edited = edit_sheet(ws, &text)?;
        items = todo::parse(&names, &todo::stripspace(&edited), false)
            .map_err(|errors| anyhow!("{}\nnothing was changed", errors.join("\n")))?;
        if items.iter().all(|i| !i.counts()) {
            bail!("nothing to do");
        }
    }
    let moves = guard.moves(&names, items)?;
    enter(backend, ws, &branch)?;
    let start = match args.onto.as_ref().or(args.upstream.as_ref()) {
        Some(typed) => typed.clone(),
        None => base.to_hex(),
    };
    local_merge::begin_rewrite(
        backend,
        ws,
        store,
        &branch,
        Rewrite {
            moves,
            base,
            start,
            tip,
            published: published.unwrap_or(tip),
            no_ff: args.no_ff,
        },
        &who,
    )
}
