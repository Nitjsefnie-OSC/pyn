//! `pyn init`: starts a pyn server-home repository in a folder that is not tracked yet (#570, decision #562).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::client::Api;
use crate::repo_tool::{self, RepoTool};
use crate::workspace::{Settings, Workspace, resolve};
use crate::{
    RepoCommand, address, branch, credentials, git_home, http_transport, standalone, userconfig,
};

/// The starter policy; a test keeps it equal to the server's `DEFAULT_INITIAL_POLICY`.
pub(crate) const POLICY: &str = r#"# Collaboration policy: which paths are shared (merged, edited concurrently) and which are exclusive
# (one editor at a time, through a lock). A path no entry covers uses `default`.
# Most specific wins: an exact file, then a glob, then a folder (the deepest folder wins).
# Between two globs, exclusive wins. See docs/concepts/pyn-toml.md.
[meta]
default = "shared"

# File kinds that cannot be merged are exclusive. Add or remove entries as your project needs.
[exclusive]
paths = [
  # Policy for this file itself: an exact entry beats the `**/*.toml` glob below.
  ".pyn/pyn.toml",

  # 3D models and art
  "**/*.obj",
  "**/*.fbx",
  "**/*.blend",
  "**/*.glb",
  "**/*.psd",
  "**/*.kra",
  "**/*.ai",

  # Images
  "**/*.png",
  "**/*.jpg",
  "**/*.jpeg",
  "**/*.tga",
  "**/*.exr",
  "**/*.tif",
  "**/*.tiff",

  # Audio and video
  "**/*.wav",
  "**/*.mp3",
  "**/*.ogg",
  "**/*.flac",
  "**/*.mp4",
  "**/*.mov",

  # Engine assets
  "**/*.uasset",
  "**/*.umap",

  # Archives and documents
  "**/*.zip",
  "**/*.7z",
  "**/*.rar",
  "**/*.docx",
  "**/*.xlsx",
  "**/*.pptx",
  "**/*.pdf",

  # Compiled
  "**/*.dll",
  "**/*.exe",
  "**/*.so",
  "**/*.dylib",
  "**/*.a",
  "**/*.lib",
]

# An example of a shared kind; `.pyn/pyn.toml` above is the exception to this glob.
[shared]
paths = [
  "**/*.toml",
]
"#;

/// The mode of paths no policy entry covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DefaultMode {
    Shared,
    Exclusive,
}

const ASK_ATTEMPTS: usize = 3;

/// The flag wins; without a terminal the answer is `shared` and nothing is asked.
pub(crate) fn choose_default(
    flag: Option<DefaultMode>,
    terminal: bool,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<DefaultMode> {
    if let Some(mode) = flag {
        return Ok(mode);
    }
    if !terminal {
        return Ok(DefaultMode::Shared);
    }
    for _ in 0..ASK_ATTEMPTS {
        write!(
            out,
            "Paths no entry covers are: shared (edits are merged, like git) or exclusive (a lock is needed)? [shared] "
        )?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(DefaultMode::Shared);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" | "s" | "shared" => return Ok(DefaultMode::Shared),
            "e" | "exclusive" => return Ok(DefaultMode::Exclusive),
            other => writeln!(out, "`{other}` is not shared or exclusive")?,
        }
    }
    anyhow::bail!("no valid answer; pass --default shared or --default exclusive")
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct InitArgs {
    /// The folder to start the repository in; created if missing. The current folder if omitted.
    directory: Option<PathBuf>,
    /// Name the first branch this instead of `main`.
    #[arg(short = 'b', long = "initial-branch", value_name = "NAME")]
    initial_branch: Option<String>,
    /// Print nothing but errors.
    #[arg(short, long)]
    quiet: bool,
    /// Create the repository named by `--repo` on the server without asking.
    #[arg(long)]
    create_on_server: bool,
    /// Never ask to create the repository on the server.
    #[arg(long)]
    no_create_on_server: bool,
}

/// The global options that say which server and repository to act on.
pub struct Remote {
    pub server: Option<String>,
    pub repo: Option<String>,
    pub token: Option<String>,
    pub user: Option<String>,
}

enum Create {
    Yes,
    No,
}

fn decide(args: &InitArgs, server: Option<&str>, repo: Option<&str>) -> Result<Create> {
    if args.create_on_server && args.no_create_on_server {
        crate::usage_error("`--create-on-server` and `--no-create-on-server` conflict");
    }
    if let Some(repo) = repo {
        address::split_repo(repo)?;
        if args.initial_branch.is_some() {
            crate::usage_error(
                "`--initial-branch` cannot be used when the repository is connected to the server",
            );
        }
    }
    if args.create_on_server {
        return match (server, repo) {
            (Some(_), Some(_)) => Ok(Create::Yes),
            _ => crate::no_server_exit(
                "init --create-on-server",
                "`--create-on-server` needs a server and `--repo owner/name`",
                crate::json_out::on(),
                129,
            ),
        };
    }
    match (server, repo) {
        (Some(server), Some(repo)) if !args.no_create_on_server && crate::interactive() => ask(
            &format!("Create {repo} on {server}? [y/N] "),
            &mut std::io::stdin().lock(),
            &mut std::io::stderr(),
        ),
        _ => Ok(Create::No),
    }
}

fn ask(question: &str, input: &mut impl BufRead, out: &mut impl Write) -> Result<Create> {
    write!(out, "{question}")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Create::Yes,
        _ => Create::No,
    })
}

pub fn init(args: &InitArgs, cwd: &Path, remote: Remote) -> Result<()> {
    let target = match &args.directory {
        Some(d) => cwd.join(d),
        None => cwd.to_path_buf(),
    };
    let yours = Settings::load(&userconfig::path()?).context("the user settings cannot be read")?;
    let server = resolve(remote.server, None, yours.server.as_ref(), None);
    let create = decide(args, server.as_deref(), remote.repo.as_deref())?;
    let initial_branch = args
        .initial_branch
        .clone()
        .unwrap_or_else(|| branch::DEFAULT_BRANCH.to_string());
    if git_home::is_tracked(&target)? || target.join(".pyn").exists() {
        let hint = if target.ancestors().any(|p| p.join(".git").exists()) {
            "; `pyn convert` adopts a git repository"
        } else {
            ""
        };
        eprintln!(
            "fatal: {} is already a pyn workspace or git repository, or inside one{hint}",
            target.display()
        );
        crate::workspace_lock::exit(128);
    }
    let local = !matches!(create, Create::Yes) && remote.repo.is_none();
    if local {
        crate::local_branches::check_branch_name(&initial_branch)?;
    }
    std::fs::create_dir_all(&target)
        .with_context(|| format!("cannot mkdir {}", target.display()))?;
    let root = pyn_git::canonicalize(&target)?;
    let ws = Workspace::create(&root)?;
    std::fs::write(ws.dir.join("pyn.toml"), POLICY)
        .with_context(|| format!("writing {}", ws.dir.join("pyn.toml").display()))?;
    repo_tool::set(&ws, RepoTool::Pyn)?;
    if local {
        standalone::start(&ws, &initial_branch)?;
    }
    if !args.quiet {
        println!("Initialized empty pyn repository in {}", ws.dir.display());
    }
    if !local
        && !matches!(create, Create::Yes)
        && let Some(repo) = remote.repo.as_deref()
    {
        let mut settings = Settings::load(&ws.config_path())?;
        settings.server = server.clone();
        settings.repo = Some(repo.to_string());
        settings.save(&ws.config_path())?;
        if let Some(server) = &server {
            crate::approvals::approve_given(crate::approvals::Item::server(server));
        }
    }
    if let (Create::Yes, Some(server), Some(repo)) = (create, server, remote.repo) {
        create_on_server(
            &ws,
            &server,
            &repo,
            remote.token,
            remote.user.or(yours.user),
            args.quiet,
        )
        .map_err(|e| {
            let kept = standalone::start(&ws, &initial_branch).is_ok();
            let tail = if kept {
                "; it is a local repository, publish it later with `pyn remote add origin <url>`"
            } else {
                ""
            };
            e.context(format!(
                "the folder was initialized, but the repository was not created on the server{tail}"
            ))
        })?;
    }
    Ok(())
}

fn create_on_server(
    ws: &Workspace,
    server: &str,
    repo: &str,
    token: Option<String>,
    user: Option<String>,
    quiet: bool,
) -> Result<()> {
    create_with(ws, server, repo, token, user, true, quiet)?;
    save_connection(ws, server, repo)
}

pub(crate) fn save_connection(ws: &Workspace, server: &str, repo: &str) -> Result<()> {
    let mut settings = Settings::load(&ws.config_path())?;
    settings.server = Some(server.to_string());
    settings.repo = Some(repo.to_string());
    settings.save(&ws.config_path())?;
    crate::approvals::approve_given(crate::approvals::Item::server(server));
    Ok(())
}

/// `pyn remote add origin <url>` in a repository with no server: records the address, and creates the repository there
/// empty when asked. The repository stays local until the first push succeeds (#2275).
pub fn connect(
    ws: &Workspace,
    url: &str,
    create: Option<bool>,
    remote: Remote,
    yours_user: Option<String>,
) -> Result<()> {
    let source = address::parse_source(url)?;
    let (Some(server), repo) = (source.server, source.repo) else {
        crate::usage_error("the remote is a server address: <url>/<owner>/<name>");
    };
    let create = match create {
        Some(yes) => yes,
        None if crate::interactive() => matches!(
            ask(
                &format!("Create {repo} on {server}? [y/N] "),
                &mut std::io::stdin().lock(),
                &mut std::io::stderr(),
            )?,
            Create::Yes
        ),
        None => false,
    };
    if create {
        create_with(
            ws,
            &server,
            &repo,
            remote.token,
            remote.user.or(yours_user),
            false,
            false,
        )?;
    }
    crate::standalone::set_pending(ws, Some(url))
}

/// The server and `owner/name` of a remote address.
pub fn server_address(url: &str) -> Result<(String, String)> {
    match address::parse_source(url)? {
        address::Source {
            server: Some(server),
            repo,
        } => Ok((server, repo)),
        _ => bail!("the remote {url} is not a server address: <url>/<owner>/<name>"),
    }
}

fn create_with(
    ws: &Workspace,
    server: &str,
    repo: &str,
    token: Option<String>,
    user: Option<String>,
    with_policy: bool,
    quiet: bool,
) -> Result<()> {
    let base = server.trim_end_matches('/').to_string();
    let api = Api {
        transport: Box::new(http_transport::HttpTransport::new(base.clone())?),
        token: credentials::token_for(token, &base)?,
        base,
        user,
        repo: Some(repo.to_string()),
        branch: None,
        follows_upstream: false,
        on_git: false,
        part_size: crate::transfer::DEFAULT_PART_SIZE,
    };
    crate::repo_command(
        &api,
        RepoCommand::Create {
            name: repo.to_string(),
            visibility: None,
            lease_hours: None,
            max_locks: None,
            policy: with_policy.then(|| ws.dir.join("pyn.toml")),
            no_policy: !with_policy,
            default_branch: None,
            default: None,
            description: None,
            links: Vec::new(),
            topics: Vec::new(),
            quiet,
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offline_starter_equals_the_servers() {
        assert_eq!(POLICY, pyn_core::rules::DEFAULT_INITIAL_POLICY);
    }

    fn answer(text: &str, terminal: bool) -> (Result<DefaultMode>, String) {
        let mut out = Vec::new();
        let got = choose_default(None, terminal, &mut text.as_bytes(), &mut out);
        (got, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_prompt_accepts_words_and_letters() {
        for (text, want) in [
            ("\n", DefaultMode::Shared),
            ("s\n", DefaultMode::Shared),
            ("Shared\n", DefaultMode::Shared),
            ("e\n", DefaultMode::Exclusive),
            (" EXCLUSIVE \n", DefaultMode::Exclusive),
            ("", DefaultMode::Shared),
            ("what\nexclusive\n", DefaultMode::Exclusive),
        ] {
            let (got, out) = answer(text, true);
            assert_eq!(got.unwrap(), want, "{text:?}");
            assert!(out.contains("[shared]"), "{out}");
        }
    }

    #[test]
    fn unrecognised_answers_are_bounded() {
        let (got, _) = answer("x\ny\nz\nexclusive\n", true);
        assert!(got.unwrap_err().to_string().contains("--default"));
    }

    #[test]
    fn no_terminal_or_a_flag_asks_nothing() {
        let (got, out) = answer("exclusive\n", false);
        assert_eq!((got.unwrap(), out.as_str()), (DefaultMode::Shared, ""));
        let mut out = Vec::new();
        let flagged = choose_default(
            Some(DefaultMode::Exclusive),
            true,
            &mut "".as_bytes(),
            &mut out,
        );
        assert_eq!(flagged.unwrap(), DefaultMode::Exclusive);
        assert!(out.is_empty());
    }

    #[test]
    fn only_yes_answers_create() {
        for (text, yes) in [
            ("y\n", true),
            ("YES\n", true),
            ("\n", false),
            ("n\n", false),
            ("", false),
        ] {
            let got = ask("?", &mut text.as_bytes(), &mut Vec::new()).unwrap();
            assert_eq!(matches!(got, Create::Yes), yes, "{text:?}");
        }
    }
}
