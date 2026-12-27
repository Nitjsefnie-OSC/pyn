//! `pyn reset` in a `local_store` workspace: drops unpublished local commits, keeping or discarding their changes.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Args};
use pyn_gitwork::{Entry, Pathspec};
use pyn_object::ObjectId;
use pyn_proto as api;

use crate::backend::Backend;
use crate::edit_base::{self, MadeOn};
use crate::git_home::Exits;
use crate::lines::Lines;
use crate::local_merge::flat;
use crate::local_refs::Reason;
use crate::local_store::{Files, LocalStore};
use crate::local_sync::api_mode;
use crate::snapshot::{self, Base, short};
use crate::spelling::Names;
use crate::staging::{self, Index};
use crate::taken::{self, Fate, Taken};
use crate::workspace::{FileState, Workspace, hash_of, set_read_only};
use crate::{branch, local_switch, localfile, merging, sync};

/// As in git the modes are alternatives and the last one given wins, so each overrides all of them.
const MODES: [&str; 5] = ["soft", "mixed", "hard", "keep", "merge"];

#[derive(Args, Debug, Default)]
#[command(group(ArgGroup::new("mode").args(MODES)))]
pub struct ResetArgs {
    /// Move only the branch; the index and files stay (a workspace: keep the dropped commits' changes staged).
    #[arg(long, overrides_with_all = MODES)]
    soft: bool,
    /// Reset the index too, keeping the files (the default).
    #[arg(long, overrides_with_all = MODES)]
    mixed: bool,
    /// Reset the index and the files, discarding local changes.
    #[arg(long, overrides_with_all = MODES)]
    hard: bool,
    /// Git repository: reset, but stop if a file with local changes would be overwritten.
    #[arg(long, overrides_with_all = MODES)]
    keep: bool,
    /// Git repository: reset, keeping files whose changes are not staged; stop if one would be overwritten.
    #[arg(long, overrides_with_all = MODES)]
    merge: bool,
    /// Git repository: do not list the changes left unstaged.
    #[arg(short, long)]
    pub(crate) quiet: bool,
    /// Choose the hunks to unstage, one at a time (a git repository only).
    #[arg(short, long)]
    pub(crate) patch: bool,
    /// Workspace: skip the typed confirmation of --hard.
    #[arg(long)]
    pub(crate) yes: bool,
    /// Update the checked-out submodules to the commits the result records (a git repository only).
    #[arg(long, overrides_with = "no_recurse_submodules")]
    pub(crate) recurse_submodules: bool,
    #[arg(long, overrides_with = "recurse_submodules")]
    pub(crate) no_recurse_submodules: bool,

    /// A revision (a workspace: HEAD, HEAD~N, a hash, a tag or `origin/<branch>` naming an unpublished local commit
    /// or the last published one; in a repository with no server any commit); default HEAD. On a git repository, paths may follow it.
    pub(crate) revs: Vec<String>,
    /// Git repository: reset only the index entries of these paths.
    #[arg(last = true)]
    pub(crate) paths: Vec<String>,
    #[command(flatten)]
    pathspec_file: crate::pathspec::PathspecFile,
}

impl ResetArgs {
    /// Fills in the pathspecs a `--pathspec-from-file` names.
    pub fn expand_pathspec_file(&mut self) -> anyhow::Result<()> {
        let conflict = self.patch.then_some("--patch");
        if self.pathspec_file.pathspec_from_file.is_some() && self.revs.len() > 1 {
            self.paths.extend(self.revs.drain(1..));
        }
        self.pathspec_file.expand(&mut self.paths, conflict)
    }

    /// `reset --merge -q [<rev>]`, which cherry-pick uses to put the index and work tree back.
    pub(crate) fn quiet_merge(rev: Option<&str>) -> Self {
        Self {
            merge: true,
            quiet: true,
            revs: rev.map(str::to_string).into_iter().collect(),
            ..Self::default()
        }
    }

    /// `reset --hard -q [<rev>]`, which rebase uses to drop a stopped pick or to go back.
    pub(crate) fn quiet_hard(rev: Option<&str>) -> Self {
        Self {
            hard: true,
            quiet: true,
            revs: rev.map(str::to_string).into_iter().collect(),
            ..Self::default()
        }
    }

    pub(crate) fn kind(&self) -> crate::git_home::ResetKind {
        use crate::git_home::ResetKind;
        match () {
            _ if self.soft => ResetKind::Soft,
            _ if self.hard => ResetKind::Hard,
            _ if self.keep => ResetKind::Keep,
            _ if self.merge => ResetKind::Merge,
            _ => ResetKind::Mixed,
        }
    }

    pub(crate) fn mixed(&self) -> bool {
        self.mixed
    }

    /// Whether a mode flag was given, since `--patch` takes none.
    pub(crate) fn has_mode(&self) -> bool {
        self.soft || self.mixed || self.hard || self.keep || self.merge
    }

    /// The one revision a workspace takes; git's other forms need a git repository.
    fn commit(&self) -> Result<Option<&str>> {
        if self.patch
            || self.keep
            || self.merge
            || self.quiet
            || self.recurse_submodules
            || !self.paths.is_empty()
            || self.revs.len() > 1
        {
            bail!(
                "`--patch`, `--keep`, `--merge`, `-q`, paths and more than one revision need a git repository; \
                 a workspace resets to one commit"
            );
        }
        Ok(self.revs.first().map(String::as_str))
    }
}

#[derive(PartialEq, Eq)]
enum Kind {
    Soft,
    Mixed,
    Hard,
}

/// The commits the local branch may move back to: its unpublished first-parent chain and the published tip.
fn candidates(
    store: &LocalStore,
    tip: ObjectId,
    published: Option<ObjectId>,
) -> Result<Vec<ObjectId>> {
    let known = store.ancestors(published)?;
    let mut out = vec![];
    let mut at = Some(tip);
    while let Some(id) = at {
        out.push(id);
        if known.contains(&id) {
            break;
        }
        at = store.repo().commit(&id)?.parents.first().copied();
    }
    if let Some(p) = published
        && !out.contains(&p)
    {
        out.push(p);
    }
    Ok(out)
}

fn pick(
    store: &LocalStore,
    ws: &Workspace,
    text: &str,
    tip: ObjectId,
    (chain, published): (&[ObjectId], Option<ObjectId>),
) -> Result<ObjectId> {
    let stored = |hash: &str| {
        let found = store.repo().resolve(hash);
        found.map_err(|_| anyhow::anyhow!("{text} is not a commit of this repository"))
    };
    let id = match snapshot::parse_commit(text) {
        Some(found) => {
            let start = match &found.base {
                Base::Head => tip,
                Base::Hash(h) if store.standalone() => stored(h)?,
                Base::Hash(h) => {
                    let hits: Vec<&ObjectId> = chain
                        .iter()
                        .filter(|c| c.to_hex().starts_with(h.as_str()))
                        .collect();
                    match hits.as_slice() {
                        [one] => **one,
                        _ => stored(h)?,
                    }
                }
            };
            found.follow(text, start, |id| Ok(store.repo().commit(id)?.parents))?
        }
        None => local_switch::resolve(store, ws, text).map_err(|_| {
            anyhow::anyhow!(
                "{text} is not a commit; use HEAD, HEAD~N, a commit hash, a tag or origin/<branch>"
            )
        })?,
    };
    // A commit on no branch, such as one the reflog names, fits when it builds on the published tip.
    let builds_on = |p| anyhow::Ok(store.ancestors(Some(id))?.contains(&p));
    if !store.standalone()
        && !chain.contains(&id)
        && !published.map(builds_on).transpose()?.unwrap_or(false)
    {
        bail!(
            "{text} is not an unpublished local commit or the published tip; only those can be reset to"
        );
    }
    Ok(id)
}

/// The file or link that stands where a folder of `path` has to be, if there is one.
fn file_above(ws: &Workspace, path: &str) -> Option<String> {
    path.match_indices('/')
        .filter_map(|(at, _)| path.get(..at))
        .find(|folder| localfile::exists(&ws.abs(folder)))
        .map(str::to_string)
}

type State = BTreeMap<String, FileState>;

/// The exclusive files among `paths` that are at a version that `pyn lock` or `pyn update` brought in, newer than the
/// branch, when it goes from `tip` to `target`, whose files and revisions are given: the copy here is of that version, or
/// what the local commits changed was made on it. `target`'s own replaces it unless it is an earlier one. Second, the
/// files whose version the server did not tell.
fn brought_in(
    (backend, ws, store): (&dyn Backend, &Workspace, &LocalStore),
    state: &State,
    (tip, target): (ObjectId, ObjectId),
    (wanted, revisions): (&Files, &BTreeMap<String, Option<u64>>),
    paths: &[&str],
) -> Result<(State, Vec<(String, u64)>)> {
    let mut unknown = Vec::new();
    if paths.is_empty() {
        return Ok((State::new(), unknown));
    }
    let own = flat(store, Some(tip))?;
    let mut under = Vec::new();
    for id in local_switch::newest_known(store, &tip, &store.on_server()?)? {
        under.push((id, flat(store, Some(id))?));
    }
    let (mut made_on, mut here, mut committed) = (MadeOn::new(store), State::new(), Vec::new());
    for path in paths {
        let entry = own.get(path.as_bytes());
        let known = state.get(*path);
        // The copy is not of the version the commits have, so what they were made on says nothing about it.
        if let Some(known) = known.filter(|k| !taken::is_at(k, entry)) {
            here.insert(path.to_string(), known.clone());
            continue;
        }
        // What a merge took from the server goes with the merge.
        let of_server = |(_, files): &(ObjectId, Files)| files.get(path.as_bytes()) == entry;
        if under.iter().any(of_server) {
            continue;
        }
        let base = match known {
            Some(known) => known.revision,
            None => {
                let content = edit_base::key(entry.map(|e| &e.id));
                made_on.of(tip, path, &content)?
            }
        };
        let there = revisions.get(*path).copied().flatten();
        if let Some(base) = base.filter(|b| *b > there.unwrap_or(0)) {
            committed.push((path.to_string(), base));
        }
    }
    let mut lines = Lines::new(backend, ws, Some(store));
    lines.find(&committed, &[])?;
    let mut bases = State::new();
    for (path, base) in committed {
        let Some(line) = lines.of(&path, base)? else {
            unknown.push((path, base));
            continue;
        };
        let version = FileState {
            revision: Some(base),
            hash: line.content.clone(),
            legacy: false,
            mode: "exclusive".into(),
            file_mode: line.file_mode,
            base: None,
            exclusive_hash: None,
        };
        bases.insert(path, version);
    }
    let carried = |taken: &Taken, path: &str| {
        let content = wanted.get(path.as_bytes()).map(|e| e.id.to_hex());
        taken.fate(path, content.as_deref()) == Some(Fate::Carried)
    };
    let taken = Taken::find((backend, ws), store, &here, (tip, &own), &[target], true)?;
    here.retain(|path, _| carried(&taken, path));
    for (id, files) in &under {
        let taken = Taken::find((backend, ws), store, &bases, (*id, files), &[target], true)?;
        bases.retain(|path, _| carried(&taken, path));
    }
    here.extend(bases);
    Ok((here, unknown))
}

pub fn reset(backend: &dyn Backend, ws: &Workspace, args: ResetArgs) -> Result<()> {
    merging::refuse_during_merge(ws, "reset")?;
    if args.soft && !crate::unmerged::recorded(ws)?.is_empty() {
        return Err(Exits(
            128,
            "Cannot do a soft reset in the middle of a merge.".into(),
        )
        .into());
    }
    let commit = args.commit()?;
    let kind = match (args.soft, args.hard) {
        (true, _) => Kind::Soft,
        (_, true) => Kind::Hard,
        _ => Kind::Mixed,
    };
    let branch = branch::name(Some(ws));
    let Some(store) = LocalStore::open(ws) else {
        bail!(
            "`pyn reset` works on the local commits of a workspace that keeps them; `pyn migrate` converts an older one"
        );
    };
    // Before any file changes, so a `HEAD` that cannot move stops the reset first.
    store.follow_workspace()?;
    let Some(tip) = store.tip(&branch)? else {
        bail!("branch '{branch}' has no local commits");
    };
    let published = store.published(&branch)?;
    let chain = candidates(&store, tip, published)?;
    let typed = commit.unwrap_or("HEAD");
    let target = pick(&store, ws, typed, tip, (&chain, published))?;
    if kind == Kind::Hard && !args.yes {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            bail!(
                "`--hard` discards local commits and changes and needs confirmation, but there is no terminal to ask on; pass --yes to confirm. Nothing was changed"
            );
        }
        eprint!(
            "This discards local commits and uncommitted changes. Type the branch name to confirm: "
        );
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != branch {
            bail!("not confirmed");
        }
    }
    let repo = store.repo();
    let (t_tree, tip_tree) = (store.tree_of(Some(target))?, store.tree_of(Some(tip))?);
    let mut state = ws.load_state()?;
    let staged = match kind {
        Kind::Soft => Index::load(ws)?,
        // What it says no longer counts, so a damaged one does not stop the reset.
        _ => Index::load(ws).unwrap_or_default(),
    };
    // As in git, a file taken out of the index is not the repository's to delete.
    let let_go: BTreeSet<String> = (staged.entries.iter())
        .filter(|(path, e)| e.deleted && ws.has(path))
        .map(|(path, _)| path.clone())
        .collect();
    let mut index = match kind {
        Kind::Soft => staged,
        _ => Index::default(),
    };
    let wanted = repo.flatten_work(t_tree.as_ref(), &Pathspec::default())?;
    let mut paths: BTreeMap<String, (Option<Entry>, Option<Entry>)> = BTreeMap::new();
    for c in repo.diff_trees(t_tree.as_ref(), tip_tree.as_ref(), &Pathspec::default())? {
        let mode = c.new.or(c.old).map(|e| e.mode);
        if mode.is_some_and(|m| pyn_gitwork::skip_entry(&c.path, m)) {
            continue;
        }
        paths.insert(
            String::from_utf8_lossy(&c.path).into_owned(),
            (c.old, c.new),
        );
    }
    if kind == Kind::Hard {
        for (path, known) in &state {
            let entry = wanted.get(path.as_bytes()).copied();
            let abs = ws.abs(path);
            let same = match (&entry, ws.has(path)) {
                (Some(_), true) => {
                    let (mode, bytes) = localfile::read(&abs)?;
                    !known.changed(mode, &bytes)
                }
                (None, false) => true,
                _ => false,
            };
            if !same {
                paths.entry(path.clone()).or_insert((entry, entry));
            }
        }
    }
    let files = backend.list_files()?;
    let me = backend.whoami()?;
    let (listed, failed) = local_switch::entries_checked(backend, &store, &target)?;
    let served: BTreeMap<String, Option<u64>> = listed
        .into_iter()
        .filter(|e| e.revision != Some(0))
        .map(|e| (e.path, e.revision))
        .collect();
    // The branch may have one shared by a policy older than the server's.
    let listed_exclusive: BTreeSet<&str> = (files.iter())
        .filter(|f| f.mode == api::Mode::Exclusive)
        .map(|f| f.path.as_str())
        .collect();
    let exclusive: Vec<&str> = (paths.keys().map(String::as_str))
        .filter(|path| {
            state.get(*path).is_some_and(taken::is_exclusive) || listed_exclusive.contains(path)
        })
        .filter(|_| !store.standalone())
        .collect();
    if failed && !exclusive.is_empty() {
        bail!(
            "the server did not say which revisions that commit has of these files, so nothing was changed; run the \
             command again:\n\t{}",
            exclusive.join("\n\t")
        );
    }
    let (mut kept, unknown) = brought_in(
        (backend, ws, &store),
        &state,
        (tip, target),
        (&wanted, &served),
        &exclusive,
    )?;
    for (path, version) in &kept {
        if let Some((old, _)) = paths.get_mut(path) {
            *old = Some(taken::entry_of(version)?);
        }
    }
    let mut in_the_way = BTreeSet::new();
    if kind == Kind::Hard {
        let stay = kept.keys().map(String::as_bytes);
        ws.check_collisions(wanted.keys().map(Vec::as_slice).chain(stay))?;
        let here = |kept: bool| {
            paths
                .iter()
                .filter(move |(_, (old, _))| old.is_some() == kept)
                .map(|(p, _)| p.as_str())
        };
        in_the_way = here(true).filter_map(|p| file_above(ws, p)).collect();
        let removed = here(false)
            .filter(|p| !let_go.contains(*p))
            .chain(in_the_way.iter().map(String::as_str));
        ws.check_replacing(
            paths.keys().map(String::as_str),
            here(true),
            &removed.collect(),
        )?;
    }
    if kind == Kind::Hard {
        // Content that cannot be had stops the reset before a file changes.
        for (path, (old, _)) in &paths {
            if let Some(entry) = old
                && !store.has(&entry.id)?
            {
                store.blob(backend, &entry.id.to_hex()).with_context(|| {
                    format!("reading the content of {path}; nothing was changed")
                })?;
            }
        }
    }
    for path in &in_the_way {
        let file = ws.dest(path)?;
        set_read_only(&file, false)?;
        std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
    }
    if kind == Kind::Hard {
        let (removed, written): (Vec<_>, Vec<_>) =
            (paths.iter()).partition(|(p, (old, _))| old.is_none() && !let_go.contains(*p));
        Names::of(ws, &state, &Index::default())?.respell_folders(
            ws,
            &removed.iter().map(|(p, _)| p.as_str()).collect(),
            written.iter().map(|(p, _)| p.as_str()),
        );
    }
    let mut order: Vec<_> = paths.into_iter().collect();
    order.sort_by_key(|(_, (old, _))| old.is_some());
    let mut made_on = MadeOn::new(&store);
    for (path, (old, new)) in order {
        let previous = state.remove(&path);
        let revision = served
            .get(&path)
            .copied()
            .unwrap_or_else(|| previous.as_ref().map_or(Some(0), |k| k.revision));
        let mode = previous.as_ref().map_or_else(
            || {
                files
                    .iter()
                    .find(|f| f.path == path)
                    .map_or("shared", |f| sync::mode_name(f.mode))
                    .to_string()
            },
            |k| k.mode.clone(),
        );
        if kind == Kind::Soft {
            let known = previous.as_ref().and_then(|k| k.revision);
            let at_tip = previous
                .as_ref()
                .is_some_and(|k| taken::is_at(k, new.as_ref()));
            // The copy here may be of another revision than the one the commits changed.
            let base_revision = match at_tip || store.standalone() {
                true => known,
                false => {
                    let content = edit_base::key(new.as_ref().map(|e| &e.id));
                    made_on.of(tip, &path, &content)?.or(known)
                }
            };
            let entry = match new {
                Some(n) => {
                    let bytes = store.blob(backend, &n.id.to_hex())?;
                    let hash = hash_of(&bytes);
                    staging::store(ws, &hash, &bytes)?;
                    staging::Entry {
                        hash,
                        file_mode: api_mode(n.mode)?,
                        base_revision,
                        base_commit: previous.as_ref().and_then(FileState::write_base),
                        deleted: false,
                    }
                }
                None => staging::Entry {
                    hash: String::new(),
                    file_mode: api_mode(old.map_or(pyn_object::FileMode::Regular, |o| o.mode))?,
                    base_revision,
                    base_commit: previous.as_ref().and_then(FileState::write_base),
                    deleted: true,
                },
            };
            index.entries.entry(path.clone()).or_insert(entry);
        }
        let Some(entry) = old else {
            if kind == Kind::Hard && !let_go.contains(&path) {
                let abs = ws.abs(&path);
                if ws.has(&path) {
                    set_read_only(&abs, false)?;
                    std::fs::remove_file(&abs)?;
                }
            }
            continue;
        };
        let record = match kept.remove(&path) {
            Some(version) => version,
            None => FileState {
                revision,
                hash: entry.id.to_hex(),
                legacy: false,
                mode,
                file_mode: api_mode(entry.mode)?,
                base: None,
                exclusive_hash: None,
            },
        };
        if kind == Kind::Hard {
            let bytes = store.blob(backend, &record.hash)?;
            let target = ws.dest_with_parents(&path)?;
            set_read_only(&target, false)?;
            ws.write_file(&path, &bytes)?;
            localfile::apply(&target, &path, record.file_mode)?;
            let held = files
                .iter()
                .find(|f| f.path == path)
                .is_some_and(|f| !sync::wants_read_only(ws, f, &me));
            if taken::is_exclusive(&record) && !held {
                ws.lock_down(&target)?;
            }
        }
        state.insert(path, record);
    }
    let why = format!("reset: moving to {}", commit.unwrap_or("HEAD"));
    store.move_tip(&branch, tip, target, Reason::new(&target, &why))?;
    ws.save_state(&state)?;
    index.save(ws)?;
    if kind != Kind::Soft {
        crate::unmerged::clear(ws)?;
    }
    for (path, revision) in unknown {
        eprintln!(
            "warning: revision {revision} of {path}, which your commit was made on, could not be read from the server, \
             so the file is recorded at the older version that {typed} has; `pyn pull` brings the newest"
        );
    }
    let at = short(&target.to_hex()).to_string();
    if store.standalone() {
        println!("Branch '{branch}' is now at {at}");
        return Ok(());
    }
    let left = store.unpublished(&branch)?.ahead;
    println!("Branch '{branch}' is now at {at}; {left} local commit(s) are not yet published");
    Ok(())
}
