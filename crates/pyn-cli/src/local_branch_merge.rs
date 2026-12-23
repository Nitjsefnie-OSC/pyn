//! `pyn merge` in a workspace with local commits (docs/concepts/merging.md): git's merge, made in the local store and
//! published by `pyn push`. The server's lock and policy rules apply when it is pushed.

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use pyn_git::Expect;
use pyn_gitwork::Pathspec;
use pyn_object::{Commit, Kind, ObjectId, Signature};
use pyn_proto::{ActivePolicy, PolicySource};

use crate::backend::Backend;
use crate::client::Api;
use crate::git_home::clean_message;
use crate::local_commit::{author, require_identity, signature};
use crate::local_refs::Reason;
use crate::local_store::{ALGORITHM, Files, LocalStore, build_trees};
use crate::local_sync::{Joined, Judge, Rejected};
use crate::merging::MergeArgs;
use crate::policy::{POLICY_PATH, Policy};
use crate::snapshot::{self, short};
use crate::workspace::Workspace;
use crate::{autostash, branch, forwarded, local_merge, local_switch, local_tags};

/// How deep the bases of a criss-cross merge are merged, as the server does.
const MAX_BASE_DEPTH: u8 = 4;

/// What the person named, for the default message and the hints.
enum Source {
    Local(String),
    Remote(String),
    Tag(String),
    Commit(String),
}

impl Source {
    fn label(&self) -> String {
        match self {
            Source::Local(n) | Source::Tag(n) | Source::Commit(n) => n.clone(),
            Source::Remote(n) => format!("origin/{n}"),
        }
    }

    fn message(&self, into: &str) -> String {
        let what = match self {
            Source::Local(n) => format!("branch '{n}'"),
            Source::Remote(n) => format!("remote-tracking branch 'origin/{n}'"),
            Source::Tag(n) => format!("tag '{n}'"),
            Source::Commit(n) => format!("commit '{n}'"),
        };
        match into {
            "main" | "master" => format!("Merge {what}"),
            _ => format!("Merge {what} into {into}"),
        }
    }
}

/// A local branch, a tracking branch, a tag or commit of the store, else a server branch or commit, fetched.
fn source_of(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    store: &LocalStore,
    spec: &str,
) -> Result<(ObjectId, Source)> {
    let current = branch::name(Some(ws));
    let named = local_switch::before(store, spec.to_string());
    let spec = named.as_str();
    if let Some(tip) = store.tip(spec).ok().flatten() {
        return Ok((tip, Source::Local(spec.to_string())));
    }
    if let Some(name) = spec.strip_prefix("origin/")
        && let Some(tip) = store.remote_tip(name).ok().flatten()
    {
        return Ok((tip, Source::Remote(name.to_string())));
    }
    if local_tags::expand(store, spec)?.is_some() {
        let id = local_switch::resolve(store, ws, spec)?;
        let source = match spec.contains("@{") {
            true => Source::Commit(spec.to_string()),
            false => Source::Tag(spec.to_string()),
        };
        return Ok((id, source));
    }
    let found = branch::find(api, spec);
    if matches!(found, Ok(Some(_))) {
        store.fetch(backend, &[spec.to_string()], &current)?;
        let tip = store
            .remote_tip(spec)?
            .with_context(|| format!("branch '{spec}' has no commits yet"))?;
        return Ok((tip, Source::Remote(spec.to_string())));
    }
    if let Ok(id) = local_switch::resolve(store, ws, spec) {
        return Ok((id, Source::Commit(spec.to_string())));
    }
    found?;
    if snapshot::parse_commit(spec).is_some() {
        let id = crate::local_store::parse_id(&snapshot::resolve(backend, spec)?)?;
        store.fetch(backend, &[], &current)?;
        if store.has(&id)? {
            return Ok((id, Source::Commit(spec.to_string())));
        }
    }
    bail!("{spec} - not something we can merge")
}

fn files_of(store: &LocalStore, commit: Option<ObjectId>) -> Result<Files> {
    let tree = store.tree_of(commit)?;
    Ok(store
        .repo()
        .flatten(tree.as_ref(), &Pathspec::default())?
        .into_iter()
        .collect())
}

/// The policy the server applies to commits that have no policy file; `None` once its default branch has a valid file,
/// as it then names only that one, and when a rule does not compile.
fn unfiled_policy(api: &Api) -> Result<Option<Policy>> {
    let active: ActivePolicy = api.send(api.get(&api.repo_route("/policy")?))?.json()?;
    Ok(match active.source {
        PolicySource::Initial => Policy::of_active(&active),
        PolicySource::File => None,
    })
}

/// Per path whether it is shared, under the later policy of the two sides' newest server commits; a path neither has
/// takes the mode the local branch's policy file gives it. When neither side has a policy file, the server's policy for
/// such commits decides, and with no server the path is shared. A path left out is exclusive, or has its old name's mode
/// when only its case changed.
fn modes(
    backend: &dyn Backend,
    api: &Api,
    store: &LocalStore,
    here: &str,
    (ours, theirs): (ObjectId, ObjectId),
) -> Result<HashMap<String, bool>> {
    let stored = store.on_server()?;
    let mut sides = Vec::new();
    for tip in [theirs, ours] {
        let mut at = Some(tip);
        while let Some(id) = at.filter(|id| !stored.contains(id)) {
            at = store.repo().commit(&id)?.parents.first().copied();
        }
        let Some(at) = at else { continue };
        let (_, snap) = backend.snapshot(Some(&at.to_hex()))?;
        let policy = snap
            .iter()
            .find(|e| e.path == POLICY_PATH)
            .map_or(0, |e| e.revision.unwrap_or_default());
        sides.push((policy, snap));
    }
    sides.sort_by_key(|(policy, _)| *policy);
    let mut modes: HashMap<String, bool> = sides
        .into_iter()
        .flat_map(|(_, snap)| snap)
        .map(|e| (e.path, e.mode == pyn_proto::Mode::Shared))
        .collect();
    let (mine, other) = (files_of(store, Some(ours))?, files_of(store, Some(theirs))?);
    let unlisted: Vec<String> = mine
        .keys()
        .chain(other.keys())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .filter(|path| !modes.contains_key(path))
        .collect();
    if unlisted.is_empty() {
        return Ok(modes);
    }
    let filed = [&mine, &other]
        .iter()
        .any(|files| files.contains_key(POLICY_PATH.as_bytes()));
    let policy = if filed {
        store.policy_at_tip(here)?
    } else if store.standalone() {
        Some(Policy::shared())
    } else {
        unfiled_policy(api)?
    };
    if let Some(policy) = policy {
        for path in unlisted {
            let shared = policy.mode_for(&path) == pyn_proto::Mode::Shared;
            modes.insert(path, shared);
        }
    }
    Ok(modes)
}

/// Whether some path was changed by both sides since `base`, which needs its mode to be decided.
fn both_changed(
    store: &LocalStore,
    base: Option<ObjectId>,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<bool> {
    let (b, o, t) = (
        files_of(store, base)?,
        files_of(store, Some(ours))?,
        files_of(store, Some(theirs))?,
    );
    Ok(o.iter().any(|(path, mine)| {
        t.get(path)
            .is_some_and(|other| other != mine && b.get(path) != Some(mine))
    }))
}

/// Merges `ours` and `theirs` over `base`; an exclusive file both changed is a conflict even under the person's lock.
fn join(
    backend: &dyn Backend,
    store: &LocalStore,
    (modes, folds): (&HashMap<String, bool>, bool),
    (base, ours, theirs): (Option<ObjectId>, ObjectId, ObjectId),
    labels: (&str, &str),
) -> Result<Joined> {
    let mut judge = Judge::new(backend, theirs);
    judge.preset(modes.clone());
    judge.fold_names(folds);
    store.join_judged(backend, &mut judge, (base, ours, theirs), labels)
}

/// The one base to merge over: of several, they are merged into a commit that no ref keeps, conflicts staying in it.
fn single_base(
    backend: &dyn Backend,
    store: &LocalStore,
    (modes, folds): (&HashMap<String, bool>, bool),
    bases: &[ObjectId],
    depth: u8,
) -> Result<Option<ObjectId>> {
    let Some((first, rest)) = bases.split_first() else {
        return Ok(None);
    };
    let mut merged = *first;
    for next in rest {
        let inner = store.merge_bases(merged, *next)?;
        let base = match depth < MAX_BASE_DEPTH {
            true => single_base(backend, store, (modes, folds), &inner, depth + 1)?,
            false => None,
        };
        let labels = ("Temporary merge branch 1", "Temporary merge branch 2");
        let mut joined = join(
            backend,
            store,
            (modes, folds),
            (base, merged, *next),
            labels,
        )?;
        for (path, conflict) in &joined.conflicts {
            if let (Some(bytes), Some(mut entry)) = (&conflict.working, conflict.placeholder) {
                entry.id = store.repo().objects().write(Kind::Blob, bytes)?;
                joined.files.insert(path.clone(), entry);
            }
        }
        let nobody = Signature {
            name: b"pyn".to_vec(),
            email: b"pyn".to_vec(),
            time: 0,
            offset_minutes: 0,
        };
        merged = commit(
            store,
            &joined.files,
            vec![merged, *next],
            (&nobody, &nobody),
            b"virtual base\n".to_vec(),
        )?;
    }
    Ok(Some(merged))
}

fn commit(
    store: &LocalStore,
    files: &Files,
    parents: Vec<ObjectId>,
    (author, who): (&Signature, &Signature),
    message: Vec<u8>,
) -> Result<ObjectId> {
    let (tree, trees) = build_trees(files)?;
    let objects = store.repo().objects();
    for (_, body) in trees {
        objects.write(Kind::Tree, &body)?;
    }
    let record = Commit {
        tree,
        parents,
        author: author.clone(),
        committer: who.clone(),
        extra_headers: Vec::new(),
        message,
    };
    Ok(objects.write(Kind::Commit, &record.encode(ALGORITHM)?)?)
}

/// The paths that differ between two sets of files.
fn changed<'a>(from: &'a Files, to: &'a Files) -> BTreeSet<&'a Vec<u8>> {
    from.keys()
        .chain(to.keys())
        .filter(|p| from.get(*p) != to.get(*p))
        .collect()
}

fn print_paths(from: &Files, to: &Files) {
    for path in changed(from, to) {
        println!(" {}", String::from_utf8_lossy(path));
    }
}

fn print_preview(
    source: &str,
    into: &str,
    outcome: &str,
    (from, to): (&Files, &Files),
    conflicts: &BTreeSet<&Vec<u8>>,
) {
    println!("Merging {source} into {into}");
    println!("{outcome}");
    let name = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
    let mut rows: Vec<Vec<String>> = changed(from, to)
        .into_iter()
        .filter(|p| !conflicts.contains(p))
        .map(|p| {
            let how = if to.contains_key(p) {
                "changed"
            } else {
                "removed"
            };
            vec![how.to_string(), name(p)]
        })
        .collect();
    rows.extend(
        conflicts
            .iter()
            .map(|p| vec!["conflict".to_string(), name(p)]),
    );
    if !rows.is_empty() {
        println!("{}", crate::table::shown(&["RESULT", "PATH"], &rows));
    }
}

/// `aside` puts uncommitted changes aside first, once it is known that there is something to merge.
/// When the branch could not be moved, puts the files back where the branch still is, so they do not pass for its own.
fn undo_on_failure(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (from, back): (Option<ObjectId>, Option<ObjectId>),
    moved: Result<()>,
) -> Result<()> {
    let Err(e) = moved else { return Ok(()) };
    let Some(back) = back else { return Err(e) };
    match local_switch::bring_to(backend, ws, store, (from, &back)) {
        Ok(()) => Err(e),
        Err(undo) => Err(e.context(format!("the files could not be put back either: {undo:#}"))),
    }
}

pub fn run(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    args: &MergeArgs,
    aside: bool,
) -> Result<()> {
    let spec = args
        .source
        .as_deref()
        .context("specify a branch to merge; see `pyn branch`")?;
    let here = branch::name(Some(ws));
    let store = LocalStore::open_or_create(ws, &here)?;
    let ours = store.tip(&here)?;
    let (theirs, source) = source_of(backend, api, ws, &store, spec)?;
    if let Some(ours) = ours
        && store.ancestors(Some(ours))?.contains(&theirs)
    {
        println!("Already up to date.");
        return Ok(());
    }
    let forward = match ours {
        Some(ours) => store.ancestors(Some(theirs))?.contains(&ours),
        None => true,
    };
    if args.ff_only && !forward {
        bail!("Not possible to fast-forward, aborting.");
    }
    let incoming = files_of(&store, Some(theirs))?;
    let wanted = || {
        incoming
            .iter()
            .filter(|(p, e)| !pyn_gitwork::skip_entry(p, e.mode))
    };
    pyn_gitwork::check_paths(wanted().map(|(p, _)| p.as_slice()))?;
    ws.check_collisions(wanted().map(|(p, _)| p))?;
    let before = files_of(&store, ours)?;
    let was = ours.map_or(Expect::Absent, Expect::Id);

    if forward && (!args.no_ff || ours.is_none()) {
        if args.preview {
            print_preview(
                spec,
                &here,
                "Fast-forward",
                (&before, &incoming),
                &BTreeSet::new(),
            );
            return Ok(());
        }
        if aside {
            autostash::put_aside(backend, ws, &store)?;
        }
        local_switch::bring_to(backend, ws, &store, (ours, &theirs))?;
        let earlier = forwarded::standing(&store, &here);
        let why = format!("merge {spec}: Fast-forward");
        let moved = store.move_branch((&here, "merging"), was, &theirs, Reason::new(&theirs, &why));
        undo_on_failure(backend, ws, &store, (Some(theirs), ours), moved)?;
        if let Some(ours) = ours {
            forwarded::note(&store, &here, (&ours, &theirs), earlier)?;
        }
        let from = ours.map_or_else(String::new, |o| short(&o.to_hex()).to_string());
        println!("Updating {from}..{}\nFast-forward", short(&theirs.to_hex()));
        print_paths(&before, &incoming);
        return Ok(());
    }
    let ours = ours.context("the current branch has no commit to merge into")?;
    let bases = store.merge_bases(ours, theirs)?;
    let first = bases.first().copied();
    let needed = bases.len() > 1 || both_changed(&store, first, ours, theirs)?;
    let modes = match needed {
        true => modes(backend, api, &store, &here, (ours, theirs))?,
        false => HashMap::new(),
    };
    let how = (&modes, ws.case_insensitive()?);
    let base = single_base(backend, &store, how, &bases, 0)?;
    let label = source.label();
    let joined = join(backend, &store, how, (base, ours, theirs), ("HEAD", &label))?;
    if !joined.tangled.is_empty() {
        return Err(Rejected(format!(
            "error: the merge would put a file and a folder under the same name; nothing was changed\n\t{}",
            joined.tangled.join("\n\t")
        ))
        .into());
    }
    if args.preview {
        let conflicts: BTreeSet<&Vec<u8>> = joined.conflicts.keys().collect();
        let outcome = if conflicts.is_empty() {
            "Merge commit"
        } else {
            "Conflicts"
        };
        print_preview(spec, &here, outcome, (&before, &joined.files), &conflicts);
        return Ok(());
    }
    require_identity(&store)?;
    if aside {
        autostash::put_aside(backend, ws, &store)?;
    }
    let message = if args.message.is_empty() {
        source.message(&here)
    } else {
        args.message.join("\n\n")
    };
    for path in changed(&before, &joined.files) {
        if joined.files.get(path) != incoming.get(path) && !joined.conflicts.contains_key(path) {
            println!("Auto-merging {}", String::from_utf8_lossy(path));
        }
    }
    // An older server takes a merge only once it holds the merged commits.
    let unpublished = !store.standalone()
        && !store.on_server()?.contains(&theirs)
        && !crate::packed::capabilities(api).is_some_and(|c| c.push_side_commits);
    let hint = || {
        if unpublished {
            let name = match &source {
                Source::Local(n) => n.as_str(),
                _ => "<branch>",
            };
            eprintln!(
                "hint: The server lacks the merged commits, which `pyn push` of '{here}' needs: run `pyn push origin {name}` first."
            );
        }
    };

    if !joined.conflicts.is_empty() || args.no_commit {
        let stop = local_merge::Stop {
            orig: ours,
            theirs,
            message: String::from_utf8_lossy(&clean_message(&[message])).into_owned(),
        };
        local_merge::record_merge(backend, ws, &store, &here, stop, &joined, true)?;
        hint();
        if joined.conflicts.is_empty() {
            println!(
                "Automatic merge went well; stopped before committing as requested.\n\
                 Conclude it with `pyn commit`, or give it up with `pyn merge --abort`."
            );
            return Ok(());
        }
        println!(
            "{}",
            local_merge::stopped_text(&joined, "pyn merge --abort")
        );
        crate::workspace_lock::exit(1);
    }
    let who = signature(backend, Some(ws))?;
    let tip = commit(
        &store,
        &joined.files,
        vec![ours, theirs],
        (&author(&store, &who)?, &who),
        clean_message(&[message]),
    )?;
    local_switch::bring_to(backend, ws, &store, (Some(ours), &tip))?;
    let why = format!("merge {spec}: Merge made by the 'ort' strategy.");
    let moved = store.move_branch((&here, "merging"), was, &tip, Reason::new(&tip, &why));
    undo_on_failure(backend, ws, &store, (Some(tip), Some(ours)), moved)?;
    println!("Merge made by the 'ort' strategy.");
    print_paths(&before, &joined.files);
    hint();
    Ok(())
}
