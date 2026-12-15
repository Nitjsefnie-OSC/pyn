//! `pyn remote` on a git repository: the remotes in `.git/config`, edited as git does, and the one server of a pyn home.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand};
use pyn_git::{
    ConfigFile, Error, Expect, Ref, Remote, add_remote, is_valid_remote_name, remote_names,
    remove_remote, rename_remote,
};

use super::remote_query as query;
use super::{GitHome, Refused};

/// List and edit remotes.
#[derive(Debug, Args)]
pub struct RemoteArgs {
    /// Show the URLs of each remote.
    #[arg(short, long)]
    verbose: bool,
    #[command(subcommand)]
    command: Option<RemoteCommand>,
}

impl RemoteArgs {
    /// Whether the invocation fetches, and so renders ids and writes refs.
    pub(super) fn fetches(&self) -> bool {
        matches!(
            self.command,
            Some(RemoteCommand::Update { .. } | RemoteCommand::Add { fetch: true, .. })
        )
    }
}

#[derive(Debug, Subcommand)]
enum RemoteCommand {
    /// Define a remote with one URL and the default fetch refspec.
    Add {
        /// Fetch the remote after adding it.
        #[arg(short = 'f', long)]
        fetch: bool,
        /// Mirror the remote: `fetch` stores every ref, `push` makes `pyn push` send every ref.
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "", value_name = "fetch|push")]
        mirror: Option<String>,
        /// Fetch only this branch; repeatable.
        #[arg(short = 't', long = "track", value_name = "branch")]
        track: Vec<String>,
        /// Make `refs/remotes/<name>/HEAD` point at this branch.
        #[arg(short = 'm', long = "master", value_name = "master")]
        master: Option<String>,
        /// In a repository with no server: create the repository on the server without asking.
        #[arg(long)]
        create_on_server: bool,
        /// In a repository with no server: never ask to create the repository on the server.
        #[arg(long)]
        no_create_on_server: bool,
        name: String,
        url: String,
    },
    /// Delete a remote, its remote-tracking branches and the tracking set up for it.
    #[command(visible_alias = "rm")]
    Remove { name: String },
    /// Rename a remote, its remote-tracking branches and its tracking configuration.
    Rename { old: String, new: String },
    /// Change, add or delete a remote's URLs.
    SetUrl {
        /// Work on the push URLs.
        #[arg(long)]
        push: bool,
        /// Add `<newurl>` as one more URL.
        #[arg(long, conflicts_with = "old")]
        add: bool,
        /// Delete the URLs that contain `<newurl>`.
        #[arg(long, conflicts_with = "old")]
        delete: bool,
        name: String,
        /// The new URL (with --delete, the URL to delete).
        url: String,
        /// Replace the URLs that contain this one.
        old: Option<String>,
    },
    /// Print a remote's URL.
    GetUrl {
        /// Print the push URLs.
        #[arg(long)]
        push: bool,
        /// Print every URL, not the first.
        #[arg(long)]
        all: bool,
        name: String,
    },
    /// Describe a remote: its HEAD, its branches against the local refs, and the pull and push setup.
    Show {
        /// Do not ask the remote; describe it from the stored refs.
        #[arg(short = 'n')]
        no_query: bool,
        names: Vec<String>,
    },
    /// Fetch the named remotes and groups, or the default set.
    Update {
        /// Delete remote-tracking refs the remote no longer has.
        #[arg(short, long, overrides_with = "no_prune")]
        prune: bool,
        #[arg(long, overrides_with = "prune")]
        no_prune: bool,
        names: Vec<String>,
    },
    /// Delete the remote-tracking refs whose branch the remote no longer has.
    Prune {
        /// Report what would be deleted and change nothing.
        #[arg(short = 'n', long)]
        dry_run: bool,
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Set, find or delete `refs/remotes/<name>/HEAD`.
    SetHead {
        /// Take the branch the remote's HEAD points at.
        #[arg(short, long)]
        auto: bool,
        /// Delete the ref.
        #[arg(short, long)]
        delete: bool,
        name: String,
        branch: Option<String>,
    },
    /// Replace (or with --add, extend) the branches a remote fetches.
    SetBranches {
        /// Keep the fetch refspecs already there.
        #[arg(long)]
        add: bool,
        name: String,
        #[arg(required = true)]
        branches: Vec<String>,
    },
}

/// Prints `message` on standard error and exits with git's status for it.
pub(super) fn fail(code: i32, message: String) -> ! {
    eprintln!("{message}");
    std::process::exit(code)
}

fn no_such(name: &str) -> ! {
    fail(2, format!("error: No such remote: '{name}'"))
}

/// `get-url` and `set-url` word the same refusal without the colon.
fn no_such_url(name: &str) -> ! {
    fail(2, format!("error: No such remote '{name}'"))
}

fn config_path(git: &GitHome) -> PathBuf {
    git.repo.git().common_dir().join("config")
}

fn edit<T>(git: &GitHome, change: impl FnOnce(&mut ConfigFile) -> pyn_git::Result<T>) -> Result<T> {
    let path = config_path(git);
    let mut file = ConfigFile::lock(&path)?;
    let out = change(&mut file)?;
    file.save()?;
    Ok(out)
}

fn existing(git: &GitHome, name: &str) -> Remote {
    Remote::read(git.repo.config(), name).unwrap_or_else(|| no_such(name))
}

fn existing_for_url(git: &GitHome, name: &str) -> Remote {
    Remote::read(git.repo.config(), name).unwrap_or_else(|| no_such_url(name))
}

fn list(git: &GitHome, verbose: bool) {
    let config = git.repo.config();
    for name in remote_names(config) {
        if !verbose {
            println!("{name}");
            continue;
        }
        let remote = Remote::read(config, &name).unwrap_or_default();
        let Some(first) = remote.urls.first() else {
            println!("{name}\t");
            continue;
        };
        println!("{name}\t{first} (fetch)");
        for url in remote.push_targets() {
            println!("{name}\t{url} (push)");
        }
    }
}

struct AddArgs<'a> {
    fetch: bool,
    mirror: Option<&'a str>,
    track: &'a [String],
    master: Option<&'a str>,
    name: &'a str,
    url: &'a str,
}

fn add(git: &GitHome, a: AddArgs) -> Result<()> {
    let AddArgs {
        fetch,
        mirror,
        track,
        master,
        name,
        url,
    } = a;
    let (mirror_fetch, mirror_push) = match mirror {
        None => (false, false),
        Some("") => {
            eprintln!(
                "warning: --mirror is dangerous and deprecated; please\n\t use --mirror=fetch or --mirror=push instead"
            );
            (true, true)
        }
        Some("fetch") => (true, false),
        Some("push") => (false, true),
        Some(other) => fail(129, format!("error: unknown mirror argument: {other}")),
    };
    if mirror.is_some() && master.is_some() {
        fail(
            128,
            "fatal: specifying a master branch makes no sense with --mirror".into(),
        );
    }
    if mirror_push && !mirror_fetch && !track.is_empty() {
        fail(
            128,
            "fatal: specifying branches to track makes sense only with fetch mirrors".into(),
        );
    }
    if !is_valid_remote_name(name) {
        fail(128, format!("fatal: '{name}' is not a valid remote name"));
    }
    if remote_names(git.repo.config()).iter().any(|n| n == name) {
        fail(3, format!("error: remote {name} already exists."));
    }
    edit(git, |file| {
        if mirror.is_none() && track.is_empty() {
            return add_remote(file, name, url);
        }
        file.add("remote", Some(name), "url", url)?;
        for b in track {
            let spec = if mirror.is_some() {
                format!("+refs/{b}:refs/{b}")
            } else {
                format!("+refs/heads/{b}:refs/remotes/{name}/{b}")
            };
            file.add("remote", Some(name), "fetch", &spec)?;
        }
        if mirror_fetch && track.is_empty() {
            file.add("remote", Some(name), "fetch", "+refs/*:refs/*")?;
        }
        if mirror_push {
            file.add("remote", Some(name), "mirror", "true")?;
        }
        Ok(())
    })?;
    if let Some(branch) = master {
        let head = format!("refs/remotes/{name}/HEAD");
        let target = format!("refs/remotes/{name}/{branch}");
        let refs = git.repo.refs();
        refs.set_symbolic(&head, &target)?;
        if let Some(id) = refs.resolve(&target)? {
            git.log_ref(&head, None, &id, "remote add", false)?;
        }
    }
    if fetch {
        super::fetch::after_add(git, name)?;
    }
    Ok(())
}

/// Every ref under `refs/remotes/<remote>/`, including a symbolic `HEAD` whose target is gone.
fn remote_refs(git: &GitHome, remote: &str) -> Result<Vec<String>> {
    let refs = git.repo.refs();
    let prefix = format!("refs/remotes/{remote}/");
    let mut names: Vec<String> = refs.list(&prefix)?.into_iter().map(|(n, _)| n).collect();
    let head = format!("{prefix}HEAD");
    if !names.contains(&head) && refs.read(&head)?.is_some() {
        names.push(head);
    }
    Ok(names)
}

fn remove(git: &GitHome, name: &str) -> Result<()> {
    existing(git, name);
    let refs = git.repo.refs();
    for ref_name in remote_refs(git, name)? {
        refs.delete(&ref_name, Expect::Any)?;
        refs.write_reflog(&ref_name, &[])?;
    }
    edit(git, |file| {
        remove_remote(file, name);
        Ok(())
    })
}

fn message(old: &str, new: &str) -> String {
    format!("remote: renamed {old} to {new}")
}

fn move_refs(git: &GitHome, old: &str, new: &str) -> Result<()> {
    let refs = git.repo.refs();
    let (from, to) = (
        format!("refs/remotes/{old}/"),
        format!("refs/remotes/{new}/"),
    );
    let mut found = Vec::new();
    for name in remote_refs(git, old)? {
        found.push((refs.read(&name)?, refs.resolve(&name)?, name));
    }
    for (current, resolved, name) in found {
        let target = format!("{to}{}", name.strip_prefix(&from).unwrap_or(&name));
        match current {
            Some(Ref::Symbolic(t)) => {
                let t = t
                    .strip_prefix(&from)
                    .map_or(t.clone(), |r| format!("{to}{r}"));
                refs.set_symbolic(&target, &t)?;
                refs.write_reflog(&name, &[])?;
                if let Some(id) = resolved {
                    git.log_ref(&target, None, &id, &message(&name, &target), false)?;
                }
            }
            Some(Ref::Direct(id)) => {
                refs.update_checked(&target, Expect::Absent, &id)?;
                refs.rename_reflog(&name, &target)?;
                git.log_ref(&target, Some(&id), &id, &message(&name, &target), false)?;
            }
            None => continue,
        }
        refs.delete(&name, Expect::Any)?;
    }
    Ok(())
}

fn rename(git: &GitHome, old: &str, new: &str) -> Result<()> {
    existing(git, old);
    if !is_valid_remote_name(new) {
        fail(128, format!("fatal: '{new}' is not a valid remote name"));
    }
    if remote_names(git.repo.config()).iter().any(|n| n == new) {
        fail(3, format!("error: remote {new} already exists."));
    }
    let kept = edit(git, |file| rename_remote(file, old, new))?;
    for spec in kept {
        eprintln!(
            "warning: Not updating non-default fetch refspec\n\t{spec}\n\tPlease update the configuration manually if necessary."
        );
    }
    move_refs(git, old, new)
}

struct UrlEdit<'a> {
    name: &'a str,
    push: bool,
    add: bool,
    delete: bool,
    url: &'a str,
    old: Option<&'a str>,
}

fn set_url(git: &GitHome, e: UrlEdit) -> Result<()> {
    let remote = existing_for_url(git, e.name);
    if e.add && e.delete {
        fail(128, "fatal: --add --delete doesn't make sense".into());
    }
    let key = if e.push { "pushurl" } else { "url" };
    let full = format!("remote.{}.{key}", e.name);
    let name = Some(e.name);
    if (e.old.is_none() && !e.delete) || e.add {
        let done = edit(git, |file| match e.add {
            true => file.add("remote", name, key, e.url),
            false => file.set("remote", name, key, e.url),
        });
        return match done {
            Err(err) if matches!(err.downcast_ref::<Error>(), Some(Error::MultipleValues(_))) => {
                eprintln!("warning: {err}");
                fail(128, format!("fatal: could not set '{full}' to '{}'", e.url))
            }
            other => other,
        };
    }
    let pattern = e.old.unwrap_or(e.url);
    let urls = if e.push {
        &remote.push_urls
    } else {
        &remote.urls
    };
    let matches = urls.iter().filter(|u| u.contains(pattern)).count();
    if !e.delete && matches == 0 {
        fail(128, format!("fatal: No such URL found: {pattern}"));
    }
    if e.delete && matches == urls.len() && !e.push {
        fail(128, "fatal: Will not delete all non-push URLs".into());
    }
    let changed = edit(git, |file| {
        if e.delete {
            Ok(file.unset_where("remote", name, key, |v| v.contains(pattern)))
        } else {
            file.replace_where("remote", name, key, e.url, |v| v.contains(pattern))
        }
    })?;
    if e.delete && changed == 0 {
        fail(128, format!("fatal: could not unset '{full}'"));
    }
    Ok(())
}

fn get_url(git: &GitHome, name: &str, push: bool, all: bool) {
    let remote = existing_for_url(git, name);
    let urls = if push {
        remote.push_targets()
    } else {
        &remote.urls
    };
    match urls {
        [] => println!("{name}"),
        _ if all => urls.iter().for_each(|u| println!("{u}")),
        [first, ..] => println!("{first}"),
    }
}

fn set_branches(git: &GitHome, add: bool, name: &str, branches: &[String]) -> Result<()> {
    existing_for_url(git, name);
    edit(git, |file| {
        if !add {
            file.unset_all("remote", Some(name), "fetch");
        }
        for b in branches {
            let spec = format!("+refs/heads/{b}:refs/remotes/{name}/{b}");
            file.add("remote", Some(name), "fetch", &spec)?;
        }
        Ok(())
    })
}

pub fn remote(git: &GitHome, args: RemoteArgs) -> Result<()> {
    match args.command {
        None => {
            list(git, args.verbose);
            Ok(())
        }
        Some(RemoteCommand::Add {
            fetch,
            mirror,
            track,
            master,
            create_on_server,
            no_create_on_server,
            name,
            url,
        }) => {
            if create_on_server || no_create_on_server {
                crate::usage_error(
                    "`--create-on-server` and `--no-create-on-server` apply to a repository with no server",
                );
            }
            add(
                git,
                AddArgs {
                    fetch,
                    mirror: mirror.as_deref(),
                    track: &track,
                    master: master.as_deref(),
                    name: &name,
                    url: &url,
                },
            )
        }
        Some(RemoteCommand::Remove { name }) => remove(git, &name),
        Some(RemoteCommand::Rename { old, new }) => rename(git, &old, &new),
        Some(RemoteCommand::SetUrl {
            push,
            add,
            delete,
            name,
            url,
            old,
        }) => set_url(
            git,
            UrlEdit {
                name: &name,
                push,
                add,
                delete,
                url: &url,
                old: old.as_deref(),
            },
        ),
        Some(RemoteCommand::GetUrl { push, all, name }) => {
            get_url(git, &name, push, all);
            Ok(())
        }
        Some(RemoteCommand::Show { no_query, names }) => query::show(git, no_query, &names),
        Some(RemoteCommand::Update {
            prune,
            no_prune,
            names,
        }) => query::update(
            git,
            prune.then_some(true).or(no_prune.then_some(false)),
            args.verbose,
            &names,
        ),
        Some(RemoteCommand::Prune { dry_run, names }) => query::prune(git, dry_run, &names),
        Some(RemoteCommand::SetHead {
            auto,
            delete,
            name,
            branch,
        }) => {
            let action = match (auto, delete, branch.as_deref()) {
                (true, false, None) => query::HeadAction::Auto,
                (false, true, None) => query::HeadAction::Delete,
                (false, false, Some(b)) => query::HeadAction::Set(b),
                _ => crate::usage_error(
                    "`pyn remote set-head` takes <name> and exactly one of <branch>, `-a` or `-d`",
                ),
            };
            query::set_head(git, &name, action)
        }
        Some(RemoteCommand::SetBranches {
            add,
            name,
            branches,
        }) => set_branches(git, add, &name, &branches),
    }
}

/// What a remote command does in a repository with no server.
pub enum Standalone {
    Nothing,
    Add(Connect),
    SetUrl(String),
    Remove,
}

/// A repository with no server has no remote: `add origin <url>` only records the server it will be published to.
pub struct Connect {
    pub url: String,
    pub create: Option<bool>,
}

/// `pending` is the recorded origin, if any; listing and `get-url` answer from it.
pub fn on_standalone(args: &RemoteArgs, pending: Option<&str>) -> Standalone {
    match &args.command {
        None => {
            if let Some(url) = pending {
                if args.verbose {
                    println!("origin\t{url} (fetch)\norigin\t{url} (push)");
                } else {
                    println!("origin");
                }
            }
            Standalone::Nothing
        }
        Some(RemoteCommand::Add {
            fetch,
            mirror,
            track,
            master,
            create_on_server,
            no_create_on_server,
            name,
            url,
        }) => {
            if *create_on_server && *no_create_on_server {
                crate::usage_error("`--create-on-server` and `--no-create-on-server` conflict");
            }
            if *fetch || mirror.is_some() || !track.is_empty() || master.is_some() {
                crate::usage_error(
                    "a pyn repository's remote is its server: `-f`, `--mirror`, `-t` and `-m` do not apply",
                );
            }
            if name != "origin" {
                crate::usage_error("a pyn repository has one remote, named origin");
            }
            if pending.is_some() {
                already_there();
            }
            Standalone::Add(Connect {
                url: url.clone(),
                create: match (*create_on_server, *no_create_on_server) {
                    (true, _) => Some(true),
                    (_, true) => Some(false),
                    _ => None,
                },
            })
        }
        Some(RemoteCommand::GetUrl { name, .. }) => match pending.filter(|_| name == "origin") {
            Some(url) => {
                println!("{url}");
                Standalone::Nothing
            }
            None => no_such_url(name),
        },
        Some(RemoteCommand::SetUrl {
            push,
            add,
            delete,
            name,
            url,
            old,
        }) => {
            let Some(pending) = pending.filter(|_| name == "origin") else {
                no_such_url(name)
            };
            if *push || *add || *delete {
                crate::usage_error(
                    "a pyn repository's remote is its server, one address: `--push`, `--add` and `--delete` do not apply",
                );
            }
            if let Some(old) = old.as_deref().filter(|old| !pending.contains(old)) {
                fail(128, format!("fatal: No such URL found: {old}"));
            }
            Standalone::SetUrl(url.clone())
        }
        Some(RemoteCommand::Remove { name }) => match pending.filter(|_| name == "origin") {
            Some(_) => Standalone::Remove,
            None => no_such(name),
        },
        Some(RemoteCommand::Rename { old, .. }) => match pending.filter(|_| old == "origin") {
            Some(_) => crate::usage_error("a pyn repository has one remote, named origin"),
            None => no_such(old),
        },
        Some(_) => fail(
            2,
            "error: no remote is set; add the server with `pyn remote add origin <url>/<owner>/<name>`".into(),
        ),
    }
}

/// `pyn remote add origin` where origin is the server already: git's refusal.
pub fn already_there() -> ! {
    fail(3, "error: remote origin already exists.".into())
}

/// A pyn server home has the one remote, `origin`: the server and repository it is set to use.
pub fn on_server(args: &RemoteArgs, server: &str, repo: Option<&str>) -> Result<()> {
    let url = |repo: &str| format!("{}/{repo}", server.trim_end_matches('/'));
    match &args.command {
        Some(RemoteCommand::GetUrl { name, .. }) => {
            if name != "origin" {
                no_such_url(name);
            }
            println!("{}", url(repo.ok_or_else(no_repo)?));
            return Ok(());
        }
        Some(RemoteCommand::Add { name, .. }) if name == "origin" => already_there(),
        Some(_) => {
            return Err(Refused(
                "a pyn server home has exactly one home, one server and one repository identity, so its remote cannot be added, removed, renamed or changed; set it with `pyn config set server <url>` and `pyn config set repo <owner/name>` (see the one-home rule in docs/concepts/git-compatibility.md)"
                    .into(),
            )
            .into());
        }
        None => {}
    }
    let repo = repo.ok_or_else(no_repo)?;
    if !args.verbose {
        println!("origin");
        return Ok(());
    }
    let url = url(repo);
    println!("origin\t{url} (fetch)\norigin\t{url} (push)");
    Ok(())
}

fn no_repo() -> Refused {
    Refused("no repository is set; set one with `pyn config set repo <owner/name>`".into())
}
