//! `pyn tag` on a pyn server workspace: tags are refs in the local store, never pushed, and `show` and `diff` resolve them.

use std::path::Path;

use anyhow::{Result, bail};
use pyn_git::Expect;
use pyn_object::{Kind, ObjectId, Tag};

use crate::backend::Backend;
use crate::branch;
use crate::git_home::{self, TagArgs};
use crate::local_commit::signature;
use crate::local_store::LocalStore;
use crate::log_list::is_under;
use crate::snapshot;
use crate::staging::Index;
use crate::time;
use crate::workspace::Workspace;

/// A tag name resolved: the commit's id with any `~` and `^` steps kept, and the tag message of an annotated tag.
pub struct Named {
    pub rev: String,
    pub annotation: Option<String>,
}

const TAGS: &str = "refs/tags/";

fn open(ws: Option<&Workspace>) -> Result<LocalStore> {
    match ws.and_then(LocalStore::open) {
        Some(store) => Ok(store),
        None => bail!(
            "tags live in the local store, which this workspace does not have; turn it on with `pyn config set local_store true` and run `pyn update`"
        ),
    }
}

/// `HEAD` means the workspace branch's local tip here, not whatever the store's own HEAD names.
pub(crate) fn resolve_target(store: &LocalStore, branch: &str, spec: &str) -> Result<ObjectId> {
    let split = spec.find(['~', '^']).unwrap_or(spec.len());
    let spec = match spec.split_at_checked(split) {
        Some(("HEAD" | "@", steps)) => {
            // A rename cut off between its two names leaves the branch under the third ref only.
            let full = format!("refs/heads/{branch}");
            match store.repo().resolve(&full) {
                Err(_) if let Some(tip) = store.renaming_tip(branch)? => {
                    format!("{}{steps}", tip.to_hex())
                }
                _ => format!("{full}{steps}"),
            }
        }
        _ => spec.to_string(),
    };
    Ok(store.repo().resolve(&spec)?)
}

pub fn run(backend: &dyn Backend, ws: Option<&Workspace>, args: TagArgs) -> Result<()> {
    args.check_modes();
    if args.sign || args.local_user.is_some() {
        bail!("signed tags need a git repository; a pyn server workspace has no signing key");
    }
    if args.server || ws.and_then(LocalStore::open).is_none() {
        return crate::server_tags::run(backend, ws, args);
    }
    let store = open(ws)?;
    if args.delete {
        return git_home::delete_tags(
            store.repo(),
            &args.names,
            &crate::commit_format::IdFormat::Server,
        );
    }
    if args.list || args.names.is_empty() {
        return git_home::list_tags(store.repo(), &args.names);
    }
    let branch = branch::name(ws);
    match args.names.as_slice() {
        [name] => create(backend, ws, &store, &branch, &args, name, None),
        [name, target] => create(backend, ws, &store, &branch, &args, name, Some(target)),
        _ => bail!("too many arguments to create a tag; the usage is `pyn tag <name> [<commit>]`"),
    }
}

fn create(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    store: &LocalStore,
    branch: &str,
    args: &TagArgs,
    name: &str,
    target: Option<&str>,
) -> Result<()> {
    let full = git_home::check_name(name)?;
    let refs = store.repo().refs();
    let old = refs.resolve(&full)?;
    if old.is_some() && !args.force {
        bail!("tag '{name}' already exists");
    }
    let object = match resolve_target(store, branch, target.unwrap_or("HEAD")) {
        Ok(id) => id,
        Err(_) if target.is_none() => bail!("Failed to resolve 'HEAD' as a valid ref."),
        Err(e) => return Err(e),
    };
    let id = if args.annotate || !args.message.is_empty() {
        let tagger = signature(backend, ws)?;
        let tag = git_home::annotation(store.repo(), name, object, tagger, &args.message)?;
        let body = tag.encode(crate::local_store::ALGORITHM)?;
        store.repo().objects().write(Kind::Tag, &body)?
    } else {
        object
    };
    refs.update_checked(&full, old.map_or(Expect::Absent, Expect::Id), &id)?;
    if let Some(old) = old {
        println!(
            "Updated tag '{name}' (was {})",
            crate::commit_format::IdFormat::Server.short(&old)
        );
    }
    Ok(())
}

/// The commit `text` names when it is a ref with an `@{...}` suffix, such as `HEAD@{1}`; none for anything else.
fn marked(store: &LocalStore, text: &str) -> Result<Option<ObjectId>> {
    let Some((base, _)) = text.split_once("@{") else {
        return Ok(None);
    };
    let repo = store.repo();
    if !base.is_empty() && repo.expand_ref_name(base)?.is_none() {
        return Ok(None);
    }
    if let Some(why) = store
        .stuck_head()?
        .filter(|_| matches!(base, "" | "HEAD" | "@"))
    {
        bail!("{text} cannot be read: {why}");
    }
    Ok(Some(repo.resolve(text)?))
}

/// Whether `text` has an `@{...}` suffix on the name of a ref of the store around `cwd`.
pub fn is_marked(cwd: &std::path::Path, text: &str) -> bool {
    text.split_once("@{").is_some_and(|(base, _)| {
        store_at(cwd).is_some_and(|s| {
            base.is_empty() || matches!(s.repo().expand_ref_name(base), Ok(Some(_)))
        })
    })
}

/// The commit a tag name leads, if `text` starts with a tag of the local store; with no server, a branch name too.
pub fn expand(store: &LocalStore, text: &str) -> Result<Option<Named>> {
    let split = text.find(['~', '^']).unwrap_or(text.len());
    let (base, steps) = text.split_at(split);
    if let Some(id) = marked(store, text)? {
        return Ok(Some(Named {
            rev: id.to_hex(),
            annotation: None,
        }));
    }
    if matches!(base, "" | "HEAD" | "@") || git_home::check_name(base).is_err() {
        return Ok(None);
    }
    let full = git_home::tag_ref(base);
    let Some(id) = store.repo().refs().resolve(&full)? else {
        let tip = match store.standalone() {
            true => store.tip(base)?,
            false => None,
        };
        return Ok(tip.map(|tip| Named {
            rev: format!("{}{steps}", tip.to_hex()),
            annotation: None,
        }));
    };
    let commit = store.repo().resolve(&full)?;
    let object = store.repo().objects().read(&id)?;
    let annotation = if steps.is_empty() && object.kind == Kind::Tag {
        let tag = Tag::parse(crate::local_store::ALGORITHM, &object.data)?;
        Some(describe(base, &tag))
    } else {
        None
    };
    Ok(Some(Named {
        rev: format!("{}{steps}", commit.to_hex()),
        annotation,
    }))
}

/// `text` split into the branch of an `origin/<branch>` name and the steps after it; none for anything else.
fn fetched_name(text: &str) -> Option<(&str, &str)> {
    let (base, steps) = text.split_at(text.find(['~', '^']).unwrap_or(text.len()));
    let branch = base.strip_prefix("origin/")?;
    git_home::check_name(base)
        .is_ok()
        .then_some((branch, steps))
}

/// The commit `origin/<branch>` leads to as last fetched, any `~` and `^` steps kept; none with no such branch.
pub fn fetched(store: &LocalStore, text: &str) -> Result<Option<String>> {
    let Some((branch, steps)) = fetched_name(text) else {
        return Ok(None);
    };
    let tip = store.remote_tip(branch)?;
    let rev = tip.map(|tip| format!("{}{steps}", tip.to_hex()));
    Ok(rev.filter(|rev| snapshot::parse_commit(rev).is_some()))
}

/// The commit of [`expand`], else of [`fetched`]: a tag comes before a remote-tracking branch, as in git.
pub fn revision(store: &LocalStore, text: &str) -> Result<Option<String>> {
    match expand(store, text)? {
        Some(named) => Ok(Some(named.rev)),
        None => fetched(store, text),
    }
}

/// Whether `text` is a file or folder in `cwd`, or one the workspace tracks that is gone from the disk.
fn is_path(ws: &Workspace, cwd: &Path, text: &str) -> Result<bool> {
    if cwd.join(text).exists() {
        return Ok(true);
    }
    let path = ws.repo_prefix(cwd, text)?;
    let under = |known: &String| is_under(known, &path);
    Ok(ws.load_state()?.keys().any(under) || Index::load(ws)?.entries.keys().any(under))
}

/// Whether `text` starts with a remote-tracking branch and is no path of the workspace around `cwd`.
pub fn is_fetched(cwd: &Path, text: &str) -> bool {
    Workspace::discover(cwd).is_some_and(|ws| {
        LocalStore::open(&ws).is_some_and(|s| matches!(fetched(&s, text), Ok(Some(_))))
            && !matches!(is_path(&ws, cwd, text), Ok(true))
    })
}

fn describe(name: &str, tag: &Tag) -> String {
    let mut out = format!("tag {name}\n");
    if let Some(t) = &tag.tagger {
        let when = chrono::DateTime::from_timestamp(t.time, 0).unwrap_or_default();
        out.push_str(&format!(
            "Tagger: {} <{}>\nDate:   {}\n",
            String::from_utf8_lossy(&t.name),
            String::from_utf8_lossy(&t.email),
            time::local(when)
        ));
    }
    out.push('\n');
    out.push_str(&String::from_utf8_lossy(&tag.message));
    out.push('\n');
    out
}

/// Each commit argument of `diff` with a leading tag or `origin/<branch>` name replaced by its commit, for `a..b` both
/// sides. An `origin/` name that is neither a branch as last fetched nor a path is refused, as git does.
pub fn expand_args(ws: Option<&Workspace>, args: &[String]) -> Result<Vec<String>> {
    let Some(ws) = ws else {
        return Ok(args.to_vec());
    };
    let store = LocalStore::open(ws);
    let cwd = std::env::current_dir()?;
    let one = |arg: &str, text: &str| -> Result<String> {
        if Path::new(text).exists() {
            return Ok(text.to_string());
        }
        if let Some(store) = &store
            && let Some(named) = expand(store, text)?
        {
            return Ok(named.rev);
        }
        if fetched_name(text).is_none() || is_path(ws, &cwd, arg)? {
            return Ok(text.to_string());
        }
        if let Some(store) = &store
            && let Some(rev) = fetched(store, text)?
        {
            return Ok(rev);
        }
        bail!(
            "ambiguous argument '{arg}': unknown revision or path not in the working tree.\n\
             Use '--' to separate paths from revisions, like this:\n\
             'git <command> [<revision>...] -- [<file>...]'"
        )
    };
    args.iter()
        .map(|a| match a.split_once("..") {
            // `a...b` is refused by the name it was given.
            Some((_, y)) if y.starts_with('.') => Ok(a.clone()),
            Some((x, y)) => Ok(format!("{}..{}", one(a, x)?, one(a, y)?)),
            None => one(a, a),
        })
        .collect()
}

fn store_at(cwd: &std::path::Path) -> Option<LocalStore> {
    Workspace::discover(cwd).as_ref().and_then(LocalStore::open)
}

/// The names `expand` takes: the tags of the workspace around `cwd` and, with no server, its branches.
pub fn names(cwd: &std::path::Path) -> Vec<String> {
    let Some(store) = store_at(cwd) else {
        return Vec::new();
    };
    let listed = store.repo().refs().list(TAGS);
    let tags = listed
        .into_iter()
        .flatten()
        .filter_map(|(full, _)| Some(full.strip_prefix(TAGS)?.to_string()));
    let branches = match store.standalone() {
        true => store.heads().unwrap_or_default(),
        false => Vec::new(),
    };
    tags.chain(branches.into_iter().map(|(name, _)| name))
        .collect()
}

/// [`listed`] for the workspace around `cwd`; true where no server is needed.
pub fn listed_at(backend: &dyn Backend, cwd: &std::path::Path, id: &str) -> Result<bool> {
    match store_at(cwd).filter(|s| !s.standalone()) {
        Some(store) => listed(backend, &store, &crate::local_store::parse_id(id)?),
        None => Ok(true),
    }
}

/// Whether the server has the commit `id`. It is asked about one that no remote-tracking branch leads to: its branch
/// may have been deleted there.
pub fn listed(backend: &dyn Backend, store: &LocalStore, id: &ObjectId) -> Result<bool> {
    // The tips come first, as the rest reads their whole history.
    if store.remote_heads()?.iter().any(|(_, tip)| tip == id) || store.on_server()?.contains(id) {
        return Ok(true);
    }
    let api = backend.pyn_server("log")?;
    let route = api.repo_route(crate::route::route("/commits/{}", &[&id.to_hex()]))?;
    match api.send(api.get(&route)) {
        Ok(_) => Ok(true),
        Err(e) => match e.downcast_ref::<crate::client::ApiError>() {
            Some(refused) if refused.code == "commit_not_found" => Ok(false),
            _ => Err(e),
        },
    }
}

/// [`revision`] for the workspace around `cwd`.
pub fn revision_at(cwd: &Path, text: &str) -> Result<Option<String>> {
    match store_at(cwd) {
        Some(store) => revision(&store, text),
        None => Ok(None),
    }
}
