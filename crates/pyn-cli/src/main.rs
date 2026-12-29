use std::cell::OnceCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use pyn_proto as api;

/// `eprintln!`, with the word that opens a message painted when standard error has colour.
macro_rules! eprintln {
    () => {
        std::eprintln!()
    };
    ($($arg:tt)*) => {
        $crate::colour::say(format_args!($($arg)*))
    };
}

mod access_session;
mod account;
mod activity;
mod address;
mod admin;
mod agents;
mod approvals;
mod autostash;
mod backend;
mod branch;
mod branch_color;
#[cfg(test)]
mod cli_docs;
mod client;
mod closed_pipe;
mod collisions;
mod colour;
mod commit_format;
mod credentials;
mod date_mode;
mod diff;
mod diff_color;
mod diff_driver;
mod diff_opts;
mod diff_raw;
mod diffstat;
mod dirstat;
mod doctor;
mod edit_base;
mod ext_diff;
mod forwarded;
mod freeze;
mod git_home;
mod git_log_options;
mod http_transport;
mod incoming;
mod init_pyn;
mod issue;
mod json_out;
mod limits;
mod lines;
mod links;
mod local_blame;
mod local_branch_merge;
mod local_branches;
mod local_commit;
mod local_merge;
mod local_pick;
mod local_rebase;
mod local_refs;
mod local_reset;
mod local_stash;
mod local_store;
mod local_switch;
mod local_sync;
mod local_tags;
mod local_view;
mod localfile;
mod lock_path;
mod lock_view;
mod lock_watch;
mod lockcheck;
mod log_filter;
mod log_json;
mod log_list;
mod log_offline;
mod ls_remote;
mod merging;
mod migrate;
mod milestone;
mod mv_plan;
mod new_files;
mod no_index;
mod org_settings;
mod owner_locks;
mod packed;
mod paging;
mod pathspec;
mod plaintext;
mod platform;
mod policy;
mod policy_lint;
mod pr;
mod probe;
mod profile;
mod push_tags;
mod pyn_server;
mod quiet;
mod reader_gone;
mod rename;
mod repo_tool;
mod restore_notes;
mod rm_mv;
mod route;
mod sanitize;
mod server_tags;
mod short_status;
mod snapshot;
mod spelling;
mod staging;
mod stale_edit;
mod stall;
mod standalone;
mod state_repair;
mod status_color;
mod stranded;
mod sync;
mod table;
mod taken;
mod time;
mod token_args;
mod transfer;
mod transport;
mod two_factor;
mod unmerged;
mod unsupported;
mod update;
mod userconfig;
mod verify;
mod watch;
mod webhook;
mod word_diff;
mod work_trees;
mod workspace;
mod workspace_lock;
mod xdiff;

use backend::Backend;
use client::Api;
use http_transport::Origin;
use pyn_server::PynServer;
use transport::Method;
use workspace::{Settings, Workspace, resolve};

use crate::lock_view::LockView;
use crate::route::{Route, route};
use userconfig::DEFAULT_SERVER;

/// pyn: version control that merges what can be merged and locks what shouldn't be.
#[derive(Parser)]
#[command(name = "pyn", version, styles = help_styles(), color = clap::ColorChoice::Never)]
struct Cli {
    /// The server to talk to; falls back to the workspace's setting, then your user setting, then localhost.
    #[arg(long, env = "PYN_SERVER")]
    server: Option<String>,
    /// API token to sign in with; defaults to the sign-in saved by `pyn login`. A value on the command line is visible in the process list: pass `-` to read the token from standard input, or use the PYN_TOKEN environment variable.
    #[arg(long, env = "PYN_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Dev identity sent as X-Pyn-User; only works against a server running with PYN_DEV_AUTH.
    #[arg(long, env = "PYN_USER")]
    user: Option<String>,
    /// The repository as owner/name; falls back to the workspace's setting, then your user setting.
    #[arg(long, env = "PYN_REPO", global = true)]
    repo: Option<String>,
    /// `--repo` as typed on the command line, not taken from `PYN_REPO`.
    #[arg(skip)]
    repo_typed: Option<String>,
    /// `--server` was typed on the command line, not taken from `PYN_SERVER`.
    #[arg(skip)]
    server_typed: bool,
    /// Machine-readable output for whoami, version --check, status, branch, log, locks, lock, unlock, files, ls, summary, activity, issue, label, milestone, audit --collisions and admin access-session; see docs/cli-json.md.
    #[arg(long, global = true)]
    json: bool,
    /// Color the output: `always`, `never` or `auto` (a terminal that can show it); `always` without a value. See docs/concepts/colours.md.
    #[arg(long, global = true, value_name = "WHEN", num_args = 0..=1, require_equals = true, default_missing_value = "always", value_parser = ["always", "never", "auto", "true", "false"], overrides_with = "no_color")]
    color: Option<String>,
    /// Do not color the output.
    #[arg(long = "no-color", global = true, overrides_with = "color")]
    no_color: bool,
    #[command(subcommand)]
    command: Command,
}

/// Contiguous groups in `pyn --help` order; each gets its own clap-generated function, which keeps
/// unoptimized builds within a normal thread's stack.
#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Accounts(Accounts),
    #[command(flatten)]
    Branching(Branching),
    #[command(flatten)]
    Syncing(Syncing),
    #[command(flatten)]
    Workspaces(Workspaces),
    #[command(flatten)]
    Inspection(Inspection),
    #[command(flatten)]
    Plumbing(Plumbing),
    #[command(flatten)]
    Identity(Identity),
    #[command(flatten)]
    Locking(Locking),
    #[command(flatten)]
    Editing(Editing),
    #[command(flatten)]
    History(History),
    #[command(flatten)]
    Administration(Administration),
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Subcommand)]
enum Accounts {
    /// Sign in with a user name and password and remember it for this server.
    Login {
        username: String,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Forget the saved sign-in for this server and end that session.
    Logout,
    /// Create an account. Invite-only servers need --invite; open servers that verify addresses need --email.
    Register {
        username: String,
        #[arg(long)]
        invite: Option<String>,
        #[arg(long)]
        email: Option<String>,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Manage your own account: email addresses, username and deletion.
    #[command(subcommand)]
    Account(account::AccountCommand),
    /// Change your own password.
    Password {
        /// Read the current password, then the new one, from standard input.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Download a repository into a new folder: from a pyn server, or from a git URL into a git repository.
    ///
    /// `--revision`, `--local-store` and `--no-local-store` are for a pyn server; the other options are for a git
    /// source.
    Clone {
        /// `<server>/owner/name` or `owner/name` for a pyn server; for git, an `https://`, `ssh://` or `file://` URL, `user@host:path`, or the path of a repository on this machine (`./name`, `/srv/name`).
        source: String,
        /// Where to put it; defaults to a folder named after the repository.
        dir: Option<std::path::PathBuf>,
        /// Check out the repository as of this commit (`HEAD~N`, a commit hash) instead of the newest (a pyn server only).
        #[arg(long)]
        revision: Option<String>,
        /// Keep local commits in a store under `.pyn/local_only/store/` (the default on a pyn server; accepted for scripts).
        #[arg(long, conflicts_with = "no_local_store")]
        local_store: bool,
        /// Commit straight to the server, as before local commits (a pyn server only).
        #[arg(long)]
        no_local_store: bool,
        #[command(flatten)]
        git: Box<git_home::CloneOptions>,
    },
    /// Create, list and delete repositories.
    #[command(subcommand)]
    Repo(RepoCommand),
    /// Create, inspect and delete organizations, and manage who belongs to them.
    #[command(subcommand)]
    Org(OrgCommand),
    /// List, accept and decline your invitations to organizations.
    #[command(subcommand)]
    Invitation(InvitationCommand),
    /// Create and manage an organization's teams, and grant them roles on its repositories.
    #[command(subcommand)]
    Team(TeamCommand),
}

#[derive(Subcommand)]
enum Branching {
    /// List, create, rename or delete branches.
    ///
    /// On a pyn server, `-t` and `--no-track` are refused.
    Branch(branch::BranchArgs),
    /// Switch the workspace to another branch.
    ///
    /// On a pyn server, `-C`, `--orphan`, `-q`, `-t`, `--no-track` and `--recurse-submodules` are refused.
    Switch(branch::SwitchArgs),
    /// Switch branches, or restore files from the workspace's revisions or from another commit (`pyn lock` takes a lock).
    ///
    /// On a pyn server, `-B`, `-q`, `-p`, `-t`, `--no-track` and `--recurse-submodules` are refused.
    Checkout(branch::CheckoutArgs),
    /// Merge a branch into the current branch.
    ///
    /// On a pyn server, `-m`, `--no-ff`, `--ff-only`, `--no-commit`, `--preview`, `--abort` and `--continue` apply;
    /// the strategy, squash, signing, editor, diffstat and progress options, `--quit` and most others are refused
    /// there.
    Merge(merging::MergeArgs),
    /// Propose, discuss and merge changes between branches as pull requests.
    #[command(subcommand)]
    Pr(pr::PrCommand),
    /// Open, discuss and close a repository's issues.
    #[command(subcommand)]
    Issue(issue::IssueCommand),
    /// List and manage the labels of a repository's issues.
    #[command(subcommand)]
    Label(issue::LabelCommand),
    /// Group a repository's issues into milestones.
    #[command(subcommand)]
    Milestone(milestone::MilestoneCommand),
    /// Create, list and delete tags; on a pyn server `pyn push` publishes them.
    Tag(git_home::TagArgs),
    /// Save uncommitted changes, list them and put them back.
    Stash(git_home::StashArgs),
    /// Manage linked work trees of a repository (a git repository, or a pyn repository with the local store).
    Worktree(git_home::WorktreeArgs),
    /// Initialize, update and inspect nested repositories recorded as gitlinks (a git repository only).
    Submodule(git_home::SubmoduleArgs),
    /// Remove untracked files from the work tree (a git repository only).
    Clean(git_home::CleanArgs),
    /// Search the work tree, the index (--cached) or revisions for a pattern, as `git grep` (a git repository only).
    Grep(git_home::GrepArgs),
    /// Find the commit that introduced a change by binary search, as `git bisect` (a git repository only).
    Bisect(git_home::BisectArgs),
    /// Show what commit last changed each line of a file, as `git blame`.
    Blame(git_home::BlameArgs),
    /// Like `blame`, in `git annotate`'s layout.
    Annotate(git_home::BlameArgs),
    /// Show, check and prune the reflog: where `HEAD` and each branch have been.
    Reflog(git_home::ReflogArgs),
    /// Track paths with Git LFS, and fetch, pull, push, list and prune its objects (a git repository only).
    Lfs(git_home::LfsArgs),
}

#[derive(Subcommand)]
enum Syncing {
    /// Reapply the current branch's commits on top of another base.
    ///
    /// On a pyn server only unpublished local commits are rewritten, so published history never changes. A workspace
    /// cloned with `--no-local-store` has none to rebase.
    Rebase(git_home::RebaseArgs),
    /// Convert a workspace made before local commits to one that keeps them (a pyn server only).
    Migrate,
    /// Apply the changes of existing commits as new commits on the current branch.
    CherryPick(local_pick::PickArgs),
    /// Undo the changes of existing commits with new commits on the current branch.
    Revert(local_pick::RevertArgs),
    /// Drop unpublished local commits, keeping their changes staged (--soft) or in the files
    /// (default), or discarding them (--hard, asks for confirmation).
    Reset(local_reset::ResetArgs),
    /// List and edit remotes; a pyn server has one, `origin`, set by `pyn config`.
    ///
    /// On a pyn server, listing (also with `-v`) and `get-url` work; the other subcommands are refused there. A
    /// repository with no server takes `add origin <url>/<owner>/<name>`, which only records the server until the first
    /// push; until then `set-url origin` changes it and `remove origin` forgets it.
    Remote(git_home::RemoteArgs),
    /// Download objects and refs from a git remote, or the server's new commits into the local store.
    ///
    /// On a pyn server it takes no arguments or options.
    Fetch(git_home::FetchArgs),
    /// Fetch, then merge the result into the current branch.
    ///
    /// On a pyn server it takes no repository or refspec, and of the options only `--rebase`, `--no-rebase`,
    /// `--abort`, `--continue` and `--skip`. A workspace cloned with `--no-local-store` only updates its files.
    Pull(git_home::PullArgs),
    /// Upload commits and refs to a git remote, or publish local commits to the pyn server.
    ///
    /// On a pyn server the only remote is `origin`, `--force` moves tags and never a branch, and the other options are
    /// `-u`, `-d` (`:<name>` deletes too) and `--tags`. A workspace cloned with `--no-local-store` has nothing to push, as `pyn commit`
    /// already publishes. In a repository with no server, the first push that sends a branch to the `origin` that
    /// `pyn remote add` recorded connects it to that server; a push that fails or stops leaves it local.
    Push(git_home::PushArgs),
}

#[derive(Subcommand)]
enum Workspaces {
    /// List the references in a remote git repository (ssh, smart HTTP or a local path; works anywhere).
    LsRemote(ls_remote::LsRemoteArgs),
    /// Create, verify and unpack git bundle files (`list-heads` works anywhere; the rest need a git repository).
    Bundle(git_home::BundleArgs),
    /// Show what changed in this workspace, and what differs from the server when there is one.
    Status(short_status::StatusArgs),
    /// Start a pyn repository in a folder that is not tracked yet (`pyn convert` adopts a git repository).
    ///
    /// Like `git init` it contacts nothing: the repository is complete on its own, with commits, branches and merges
    /// local, and only sharing and locks need a server. The server in the settings is where it is published later. It
    /// is a workspace of a server only when `--repo` names one or the offer to create it there is accepted.
    Init(init_pyn::InitArgs),
    /// Start a new repository used like git: a real `.git` written by pyn, plus pyn's own folder.
    InitGit(git_home::InitGitArgs),
    /// Adopt an existing git repository (hide `.pyn/` from git), or move it between homes keeping its history: `--home git` from a pyn server workspace, `--home pyn` from a git repository.
    Convert(git_home::ConvertArgs),
    /// Fetch new and newer files; files with local changes are left alone.
    ///
    /// For a pyn server workspace; in a git repository use `pyn pull`. With local history, shared files are not
    /// brought from a commit older than `HEAD`: use `pyn checkout <commit> -- <path>` for that.
    Update {
        /// Only these paths; everything if omitted.
        paths: Vec<String>,
        /// Bring the files to the repository as of this commit (`HEAD~N`, a commit hash), older or newer than the workspace.
        #[arg(long)]
        revision: Option<String>,
    },
}

#[derive(Subcommand)]
enum Inspection {
    /// Show changes between the workspace and a commit, between two commits, or since the last update.
    ///
    /// On a pyn server these need a git repository: `--raw`, `-z`, `--abbrev`, `--no-abbrev`, the whitespace options
    /// other than `-w`, `-W`, `--inter-hunk-context`, the prefix options, `--full-index`, `-a`, the algorithm and
    /// indent heuristic options, external diff and textconv, `-R`, `--diff-filter`, `--find-copies-harder`, color and
    /// word diff, `--stat-width` and the other diffstat sizes, `--compact-summary`, `--dirstat` and
    /// `--ignore-submodules`.
    Diff {
        /// Up to two commits (`HEAD`, `HEAD~2`, `HEAD^`, a commit hash, or `a1b2c3d4..HEAD`), then paths. On a pyn
        /// server a side left out of `..` is `HEAD`, and `a...b` is refused.
        args: Vec<String>,
        /// Paths to limit the diff to, after `--`.
        #[arg(last = true)]
        paths: Vec<String>,
        #[command(flatten)]
        format: Box<DiffFormat>,
        /// Exit with 1 if there are differences, 0 if none.
        #[arg(long)]
        exit_code: bool,
        /// Print nothing; exit with 1 if there are differences.
        #[arg(short, long)]
        quiet: bool,
        /// Compare the staged changes with the last commit instead of the work tree with the staged changes.
        #[arg(long, alias = "staged")]
        cached: bool,
        /// Compare two paths on the file system, in or out of a repository; exits with 1 if they differ.
        #[arg(long)]
        no_index: bool,
        /// Print nothing; only the exit status says anything.
        #[arg(short = 's', long = "no-patch")]
        no_patch: bool,
        /// Ignore changes in submodules: `none`, `untracked`, `dirty` or `all` (a git repository only).
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "all",
            value_name = "WHEN"
        )]
        ignore_submodules: Option<String>,
    },
    /// Print the object ids revisions name, and facts about the repository (a git repository only).
    RevParse(git_home::RevParseArgs),
    /// Show the attributes that apply to paths (a git repository only).
    CheckAttr(git_home::CheckAttrArgs),
    /// Show the files in the index and the work tree (a git repository only).
    LsFiles(git_home::LsFilesArgs),
    /// List the contents of a tree object (a git repository only).
    LsTree(git_home::LsTreeArgs),
    /// Show an object's type, size or content (a git repository only).
    CatFile(git_home::CatFileArgs),
    /// Check the signature of commits (a git repository only).
    VerifyCommit(git_home::VerifyCommitArgs),
    /// Check the signature of tags (a git repository only).
    VerifyTag(git_home::VerifyTagArgs),
    /// List the refs and the ids they point at (a git repository only).
    ShowRef(git_home::ShowRefArgs),
    /// Choose which tracked files the work tree holds (a git repository only).
    SparseCheckout(git_home::SparseCheckoutArgs),
}

#[derive(Subcommand)]
enum Plumbing {
    /// Count loose objects and packs and the space they take (a git repository only).
    CountObjects(git_home::CountObjectsArgs),
    /// Check the connectivity and validity of the objects (a git repository only).
    Fsck(git_home::FsckArgs),
    /// Remove unreachable loose objects (a git repository only).
    Prune(git_home::PruneArgs),
    /// Clean up and optimize the repository's storage (a git repository only).
    Gc(git_home::GcArgs),
    /// Pack loose refs into one file (a git repository only).
    PackRefs(git_home::PackRefsArgs),
    /// Remove loose objects that a pack also holds (a git repository only).
    PrunePacked(git_home::PrunePackedArgs),
    /// Write a pack of the listed objects (a git repository only).
    PackObjects(git_home::PackObjectsArgs),
    /// Unpack a pack read from standard input into loose objects (a git repository only).
    UnpackObjects(git_home::UnpackObjectsArgs),
    /// Run housekeeping tasks and register the repository for them (a git repository only).
    Maintenance(git_home::MaintenanceArgs),
    /// Pack objects into packs and drop what they replace (a git repository only).
    Repack(git_home::RepackArgs),
    /// Summarize the history by author (a git repository only).
    Shortlog(git_home::ShortlogArgs),
    /// Show the canonical name and email of contacts (a git repository only).
    CheckMailmap(git_home::CheckMailmapArgs),
    /// Name a commit after the nearest tag it descends from (a git repository only).
    Describe(git_home::DescribeArgs),
    /// Name a commit relative to the refs that reach it (a git repository only).
    NameRev(git_home::NameRevArgs),
    /// Write commits as patch emails (a git repository only).
    FormatPatch(git_home::FormatPatchArgs),
    /// Apply a patch to the files and optionally the index (a git repository only).
    Apply(git_home::ApplyArgs),
    /// Apply patch emails from a mailbox and commit them (a git repository only).
    Am(git_home::AmArgs),
    /// Show a commit: its message and what it changed (the newest commit if none is named).
    Show {
        /// Commits (`HEAD`, `HEAD~N`, `HEAD^` or a hash of at least 4 digits), then paths; a git repository takes several.
        args: Vec<String>,
        /// Paths to limit the diff to, after `--`.
        #[arg(last = true)]
        paths: Vec<String>,
        /// Print only the commit, not its diff.
        #[arg(short = 's', long = "no-patch")]
        no_patch: bool,
        /// Diff a merge against its first parent unless an option says otherwise.
        #[arg(long)]
        first_parent: bool,
        #[command(flatten)]
        merges: git_home::MergeArgs,
        #[command(flatten)]
        fmt: commit_format::FormatArgs,
        #[command(flatten)]
        decorate: Box<git_home::DecorateArgs>,
        /// Check and print each signed commit's signature; on a pyn server, the server's verification of it.
        #[arg(long)]
        show_signature: bool,
        #[command(flatten)]
        format: Box<DiffFormat>,
    },
}

#[derive(Subcommand)]
enum Identity {
    /// Read and write settings, per workspace or for your user; on a git repository also git's `config` flag forms.
    ///
    /// `init`, `list`, `get` and `set` work on pyn's own settings. Without a subcommand, `pyn config` behaves as `git
    /// config`: it reads and writes git configuration files, whose keys are written `section.name`. A pyn server
    /// workspace has no repository git file, so writing that way there needs `--global`, `--system` or `--file`.
    Config(ConfigArgs),
    /// Show who you are signed in as and, in a repository, what you may do there.
    Whoami,
    /// Check the setup and say what to fix; changes nothing and prints no token.
    ///
    /// Looks at the workspace, the server and the version of it, the sign-in and its expiry, the repository, its policy
    /// and locks about to end. Exits with 1 when a problem is found (warnings do not count).
    Doctor,
    /// Show the pyn version; with --check, ask the server you are signed in to whether a newer release exists.
    ///
    /// `--json` goes with `--check` only.
    Version {
        /// Ask the server (administrators only; the server must have its update check on).
        #[arg(long)]
        check: bool,
    },
    /// Show profiles, and edit your own display name, bio, links and avatar.
    #[command(subcommand)]
    Profile(profile::ProfileCommand),
    /// Link SSH public keys to your account.
    #[command(subcommand)]
    Key(KeyCommand),
    /// Create, list and revoke invitation codes for a personal repository (needs manage_users).
    #[command(subcommand)]
    Invite(InviteCommand),
    /// Add accounts to the current repository (needs manage_users).
    #[command(subcommand)]
    User(UserCommand),
}

#[derive(Subcommand)]
enum Locking {
    /// List live locks in the repository, with --mine yours in every repository, or with --all those across an owner's
    /// repositories (--repo then takes a repository name to narrow to).
    ///
    /// In a git repository this lists the Git LFS locks of the remote, with `--mine` only yours there; `--watch` needs a
    /// pyn server. `--repo` or `PYN_REPO` lists that repository on a pyn server instead.
    Locks {
        #[arg(long)]
        mine: bool,
        /// Every repository of a user or organization that you can read.
        #[arg(long, conflicts_with_all = ["mine", "watch"])]
        all: bool,
        #[command(flatten)]
        filters: owner_locks::Filters,
        /// Keep running and print a line per lock change (with --json, one document per line).
        #[arg(long, conflicts_with = "mine")]
        watch: bool,
        /// With --watch, resume after this cursor (a `cursor` from an earlier line) instead of starting now.
        #[arg(long, requires = "watch", value_name = "CURSOR")]
        after: Option<String>,
        /// With --watch, seconds between polls when the server has no change stream.
        #[arg(long, requires = "watch", value_name = "SECONDS", default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
        interval: u64,
    },
    /// List files with their mode, head revision and lock.
    Files,
    /// List a folder of the repository (the root by default) with each entry's mode, last change and lock.
    Ls {
        path: Option<String>,
        /// List it at a branch, tag or commit id (tried in that order) instead of the workspace's branch (a pyn server only).
        #[arg(long = "ref", value_name = "REF")]
        at: Option<String>,
    },
    /// Show the repository summary: counts, locks and recent activity.
    Summary,
    /// Take the lock on exclusive files (not folders), each on its own; with --renew, extend the leases of locks you already hold.
    ///
    /// Takes file names, not patterns. A path with no file on the branch or in the workspace is locked with a warning.
    ///
    /// In a git repository this takes a Git LFS lock on the remote's LFS server; `--base` and `--renew` need a pyn
    /// server. `--repo` or `PYN_REPO` locks in that repository on a pyn server instead.
    Lock {
        /// The files to lock; with --renew, the locks to renew (by default every lock you hold in the repository).
        #[arg(required_unless_present = "renew", value_name = "PATH")]
        paths: Vec<String>,
        /// Revision your copy is at; by default the workspace's, or the server's head outside a workspace. One path only.
        #[arg(long, value_parser = revision_number, conflicts_with = "renew")]
        base: Option<u64>,
        /// For a copy edited on an older revision: keep your changes as the next revision of the head.
        #[arg(long, conflicts_with_all = ["base", "take_theirs", "renew"])]
        keep_mine: bool,
        /// For a copy edited on an older revision: take the head and set your copy aside as `<file>.mine`.
        #[arg(long, conflicts_with_all = ["base", "renew"])]
        take_theirs: bool,
        /// Extend the lease of locks you hold instead of taking one; takes no new slot.
        #[arg(long)]
        renew: bool,
        /// Take the lock from one of your own agents that holds it, in one step. Anyone else's lock still refuses.
        #[arg(long, conflicts_with = "renew")]
        take_over: bool,
    },
    /// Give up your locks without committing; with --force, remove someone else's (needs force_unlock, and on a pyn
    /// server a reason).
    /// With --force --all, remove the locks the filters select across an owner's repositories, after confirming.
    ///
    /// In a git repository this removes a Git LFS lock; `--repo` or `PYN_REPO` unlocks on a pyn server instead.
    Unlock {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        paths: Vec<String>,
        /// Remove another user's lock instead of giving up your own.
        #[arg(long)]
        force: bool,
        /// Why the lock is removed; recorded in the audit log. A pyn server needs it with --force.
        #[arg(long, requires = "force")]
        reason: Option<String>,
        /// Every repository of a user or organization where you hold force_unlock; --repo then takes a name.
        #[arg(long, requires = "force")]
        all: bool,
        #[command(flatten)]
        filters: owner_locks::Filters,
        /// With --all, remove without asking.
        #[arg(long, requires = "all")]
        yes: bool,
    },
    /// Make a read-only exclusive file writable without taking its lock.
    ///
    /// When the server can be reached and someone else holds the lock, it names them and asks first; `--yes` skips the
    /// question, which is needed without a terminal.
    Edit {
        #[arg(required = true)]
        paths: Vec<String>,
        /// Make the files writable even when someone else holds their lock, without asking.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum Editing {
    /// Stage changes for the next commit: paths, folders or `.`. An exclusive path needs your lock only to publish.
    Add {
        paths: Vec<String>,
        #[command(flatten)]
        pathspec_file: pathspec::PathspecFile,
        /// Stage changes to files that are already tracked, not new files.
        #[arg(short = 'u', long)]
        update: bool,
        /// Stage new, changed and deleted files; with no path, in the whole repository.
        #[arg(short = 'A', long, conflicts_with = "update")]
        all: bool,
        /// Show what would be staged without staging it.
        #[arg(short = 'n', long)]
        dry_run: bool,
        #[arg(short, long)]
        verbose: bool,
        /// Stage files that ignore rules hide.
        #[arg(short, long)]
        force: bool,
        /// Choose the hunks to stage, one at a time (a git repository only).
        #[arg(short, long)]
        patch: bool,
        /// Choose what to stage from a menu (a git repository only).
        #[arg(short, long)]
        interactive: bool,
        /// Record new files as to be added later, with empty content in the index (a git repository only).
        #[arg(short = 'N', long)]
        intent_to_add: bool,
        /// Stage every tracked file again through the clean conversion; implies --update (a git repository only).
        #[arg(long)]
        renormalize: bool,
    },
    /// Remove files from the work tree and stage the removal (`--cached` keeps the files). Exclusive paths need your lock.
    Rm(rm_mv::RmArgs),
    /// Rename or move files and folders; on a pyn server the move is staged as a deletion and an addition.
    Mv(mv_plan::MvArgs),
    /// Commit the staged changes as one unit of work (or the named paths as they are). On a pyn server the commit is local
    /// until `pyn push`, which releases their locks. Only a workspace that opted out (`--no-local-store`) publishes at once.
    Commit {
        /// Commit only these paths, as they are on disk, instead of the staged changes.
        paths: Vec<String>,
        /// Local file to upload for a single path; in a workspace, the file at the path by default. On a git
        /// repository it is the commit message file, as `-F`.
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        /// What your copy is at: a revision, or a commit holding it (a shared file has no revision number).
        #[arg(long, value_parser = copy_base)]
        base: Option<CopyBase>,
        /// The commit message; repeat for more paragraphs. A merge in progress has its own.
        #[arg(short, long)]
        message: Vec<String>,
        /// Stage every changed tracked file first, as in git; new files are not included.
        #[arg(short = 'a', long)]
        all: bool,
        /// Stage the untracked files that are not ignored first (a pyn extension; git's `commit -u` is `--untracked-files`).
        #[arg(short = 'u', long)]
        untracked: bool,
        #[command(flatten)]
        git: Box<git_home::GitCommitArgs>,
    },
    /// Fetch a file's content at a revision (the head if omitted).
    Get {
        path: String,
        #[arg(long, value_parser = revision_number)]
        rev: Option<u64>,
        /// Read the file at a commit, branch or tag instead (`HEAD`, `HEAD~N`, a hash, also of an unpublished commit).
        #[arg(long, conflicts_with = "rev")]
        commit: Option<String>,
        /// Write to this file instead of stdout. A link at the file is replaced, a link on the way to it is followed, and an existing file keeps its permissions.
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },
    /// Inspect policy changes before committing them.
    #[command(subcommand)]
    Policy(PolicyCommand),
}

#[derive(Subcommand)]
enum History {
    /// Put files back to the last commit or to an older revision, or with --staged take paths out of the staged changes.
    ///
    /// Paths alone go back to what is staged, else to the last commit, as in git. On a pyn server only an exclusive
    /// file can be restored to an older revision; for a shared file in a workspace, `--source <commit>` puts that
    /// commit's version back to commit again. In a workspace this follows `git restore --source`: the working copy
    /// (with --staged the index) takes the revision's content, for you to commit and push. Outside a workspace, or in
    /// one without local commits, it makes the revision the new head on the server at once, which needs the lock and
    /// the restore permission and asks for confirmation. In a git repository this follows `git restore`.
    Restore {
        /// The paths to put back (with --staged, to unstage), or one path and its older revision (or use --source). A
        /// second word that reads as a revision is one, also where a file has that name.
        #[arg(required_unless_present_any = ["patch", "pathspec_from_file"])]
        args: Vec<String>,
        #[command(flatten)]
        pathspec_file: pathspec::PathspecFile,
        /// The older revision to restore from, as in `git restore --source`; a commit for a shared file or one the
        /// commit lacks (which removes it), in a git repository and with no server. A number that names no commit is a revision of an
        /// exclusive file.
        #[arg(short = 's', long)]
        source: Option<String>,
        /// Unstage the paths: put the staged changes back to the last commit, or with a revision stage its content.
        #[arg(short = 'S', long)]
        staged: bool,
        /// Restore the work tree files (with --staged, both); on a pyn server a revision only in a workspace with local
        /// commits.
        #[arg(short = 'W', long)]
        worktree: bool,
        /// Take the current branch's version of unmerged paths (a git repository only).
        #[arg(long, overrides_with = "theirs")]
        ours: bool,
        /// Take the merged-in version of unmerged paths (a git repository only).
        #[arg(long, overrides_with = "ours")]
        theirs: bool,
        /// Recreate the conflicted merge of unmerged paths (a git repository only).
        #[arg(long)]
        merge: bool,
        /// Restore paths outside the sparse-checkout patterns too (a git repository only).
        #[arg(long)]
        ignore_skip_worktree_bits: bool,
        /// Choose the hunks to restore, one at a time (a git repository only).
        #[arg(short, long, conflicts_with_all = ["ours", "theirs", "merge", "message", "yes"])]
        patch: bool,
        /// The restore's commit message, where the restore is made on the server.
        #[arg(short, long)]
        message: Option<String>,
        /// Skip the typed confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Show recent activity across the repositories you take part in or watch, newest first.
    Activity {
        /// Only repositories of this user or organization.
        #[arg(long, conflicts_with = "repo")]
        owner: Option<String>,
        /// Only this repository, `owner/name`.
        #[arg(long)]
        repo: Option<String>,
        #[arg(long, value_enum)]
        kind: Option<activity::Kind>,
        /// Show entries older than this id.
        #[arg(long)]
        before: Option<i64>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Show the audit log, newest first (needs the view_audit permission).
    Audit {
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        actor: Option<String>,
        /// An action such as checkout (taking a lock), release, restore, force_unlock, member_added, role_changed, token_created or repo_updated.
        #[arg(long)]
        action: Option<String>,
        /// Only events this request caused.
        #[arg(long)]
        request_id: Option<String>,
        /// Only events of this operation: one command, or one action in the web app.
        #[arg(long)]
        operation_id: Option<String>,
        /// Show events older than this id.
        #[arg(long)]
        before: Option<i64>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Instead of the log, list the branch's paths that differ only by case or Unicode form (needs only read access; takes `--json`).
        #[arg(long, conflicts_with_all = ["path", "actor", "action", "request_id", "operation_id", "before", "limit"])]
        collisions: bool,
    },
    /// Show a path's revisions, or without a path the repository's, newest first: each row's commit, and `rN` for an
    /// exclusive path.
    ///
    /// On a pyn server `--author` and `--grep` take one plain string each, and these need a git repository:
    /// `--committer`, `--invert-grep`, `--all-match`, `-E`, `-F`, `--basic-regexp`, `-P`, `--merges`, `--no-merges`,
    /// `--skip`, `--reverse`, `--all`, `--first-parent`, `--graph`, `--follow`, `-S`, `-G`, `--show-signature`,
    /// `--decorate`, `--abbrev`, the merge diff options and more than one path.
    #[command(visible_alias = "history")]
    Log {
        path: Option<String>,
        /// Only paths matching this glob; without a slash it matches at any depth (`*.ts`, `Source/**`). A pyn server only.
        #[arg(long, conflicts_with = "path")]
        filter: Option<String>,
        /// Show at most this many revisions (50 for the repository view, all for a path).
        #[arg(short = 'n', long = "max-count", visible_alias = "limit")]
        limit: Option<usize>,
        /// List commits instead of revisions.
        #[arg(long, conflicts_with_all = ["path", "filter"])]
        commits: bool,
        /// Read the history a branch, tag or commit id (tried in that order) contains instead of the workspace's branch (a pyn server only).
        #[arg(long = "ref", value_name = "REF")]
        at: Option<String>,
        #[command(flatten)]
        git: Box<git_home::GitLogArgs>,
    },
    /// Check that history is intact: every revision's hash and its link to the one before, and the audit log's chain.
    ///
    /// Prints one line per break and exits 1 if there is any, like `git fsck`. The audit log is checked when you have
    /// the view_audit permission and no path is given.
    Verify {
        /// Check only this path.
        path: Option<String>,
        /// Also print what was checked.
        #[arg(short, long)]
        verbose: bool,
    },
    /// Manage your API tokens.
    #[command(subcommand)]
    Token(TokenCommand),
}

#[derive(Subcommand)]
enum Administration {
    /// Run first-run setup on a new server: creates the first administrator and records the essentials.
    Setup {
        /// The first administrator's user name.
        username: String,
        /// The one-time setup token from the server's log or its PYN_SETUP_TOKEN setting. A value on the command line is visible in the process list: prefer the environment variable.
        #[arg(long, env = "PYN_SETUP_TOKEN", hide_env_values = true)]
        setup_token: Option<String>,
        #[arg(long)]
        email: Option<String>,
        #[arg(long)]
        server_name: Option<String>,
        /// The address people reach the web app at; verification links use it.
        #[arg(long)]
        public_url: Option<String>,
        /// `open`, `invite` or `closed`; the server's configured default if omitted.
        #[arg(long)]
        registration: Option<String>,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Server administration (server administrators and service credentials only).
    #[command(subcommand)]
    Admin(admin::AdminCommand),
    /// Watch a repository you can read: hear about all its activity (the default), only its locks, or nothing.
    Watch {
        /// `owner/name`.
        name: String,
        #[arg(long, value_enum, default_value = "all")]
        level: watch::Level,
    },
    /// Stop watching a repository.
    Unwatch {
        /// `owner/name`.
        name: String,
    },
    /// List the repositories you watch, with your level in each.
    Watching,
    /// Show what you or an organization you own use on the server, and any limits that apply.
    Usage {
        /// A user or organization; you by default.
        owner: Option<String>,
    },
    /// Manage the repository's webhooks: where its events are sent, with signing secrets and a delivery log.
    #[command(subcommand)]
    Webhook(webhook::OwnedWebhookCommand),
    /// List or change who has which role.
    #[command(subcommand)]
    Member(MemberCommand),
    /// List or change what each role grants.
    #[command(subcommand)]
    Role(RoleCommand),
}

#[derive(clap::Args, Debug)]
struct DiffFormat {
    /// Lines of context around each change.
    #[arg(short = 'U', long = "unified", value_name = "N", default_value_t = 3)]
    context: usize,
    /// Show a diffstat instead of the patch, optionally `=<width>[,<name-width>[,<count>]]`.
    #[arg(long, value_name = "WIDTHS", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    stat: Option<String>,
    /// Show only the totals line of the diffstat.
    #[arg(long)]
    shortstat: bool,
    /// Show added and deleted line counts per file.
    #[arg(long)]
    numstat: bool,
    /// Report trailing whitespace and space before tab in added lines; exit with 2 if any.
    #[arg(long, conflicts_with_all = ["name_only", "name_status"])]
    check: bool,
    /// Show only the names of changed files.
    #[arg(long, conflicts_with = "name_status")]
    name_only: bool,
    /// Show the names and the kind of change (A, M, D, and R or C with a similarity) of changed files.
    #[arg(long)]
    name_status: bool,
    /// Show creations, deletions, renames and mode changes.
    #[arg(long)]
    summary: bool,
    #[command(flatten)]
    renames: rename::Flags,
    #[command(flatten)]
    pub(crate) extra: diff_opts::OutputFlags,
}

impl DiffFormat {
    /// Whether `--stat` or an option that implies it was given.
    pub(crate) fn stat_given(&self) -> bool {
        self.stat.is_some() || self.extra.stat_implied() || self.extra.patch_with_stat()
    }

    fn format(&self) -> diff::Format {
        if self.check || self.name_only || self.name_status {
            return self.build();
        }
        if self.stat.is_none() && self.extra.stat_implied() && self.extra.raw() {
            usage_error("a --stat option does not combine with another output format");
        }
        if self.extra.dirstat_given()
            && (self.stat_given()
                || self.shortstat
                || self.numstat
                || self.name_only
                || self.name_status
                || self.check
                || self.summary
                || self.extra.raw())
        {
            usage_error("`--dirstat` together with another output format is not built");
        }
        let mut format = self.build();
        if self.extra.patch() && format.kind != diff::Kind::Patch {
            match format.kind {
                diff::Kind::Summary => format.kind = diff::Kind::Patch,
                diff::Kind::Stat
                | diff::Kind::ShortStat
                | diff::Kind::NumStat
                | diff::Kind::Raw
                | diff::Kind::Dirstat => format.with_patch = true,
                _ => usage_error("`-p` together with another output format is not built"),
            }
        }
        format
    }

    /// `--check`, `--name-only` and `--name-status` replace every other output format, as in git.
    fn build(&self) -> diff::Format {
        let mut stats = Vec::new();
        if self.stat_given() || self.extra.patch_with_stat() {
            stats.push(diff::Kind::Stat);
        }
        if self.shortstat {
            stats.push(diff::Kind::ShortStat);
        }
        if self.numstat {
            stats.push(diff::Kind::NumStat);
        }
        let named = self.check || self.name_only || self.name_status;
        let kind = if self.check {
            diff::Kind::Check
        } else if self.name_only {
            diff::Kind::NameOnly
        } else if self.name_status {
            diff::Kind::NameStatus
        } else if self.extra.dirstat_given() {
            diff::Kind::Dirstat
        } else if self.extra.raw() || self.extra.patch_with_raw() {
            diff::Kind::Raw
        } else if let Some(first) = stats.first() {
            *first
        } else if self.summary {
            diff::Kind::Summary
        } else {
            diff::Kind::Patch
        };
        diff::Format {
            context: self.context,
            kind,
            opts: self.extra.opts(),
            renames: self.renames.request(),
            summary: self.summary && !named,
            with_patch: false,
            also: if stats.contains(&kind) {
                stats.split_off(1)
            } else {
                Vec::new()
            },
            kept: Vec::new(),
            unmerged: Vec::new(),
        }
    }
}

#[derive(Subcommand)]
enum RepoCommand {
    /// Create a repository in your namespace, or in an organization that lets you; you become its admin.
    Create {
        /// `name`, or `owner/name` where owner is you or an organization you may create repositories in.
        name: String,
        /// `public` or `private`; private by default.
        #[arg(long)]
        visibility: Option<String>,
        /// How long a lock lasts before it expires unless renewed.
        #[arg(long)]
        lease_hours: Option<u32>,
        /// Locks one user may hold at once; the server's default if omitted, and a limit in the policy file wins.
        #[arg(long)]
        max_locks: Option<u32>,
        /// Use this file as the repository's first `.pyn/pyn.toml` instead of the starter policy.
        #[arg(long, conflicts_with = "no_policy")]
        policy: Option<PathBuf>,
        /// Create the repository without a `.pyn/pyn.toml`; the repository's initial policy applies until one is added.
        #[arg(long)]
        no_policy: bool,
        /// Whether paths no policy entry covers are `shared` or `exclusive` in the starter policy. Asked in a terminal
        /// when omitted; `shared` otherwise. Not with `--policy` or `--no-policy`.
        #[arg(long, value_enum, conflicts_with_all = ["policy", "no_policy"])]
        default: Option<init_pyn::DefaultMode>,
        /// One line describing the repository.
        #[arg(long)]
        description: Option<String>,
        /// A named http or https link shown with the description, as `NAME=URL`; repeat for a second.
        #[arg(long = "link", value_parser = parse_link)]
        links: Vec<api::RepoLink>,
        /// A topic; repeat for more.
        #[arg(long = "topic")]
        topics: Vec<String>,
        /// The name of the default branch; `main` if omitted.
        #[arg(long)]
        default_branch: Option<String>,
        #[arg(skip)]
        quiet: bool,
    },
    /// Show a repository: its description, links, topics, languages, visibility, counts and your role.
    Show {
        /// `owner/name`.
        name: String,
    },
    /// Change a repository's description, links, topics or default branch; an empty description clears it. Owner and
    /// admin only.
    Edit {
        /// `owner/name`.
        name: String,
        #[arg(long)]
        description: Option<String>,
        /// Replace the links with these, as `NAME=URL`; repeat for a second.
        #[arg(long = "link", value_parser = parse_link, conflicts_with = "no_links")]
        links: Vec<api::RepoLink>,
        /// Remove every link.
        #[arg(long)]
        no_links: bool,
        /// Replace the topics with these; repeat for more.
        #[arg(long = "topic", conflicts_with = "no_topics")]
        topics: Vec<String>,
        /// Remove every topic.
        #[arg(long)]
        no_topics: bool,
        /// Whether people who can read the repository may fork it while it is private.
        #[arg(long)]
        allow_private_forks: Option<bool>,
        /// Make this branch the default. It must hold the same `.pyn/pyn.toml` revision as the current default, so
        /// changing the default never changes the policy.
        #[arg(long)]
        default_branch: Option<String>,
    },
    /// Set or clear a repository's icon. Owner and admin only.
    #[command(subcommand)]
    Icon(RepoIconCommand),
    /// Fork a repository you can read into your namespace or an organization: a copy of its default branch with its
    /// history and tags, and its policy, without its locks, linked to it as its source.
    Fork {
        /// `owner/name` of the repository to fork.
        name: String,
        /// The fork's name; the source's by default.
        #[arg(long = "name")]
        new_name: Option<String>,
        /// An organization to fork into; you by default.
        #[arg(long)]
        owner: Option<String>,
        /// Copy every branch and tag, not only the default branch.
        #[arg(long)]
        all_branches: bool,
    },
    /// List the forks of a repository that you may see.
    Forks {
        /// `owner/name`.
        name: String,
    },
    /// List the repositories you belong to.
    List {
        /// Only this owner's, including its public repositories you have no role in.
        #[arg(long)]
        owner: Option<String>,
    },
    /// List public repositories on the server, including ones you have no role in; works signed out.
    Explore {
        /// At most this many repositories.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Star a repository you can read; starring it again changes nothing.
    Star {
        /// `owner/name`.
        name: String,
    },
    /// Remove your star from a repository.
    Unstar {
        /// `owner/name`.
        name: String,
    },
    /// List the repositories someone starred that you may see, newest star first.
    Starred {
        /// The account; you by default.
        user: Option<String>,
    },
    /// Make a repository public (anyone may read it) or private (members only). Owner and admin only.
    Visibility {
        /// `owner/name`.
        name: String,
        /// `public` or `private`.
        visibility: String,
    },
    /// Show or set the role every member of the owning organization holds on a repository. Needs `manage_users`.
    BaseRole {
        /// `owner/name` of an organization's repository.
        name: String,
        /// `reader`, `writer`, `maintainer` or `admin`, or `none` to remove it; omit to show it.
        role: Option<String>,
    },
    /// Show the stored bytes, cap, files and revisions of a repository.
    Usage {
        /// `owner/name`.
        name: String,
        /// Also list stored bytes by top-level folder and the largest paths (repository admins).
        #[arg(long)]
        breakdown: bool,
    },
    /// Set the most space a repository may use: bytes, or a size like 50G; `default` removes the cap.
    /// Owner, server administrator or a service credential with manage_limits.
    StorageCap {
        /// `owner/name`.
        name: String,
        size: limits::LimitValue,
    },
    /// Delete a repository with its files, history, locks and access. Its audit log is kept.
    Delete {
        /// `owner/name`.
        name: String,
        /// Skip the typed confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum RepoIconCommand {
    /// Upload a png, jpeg or webp image of at most 1 MiB as the icon.
    Set {
        /// `owner/name`.
        name: String,
        file: PathBuf,
    },
    /// Remove the icon; the owner's avatar shows instead.
    Clear {
        /// `owner/name`.
        name: String,
    },
}

#[derive(Subcommand)]
enum OrgCommand {
    /// Create an organization; you become its first owner.
    Create { name: String },
    /// List the organizations you belong to.
    List,
    /// Show an organization, and its members if you belong to it.
    Show { name: String },
    /// Delete an organization that owns no repositories. Its audit log is kept.
    Delete {
        name: String,
        /// Skip the typed confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Show an organization's audit log, newest first (owners only).
    Audit {
        name: String,
        /// Only events this request caused.
        #[arg(long)]
        request_id: Option<String>,
        /// Only events of this operation: one command, or one action in the web app.
        #[arg(long)]
        operation_id: Option<String>,
        /// Only entries older than this id.
        #[arg(long)]
        before: Option<i64>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// List and change an organization's members.
    #[command(subcommand)]
    Member(OrgMemberCommand),
    /// List and cancel an organization's pending invitations.
    #[command(subcommand)]
    Invitation(OrgInvitationCommand),
    /// Show and change who may create repositories in an organization (owners only).
    #[command(subcommand)]
    Policy(OrgPolicyCommand),
    /// Show and change an organization's repository defaults (owners only).
    #[command(subcommand)]
    Settings(org_settings::OrgSettingsCommand),
    /// Manage an organization's webhooks: where its events are sent, with signing secrets and a delivery log (owners only).
    #[command(alias = "webhooks")]
    Webhook {
        org: String,
        #[command(subcommand)]
        command: webhook::OwnedWebhookCommand,
    },
}

#[derive(Subcommand)]
enum InvitationCommand {
    /// List the organization invitations waiting for you.
    List,
    /// Accept an invitation and join the organization with the offered role.
    Accept { org: String },
    /// Decline an invitation.
    Decline { org: String },
}

#[derive(Subcommand)]
enum OrgInvitationCommand {
    /// List an organization's pending invitations (owners only).
    List { org: String },
    /// Withdraw a pending invitation (owners only).
    Cancel { org: String, user: String },
}

#[derive(Subcommand)]
enum OrgPolicyCommand {
    /// Show the base setting for members and the rules.
    Show { org: String },
    /// Set what members may create when no rule applies.
    Set {
        org: String,
        /// `none`, `private` or `both`.
        #[arg(long)]
        members: String,
    },
    /// Let a team, user or role create repositories.
    Allow {
        org: String,
        /// `team`, `user` or `role`.
        kind: String,
        /// A team slug, a user name, or `owner` or `member` for a role.
        subject: String,
        /// `public`, `private` or `both`.
        #[arg(long, default_value = "both")]
        scope: String,
    },
    /// Stop a team, user or role from creating repositories; beats any allow.
    Deny {
        org: String,
        kind: String,
        subject: String,
        #[arg(long, default_value = "both")]
        scope: String,
    },
    /// Remove an allow or deny rule.
    Remove {
        org: String,
        /// `allow` or `deny`.
        effect: String,
        kind: String,
        subject: String,
    },
}

#[derive(Subcommand)]
enum OrgMemberCommand {
    /// List an organization's members.
    List { org: String },
    /// Invite an existing account to an organization (owners only); a server administrator may be able to add directly.
    #[command(alias = "invite")]
    Add {
        org: String,
        user: String,
        /// `owner` or `member`; member by default.
        #[arg(long)]
        role: Option<String>,
    },
    /// Change a member's role to `owner` or `member` (owners only).
    Set {
        org: String,
        user: String,
        role: String,
    },
    /// Remove a member, or leave by naming yourself. Drops their direct roles on the organization's repositories.
    Remove { org: String, user: String },
}

#[derive(Subcommand)]
enum TeamCommand {
    /// Create a team (organization owners only).
    Create {
        org: String,
        /// Display name; the slug is derived from it unless `--slug` is given.
        name: String,
        /// 1 to 39 lowercase letters, digits, `-` or `_`, starting with a letter or digit.
        #[arg(long)]
        slug: Option<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// List an organization's teams.
    List { org: String },
    /// Show a team with its members and the repositories it holds roles in.
    Show {
        /// `org/team`.
        team: String,
    },
    /// Delete a team, its memberships and its roles on repositories (owners only).
    Delete {
        /// `org/team`.
        team: String,
        /// Skip the typed confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Add or remove team members.
    #[command(subcommand)]
    Member(TeamMemberCommand),
    /// Give a team a role on one of the organization's repositories.
    Grant {
        /// `org/team`.
        team: String,
        /// `owner/name` of a repository the organization owns.
        repo: String,
        /// `reader`, `writer`, `maintainer` or `admin`.
        #[arg(long)]
        role: String,
    },
    /// Take a team's role on a repository away.
    Revoke {
        /// `org/team`.
        team: String,
        repo: String,
    },
    /// List the teams that hold a role in a repository.
    Access {
        /// `owner/name`; the current repository if omitted.
        repo: Option<String>,
    },
}

#[derive(Subcommand)]
enum TeamMemberCommand {
    /// Add an organization member to a team (owners only).
    Add {
        /// `org/team`.
        team: String,
        user: String,
    },
    /// Remove a user from a team (owners only).
    Remove {
        /// `org/team`.
        team: String,
        user: String,
    },
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct ConfigArgs {
    #[command(subcommand)]
    cmd: Option<ConfigCommand>,
    #[command(flatten)]
    git: git_home::ConfigFlags,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Ask for the user settings and write them to the user configuration file.
    Init,
    /// Show the settings that are set (the effective values unless --global or --local is given).
    List {
        #[arg(long, conflicts_with = "local")]
        global: bool,
        #[arg(long)]
        local: bool,
    },
    /// Show one setting.
    Get {
        key: String,
        #[arg(long, conflicts_with = "local")]
        global: bool,
        #[arg(long)]
        local: bool,
    },
    /// Set one setting for this workspace or git repository (--local, the default), or for your user with --global.
    Set {
        key: String,
        value: String,
        #[arg(long, conflicts_with = "local")]
        global: bool,
        #[arg(long)]
        local: bool,
    },
    /// Remove one setting of this workspace or git repository (--local, the default), or of your user with --global.
    Unset {
        key: String,
        #[arg(long, conflicts_with = "local")]
        global: bool,
        #[arg(long)]
        local: bool,
    },
    /// Approve the server, editor and store settings this folder asks for, after showing each one and where it is from.
    Trust,
}

#[derive(Subcommand)]
enum PolicyCommand {
    /// Show which paths would change mode, and which locks would be released, if this policy file were committed.
    Preview {
        /// A proposed `pyn.toml`.
        file: std::path::PathBuf,
    },
    /// List tracked paths where `lockable` in `.gitattributes` and `exclusive` in `.pyn/pyn.toml` disagree (git repositories).
    Lint {
        /// The policy to check against; the work tree's `.pyn/pyn.toml` by default.
        #[arg(long)]
        policy: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Create a token. It is shown once, and cannot be changed afterwards.
    Create {
        name: String,
        /// Comma-separated resource:level grants, for example contents:write,locks:admin, org_members:read or account_ssh_keys:write. Repository resources: metadata, contents, locks, policy, members, administration, audit, issues. Organization: org_members, org_teams, org_administration, org_audit. Account: account_profile, account_ssh_keys, account_locks. Levels: read and write, and admin for locks; metadata, audit, org_audit and account_locks take read only, policy and account_profile write only.
        #[arg(long, value_delimiter = ',', required_unless_present = "agent", conflicts_with_all = ["read_write", "full_access"])]
        permissions: Vec<String>,
        /// The resource owner: your account (the default) or an organization you belong to; taken from --repos when those are given.
        #[arg(long, conflicts_with = "agent")]
        owner: Option<String>,
        /// Repository access: public, all (every repository of the owner) or selected. Selected when --repos is given, or when permissions name repository resources; public otherwise.
        #[arg(long, conflicts_with_all = ["agent", "all_repos"])]
        access: Option<String>,
        /// Comma-separated repositories (owner/name) of a selected token; the current repository by default. An agent may name repositories of several owners.
        #[arg(long, value_delimiter = ',', conflicts_with = "all_repos")]
        repos: Vec<String>,
        /// Make an agent token: its name is the agent's, and the locks it takes are its own. Read only unless told otherwise.
        #[arg(long)]
        agent: bool,
        /// An agent that reaches every repository you can use, now and later.
        #[arg(long, requires = "agent")]
        all_repos: bool,
        /// An agent that may write files and take locks.
        #[arg(long, requires = "agent", conflicts_with = "full_access")]
        read_write: bool,
        /// An agent that may do everything you may in its repositories, never account management. Asks before it makes one.
        #[arg(long, requires = "agent")]
        full_access: bool,
        /// Confirm --full-access without asking, as is needed without a terminal.
        #[arg(long, requires = "full_access")]
        yes: bool,
        /// Expire the token after this many days; 30 by default.
        #[arg(long, conflicts_with_all = ["never", "expires"])]
        expires_days: Option<i64>,
        /// Expire the token at the end of this date (YYYY-MM-DD, UTC).
        #[arg(long, conflicts_with = "never")]
        expires: Option<String>,
        /// Never expire the token.
        #[arg(long)]
        never: bool,
    },
    /// List your tokens, or another user's with --for (needs manage_users in a repository they belong to).
    List {
        #[arg(long = "for")]
        for_user: Option<String>,
    },
    /// Revoke a token by id.
    Revoke { id: String },
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Add a public key. Without a file, uses ~/.ssh/id_ed25519.pub, id_ecdsa.pub or id_rsa.pub, whichever exists first.
    Add {
        /// A public key file (a `.pub` file).
        file: Option<std::path::PathBuf>,
        /// A name for the key; defaults to the comment in the key.
        #[arg(long)]
        title: Option<String>,
    },
    /// List your keys, or another user's with --for (server administrators only).
    List {
        #[arg(long = "for")]
        for_user: Option<String>,
    },
    /// Remove a key by id.
    Remove {
        id: String,
        #[arg(long = "for")]
        for_user: Option<String>,
    },
}

#[derive(Subcommand)]
enum InviteCommand {
    /// Create a one-time invitation code. It is shown once.
    Create {
        /// `reader`, `writer`, `maintainer` or `admin`.
        #[arg(long, default_value = "reader")]
        role: String,
        /// How long the invitation can be used, in hours: 1 to 8760.
        #[arg(long, default_value_t = 48)]
        hours: i64,
    },
    List,
    Revoke {
        id: String,
    },
}

#[derive(Subcommand)]
enum UserCommand {
    /// Add an account with an initial password and a role.
    Add {
        username: String,
        /// `reader`, `writer`, `maintainer` or `admin`.
        #[arg(long, default_value = "reader")]
        role: String,
        #[arg(long)]
        password_stdin: bool,
    },
}

#[derive(Subcommand)]
enum MemberCommand {
    List,
    /// Give an existing account a role; register new people with `pyn user add` or an invitation.
    Set {
        user: String,
        /// `reader`, `writer`, `maintainer` or `admin`.
        role: String,
    },
    /// Take an account's direct role away; access through a team or the organization stays.
    Remove {
        user: String,
    },
}

#[derive(Subcommand)]
enum RoleCommand {
    List,
    /// Replace what a role grants.
    Set {
        /// `reader`, `writer`, `maintainer` or `admin`.
        role: String,
        /// Comma-separated permissions: `read`, `lock`, `checkin`, `restore`, `force_unlock`, `edit_policy`,
        /// `manage_users`, `manage_roles`, `view_audit`.
        #[arg(long, value_delimiter = ',', required = true)]
        permissions: Vec<String>,
    },
}

/// The `--request-id` and `--operation-id` filters of an audit log.
struct IdFilter {
    request_id: Option<String>,
    operation_id: Option<String>,
}

impl IdFilter {
    fn apply(&self, mut req: transport::Call) -> transport::Call {
        for (key, value) in [
            ("request_id", &self.request_id),
            ("operation_id", &self.operation_id),
        ] {
            if let Some(v) = value {
                req = req.query(&[(key, v)]);
            }
        }
        req
    }

    /// A server without these filters ignores them; its unfiltered answer is refused rather than shown.
    fn check(&self, page: &api::AuditPage) -> Result<()> {
        let matches = |want: &Option<String>, got: &Option<String>| want.is_none() || want == got;
        let all = page.entries.iter().all(|e| {
            matches(&self.request_id, &e.request_id) && matches(&self.operation_id, &e.operation_id)
        });
        if !all {
            bail!("this server cannot filter the audit log by id; upgrade the server");
        }
        Ok(())
    }
}

fn fatal_message(error: &anyhow::Error) -> String {
    let mut message = String::new();
    let mut previous = String::new();
    for cause in error.chain() {
        let detail = cause.to_string();
        // A wrapper's Display may already embed its source as `{source}` or `<context>: {source}`.
        let embedded = previous == detail || previous.ends_with(&format!(": {detail}"));
        if !embedded {
            if !message.is_empty() {
                message.push_str(": ");
            }
            message.push_str(&detail);
        }
        previous = detail;
    }
    message
}

/// Puts `branch.<current>.mergeOptions` right after `merge`, so the command line's own options win; with
/// `--abort`, `--continue` or `--quit` they are only checked.
fn with_merge_options(mut args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    const ENDS: [&str; 3] = ["--abort", "--continue", "--quit"];
    let mut i = 1;
    while let Some(arg) = args.get(i) {
        match arg.to_str() {
            Some("--server" | "--token" | "--user" | "--repo") => i += 1,
            Some(a) if a.starts_with('-') => {}
            _ => break,
        }
        i += 1;
    }
    if args.get(i).is_none_or(|a| a != "merge") {
        return args;
    }
    let git = std::env::current_dir()
        .ok()
        .and_then(|cwd| git_home::detect(&cwd).ok().flatten());
    if args.iter().any(|a| ENDS.iter().any(|e| a == e)) {
        if let Some(git) = &git {
            git_home::check_merge_options(git);
        }
        return args;
    }
    let configured = git.and_then(|git| git_home::configured_merge_options(&git));
    if let Some(words) = configured {
        args.splice(i + 1..i + 1, words.into_iter().map(Into::into));
    }
    args
}

/// The 16 colors of the terminal for `--help` and usage errors; the text is painted only where `colour` says so.
const fn help_styles() -> clap::builder::styling::Styles {
    use clap::builder::styling::{AnsiColor, Effects, Styles};
    Styles::styled()
        .header(AnsiColor::Yellow.on_default().effects(Effects::BOLD))
        .usage(AnsiColor::Yellow.on_default().effects(Effects::BOLD))
        .literal(AnsiColor::Green.on_default().effects(Effects::BOLD))
        .placeholder(AnsiColor::Cyan.on_default())
        .error(AnsiColor::Red.on_default().effects(Effects::BOLD))
        .valid(AnsiColor::Green.on_default())
        .invalid(AnsiColor::Yellow.on_default())
}

/// Prints what clap has to say (help, version, a usage error), painted when its stream is.
fn print_clap(e: &clap::Error) {
    use std::io::Write;
    let stream = if e.use_stderr() {
        colour::Stream::Err
    } else {
        colour::Stream::Out
    };
    let styled = e.render();
    let text = if colour::on(stream, &["color.ui"]) {
        styled.ansi().to_string()
    } else {
        styled.to_string()
    };
    let _ = if e.use_stderr() {
        std::io::stderr().write_all(text.as_bytes())
    } else {
        std::io::stdout().write_all(text.as_bytes())
    };
}

/// A repeated switch means the same as one, as in git; counted, listed and grouped options keep their meaning.
fn repeats_allowed(cmd: clap::Command) -> clap::Command {
    use clap::ArgAction;
    let switches: Vec<_> = cmd
        .get_arguments()
        .filter(|a| matches!(a.get_action(), ArgAction::SetTrue | ArgAction::SetFalse))
        .filter(|a| {
            !cmd.get_groups()
                .any(|g| !g.clone().is_multiple() && g.get_args().any(|id| id == a.get_id()))
        })
        .map(|a| a.get_id().clone())
        .collect();
    let names: Vec<_> = cmd
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    let mut cmd = switches
        .into_iter()
        .fold(cmd, |c, id| c.mut_arg(id.clone(), |a| a.overrides_with(id)));
    for name in names {
        cmd = cmd.mut_subcommand(name, repeats_allowed);
    }
    cmd
}

fn parse_cli(args: Vec<std::ffi::OsString>) -> Result<Cli, clap::Error> {
    use clap::FromArgMatches;
    let matches = repeats_allowed(Cli::command()).try_get_matches_from(args)?;
    let mut cli = Cli::from_arg_matches(&matches)?;
    // A set but empty PYN_TOKEN means no token, so the saved sign-in applies.
    cli.token = cli.token.filter(|t| !t.is_empty());
    cli.repo = cli.repo.map(|r| address::stored_repo(&r));
    if matches.value_source("repo") == Some(clap::parser::ValueSource::CommandLine) {
        cli.repo_typed = cli.repo.clone();
    }
    cli.server_typed =
        matches.value_source("server") == Some(clap::parser::ValueSource::CommandLine);
    if let Command::Branching(Branching::Merge(merge)) = &mut cli.command
        && let Some(("merge", sub)) = matches.subcommand()
    {
        merge.order_message_parts(sub);
    }
    Ok(cli)
}

fn main() {
    closed_pipe::install();
    colour::set_console(platform::enable_colour());
    colour::set_flag(colour::flag_from_args(
        &std::env::args_os().collect::<Vec<_>>(),
    ));
    pyn_gittransport::promisor::install();
    git_home::lfs_net::install();
    if let Some(name) = subcommand_refused_on_git() {
        let json = std::env::args_os().any(|a| a == "--json");
        no_server_exit(&name, &unsupported::message_on_git(&name), json, 1);
    }
    if let Some(name) = first_subcommand()
        && unsupported::REFUSED_OFF_GIT.contains(&name.as_str())
        && !in_git_home()
        && !in_pyn_workspace()
    {
        eprintln!("fatal: not a git repository (or any of the parent directories): .git");
        crate::workspace_lock::exit(128);
    }
    let mut cli = match parse_cli(with_merge_options(attached_gpg_keys(attached_pull_rebase(
        counted_log(numbered_commits(rename::attached(
            std::env::args_os().collect(),
        ))),
    )))) {
        Ok(cli) => cli,
        Err(e) => {
            let code = match (e.use_stderr(), fatal_option_error(&e)) {
                (false, _) => 0,
                (true, true) => 128,
                (true, false) => 129,
            };
            if let Some(arg) = unrecognized_log_option(&e) {
                eprintln!("fatal: unrecognized argument: {arg}");
                crate::workspace_lock::exit(128);
            }
            print_clap(&e);
            crate::workspace_lock::exit(code);
        }
    };
    if cli.json {
        if !json_supported(&cli.command) {
            usage_error("`--json` is not available for this command");
        }
        json_out::set();
    }
    if let Err(e) = expand_pathspec_files(&mut cli.command) {
        eprintln!("fatal: {e}");
        crate::workspace_lock::exit(128);
    }
    if let Command::Editing(Editing::Add {
        paths,
        update: false,
        all: false,
        patch: false,
        interactive: false,
        ..
    }) = &cli.command
        && paths.is_empty()
        && (in_git_home() || in_pyn_workspace())
        && !in_bare_git_home()
    {
        eprintln!("Nothing specified, nothing added.");
        eprintln!("hint: Maybe you wanted to say 'git add .'?");
        eprintln!("hint: Turn this message off by running");
        eprintln!("hint: \"git config advice.addEmptyPathspec false\"");
        crate::workspace_lock::exit(0);
    }
    if let Command::Identity(Identity::Config(args)) = &cli.command
        && args.cmd.is_none()
        && !args.git.is_empty()
    {
        let result = std::env::current_dir()
            .map_err(Into::into)
            .and_then(|cwd| git_home::config_flags(&cwd, &args.git));
        if let Err(e) = result {
            eprintln!("fatal: {}", sanitize::text(&fatal_message(&e)));
            crate::workspace_lock::exit(128);
        }
        return;
    }
    if let Command::Plumbing(Plumbing::Shortlog(args)) = &cli.command
        && !in_git_home()
        && !in_pyn_workspace()
    {
        if let Err(e) = git_home::shortlog_outside_repo(args) {
            eprintln!("fatal: {}", sanitize::text(&fatal_message(&e)));
            crate::workspace_lock::exit(128);
        }
        return;
    }
    if let Command::Workspaces(Workspaces::Status(args)) = &cli.command
        && let Err((code, message)) = args.check_porcelain()
    {
        eprintln!("{message}");
        crate::workspace_lock::exit(code);
    }
    if let Command::Editing(Editing::Rm(args)) = &cli.command
        && args.paths.is_empty()
    {
        eprintln!("fatal: No pathspec was given. Which files should I remove?");
        crate::workspace_lock::exit(128);
    }
    if let Command::External(args) = &cli.command {
        let name = args
            .first()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_default();
        let message = if in_git_home() {
            unsupported::message_on_git(&name)
        } else {
            unsupported::message(&name)
        };
        eprintln!("{message}");
        crate::workspace_lock::exit(1);
    }
    let json = json_out::on();
    let report = |prefix: &str, e: &anyhow::Error, message: &str| {
        let message = sanitize::text(message);
        if json {
            json_out::print_error(e, &message);
        } else {
            eprintln!("{prefix}{message}");
        }
    };
    standalone::publishing(&cli.command);
    let done = run(cli);
    place_submodules();
    workspace_lock::release();
    if let Err(e) = done {
        if let Some(refused) = e.downcast_ref::<git_home::Refused>() {
            report("error: ", &e, &refused.to_string());
            crate::workspace_lock::exit(1);
        }
        if let Some(exits) = e.downcast_ref::<git_home::Exits>() {
            report("error: ", &e, &exits.1);
            crate::workspace_lock::exit(exits.0);
        }
        if let Some(rejected) = e.downcast_ref::<local_sync::Rejected>() {
            report("", &e, &rejected.to_string());
            crate::workspace_lock::exit(1);
        }
        if let Some(declined) = e.downcast_ref::<local_sync::Declined>() {
            report("fatal: ", &e, &declined.to_string());
            crate::workspace_lock::exit(1);
        }
        if let Some(rejected) = e.downcast_ref::<local_sync::LockRejected>() {
            report("", &e, &rejected.to_string());
            crate::workspace_lock::exit(128);
        }
        if let Some(left) = e.downcast_ref::<autostash::LeftAside>()
            && left.rejected()
        {
            report("", &e, &left.to_string());
            crate::workspace_lock::exit(1);
        }
        report("fatal: ", &e, &fatal_message(&e));
        crate::workspace_lock::exit(128);
    }
}

fn json_supported(command: &Command) -> bool {
    matches!(
        command,
        Command::Identity(Identity::Whoami)
            | Command::Identity(Identity::Doctor)
            | Command::Identity(Identity::Version { check: true })
            | Command::Workspaces(Workspaces::Status(_))
            | Command::Branching(Branching::Branch(_) | Branching::Issue(_) | Branching::Label(_))
            | Command::Branching(Branching::Milestone(_))
            | Command::History(History::Log { .. })
            | Command::Locking(Locking::Locks { .. })
            | Command::Locking(Locking::Lock { .. })
            | Command::Locking(Locking::Unlock { .. })
            | Command::Locking(Locking::Files)
            | Command::Locking(Locking::Ls { .. })
            | Command::Locking(Locking::Summary)
            | Command::History(History::Activity { .. })
            | Command::History(History::Audit {
                collisions: true,
                ..
            })
            | Command::Administration(Administration::Admin(admin::AdminCommand::AccessSession(_)))
    )
}

fn expand_pathspec_files(command: &mut Command) -> Result<()> {
    match command {
        Command::Editing(Editing::Add {
            paths,
            pathspec_file,
            patch,
            interactive,
            ..
        }) => pathspec_file.expand(
            paths,
            (*patch || *interactive).then_some("--interactive/--patch"),
        ),
        Command::History(History::Restore {
            args,
            pathspec_file,
            patch,
            ..
        }) => {
            pathspec_file.expand(args, patch.then_some("--patch"))?;
            if pathspec_file.pathspec_from_file.is_some() && args.is_empty() {
                bail!("you must specify path(s) to restore");
            }
            Ok(())
        }
        Command::Editing(Editing::Rm(a)) => a.pathspec_file.expand(&mut a.paths, None),
        Command::Syncing(Syncing::Reset(a)) => a.expand_pathspec_file(),
        Command::Branching(Branching::Checkout(a)) => a.expand_pathspec_file(),
        Command::Branching(Branching::Stash(a)) => a.expand_pathspec_file(),
        _ => Ok(()),
    }
}

/// The option git's revision parser rejects with `fatal: unrecognized argument` (128) in `log`, `show` and `reflog`.
fn unrecognized_log_option(e: &clap::Error) -> Option<String> {
    if e.kind() != clap::error::ErrorKind::UnknownArgument
        || !matches!(
            first_subcommand().as_deref(),
            Some("log" | "show" | "reflog")
        )
    {
        return None;
    }
    if std::env::args().any(|a| matches!(a.as_str(), "expire" | "delete" | "exists")) {
        return None;
    }
    let arg = e.get(clap::error::ContextKind::InvalidArg)?.to_string();
    (arg.starts_with('-') && !git_log_options::is_git_option(&arg)).then_some(arg)
}

/// Whether git reports this parser error as fatal (128) rather than as a usage error (129).
fn fatal_option_error(e: &clap::Error) -> bool {
    use clap::error::ErrorKind::{
        InvalidSubcommand, InvalidValue, UnknownArgument, ValueValidation,
    };
    let kind = e.kind();
    match first_subcommand().as_deref() {
        Some("log" | "show") => matches!(kind, InvalidValue | ValueValidation),
        Some("stash") => {
            let word = e.get(clap::error::ContextKind::InvalidArg);
            matches!(kind, UnknownArgument | InvalidSubcommand)
                && word.is_some_and(|w| !w.to_string().starts_with('-'))
        }
        _ => false,
    }
}

/// After a command that changes the workspace, its submodule folders follow the commit it left checked out.
fn place_submodules() {
    if !workspace_lock::holds() {
        return;
    }
    if let Some(ws) = std::env::current_dir()
        .ok()
        .and_then(|cwd| Workspace::discover(&cwd))
        && let Err(e) = links::sync(&ws)
    {
        eprintln!("warning: could not bring the submodule folders up to date: {e:#}");
    }
}

fn in_pyn_workspace() -> bool {
    std::env::current_dir()
        .ok()
        .is_some_and(|cwd| Workspace::discover(&cwd).is_some())
}

fn in_git_home() -> bool {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| git_home::detect(&cwd).ok().flatten())
        .is_some()
}

fn in_bare_git_home() -> bool {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| git_home::detect(&cwd).ok().flatten())
        .is_some_and(|g| g.is_bare())
}

/// Rewrites `format-patch -<n>` to `--count=<n>`, since a number is not a clap flag name.
fn numbered_commits(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some(at) = args.iter().skip(1).position(|a| a == "format-patch") else {
        return args;
    };
    let mut seen_dashes = false;
    args.into_iter()
        .enumerate()
        .map(|(i, a)| {
            let text = a.to_string_lossy();
            seen_dashes |= i > at + 1 && text == "--";
            match text.strip_prefix('-') {
                Some(n)
                    if i > at + 1
                        && !seen_dashes
                        && !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    format!("--count={n}").into()
                }
                _ => a,
            }
        })
        .collect()
}

/// Rewrites `log -<n>` to `--max-count=<n>`; clap has no option named by digits.
fn counted_log(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some(at) = args
        .iter()
        .skip(1)
        .position(|a| a == "log" || a == "history")
        .map(|i| i + 1)
    else {
        return args;
    };
    let mut ended = false;
    let rewritten = args.iter().enumerate().map(|(i, arg)| {
        let text = arg.to_string_lossy();
        ended |= i > at && text == "--";
        match text.strip_prefix('-') {
            Some(n)
                if i > at && !ended && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) =>
            {
                format!("--max-count={n}").into()
            }
            _ => arg.clone(),
        }
    });
    rewritten.collect()
}

/// Rewrites `pull -r<mode>` to `--rebase=<mode>`; clap takes an optional value only after `=`.
fn attached_pull_rebase(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some(at) = args.iter().skip(1).position(|a| a == "pull").map(|i| i + 1) else {
        return args;
    };
    let Some((head, tail)) = args.split_at_checked(at + 1) else {
        return args;
    };
    let mut out = head.to_vec();
    let mut rest = tail.iter();
    while let Some(arg) = rest.next() {
        let text = arg.to_string_lossy();
        match text.as_ref() {
            "--" => {
                out.push(arg.clone());
                out.extend(rest.by_ref().cloned());
            }
            "-s" | "-X" | "--strategy" | "--strategy-option" => {
                out.push(arg.clone());
                out.extend(rest.next().cloned());
            }
            t if let Some(mode) = t.strip_prefix("-r").filter(|m| !m.is_empty()) => {
                out.push(format!("--rebase={mode}").into());
            }
            _ => out.push(arg.clone()),
        }
    }
    out
}

/// Rewrites `-S<keyid>` to `--gpg-sign=<keyid>` on the commands that sign; clap takes an optional value only after `=`.
fn attached_gpg_keys(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    const SIGNING: [&str; 7] = [
        "commit",
        "merge",
        "pull",
        "cherry-pick",
        "revert",
        "rebase",
        "am",
    ];
    let Some((at, valued)) = args.iter().enumerate().skip(1).find_map(|(i, a)| {
        let name = SIGNING.iter().find(|n| a == **n)?;
        let valued: &[&str] = match *name {
            "commit" => &["-m", "-F", "--message", "--file", "--author", "--date"],
            "merge" => &[
                "-m",
                "-F",
                "--message",
                "-s",
                "-X",
                "--strategy",
                "--strategy-option",
            ],
            "pull" => &["-s", "-X", "--strategy", "--strategy-option"],
            "rebase" => &[
                "-s",
                "-X",
                "-x",
                "--exec",
                "--onto",
                "--strategy",
                "--strategy-option",
            ],
            "am" => &[
                "-p",
                "--directory",
                "--whitespace",
                "-C",
                "--patch-format",
                "--exclude",
                "--include",
            ],
            _ => &["-m", "--mainline", "-X", "--strategy-option", "--strategy"],
        };
        Some((i, valued))
    }) else {
        return args;
    };
    let Some((head, tail)) = args.split_at_checked(at + 1) else {
        return args;
    };
    let mut out = head.to_vec();
    let mut rest = tail.iter();
    while let Some(arg) = rest.next() {
        let text = arg.to_string_lossy();
        match text.as_ref() {
            "--" => {
                out.push(arg.clone());
                out.extend(rest.by_ref().cloned());
            }
            t if valued.contains(&t) => {
                out.push(arg.clone());
                out.extend(rest.next().cloned());
            }
            t if let Some(key) = t.strip_prefix("-S").filter(|k| !k.is_empty()) => {
                out.push(format!("--gpg-sign={key}").into());
            }
            _ => out.push(arg.clone()),
        }
    }
    out
}

/// The subcommand named on the command line, before any argument parsing.
fn first_subcommand() -> Option<String> {
    let mut args = std::env::args().skip(1);
    loop {
        let arg = args.next()?;
        match arg.as_str() {
            "--server" | "--token" | "--user" | "--repo" => {
                args.next();
            }
            a if a.starts_with('-') => {}
            _ => return Some(arg),
        }
    }
}

/// The subcommand named on the command line when a git repository cannot take it, so its arguments are never parsed.
fn subcommand_refused_on_git() -> Option<String> {
    let name = first_subcommand()?;
    (unsupported::REFUSED_BEFORE_PARSING.contains(&name.as_str()) && in_git_home()).then_some(name)
}

/// The commands that end with git's "not a git repository" outside one.
macro_rules! needs_git_repository {
    () => {
        Command::Inspection(Inspection::RevParse(_))
            | Command::Inspection(Inspection::CheckAttr(_))
            | Command::Inspection(Inspection::LsFiles(_))
            | Command::Inspection(Inspection::LsTree(_))
            | Command::Inspection(Inspection::CatFile(_))
            | Command::Inspection(Inspection::VerifyCommit(_))
            | Command::Inspection(Inspection::VerifyTag(_))
            | Command::Inspection(Inspection::ShowRef(_))
            | Command::Inspection(Inspection::SparseCheckout(_))
            | Command::Plumbing(Plumbing::CountObjects(_))
            | Command::Plumbing(Plumbing::Fsck(_))
            | Command::Plumbing(Plumbing::Prune(_))
            | Command::Plumbing(Plumbing::Gc(_))
            | Command::Plumbing(Plumbing::PackRefs(_))
            | Command::Plumbing(Plumbing::PrunePacked(_))
            | Command::Plumbing(Plumbing::PackObjects(_))
            | Command::Plumbing(Plumbing::UnpackObjects(_))
            | Command::Plumbing(Plumbing::Maintenance(_))
            | Command::Plumbing(Plumbing::Repack(_))
            | Command::Plumbing(Plumbing::Shortlog(_))
            | Command::Plumbing(Plumbing::CheckMailmap(_))
            | Command::Plumbing(Plumbing::Describe(_))
            | Command::Plumbing(Plumbing::NameRev(_))
            | Command::Branching(Branching::Bisect(_))
            | Command::Plumbing(Plumbing::FormatPatch(_))
            | Command::Plumbing(Plumbing::Apply(_))
            | Command::Plumbing(Plumbing::Am(_))
    };
}

/// Ends a command only a git repository has, before anything asks for a server.
fn refuse_off_git(command: &Command) {
    match command {
        Command::Branching(Branching::Stash(_)) if !in_pyn_workspace() => {
            eprintln!("{}", unsupported::message("stash"));
            crate::workspace_lock::exit(1);
        }
        Command::Branching(Branching::Worktree(_)) if !in_pyn_workspace() => {
            eprintln!("{}", unsupported::message("worktree"));
            crate::workspace_lock::exit(1);
        }
        Command::Branching(Branching::Submodule(_)) => {
            eprintln!("{}", unsupported::message("submodule"));
            crate::workspace_lock::exit(1);
        }
        Command::Branching(Branching::Clean(_)) => {
            eprintln!("{}", unsupported::message("clean"));
            crate::workspace_lock::exit(1);
        }
        Command::Branching(Branching::Grep(_)) => {
            eprintln!("{}", unsupported::message("grep"));
            crate::workspace_lock::exit(1);
        }
        Command::Branching(Branching::Blame(_)) if !in_pyn_workspace() => {
            eprintln!("{}", unsupported::message("blame"));
            crate::workspace_lock::exit(1);
        }
        Command::Branching(Branching::Annotate(_)) if !in_pyn_workspace() => {
            eprintln!("{}", unsupported::message("annotate"));
            crate::workspace_lock::exit(1);
        }
        Command::Branching(Branching::Reflog(_)) if !in_pyn_workspace() => {
            eprintln!("{}", unsupported::message("reflog"));
            crate::workspace_lock::exit(1);
        }
        Command::Branching(Branching::Lfs(_)) => {
            eprintln!("{}", unsupported::message("lfs"));
            crate::workspace_lock::exit(1);
        }
        needs_git_repository!() => {
            eprintln!("fatal: not a git repository (or any of the parent directories): .git");
            crate::workspace_lock::exit(128);
        }
        _ => {}
    }
}

/// The workspace the command acts on, and whether it runs in a repository that has no server. There a command only a
/// server can answer is refused, unless it names another repository and needs no workspace.
fn converted_meanwhile(cli: &Cli, cwd: &Path) -> Result<()> {
    if !matches!(cli.command, Command::Identity(Identity::Config(_)))
        && git_home::detect(cwd)?.is_some()
    {
        bail!("this workspace was converted to a git repository meanwhile; run the command again");
    }
    Ok(())
}

fn without_server(cli: &Cli, ws: Option<Workspace>) -> Result<(Option<Workspace>, bool)> {
    if matches!(cli.command, Command::Identity(Identity::Whoami))
        && cli.server.is_none()
        && ws.as_ref().is_some_and(standalone::is)
    {
        return Err(standalone::NotConnected::new("whoami").into());
    }
    if (runs_anywhere(&cli.command) && !acts_on_repository(&cli.command))
        || matches!(
            cli.command,
            Command::Identity(Identity::Config(_)) | Command::Accounts(Accounts::Clone { .. })
        )
        || !ws.as_ref().is_some_and(standalone::is)
    {
        return Ok((ws, false));
    }
    let named_repo = cli.repo_typed.is_some()
        && matches!(
            cli.command,
            Command::Locking(Locking::Files) | Command::Editing(Editing::Get { .. })
        );
    if works_alone(&cli.command) && !named_repo {
        return Ok((ws, true));
    }
    let on_workspace = matches!(
        cli.command,
        Command::Syncing(_) | Command::Branching(_) | Command::Workspaces(_)
    );
    if cli.repo_typed.is_some() && !on_workspace {
        return Ok((None, false));
    }
    let command = match &cli.command {
        Command::Workspaces(Workspaces::Convert(_)) => "convert --home git".to_string(),
        _ => first_subcommand().unwrap_or_default(),
    };
    Err(standalone::NotConnected::new(&command).into())
}

/// Commands that need nobody else, so a repository with no server has them.
fn works_alone(command: &Command) -> bool {
    match command {
        Command::Branching(
            Branching::Pr(_) | Branching::Issue(_) | Branching::Label(_) | Branching::Milestone(_),
        ) => false,
        Command::Branching(_)
        | Command::Inspection(Inspection::Diff { .. })
        | Command::Plumbing(Plumbing::Show { .. })
        | Command::Workspaces(Workspaces::Status(_))
        | Command::Locking(Locking::Edit { .. })
        | Command::Locking(Locking::Files)
        | Command::Editing(Editing::Get {
            commit: Some(_), ..
        })
        | Command::History(History::Log { .. } | History::Restore { .. }) => true,
        Command::Editing(editing) => matches!(
            editing,
            Editing::Add { .. } | Editing::Rm(_) | Editing::Mv(_) | Editing::Commit { .. }
        ),
        Command::Syncing(syncing) => matches!(
            syncing,
            Syncing::Reset(_)
                | Syncing::CherryPick(_)
                | Syncing::Revert(_)
                | Syncing::Rebase(_)
                | Syncing::Migrate
                | Syncing::Remote(_)
        ),
        _ => false,
    }
}

/// Commands that run anywhere but act on the repository of the workspace when none is named.
fn acts_on_repository(command: &Command) -> bool {
    if let Command::History(History::Token(TokenCommand::Create {
        access,
        repos,
        permissions,
        agent,
        all_repos,
        ..
    })) = command
    {
        if *agent {
            return repos.is_empty() && !all_repos;
        }
        return token_args::takes_current_repo(access.as_deref(), repos, permissions);
    }
    matches!(
        command,
        Command::Administration(
            Administration::Member(_) | Administration::Role(_) | Administration::Webhook(_)
        ) | Command::Identity(Identity::Invite(_) | Identity::User(_))
            | Command::Accounts(Accounts::Team(TeamCommand::Access { repo: None }))
    )
}

/// Whether the command is a `pyn config` that reads or writes the user's settings and not the workspace's.
fn user_settings_only(command: &Command) -> bool {
    let Command::Identity(Identity::Config(args)) = command else {
        return false;
    };
    matches!(
        args.cmd,
        Some(
            ConfigCommand::Init
                | ConfigCommand::List { global: true, .. }
                | ConfigCommand::Get { global: true, .. }
                | ConfigCommand::Set { global: true, .. }
                | ConfigCommand::Unset { global: true, .. }
        )
    )
}

/// Commands that address a server through the global config, so a git repository does not stop them.
fn runs_anywhere(command: &Command) -> bool {
    matches!(
        command,
        Command::Accounts(Accounts::Login { .. })
            | Command::Accounts(Accounts::Logout)
            | Command::Accounts(Accounts::Register { .. })
            | Command::Accounts(Accounts::Password { .. })
            | Command::Accounts(Accounts::Account(_))
            | Command::Identity(Identity::Key(_))
            | Command::Identity(Identity::Profile(_))
            | Command::History(History::Token(_))
            | Command::Identity(Identity::User(_))
            | Command::Accounts(Accounts::Org(_))
            | Command::Accounts(Accounts::Invitation(_))
            | Command::Accounts(Accounts::Team(_))
            | Command::Accounts(Accounts::Repo(_))
            | Command::Administration(Administration::Watch { .. })
            | Command::Administration(Administration::Unwatch { .. })
            | Command::Administration(Administration::Watching)
            | Command::History(History::Activity { .. })
            | Command::Administration(Administration::Usage { .. })
            | Command::Administration(Administration::Setup { .. })
            | Command::Administration(Administration::Admin(_))
            | Command::Identity(Identity::Whoami)
            | Command::Identity(Identity::Version { .. })
            | Command::Administration(Administration::Member(_))
            | Command::Administration(Administration::Role(_))
            | Command::Administration(Administration::Webhook(_))
            | Command::Identity(Identity::Invite(_))
            | Command::Workspaces(Workspaces::LsRemote(_))
            | Command::Workspaces(Workspaces::Bundle(_))
    )
}

/// Whether a lock command in a git repository goes to a pyn server, because the run names one instead of the git
/// repository's LFS locks. A server without the repository it needs is refused.
fn locks_on_server(cli: &Cli) -> Result<bool> {
    let needs_repo = match &cli.command {
        Command::Locking(Locking::Locks { mine, all, .. }) => !(*mine || *all),
        Command::Locking(Locking::Unlock { all, .. }) => !*all,
        Command::Locking(Locking::Lock { .. }) => true,
        _ => return Ok(false),
    };
    let named = |value: &Option<String>| value.as_ref().is_some_and(|v| !v.is_empty());
    if needs_repo && named(&cli.repo) {
        return Ok(true);
    }
    if !named(&cli.server) {
        return Ok(false);
    }
    if needs_repo {
        return Err(agents::Coded {
            code: standalone::CODE,
            message: "a pyn server is named but no repository, and this is a git repository: pass --repo owner/name \
                      (or set PYN_REPO), or leave out --server and PYN_SERVER to use the Git LFS locks of the remote"
                .into(),
        }
        .into());
    }
    Ok(true)
}

/// Clones from a git remote when the address is one; `None` leaves it to the pyn server clone.
fn clone_from_git(cli: &Cli, cwd: &std::path::Path) -> Result<Option<()>> {
    let Command::Accounts(Accounts::Clone {
        source,
        dir,
        revision,
        local_store,
        no_local_store,
        git,
    }) = &cli.command
    else {
        return Ok(None);
    };
    let unanswered = match address::kind(source)? {
        address::Kind::Git => None,
        address::Kind::Pyn(_) => return Ok(None),
        address::Kind::Http(src) => {
            let server = src
                .server
                .as_deref()
                .context("an http address names a server")?;
            // A configuration that cannot be read is reported by the git clone.
            let proxy = git_home::http_proxy(source, git).ok().flatten();
            match probe::decide(probe::run(server, proxy.as_deref())) {
                probe::Host::Pyn => return Ok(None),
                probe::Host::Git { inconclusive } => inconclusive.map(|why| {
                    pyn_gittransport::redact_text(&format!(
                        "{server} did not answer as a pyn server ({why})"
                    ))
                }),
            }
        }
    };
    if revision.is_some() {
        usage_error("`--revision` applies to a pyn server, not a git remote");
    }
    if *local_store || *no_local_store {
        usage_error(
            "`--local-store` and `--no-local-store` apply to a pyn server, not a git remote",
        );
    }
    git_home::clone(source, dir.as_deref(), cwd, git, unanswered.as_deref())?;
    Ok(Some(()))
}

fn run(cli: Cli) -> Result<()> {
    let cwd = std::env::current_dir()?;
    // Before anything that could refuse, write or prompt: a broken setup is what it reports.
    if matches!(cli.command, Command::Identity(Identity::Doctor)) {
        let given = doctor::Given {
            server: cli.server,
            server_typed: cli.server_typed,
            repo: cli.repo,
            repo_typed: cli.repo_typed.is_some(),
            token: cli.token,
            user: cli.user,
        };
        if !doctor::run(given, &cwd)? {
            crate::workspace_lock::exit(1);
        }
        return Ok(());
    }
    if clone_from_git(&cli, &cwd)?.is_some() {
        return Ok(());
    }
    if let Command::Workspaces(Workspaces::InitGit(args)) = &cli.command {
        return git_home::init_git(args, &cwd);
    }
    let given = cli.server.as_ref().map(|_| {
        if cli.server_typed {
            Origin::Flag
        } else {
            Origin::Env
        }
    });
    if let Command::Workspaces(Workspaces::Convert(args)) = &cli.command
        && args.home == Some(git_home::Home::Pyn)
    {
        http_transport::set_origin(given.unwrap_or(Origin::UserConfig));
        let remote = init_pyn::Remote {
            server: cli.server.clone(),
            repo: cli.repo.clone(),
            token: cli.token.clone(),
            user: cli.user.clone(),
        };
        return git_home::to_pyn(args, &cwd, remote);
    }
    if let Command::Workspaces(Workspaces::Init(args)) = &cli.command {
        http_transport::set_origin(given.unwrap_or(Origin::UserConfig));
        let remote = init_pyn::Remote {
            server: cli.server.clone(),
            repo: cli.repo.clone(),
            token: cli.token.clone(),
            user: cli.user.clone(),
        };
        return init_pyn::init(args, &cwd, remote);
    }
    if let Command::Accounts(Accounts::Clone { git, .. }) = &cli.command
        && let Some(flag) = git.first_given()
    {
        usage_error(&format!(
            "`{flag}` applies to a git remote, not a pyn server"
        ));
    }
    let git = if matches!(
        cli.command,
        Command::Accounts(Accounts::Clone { .. }) | Command::Identity(Identity::Config(_))
    ) {
        None
    } else {
        git_home::detect(&cwd)?
    };
    if let Command::Workspaces(Workspaces::LsRemote(args)) = &cli.command {
        return ls_remote::run(args, git.as_ref());
    }
    if let Command::Workspaces(Workspaces::Bundle(args)) = cli.command {
        return git_home::bundle(args, git.as_ref());
    }
    if let Command::Inspection(Inspection::Diff {
        args,
        paths,
        format,
        quiet,
        cached,
        no_index,
        no_patch,
        ..
    }) = &cli.command
        && (*no_index
            || (!cached
                && git.is_none()
                && no_index::are_paths(args.iter().chain(paths))
                && Workspace::discover(&cwd).is_none()))
    {
        let operands: Vec<String> = args.iter().chain(paths).cloned().collect();
        let shown = format.format().silenced(*no_patch);
        diff::exit_for_diff(no_index::run(&operands, &shown, *quiet, git.as_ref())?);
        return Ok(());
    }
    if let Command::Editing(Editing::Commit { git: opts, .. }) = &cli.command
        && git.is_none()
        && let Some(flag) = opts.first_given()
    {
        usage_error(&format!(
            "`pyn commit {flag}` applies to a git repository, not a pyn server: commits there are immutable \
             and `--file` is the content file"
        ));
    }
    // A commit publishes at once only outside a workspace, or in one that opted out of local commits.
    let mut here = Workspace::discover(&cwd);
    let own_home = git.is_none()
        && (!matches!(cli.command, Command::Identity(Identity::Config(_)))
            || git_home::detect(&cwd)?.is_none());
    let named = acts_on_repository(&cli.command) && cli.repo_typed.is_some();
    if let Some(w) = &here
        && own_home
        && !named
        && (!runs_anywhere(&cli.command) || acts_on_repository(&cli.command))
        && !matches!(cli.command, Command::Accounts(Accounts::Clone { .. }))
        && !user_settings_only(&cli.command)
        && !matches!(cli.command, Command::Identity(Identity::Config(_)))
        && standalone::repair(w, cli.repo.is_some())?
    {
        here = Workspace::discover(&cwd);
    }
    if let Some(w) = &here
        && own_home
        && !named
        && (!runs_anywhere(&cli.command) || acts_on_repository(&cli.command))
        && !matches!(cli.command, Command::Accounts(Accounts::Clone { .. }))
        && !user_settings_only(&cli.command)
    {
        if let Some(why) = w.link_problem() {
            bail!("{why}");
        }
        standalone::check(w)?;
    }
    let direct = here.as_ref().is_none_or(migrate::opted_out);
    if git.is_none()
        && let Command::Editing(Editing::Commit { paths, .. }) = &cli.command
        && let Some(local) = here.as_ref().map(|w| w.dir.join("local_only"))
        && let Some(path) = paths.iter().find(|p| cwd.join(p).starts_with(&local))
    {
        usage_error(&format!(
            "`pyn commit` takes no {path}: files under .pyn/local_only are never versioned"
        ));
    }
    if git.is_none()
        && direct
        && let Command::Editing(Editing::Commit {
            git: opts, paths, ..
        }) = &cli.command
        && !paths.is_empty()
        && opts.amend()
    {
        usage_error(
            "`pyn commit --amend` replaces the unpublished local tip, so a path commit sent straight to the server \
             cannot amend",
        );
    }
    if git.is_none()
        && direct
        && let Command::Editing(Editing::Commit {
            git: opts, paths, ..
        }) = &cli.command
        && !paths.is_empty()
        && let Some(flag) = opts.author_flag()
    {
        usage_error(&format!(
            "`pyn commit {flag}` applies to local commits, not to a path commit sent straight to the server"
        ));
    }
    if git.is_none()
        && !direct
        && let Command::Editing(Editing::Commit { file, base, .. }) = &cli.command
        && (file.is_some() || base.is_some())
    {
        no_server_exit(
            "commit --base",
            "`pyn commit --file` and `--base` send content straight to the server, and this workspace keeps local \
             commits: put the content at the path and commit it",
            json_out::on(),
            129,
        );
    }
    if git.is_none()
        && let Command::Editing(Editing::Commit { git: opts, .. }) = &cli.command
        && opts.quiet
    {
        quiet::set();
    }
    let mut cli = cli;
    if git.is_none()
        && let Command::Editing(Editing::Commit {
            git: opts, message, ..
        }) = &mut cli.command
        && let Some(text) = opts.server_message(message)?
    {
        *message = vec![text];
    }
    if git.is_none()
        && let Command::Editing(Editing::Commit { message, .. }) = &cli.command
        && !message.is_empty()
        && git_home::editor::edited_message(message.join("\n\n").as_bytes()).is_none()
    {
        eprintln!("Aborting commit due to empty commit message.");
        crate::workspace_lock::exit(1);
    }
    if let Command::History(History::Log { git: opts, .. }) = &cli.command
        && git.is_some()
        && let Some(why) = opts.refused()
    {
        usage_error(&format!("`pyn log {why}"));
    }
    if let Command::History(History::Log {
        git: opts, path, ..
    }) = &cli.command
        && git.is_none()
        && let Some(flag) = opts.server_unsupported().or_else(|| {
            log_filter::too_many_paths(path.as_deref(), opts, &cwd).then(|| "<path>".to_string())
        })
    {
        usage_error(&format!(
            "`pyn log {flag}` applies to a git repository, not a pyn server"
        ));
    }
    if let Command::Editing(Editing::Commit { message, paths, .. }) = &cli.command
        && message.is_empty()
        && !paths.is_empty()
        && git.is_none()
        && direct
        && !Workspace::discover(&cwd)
            .is_some_and(|w| merging::in_progress(&w) && !merging::is_paused(&w))
    {
        usage_error("the following required arguments were not provided:\n  --message <MESSAGE>");
    }
    let anywhere = runs_anywhere(&cli.command) || (git.is_some() && locks_on_server(&cli)?);
    if json_out::on() && git.is_some() && !anywhere {
        let message = "`--json` needs a pyn server, and this is a git repository";
        no_server_exit("--json", message, true, 129);
    }
    if let Some(git) = &git
        && !anywhere
    {
        return git_home::run(cli.command, git, &cwd);
    }
    let on_git = git.is_some();
    refuse_off_git(&cli.command);
    if let Command::Workspaces(Workspaces::Convert(args)) = &cli.command {
        let server_workspace = Workspace::discover(&cwd).is_some();
        if args.home != Some(git_home::Home::Git) || !server_workspace {
            if args.home == Some(git_home::Home::Git) {
                eprintln!(
                    "fatal: `pyn convert --home git` moves a pyn server workspace to a git repository, and this is not one"
                );
            } else {
                eprintln!(
                    "fatal: `pyn convert` adopts an existing git repository, and this is not one (or any of the parent directories): .git"
                );
            }
            crate::workspace_lock::exit(128);
        }
    }
    let ws = if on_git {
        None
    } else if matches!(cli.command, Command::Identity(Identity::Config(_))) {
        match git_home::workspace_at(&cwd)? {
            Some(ws) => Some(ws),
            None => Workspace::discover(&cwd),
        }
    } else {
        Workspace::discover(&cwd)
    };
    let (ws, alone) = without_server(&cli, ws)?;
    let changes = changes_workspace(&cli.command);
    if let Some(w) = ws.as_ref().filter(|_| changes) {
        match cli.command {
            Command::Workspaces(Workspaces::Convert(_)) => workspace_lock::take_whole(w)?,
            _ => workspace_lock::take(w)?,
        }
        converted_meanwhile(&cli, &cwd)?;
    } else if let Some(w) = &ws
        && matches!(
            cli.command,
            Command::Syncing(Syncing::Fetch(_) | Syncing::Push(_))
        )
    {
        workspace_lock::share_refs(w)?;
        converted_meanwhile(&cli, &cwd)?;
    }
    let user_config = userconfig::path()?;
    let mine = ws.as_ref().map(Workspace::settings).unwrap_or_default();
    let held = ws.as_ref().map(Workspace::held).unwrap_or_default();
    let mut yours = match Settings::load(&user_config) {
        Err(_) if matches!(cli.command, Command::Identity(Identity::Version { .. })) => {
            Settings::default()
        }
        read => read.with_context(|| {
            format!(
                "the user settings cannot be read; correct {} or move it away; nothing was changed",
                user_config.display()
            )
        })?,
    };
    let source = match &cli.command {
        Command::Accounts(Accounts::Clone { source, .. }) => Some(address::parse_source(source)?),
        _ => None,
    };
    let needs_server = !alone
        && !matches!(
            cli.command,
            Command::Identity(Identity::Config(_) | Identity::Version { check: false })
        )
        && source.as_ref().is_none_or(|s| s.server.is_none());
    // The folder's server counts only when nothing else names one, and then only once the person approved it.
    let named_here = cli.server.is_some() || source.as_ref().is_some_and(|s| s.server.is_some());
    let (folder_server, unapproved) = match held.server() {
        _ if named_here => (None, None),
        Ok(server) => (server, None),
        Err(not) => (Some(not.item.value.clone()), Some(not)),
    };
    if needs_server
        && cli.server.is_none()
        && folder_server.is_none()
        && yours.server.is_none()
        && !user_config.exists()
    {
        yours = userconfig::first_run(
            &user_config,
            interactive(),
            &mut std::io::stdin().lock(),
            &mut std::io::stderr(),
        )?;
    }
    http_transport::set_origin(if source.as_ref().is_some_and(|s| s.server.is_some()) {
        Origin::CloneAddress
    } else if let Some(given) = given {
        given
    } else if folder_server.is_some() {
        Origin::Workspace
    } else if yours.server.is_some() {
        Origin::UserConfig
    } else {
        Origin::Default
    });
    let typed_server = cli.server.clone();
    let typed_token = cli.token.clone();
    let typed_user = cli.user.clone();
    let server = source
        .as_ref()
        .and_then(|s| s.server.clone())
        .or_else(|| {
            resolve(
                cli.server,
                folder_server.as_ref(),
                yours.server.as_ref(),
                Some(DEFAULT_SERVER),
            )
        })
        .unwrap_or_else(|| DEFAULT_SERVER.to_string());
    let repo = match &source {
        Some(s) => Some(s.repo.clone()),
        None if alone => None,
        None => resolve(cli.repo, mine.repo.as_ref(), yours.repo.as_ref(), None)
            .map(|r| address::stored_repo(&r)),
    };
    let repo_flag = cli.repo_typed;
    let base = server.trim_end_matches('/').to_string();
    if let Some(repo) = &repo {
        local_branches::set_connected(&base, repo);
    }
    let token = match alone {
        true => None,
        false => credentials::token_for(cli.token, &base)?,
    };
    if matches!(cli.command, Command::Accounts(Accounts::Login { .. })) {
        credentials::warn_cleartext(&base, true);
    } else if token.is_some()
        || matches!(
            cli.command,
            Command::Administration(Administration::Setup { .. })
                | Command::Accounts(Accounts::Register { .. })
                | Command::Accounts(Accounts::Password { .. })
        )
    {
        credentials::warn_cleartext(&base, false);
    }
    let repo_name = repo.clone();
    let server_url = base.clone();
    // The workspace's branch belongs to its own repository: not to a clone, nor to another one named for this run.
    let cloning = matches!(cli.command, Command::Accounts(Accounts::Clone { .. }));
    let own_repo = !cloning
        && mine
            .repo
            .as_deref()
            .is_none_or(|own| repo.as_deref() == Some(address::stored_repo(own).as_str()));
    let own_ws = ws.as_ref().filter(|_| own_repo);
    let branch = branch::api_branch(own_ws);
    // `update` brings files in, which another branch's must not be, and `status` says that the upstream is gone.
    let follows_upstream = ws
        .as_ref()
        .and_then(local_store::LocalStore::open)
        .is_some()
        && !matches!(
            cli.command,
            Command::Workspaces(Workspaces::Update { .. } | Workspaces::Status(_))
        );
    let mut api = if alone {
        standalone::api()
    } else {
        let transport = match cli.command {
            Command::History(History::Log { .. }) => {
                http_transport::HttpTransport::connecting_within(
                    base.clone(),
                    http_transport::SHORT_CONNECT_TIMEOUT,
                )?
            }
            _ => http_transport::HttpTransport::new(base.clone())?,
        };
        Api {
            transport: Box::new(match unapproved {
                Some(not) => transport.blocked_by(not),
                None => transport,
            }),
            base,
            token,
            user: resolve(cli.user, mine.user.as_ref(), yours.user.as_ref(), None),
            repo,
            branch,
            follows_upstream,
            on_git,
            part_size: transfer::part_size(
                mine.upload_part_size.as_ref(),
                yours.upload_part_size.as_ref(),
            )?,
        }
    };
    if let Some(w) = &ws
        && own_repo
        && !runs_anywhere(&cli.command)
        && !matches!(cli.command, Command::Identity(Identity::Config(_)))
    {
        branch::adopt_default(&mut api, w);
    }
    let has_repo = api.repo.is_some();
    let backend = PynServer::new(api);
    // Before a command that records or publishes, so that a workspace with no store never publishes on its own.
    if let Some(w) = &ws
        && own_repo
        && has_repo
    {
        if records(&cli.command) {
            migrate::adopt(&backend, w)?;
        } else if matches!(
            cli.command,
            Command::Syncing(Syncing::Fetch(_) | Syncing::Pull(_))
        ) {
            // A workspace that cannot adopt yet is brought up to date by these, so it adopts later.
            let _ = migrate::adopt(&backend, w);
        }
    }
    let store = ws.as_ref().and_then(local_store::LocalStore::open);
    let moves_branches = records(&cli.command)
        || matches!(
            cli.command,
            Command::Syncing(Syncing::Fetch(_) | Syncing::Pull(_))
                | Command::Workspaces(Workspaces::Update { .. })
        )
        || matches!(&cli.command, Command::Branching(Branching::Stash(args)) if args.writes());
    if let Some(store) = store.as_ref().filter(|_| moves_branches)
        && let Err(e) = store.recover_renames()
    {
        let read_only = e.chain().any(|c| {
            c.downcast_ref::<std::io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                )
            })
        });
        // A repository that cannot be written is read as it is; the next command that can write finishes the rename.
        if !read_only {
            return Err(e.context(
                "a branch rename was interrupted and the branch could not be brought back",
            ));
        }
    }
    let backend = backend
        .with_store(store, branch::name(ws.as_ref()))
        .for_other_repo(!own_repo);
    // After the lock and the store are there, and before anything reads what is damaged.
    if let Some(w) = ws.as_ref().filter(|_| own_home && !named)
        && !runs_anywhere(&cli.command)
        && !cloning
        && !matches!(cli.command, Command::Identity(Identity::Config(_)))
    {
        state_repair::run(&backend, w, changes)?;
    }
    let rp = |p: &str| -> Result<String> {
        match &ws {
            Some(w) => w.repo_path(&cwd, p),
            None => Ok(p.to_string()),
        }
    };
    let in_workspace = |what: &str| -> Result<&Workspace> {
        ws.as_ref().with_context(|| {
            format!("`pyn {what}` works inside a workspace; run `pyn clone <dir>` first")
        })
    };

    if let (Command::Editing(Editing::Commit { paths, .. }), Some(w)) = (&cli.command, &ws)
        && !paths.is_empty()
        && merging::in_progress(w)
        && !merging::is_paused(w)
    {
        bail!(
            "you have not concluded your merge, so paths cannot be committed alone; \
             stage what you resolved with `pyn add` and run `pyn commit`, or give the merge up with `pyn merge --abort`"
        );
    }

    if let Some(w) = &ws
        && let Command::Workspaces(Workspaces::Update {
            paths, revision, ..
        }) = &cli.command
        // Files of a commit that is named need no branch of the server.
        && (paths.is_empty() || revision.is_none())
    {
        branch::require_published(w, "update")?;
    }

    match cli.command {
        Command::External(_)
        | Command::Workspaces(
            Workspaces::Init(_)
            | Workspaces::InitGit(_)
            | Workspaces::LsRemote(_)
            | Workspaces::Bundle(_),
        )
        | Command::Identity(Identity::Doctor)
        | Command::Branching(Branching::Submodule(_))
        | Command::Branching(Branching::Clean(_))
        | Command::Branching(Branching::Grep(_))
        | Command::Branching(Branching::Lfs(_))
        | needs_git_repository!() => {
            bail!("this command runs before a server is consulted")
        }
        Command::Workspaces(Workspaces::Convert(args)) => {
            git_home::to_git(&backend, in_workspace("convert")?, &args)?
        }
        Command::Accounts(Accounts::Login {
            username,
            password_stdin,
        }) => {
            let api = backend.pyn_server("login")?;
            let password = credentials::read_password("Password: ", password_stdin)?;
            let mut made = two_factor::login(api, &username, &password)?;
            if one_time_password(api, &made.token)? {
                made = replace_one_time_password(
                    api,
                    &username,
                    &password,
                    &made.token,
                    password_stdin,
                )?;
            }
            credentials::save(
                &api.base,
                credentials::Entry {
                    user: username.clone(),
                    token: made.token,
                },
            )?;
            let until = made
                .info
                .expires_at
                .map_or("never".to_string(), time::local);
            println!(
                "signed in as {username} on {}; the sign-in expires {until}",
                api.base
            );
        }
        Command::Accounts(Accounts::Logout) => {
            let api = backend.pyn_server("logout")?;
            let Some(saved) = credentials::load(&api.base)? else {
                println!("not signed in on {}", api.base);
                return Ok(());
            };
            if let Some(id) = credentials::token_id(&saved.token) {
                let _ = api.send(
                    api.request(Method::DELETE, route("/v1/tokens/{}", &[&id]))
                        .bearer_auth(&saved.token),
                );
            }
            credentials::remove(&api.base)?;
            println!("signed out {} from {}", saved.user, api.base);
        }
        Command::Accounts(Accounts::Register {
            username,
            invite,
            email,
            password_stdin,
        }) => {
            let api = backend.pyn_server("register")?;
            let password = credentials::read_new_password(password_stdin)?;
            let body = api::RegisterRequest {
                username: username.clone(),
                password,
                invite,
                email,
            };
            let done: api::Registered = api
                .send(api.anonymous(Method::POST, "/v1/register").json(&body))?
                .json()?;
            match done.status.as_str() {
                "pending_verification" => println!(
                    "created {username}; follow the link in the email sent to you, then sign in"
                ),
                "pending_approval" => {
                    println!(
                        "created {username}; an administrator must approve it before you can sign in"
                    )
                }
                _ => println!("created {username}; sign in with `pyn login {username}`"),
            }
        }
        Command::Accounts(Accounts::Password { password_stdin }) => {
            let api = backend.pyn_server("password")?;
            let current = credentials::read_password("Current password: ", password_stdin)?;
            let new = credentials::read_new_password(password_stdin)?;
            let body = api::ChangePasswordRequest {
                current: Some(current),
                new,
            };
            // Only the saved sign-in names the account the proof belongs to.
            let saved = credentials::load(&api.base)
                .ok()
                .flatten()
                .filter(|e| api.token.as_ref() == Some(&e.token));
            let reply =
                api.send_sensitive(api.request(Method::PUT, "/v1/me/password").json(&body))?;
            println!("password changed");
            if let Some(entry) = saved {
                two_factor::keep_changed_proof(api, &entry.user, &reply);
            }
            report_ended_sign_in(api)?;
        }
        Command::Accounts(Accounts::Account(cmd)) => {
            account::run(backend.pyn_server("account")?, cmd)?
        }
        Command::Identity(Identity::Key(KeyCommand::Add { file, title })) => {
            let api = backend.pyn_server("key")?;
            let file = file.map_or_else(default_public_key, Ok)?;
            let key = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let body = api::AddKeyRequest { title, key };
            let added: api::SshKeyInfo = api
                .send_sensitive(api.request(Method::POST, "/v1/keys").json(&body))?
                .json()?;
            println!(
                "added {} ({}) as {}",
                added.title, added.fingerprint, added.id
            );
        }
        Command::Identity(Identity::Key(KeyCommand::List { for_user })) => {
            let api = backend.pyn_server("key")?;
            let mut req = api.get("/v1/keys");
            if let Some(user) = &for_user {
                req = req.query(&[("user", user)]);
            }
            let keys: Vec<api::SshKeyInfo> = api.send(req)?.json()?;
            let rows: Vec<Vec<String>> = keys
                .into_iter()
                .map(|k| {
                    let used = k.last_used_at.map_or("never".to_string(), time::local);
                    vec![k.id.to_string(), k.algorithm, used, k.fingerprint, k.title]
                })
                .collect();
            table::show(
                &["ID", "ALGORITHM", "LAST USED", "FINGERPRINT", "TITLE"],
                &rows,
                "no keys",
            );
        }
        Command::Identity(Identity::Key(KeyCommand::Remove { id, for_user })) => {
            let api = backend.pyn_server("key")?;
            let mut req = api.request(Method::DELETE, route("/v1/keys/{}", &[&id]));
            if let Some(user) = &for_user {
                req = req.query(&[("user", user)]);
            }
            api.send_sensitive(req)?;
            println!("removed {id}");
        }
        Command::Identity(Identity::Invite(InviteCommand::Create { role, hours })) => {
            let api = backend.pyn_server("invite")?;
            let body = api::CreateInviteRequest { role, hours };
            let made: api::CreatedInvite = api
                .send(
                    api.request(Method::POST, &api.repo_route("/invites")?)
                        .json(&body),
                )?
                .json()?;
            println!("{}", made.code);
            eprintln!(
                "invitation {} for role {}, expires {}; this is the only time the code is shown",
                made.info.id,
                made.info.role,
                time::local(made.info.expires_at)
            );
        }
        Command::Identity(Identity::Invite(InviteCommand::List)) => {
            let api = backend.pyn_server("invite")?;
            let invites: Vec<api::InviteInfo> =
                api.send(api.get(&api.repo_route("/invites")?))?.json()?;
            let rows: Vec<Vec<String>> = invites
                .into_iter()
                .map(|i| {
                    let state = if i.revoked_at.is_some() {
                        "revoked".to_string()
                    } else if let Some(user) = &i.used_by {
                        format!("used by {user}")
                    } else {
                        "unused".to_string()
                    };
                    vec![i.id.to_string(), i.role, time::local(i.expires_at), state]
                })
                .collect();
            table::show(&["ID", "ROLE", "EXPIRES", "STATE"], &rows, "no invitations");
        }
        Command::Identity(Identity::Invite(InviteCommand::Revoke { id })) => {
            let api = backend.pyn_server("invite")?;
            api.send(api.request(
                Method::DELETE,
                &api.repo_route(route("/invites/{}", &[&id]))?,
            ))?;
            println!("revoked {id}");
        }
        Command::Identity(Identity::User(UserCommand::Add {
            username,
            role,
            password_stdin,
        })) => {
            let api = backend.pyn_server("user")?;
            let password = credentials::read_new_password(password_stdin)?;
            let body = api::AddUserRequest {
                username: username.clone(),
                password,
                role: role.clone(),
            };
            api.send(
                api.request(Method::POST, &api.repo_route("/users")?)
                    .json(&body),
            )?;
            println!("added {username} as {role}");
        }
        Command::Identity(Identity::Whoami) => {
            let api = backend.pyn_server("whoami")?;
            let agent = agents::caller(api);
            let mut agent_json = serde_json::json!(agent);
            if let (Some(a), Some(doc)) = (agent, agent_json.as_object_mut()) {
                doc.insert("access".into(), agents::access(a).into());
            }
            let agent_lines = |out: &mut Vec<String>| {
                let Some(a) = agent else { return };
                out.push(format!("agent {} ({})", a.name, agents::access(a)));
                out.push(match a.repository_access.mode.as_str() {
                    "all" => "repositories: all you can use".to_string(),
                    _ => format!("repositories: {}", a.repository_access.repos.join(", ")),
                });
                if let Some(at) = a.expires_at {
                    out.push(format!("expires: {}", time::local(at)));
                }
            };
            if api.repo.is_some() {
                let me: api::Me = api.send(api.get(&api.repo_route("/me")?))?.json()?;
                if json_out::on() {
                    json_out::print(serde_json::json!({
                        "user": me.user,
                        "user_id": me.user_id,
                        "repo": api.repo,
                        "permissions": me.permissions,
                        "agent": agent_json,
                    }));
                } else {
                    println!("{}\t{}", me.user, me.permissions.join(","));
                    let mut lines = Vec::new();
                    agent_lines(&mut lines);
                    lines.iter().for_each(|l| println!("{l}"));
                }
            } else {
                let me: api::Account = api.send(api.get("/v1/me"))?.json()?;
                if json_out::on() {
                    json_out::print(serde_json::json!({
                        "user": me.user,
                        "user_id": me.id,
                        "display_name": me.profile.display_name,
                        "admin": me.admin,
                        "agent": agent_json,
                    }));
                    return Ok(());
                }
                match me.profile.display_name {
                    Some(name) => println!("{} ({})", me.user, sanitize::text(&name)),
                    None => println!("{}", me.user),
                }
                let mut lines = Vec::new();
                agent_lines(&mut lines);
                lines.iter().for_each(|l| println!("{l}"));
            }
        }
        Command::Identity(Identity::Version { check: false }) => {
            println!("pyn {}", env!("CARGO_PKG_VERSION"))
        }
        Command::Identity(Identity::Version { check: true }) => {
            update::check(backend.pyn_server("version")?)?
        }
        Command::Accounts(Accounts::Repo(cmd)) => repo_command(backend.pyn_server("repo")?, cmd)?,
        Command::Accounts(Accounts::Org(cmd)) => org_command(backend.pyn_server("org")?, cmd)?,
        Command::Accounts(Accounts::Invitation(cmd)) => {
            invitation_command(backend.pyn_server("invitation")?, cmd)?
        }
        Command::Administration(Administration::Setup {
            username,
            setup_token,
            email,
            server_name,
            public_url,
            registration,
            password_stdin,
        }) => admin::setup(
            backend.pyn_server("setup")?,
            admin::SetupArgs {
                username,
                setup_token,
                email,
                server_name,
                public_url,
                registration,
                password_stdin,
            },
            interactive(),
        )?,
        Command::Administration(Administration::Admin(cmd)) => {
            admin::run(backend.pyn_server("admin")?, cmd)?
        }
        Command::Administration(Administration::Webhook(cmd)) => webhook::run_owned(
            backend.pyn_server("webhook")?,
            cmd,
            webhook::Scope::Repository,
        )?,
        Command::Administration(Administration::Watch { name, level }) => {
            watch::watch(backend.pyn_server("watch")?, &name, level)?
        }
        Command::Administration(Administration::Unwatch { name }) => {
            watch::unwatch(backend.pyn_server("unwatch")?, &name)?
        }
        Command::Administration(Administration::Watching) => {
            watch::watching(backend.pyn_server("watching")?)?
        }
        Command::Administration(Administration::Usage { owner }) => {
            limits::usage(backend.pyn_server("usage")?, owner)?
        }
        Command::Accounts(Accounts::Team(cmd)) => team_command(backend.pyn_server("team")?, cmd)?,
        Command::Locking(Locking::Locks {
            all: true, filters, ..
        }) => owner_locks::list(backend.pyn_server("locks")?, &filters, repo_flag.as_deref())?,
        Command::Locking(Locking::Locks { mine: true, .. }) => {
            let api = backend.pyn_server("locks")?;
            let locks =
                api.all_pages(&api.get("/v1/me/locks"), "after", |p: api::MyLockPage| {
                    (p.locks, p.next_after)
                })?;
            if json_out::on() {
                json_out::print_as("locks", &locks);
                return Ok(());
            }
            let rows: Vec<Vec<String>> = locks
                .into_iter()
                .map(|l| {
                    vec![
                        format!("{}/{}", l.owner, l.name),
                        time::local(l.acquired_at),
                        time::local(l.expires_at),
                        l.agent.map_or("-".to_string(), |a| a.name),
                        l.path,
                    ]
                })
                .collect();
            table::show(
                &["REPOSITORY", "ACQUIRED", "EXPIRES", "AGENT", "PATH"],
                &rows,
                "no locks",
            );
        }
        Command::Locking(Locking::Locks {
            watch: true,
            after,
            interval,
            ..
        }) => {
            let api = backend.pyn_server("locks")?;
            watch_locks(api, after, interval)?;
        }
        Command::Locking(Locking::Locks { mine: false, .. }) => {
            let api = backend.pyn_server("locks")?;
            let locks = api.list_locks()?;
            if json_out::on() {
                json_out::print_as("locks", &locks);
                return Ok(());
            }
            lock_view::learn_viewer(api, &locks);
            let rows: Vec<Vec<String>> = locks
                .iter()
                .map(|l| vec![l.who(), l.until(), l.path.clone()])
                .collect();
            let me = || backend.whoami().unwrap_or_default();
            let held: Vec<Option<&api::Lock>> = locks.iter().map(Some).collect();
            lock_view::show(
                &["OWNER", "EXPIRES", "PATH"],
                &rows,
                &held,
                &me,
                0,
                Some(1),
                "no locks",
            );
        }
        Command::Locking(Locking::Files) => files_command(&backend)?,
        Command::Locking(Locking::Ls { path, at }) => {
            ls_command(&backend, path.as_deref(), at.as_deref())?
        }
        Command::Locking(Locking::Summary) => {
            let api = backend.pyn_server("summary")?;
            let s: api::RepoSummary = api.send(api.get(&api.repo_route("/summary")?))?.json()?;
            if json_out::on() {
                json_out::print_as("summary", &s);
                return Ok(());
            }
            println!(
                "{} ({}), {} ({} exclusive, {} shared)",
                s.default_branch,
                table::count(s.branch_count.into(), "branch", "branches"),
                table::count(s.files, "file", "files"),
                s.exclusive_files,
                s.shared_files
            );
            if !s.locks.is_empty() {
                lock_view::learn_viewer(api, &s.locks);
                println!();
                let rows: Vec<Vec<String>> = s
                    .locks
                    .iter()
                    .map(|l| vec![l.who(), l.path.clone()])
                    .collect();
                let me = || backend.whoami().unwrap_or_default();
                let held: Vec<Option<&api::Lock>> = s.locks.iter().map(Some).collect();
                println!(
                    "{}",
                    lock_view::table(&["LOCKED BY", "PATH"], &rows, &held, &me, 0, None)
                );
            }
            if !s.activity.is_empty() {
                println!();
                let rows: Vec<Vec<String>> = s
                    .activity
                    .iter()
                    .map(|a| {
                        vec![
                            time::local(a.at),
                            commit_format::shown_name(
                                a.actor.as_deref().unwrap_or(lock_view::UNNAMED),
                                a.actor_current.as_deref(),
                            ),
                            a.action.clone(),
                            a.path.clone().unwrap_or_else(|| "-".into()),
                        ]
                    })
                    .collect();
                println!(
                    "{}",
                    table::render(&["WHEN", "ACTOR", "ACTION", "PATH"], &rows)
                );
            }
        }
        Command::Accounts(Accounts::Clone {
            source,
            dir,
            revision,
            local_store,
            no_local_store,
            ..
        }) => {
            let repo = repo_name.context("clone needs a repository")?;
            let dir = dir.unwrap_or_else(|| {
                git_home::default_dir(&source, false)
                    .unwrap_or_default()
                    .into()
            });
            let target = if dir.is_absolute() {
                dir
            } else {
                cwd.join(dir)
            };
            let commit = revision
                .map(|r| snapshot::resolve(&backend, &r))
                .transpose()?;
            let local_store =
                local_store || (!no_local_store && yours.local_store.as_deref() != Some("false"));
            sync::clone_into(
                &backend,
                &target,
                &server,
                &repo,
                commit.as_deref(),
                local_store,
            )?;
        }
        Command::Syncing(Syncing::Fetch(args)) => {
            require_bare(&args, "fetch");
            let w = in_workspace("fetch")?;
            if w.settings().local_store_on() {
                local_sync::fetch(&backend, w)?;
            } else {
                update_as_remote(&backend, w, ws.as_ref())?;
            }
        }
        Command::Syncing(Syncing::Pull(mut args)) => {
            let local = ws.as_ref().is_some_and(|w| w.settings().local_store_on());
            let rebase = local && args.take_rebase();
            let autostash = match local {
                true => args.take_autostash(),
                false => (false, false),
            };
            let control = args.take_control();
            require_bare(&args, "pull");
            let w = in_workspace("pull")?;
            if local {
                local_sync::pull(&backend, w, rebase, autostash, control)?;
            } else if control.is_some() {
                bail!("there is no pull to conclude: this workspace has no local commits to merge");
            } else {
                update_as_remote(&backend, w, ws.as_ref())?;
            }
        }
        Command::Syncing(Syncing::Push(mut args)) => {
            let request = args.take_server();
            require_bare(&args, "push");
            if let Ok(api) = backend.pyn_server("push") {
                agents::refuse_read_only(api, "push")?;
            }
            match ws.as_ref().filter(|w| w.settings().local_store_on()) {
                Some(w) => {
                    let sent = local_sync::push(&backend, w, request)
                        .map_err(|e| standalone::name_way_back(w, e))?;
                    if sent {
                        standalone::connected(w)?;
                    }
                }
                None if request.delete
                    || (!request.refspecs.is_empty()
                        && request.refspecs.iter().all(|r| r.starts_with(':'))) =>
                {
                    local_sync::delete_remote(&backend, None, &request)?
                }
                None if request.set_upstream
                    || request.force
                    || request.repository.is_some()
                    || !request.refspecs.is_empty() =>
                {
                    usage_error(
                        "`pyn push` takes no arguments on a pyn server without the local store",
                    )
                }
                None => println!(
                    "Nothing to push: commits go straight to the server, so `pyn commit` has already published them."
                ),
            }
        }
        Command::Syncing(Syncing::Migrate) => {
            migrate::run(&backend, in_workspace("migrate")?)?;
            approvals::approve_given(typed_server.as_deref().and_then(approvals::Item::server));
        }
        Command::Syncing(Syncing::Reset(args)) => {
            local_reset::reset(&backend, in_workspace("reset")?, &cwd, args)?;
        }
        Command::Syncing(Syncing::CherryPick(args)) => {
            local_pick::pick(&backend, in_workspace("cherry-pick")?, args)?;
        }
        Command::Syncing(Syncing::Revert(args)) => {
            local_pick::revert(&backend, in_workspace("revert")?, args)?;
        }
        Command::Branching(Branching::Tag(args)) => local_tags::run(&backend, ws.as_ref(), args)?,
        Command::Branching(Branching::Stash(args)) => {
            local_stash::stash(&backend, in_workspace("stash")?, &cwd, args)?
        }
        Command::Branching(Branching::Reflog(args)) => {
            local_refs::reflog(in_workspace("reflog")?, args)?
        }
        Command::Branching(Branching::Worktree(args)) => {
            work_trees::run(&backend, in_workspace("worktree")?, &cwd, args)?
        }
        Command::Branching(Branching::Blame(args)) => {
            local_blame::blame(&backend, in_workspace("blame")?, &cwd, args, false)?
        }
        Command::Branching(Branching::Annotate(args)) => {
            local_blame::blame(&backend, in_workspace("annotate")?, &cwd, args, true)?
        }
        Command::Syncing(Syncing::Rebase(args)) => {
            if ws.as_ref().is_some_and(|w| w.settings().local_store_on()) {
                local_rebase::rebase(&backend, in_workspace("rebase")?, &args)?;
            } else {
                eprintln!("{}", unsupported::message("rebase"));
                crate::workspace_lock::exit(1);
            }
        }
        Command::Syncing(Syncing::Remote(args)) => {
            match ws.as_ref().filter(|w| standalone::is(w)) {
                Some(w) => {
                    let pending = standalone::pending(w);
                    match git_home::remote_on_standalone(&args, pending.as_deref()) {
                        git_home::RemoteStandalone::Add(connect) => {
                            let remote = init_pyn::Remote {
                                server: None,
                                repo: None,
                                token: typed_token.clone(),
                                user: typed_user.clone(),
                            };
                            init_pyn::connect(
                                w,
                                &connect.url,
                                connect.create,
                                remote,
                                yours.user.clone(),
                            )?;
                        }
                        git_home::RemoteStandalone::SetUrl(url) => {
                            init_pyn::server_address(&url)?;
                            standalone::set_pending(w, Some(&url))?
                        }
                        git_home::RemoteStandalone::Remove => standalone::set_pending(w, None)?,
                        git_home::RemoteStandalone::Nothing => {}
                    }
                }
                None => git_home::remote_on_server(&args, &server_url, repo_name.as_deref())?,
            }
        }
        Command::Branching(Branching::Merge(args)) => {
            merging::merge_command(&backend, ws.as_ref(), args)?
        }
        Command::Branching(Branching::Pr(cmd)) => pr::pr_command(&backend, cmd)?,
        Command::Branching(Branching::Issue(cmd)) => issue::issue_command(&backend, cmd)?,
        Command::Branching(Branching::Label(cmd)) => issue::label_command(&backend, cmd)?,
        Command::Branching(Branching::Milestone(cmd)) => {
            milestone::milestone_command(&backend, cmd)?
        }
        Command::Branching(Branching::Branch(args)) => {
            branch::branch_command(&backend, ws.as_ref(), args)?
        }
        Command::Branching(Branching::Switch(args)) => {
            branch::switch_command(&backend, ws.as_ref(), args)?
        }
        Command::Branching(Branching::Checkout(args)) => {
            branch::checkout_command(&backend, ws.as_ref(), &cwd, args, &rp)?
        }
        Command::Workspaces(Workspaces::Status(args)) => {
            if args.ignore_submodules.is_some() {
                usage_error("`pyn status --ignore-submodules` needs a git repository");
            }
            let w = in_workspace("status")?;
            let format = args.format();
            let renames = args.rename_options(rename::Defaults {
                mode: Some(rename::Mode::Renames),
                ..Default::default()
            });
            if json_out::on() && (format != short_status::Format::Table || args.branch) {
                usage_error("`pyn status --json` does not combine with --short, --porcelain or -b");
            }
            let only =
                pathspec::parse(w, &cwd, &args.paths, Default::default(), false, usage_error)?;
            let commit = args
                .revision
                .map(|r| snapshot::resolve(&backend, &branch::named_commit(w, &r)?))
                .transpose()?;
            if format == short_status::Format::Table && !json_out::on() {
                branch::print_header(Some(w));
                if let Some(text) = merging::status_header(w)? {
                    print!("{text}");
                }
            }
            sync::status(
                &backend,
                w,
                commit.as_deref(),
                sync::StatusView {
                    format,
                    branch: args.branch,
                    only: &only,
                    cwd: &cwd,
                    renames,
                },
            )?
        }
        Command::Workspaces(Workspaces::Update { paths, revision }) => {
            let only = paths.iter().map(|p| rp(p)).collect::<Result<Vec<_>>>()?;
            if let Some(w) = &ws {
                merging::refuse_during_merge(w, "update")?;
            }
            let head = revision.as_deref() == Some("HEAD");
            let commit = revision
                .map(|r| {
                    let w = in_workspace("update")?;
                    snapshot::resolve(&backend, &branch::named_commit(w, &r)?)
                })
                .transpose()?;
            // Files of a commit the server does not have come with no revision to record.
            if let Some(id) = &commit
                && !local_tags::listed_at(&backend, &cwd, id)?
            {
                // Going to `HEAD` moves nothing, so its files are what there is to take.
                let hint = match head {
                    true => "`pyn checkout HEAD -- <path>` takes its files",
                    false => "`pyn checkout` goes to it",
                };
                bail!(
                    "commit {} is not on the server, so `pyn update` cannot bring its files; {hint}; nothing was changed",
                    snapshot::short(id)
                );
            }
            sync::update(&backend, in_workspace("update")?, &only, commit.as_deref())?;
        }
        Command::Inspection(Inspection::Diff {
            args,
            paths,
            format,
            exit_code,
            quiet,
            cached,
            no_patch,
            ignore_submodules,
            ..
        }) => {
            if ignore_submodules.is_some() {
                usage_error("`pyn diff --ignore-submodules` needs a git repository");
            }
            let named = DiffArgs {
                args: &args,
                paths: &paths,
                cached,
                cwd: &cwd,
            };
            if let Some(flag) = format.extra.git_only() {
                usage_error(&format!("`pyn diff {flag}` needs a git repository"));
            }
            let differs = diff_command(
                &backend,
                ws.as_ref(),
                &named,
                &format.format().silenced(no_patch),
                quiet,
            )?;
            diff::exit_for_diff(differs && (exit_code || quiet));
        }
        Command::Plumbing(Plumbing::Show {
            args,
            paths,
            no_patch,
            fmt,
            decorate,
            show_signature,
            format,
            first_parent,
            merges,
        }) => {
            if args.len() > 1 || !paths.is_empty() {
                usage_error("`pyn show` takes one commit and no paths on a pyn server");
            }
            if let Some(flag) = merges
                .given()
                .or(first_parent.then_some("--first-parent"))
                .or(format.extra.git_only())
                .or(fmt.mailmap_given())
            {
                usage_error(&format!("`pyn show {flag}` needs a git repository"));
            }
            if let Some((flag, _)) = decorate.given().into_iter().find(|(_, on)| *on) {
                usage_error(&format!("`pyn show {flag}` needs a git repository"));
            }
            let commit = args.first();
            if let Some((rev, file)) = commit.and_then(|c| c.split_once(':')) {
                return show_file(&backend, ws.as_ref(), rev, file);
            }
            let shown = ShowOpts {
                diff: format.format(),
                rendering: fmt.requested()?,
                no_patch,
                signature: show_signature,
            };
            show_command(&backend, ws.as_ref(), commit.map(String::as_str), &shown)?
        }
        Command::Editing(Editing::Policy(PolicyCommand::Lint { .. })) => {
            bail!("`pyn policy lint` checks a git repository's `.gitattributes`; this is not one")
        }
        Command::Editing(Editing::Policy(PolicyCommand::Preview { file })) => {
            let api = backend.pyn_server("policy")?;
            let content = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let body = api::PolicyPreviewRequest { content };
            let found: api::PolicyPreview = api
                .send(
                    api.request(Method::POST, &api.repo_route("/policy/preview")?)
                        .json(&body),
                )?
                .json()?;
            let rows: Vec<Vec<String>> = found
                .to_shared
                .iter()
                .map(|p| ("exclusive -> shared", p))
                .chain(
                    found
                        .to_exclusive
                        .iter()
                        .map(|p| ("shared -> exclusive", p)),
                )
                .map(|(change, path)| vec![change.to_string(), path.clone()])
                .collect();
            table::show(&["CHANGE", "PATH"], &rows, "no path changes mode");
            for lock in &found.released_locks {
                println!("would release {}'s lock on {}", lock.holder(), lock.path);
            }
            stranded::print(
                "Shared versions on other branches that this change would strand:",
                &found.stranded,
            );
        }
        Command::Identity(Identity::Config(args)) => match args.cmd {
            Some(cmd) => config_command(cmd, ws.as_ref(), &yours, &user_config)?,
            None => usage_error(
                "`pyn config` needs a subcommand (list, get, set, unset, init) or a git flag",
            ),
        },
        Command::Locking(Locking::Lock {
            paths, renew: true, ..
        }) => {
            let api = backend.pyn_server("lock --renew")?;
            agents::refuse_read_only(api, "take or renew locks")?;
            let body = api::RenewRequest {
                paths: paths.iter().map(|p| rp(p)).collect::<Result<_>>()?,
            };
            let r: api::RenewResponse = api
                .send(
                    api.request(Method::POST, &api.repo_route("/renew")?)
                        .json(&body),
                )?
                .json()?;
            if json_out::on() {
                json_out::print(serde_json::json!({
                    "renewed": r.renewed,
                    "at_limit": r.at_limit,
                }));
            } else {
                for l in &r.renewed {
                    println!("renewed {} until {}", l.path, l.until());
                }
                for l in &r.at_limit {
                    println!(
                        "not renewed {}: held as long as the policy allows, until {}; commit or unlock it",
                        l.path,
                        l.until()
                    );
                }
                if r.renewed.is_empty() && r.at_limit.is_empty() {
                    println!("no locks to renew");
                }
            }
        }
        Command::Locking(Locking::Lock {
            base: Some(_),
            paths,
            ..
        }) if paths.len() > 1 => usage_error("`pyn lock --base` takes one path"),
        Command::Locking(Locking::Lock {
            paths,
            base,
            keep_mine,
            take_theirs,
            take_over,
            ..
        }) => {
            let side = match (keep_mine, take_theirs) {
                (true, _) => Some(stale_edit::Side::Mine),
                (_, true) => Some(stale_edit::Side::Theirs),
                _ => None,
            };
            let api = backend.pyn_server("lock")?;
            agents::refuse_read_only(api, "take locks")?;
            let listing = OnceCell::new();
            each_path(&paths, "locked", |arg| {
                let path = rp(arg)?;
                let state = ws.as_ref().and_then(|w| w.load_state().ok());
                let named = lock_path::find(
                    ws.as_ref(),
                    &path,
                    state.iter().flat_map(|s| s.keys().map(String::as_str)),
                    || listed_once(&listing, || branch_files(api)),
                )?;
                named.refuse_pattern(&path, arg)?;
                let known = state
                    .as_ref()
                    .and_then(|s| s.get(&path).map(|k| k.revision));
                // Whether pyn tracks the path, and the number it has there, which a shared version lacks.
                let tracked = known.is_some();
                let known = known.flatten();
                // A copy of a shared version has no number to base the lock on, only its commit.
                let recorded = ws
                    .as_ref()
                    .and_then(|w| w.load_state().ok())
                    .and_then(|s| s.get(&path).and_then(|k| k.base_commit()));
                let explicit = base.is_some();
                let (base, committed) = match (base, &ws) {
                    (Some(b), _) => (LockBase::at_revision(&backend, &path, Some(b))?, false),
                    (None, Some(_)) => local_base(&backend, ws.as_ref(), &path, known)?,
                    (None, None) => (server_head(&backend, &path)?, false),
                };
                // A file of the path that pyn does not track is an edit of an unknown version: the lock is taken
                // at the head, and which side to keep is asked afterwards.
                let untracked = ws.as_ref().is_some_and(|w| w.has(&path))
                    && !explicit
                    && !committed
                    && !tracked;
                let mut base = match untracked {
                    true => server_head(&backend, &path)?,
                    false => base,
                };
                if tracked && !explicit && known.is_none() && base.commit.is_none() {
                    base.commit = recorded;
                }
                let history = base.history.take();
                let found = base.found.take();
                let take = |base: LockBase| -> Result<api::Lock> {
                    let mut body = api::CheckoutRequest {
                        take_over,
                        path: path.clone(),
                        base_commit: base.commit,
                        base_revision: base.revision,
                        branch: api.branch.clone(),
                    };
                    let send = |body: &api::CheckoutRequest| {
                        let call = api.request(Method::POST, &api.repo_route("/checkout")?);
                        api.send(call.json(body))
                    };
                    match send(&body) {
                        // A lock is on the path, not the branch: with the upstream gone it is taken as on a local branch.
                        Err(e) if api.follows_upstream && is_missing_branch(&e) => {
                            body.branch = None;
                            send(&body)?.json()
                        }
                        reply => reply?.json(),
                    }
                };
                let unmodified = match &ws {
                    Some(w) if !explicit && !committed => sync::unmodified(w, &path)?,
                    _ => false,
                };
                let edited = ws.is_some() && !explicit && !committed && tracked && !unmodified;
                // The server grants the lock at once by the number alone, whatever content the copy is of.
                let replaced = match (&ws, &found) {
                    (Some(w), Some(r)) if unmodified || edited => {
                        let there = (r.id, r.content.as_str());
                        lines::is_replaced(w, &path, w.load_state()?.get(&path), there)?
                    }
                    _ => false,
                };
                let (taken, forwarded) = match take(base) {
                    Err(e) if (unmodified || edited) && is_stale_base(&e) => {
                        match server_head_revision(&backend, &path)?
                            .filter(|r| !r.deleted && r.id != known)
                        {
                            Some(head) => {
                                let base = LockBase {
                                    commit: Some(head.commit.clone()),
                                    ..Default::default()
                                };
                                (take(base), Some(head))
                            }
                            None => (Err(e), None),
                        }
                    }
                    Ok(lock) if untracked => {
                        let head = server_head_revision(&backend, &path)?.filter(|r| !r.deleted);
                        let differs = match (&ws, &head) {
                            (Some(w), Some(head)) => {
                                let (_, bytes) = localfile::read(&w.abs(&path))?;
                                crate::workspace::hash_of(&bytes) != head.content
                            }
                            _ => false,
                        };
                        (Ok(lock), head.filter(|_| differs))
                    }
                    Ok(lock) if replaced => (Ok(lock), found.filter(|r| !r.deleted)),
                    taken => (taken, None),
                };
                let l = taken
                    .map_err(|e| {
                        let publish = |w| local_sync::lock_once_published(&backend, w, &path, &e);
                        let publish = ws.as_ref().and_then(|w| publish(w).ok().flatten());
                        if let Some(publish) = publish {
                            e.context(publish)
                        } else if committed {
                            stale_local_hint(e)
                        } else if edited {
                            changed_copy_hint(e)
                        } else {
                            behind_hint(e, ws.is_some())
                        }
                    })
                    .map_err(agents::reword)
                    .map_err(|e| held_by(api, &path, e))?;
                named.warn(&path);
                let mut extra = serde_json::json!({});
                let mut said = l
                    .unmerged_changes
                    .iter()
                    .map(|c| {
                        format!(
                            "warning: {} has an unmerged change to {path} by {} ({})",
                            c.branch,
                            c.author,
                            crate::time::local(c.at)
                        )
                    })
                    .collect::<Vec<_>>();
                if let (Some(w), true) = (&ws, committed)
                    && let Some(b) = edit_base::committed_behind(&backend, w, &path)
                        .ok()
                        .flatten()
                {
                    said.push(format!(
                        "warning: your local commit of {path} was edited on {}, and the server is at revision {}; \
                         the lock does not change that, and push refuses the commit: \
                         undo every unpushed commit that changes it with `pyn reset HEAD~<n>`, then commit the file again to keep your changes as the next revision, or `pyn checkout -- {path}` \
                         to take the server's",
                        match b.base {
                            None => "an unrecorded revision".to_string(),
                            Some(0) => "no revision of the server".to_string(),
                            Some(r) => format!("revision {r}"),
                        },
                        b.head
                    ));
                }
                let mut announced = false;
                if let (Some(w), Some(head)) = (&ws, &forwarded) {
                    // The copy may have been edited since it was looked at.
                    let updated =
                        unmodified && sync::fast_forward_unmodified(&backend, w, head, &l)?;
                    sync::after_lock(w, &path)?;
                    let mut known = w.load_state()?.get(&path).and_then(|k| k.revision);
                    if replaced && !updated {
                        stale_edit::forget_revision(w, &path)?;
                        known = Some(0);
                    }
                    if updated {
                        if !json_out::on() {
                            println!(
                                "updated {} to revision {}",
                                head.path,
                                head.id.unwrap_or_default()
                            );
                        }
                    } else if known != head.id {
                        let pending = stale_edit::Pending {
                            base: known.unwrap_or_default(),
                            head: head.id.unwrap_or_default(),
                        };
                        stale_edit::mark(w, &path, pending)?;
                        let side = match side {
                            None if interactive() && !json_out::on() => {
                                say_locked(&l, &mut announced);
                                stale_edit::ask(
                                    &path,
                                    pending,
                                    &mut std::io::stdin().lock(),
                                    &mut std::io::stdout(),
                                )?
                            }
                            side => side,
                        };
                        extra = match side {
                            None => {
                                said.push(format!(
                                    "{path}: {}, and the lock was taken at revision {}; \
                                     commit and push refuse it until you keep one side: {}",
                                    stale_edit::built_on(pending.base),
                                    pending.head,
                                    stale_edit::how_to_resolve(&path)
                                ));
                                serde_json::json!({ "needs_resolve": pending })
                            }
                            Some(stale_edit::Side::Mine) => {
                                stale_edit::keep_mine(&backend, w, head)?;
                                said.push(format!(
                                    "kept your changes to {path} as an edit of revision {}; commit and push them as the next revision",
                                    head.id.unwrap_or_default()
                                ));
                                serde_json::json!({ "kept": "mine" })
                            }
                            Some(stale_edit::Side::Theirs) => {
                                let aside = stale_edit::take_theirs(&backend, w, head, &l)?;
                                said.push(format!(
                                    "updated {path} to revision {}; your changes are in {aside}",
                                    head.id.unwrap_or_default()
                                ));
                                serde_json::json!({ "kept": "theirs", "set_aside": aside })
                            }
                        };
                    }
                    // A history from before the head was made does not have it.
                    let history = history.filter(|all| all.iter().any(|r| r.id == head.id));
                    let received = history.map(|all| (path.as_str(), all));
                    let _ = lines::learn(&backend, w, received, None);
                } else if let Some(w) = &ws {
                    sync::after_lock(w, &path)?;
                }
                if json_out::on() {
                    let mut doc = serde_json::json!({ "lock": l });
                    if let (Some(doc), serde_json::Value::Object(extra)) =
                        (doc.as_object_mut(), extra)
                    {
                        doc.extend(extra);
                    }
                    json_out::print(doc);
                    return Ok(());
                }
                say_locked(&l, &mut announced);
                said.iter().for_each(|line| println!("{line}"));
                Ok(())
            })?;
        }
        Command::Locking(Locking::Edit { paths, yes }) => {
            let w = in_workspace("edit")?;
            let paths = paths
                .iter()
                .map(|p| w.repo_prefix(&cwd, p))
                .collect::<Result<Vec<_>>>()?;
            lockcheck::guard_edit(&backend, w, &paths, yes)?;
            sync::edit(w, &paths)?;
        }
        Command::Editing(Editing::Add { patch: true, .. }) => {
            usage_error("`add --patch` needs a git repository; a pyn server stages whole files")
        }
        Command::Editing(Editing::Add {
            interactive: true, ..
        }) => usage_error(
            "`add --interactive` needs a git repository; a pyn server stages whole files",
        ),
        Command::Editing(Editing::Add {
            intent_to_add: true,
            ..
        }) => usage_error("`add --intent-to-add` needs a git repository"),
        Command::Editing(Editing::Add {
            renormalize: true, ..
        }) => usage_error("`add --renormalize` needs a git repository"),
        Command::Editing(Editing::Add {
            paths,
            update,
            dry_run,
            verbose,
            force,
            ..
        }) => {
            let args = staging::AddArgs {
                paths,
                update,
                dry_run,
                verbose,
                force,
                new_only: false,
            };
            if staging::add(&backend, in_workspace("add")?, &cwd, &args)? {
                crate::workspace_lock::exit(1);
            }
        }
        Command::Editing(Editing::Rm(args)) => {
            rm_mv::rm(&backend, in_workspace("rm")?, &cwd, &args)?
        }
        Command::Editing(Editing::Mv(args)) => {
            rm_mv::mv(&backend, in_workspace("mv")?, &cwd, &args)?
        }
        Command::Editing(Editing::Commit {
            paths,
            file,
            base,
            message,
            all,
            untracked,
            git: flags,
        }) if paths.is_empty() || !direct => {
            if file.is_some() || base.is_some() {
                bail!("--file and --base need a path");
            }
            if !paths.is_empty() && (all || untracked) {
                bail!("`commit -a` and `-u` stage what changed; name no paths with them");
            }
            let w = in_workspace("commit")?;
            let take = staging::Take {
                cwd: &cwd,
                paths: &paths,
                all,
                untracked,
            };
            if flags.amend() {
                if merging::in_progress(w) {
                    bail!(
                        "you are in the middle of a merge or rebase, so the tip cannot be amended; conclude it \
                         with `pyn commit` (or `pyn rebase --continue`), or give it up with `--abort`"
                    );
                }
                let message = (!message.is_empty()).then(|| message.join("\n\n"));
                staging::amend(&backend, w, message.as_deref(), take, &flags)?;
            } else if merging::in_progress(w) && !merging::is_paused(w) {
                if let Some(flag) = flags.author_flag() {
                    bail!("`pyn commit {flag}` does not apply while finishing a merge");
                }
                if all || untracked {
                    bail!(
                        "cannot do a partial commit during a merge; stage what you resolved with `pyn add`"
                    );
                }
                let message = (!message.is_empty()).then(|| message.join("\n\n"));
                let api = backend.pyn_server("commit")?;
                merging::finish(&backend, api, w, message, flags.allow_empty())?;
            } else {
                let message = (!message.is_empty()).then(|| message.join("\n\n"));
                staging::commit(&backend, w, message.as_deref(), take, &flags)?;
            }
        }
        Command::Editing(Editing::Commit { all, untracked, .. }) if all || untracked => {
            bail!("`commit -a` and `-u` stage what changed; name no paths with them")
        }
        Command::Editing(Editing::Commit {
            paths,
            file,
            base,
            message,
            ..
        }) if paths.len() > 1 => {
            if file.is_some() || base.is_some() {
                bail!("--file and --base need a single path");
            }
            let Some(w) = &ws else {
                bail!("committing several paths needs a workspace");
            };
            let message = message.join("\n\n");
            let known = w.load_state()?;
            let named = paths.iter().map(|p| rp(p)).collect::<Result<Vec<_>>>()?;
            stale_edit::refuse_commit(w, named.iter().map(String::as_str))?;
            let mut entries = Vec::new();
            let mut hashes = Vec::new();
            let mut bases = staging::Bases::new(&backend);
            let mut files = Vec::new();
            for path in &named {
                let file = w.dest(path)?;
                let (file_mode, hash) = localfile::identify(&file)?;
                files.push((hash.clone(), path.as_str(), file));
                hashes.push((path.clone(), hash, file_mode));
            }
            localfile::upload_all(&backend, &files)?;
            for (path, hash, file_mode) in &hashes {
                entries.push(api::ChangesetEntry {
                    base_commit: bases.of(path, known.get(path))?,
                    path: path.clone(),
                    content: hash.clone(),
                    file_mode: Some(*file_mode),
                    base_revision: known.get(path).and_then(|k| k.revision),
                });
            }
            let body = api::ChangesetRequest {
                entries,
                deletions: Vec::new(),
                message,
                branch: None,
            };
            let r = backend
                .commit_changeset(&body)
                .map_err(|e| behind_hint(e, true))?;
            let mut done = Vec::new();
            for (rev, (path, hash, file_mode)) in r.revisions.iter().zip(&hashes) {
                sync::after_commit(&backend, w, path, rev.id, hash, *file_mode, &rev.commit)?;
                quiet::say!("{}", now_at(rev));
                done.push(path.clone());
            }
            staging::Index::forget(w, &done)?;
        }
        Command::Editing(Editing::Commit {
            paths,
            file,
            base,
            message,
            ..
        }) => {
            let message = message.join("\n\n");
            let path = rp(paths.first().context("commit needs a path")?)?;
            let explicit_file = file.is_some();
            let file = match (file, &ws) {
                (Some(file), _) => file,
                (None, Some(w)) => w.dest(&path)?,
                (None, None) => bail!("name the file to upload, or run this inside a workspace"),
            };
            if let Some(w) = &ws
                && !explicit_file
                && base.is_none()
            {
                stale_edit::refuse_commit(w, [path.as_str()])?;
            }
            let state = ws.as_ref().map(Workspace::load_state).transpose()?;
            let known = state
                .as_ref()
                .and_then(|s| s.get(&path).and_then(|k| k.revision));
            if let Some(k) = state.as_ref().and_then(|s| s.get(&path))
                && !explicit_file
                && base.is_none()
                && localfile::exists(&file)
            {
                let (mode, bytes) = localfile::read(&file)?;
                if !k.changed(mode, &bytes) {
                    let since = k
                        .revision
                        .map_or_else(|| "it was fetched".to_string(), |r| format!("revision {r}"));
                    eprintln!("nothing to commit; {path} has not changed since {since}");
                    crate::workspace_lock::exit(1);
                }
            }
            let (file_mode, hash) = localfile::upload(&backend, &file)?;
            let (base_commit, base_revision) = match base {
                Some(CopyBase::Revision(revision)) => (None, Some(revision)),
                Some(CopyBase::Commit(commit)) => (Some(commit), None),
                None => (
                    staging::Bases::new(&backend)
                        .of(&path, state.as_ref().and_then(|s| s.get(&path)))?,
                    known,
                ),
            };
            let body = api::CheckinRequest {
                base_commit,
                path: path.clone(),
                content: hash.clone(),
                file_mode: Some(file_mode),
                base_revision,
                message,
                branch: None,
            };
            let r = backend.commit_file(&body).map_err(|e| {
                let unnumbered = ws.is_none()
                    && is_stale_base(&e)
                    && server_head_entry(&backend, &path)
                        .ok()
                        .flatten()
                        .is_some_and(|entry| entry.last_change.is_none());
                if unnumbered {
                    e.context("pass `--base <commit>` with a commit holding the version your copy is at, or lock it from a workspace")
                } else {
                    behind_hint(e, ws.is_some())
                }
            })?;
            if let Some(w) = &ws {
                sync::after_commit(&backend, w, &path, r.id, &hash, file_mode, &r.commit)?;
                staging::Index::forget(w, std::slice::from_ref(&path))?;
            }
            quiet::say!("{}", now_at(&r));
            stranded::print(
                "The policy change left shared versions on other branches that can no longer merge:",
                &r.stranded,
            );
        }
        Command::Editing(Editing::Get {
            path,
            commit: Some(commit),
            output,
            ..
        }) => {
            let path = rp(&path)?;
            let feature = "get --commit";
            match output {
                Some(file) => {
                    let mut bytes = Vec::new();
                    read_at_commit(&backend, ws.as_ref(), &commit, &path, feature, &mut bytes)?;
                    workspace::write_keeping_mode(&file, &bytes)?;
                    println!(
                        "wrote {path} at {commit} ({} bytes) to {}",
                        bytes.len(),
                        file.display()
                    );
                }
                None => read_at_commit(
                    &backend,
                    ws.as_ref(),
                    &commit,
                    &path,
                    feature,
                    &mut closed_pipe::stdout(),
                )?,
            }
        }
        Command::Editing(Editing::Get {
            path, rev, output, ..
        }) => {
            let path = rp(&path)?;
            match output {
                Some(file) => {
                    let (revision, _) = backend.download(&path, rev, &file)?;
                    let len = std::fs::metadata(&file)?.len();
                    let at = revision.map_or_else(String::new, |r| format!(" at revision {r}"));
                    println!("wrote {path}{at} ({len} bytes) to {}", file.display());
                }
                None => backend.read(&path, rev, &mut closed_pipe::stdout())?,
            }
        }
        Command::History(History::Log {
            path,
            filter,
            commits,
            limit,
            at,
            git: log_args,
        }) if json_out::on() => {
            if filter.is_some()
                || log_args.format().first_given().is_some()
                || log_args.diff_given()
                || log_filter::selects(path.as_deref(), &log_args, &cwd, false)
                || (commits && !log_args.dashed().is_empty())
            {
                usage_error("`pyn log --json` takes only a path, -n and --ref");
            }
            let path = path.or_else(|| log_args.sole_dashed().map(str::to_string));
            let path = path.map(|p| rp(&p)).transpose()?;
            log_json::print(&backend, own_ws, path.as_deref(), limit, at.as_deref())?;
        }
        Command::History(History::Log {
            path,
            filter,
            commits,
            limit,
            at,
            git: log_args,
        }) if commits
            || log_args.format().first_given().is_some()
            || log_args.diff_given()
            || log_filter::selects(path.as_deref(), &log_args, &cwd, false) =>
        {
            branch::note_branch(own_ws);
            let limit = limit.unwrap_or(50);
            let store = own_ws.and_then(local_store::LocalStore::open);
            let selected = log_filter::selects(path.as_deref(), &log_args, &cwd, true);
            if selected && filter.is_some() {
                usage_error(
                    "`pyn log --filter` cannot combine with commit filters, revisions or a path",
                );
            }
            let mut narrow = if selected {
                log_filter::build(
                    &backend,
                    store.as_ref(),
                    &log_args,
                    path.as_deref(),
                    &cwd,
                    &rp,
                )?
            } else {
                log_filter::CommitFilter::default()
            };
            if let Some(at) = &at {
                if narrow.from.is_some() {
                    usage_error("`pyn log --ref` cannot combine with revisions");
                }
                narrow.from = Some(log_json::commit_at(&backend, store.as_ref(), at)?);
            }
            let parts = log_args.diff_parts();
            let rendering = match log_args.format().requested()? {
                Some(r) => Some(r),
                None if parts.any() => Some(log_args.format().rendering()?),
                None => None,
            };
            if let Some(rendering) = rendering {
                if parts.any() && narrow.path.is_some() {
                    usage_error("`pyn log` diff output takes no path on a pyn server");
                }
                if filter.is_some() {
                    usage_error("`pyn log` with a format lists commits and takes no --filter");
                }
                return log_formatted(&backend, own_ws, limit, &rendering, &parts, &narrow);
            }
            let here = branch::name(own_ws);
            let listed = log_list::commits(&backend, store.as_ref(), &here, &narrow, limit)?;
            let rows = log_list::table_rows(store.as_ref(), &listed)?;
            table::show(
                &["COMMIT", "AUTHOR", "WHEN", "FILES", "MESSAGE"],
                &rows,
                "no commits",
            );
        }
        Command::History(History::Log {
            path,
            filter,
            limit,
            at,
            git: log_args,
            ..
        }) => {
            branch::note_branch(own_ws);
            let path = path.or_else(|| log_args.sole_dashed().map(str::to_string));
            let path = path.map(|p| rp(&p)).transpose()?;
            let store = own_ws.and_then(local_store::LocalStore::open);
            let scope = match &path {
                Some(p) => log_list::LogScope::Path(p.as_str()),
                None => log_list::LogScope::Repo(filter.as_deref()),
            };
            let max = limit.unwrap_or(if path.is_some() { usize::MAX } else { 50 });
            let here = branch::name(own_ws);
            let alone = store.as_ref().is_some_and(|s| s.standalone());
            let from = match &at {
                Some(at) if alone => Some(log_json::commit_at(&backend, store.as_ref(), at)?),
                _ => None,
            };
            let from = from.as_deref().or(at.as_deref());
            let listed = log_list::revisions(&backend, store.as_ref(), &here, &scope, (from, max))?;
            let repo_wide = path.is_none();
            let exclusive = exclusive_paths(&listed);
            let rows: Vec<_> = listed
                .iter()
                .map(|r| revision_row(r, &exclusive, alone, repo_wide))
                .collect();
            let header: &[&str] = if repo_wide {
                &["COMMIT", "REV", "AUTHOR", "WHEN", "MESSAGE", "PATH"]
            } else {
                &["COMMIT", "REV", "AUTHOR", "WHEN", "MESSAGE"]
            };
            table::show_notes(header, &rows, "no history");
        }
        Command::History(History::Verify { path, verbose }) => {
            let api = backend.pyn_server("verify")?;
            let path = path.map(|p| rp(&p)).transpose()?;
            if !verify::run(api, path.as_deref(), verbose)? {
                crate::workspace_lock::exit(1);
            }
        }
        Command::History(History::Restore { patch: true, .. }) => usage_error(
            "`restore --patch` needs a git repository; a pyn server restores whole files",
        ),
        Command::History(History::Restore { ours: true, .. })
        | Command::History(History::Restore { theirs: true, .. })
        | Command::History(History::Restore { merge: true, .. }) => usage_error(
            "`restore --ours`, `--theirs` and `--merge` need a git repository; a pyn server has no merge to take a side of",
        ),
        Command::History(History::Restore {
            args,
            source,
            staged,
            worktree,
            message,
            yes,
            ..
        }) if alone && (!staged || worktree || source.is_some()) => {
            if message.is_some() {
                usage_error("`restore` makes no commit, so it takes no message");
            }
            if staged && source.is_some() {
                usage_error(
                    "`restore --staged --source` needs a git repository; take the files with \
                     `pyn restore --source <commit> <path>` and stage them with `pyn add`",
                );
            }
            let w = in_workspace("restore")?;
            if staged {
                staging::unstage(w, &cwd, &args, true)?;
            }
            let source = source.map(|s| branch::named_commit(w, &s)).transpose()?;
            // With --staged the content is the last commit's, so nothing of an unmerged path is meant to stay.
            let from = (source.as_deref(), true, staged || source.is_some());
            branch::put_back(&backend, w, &cwd, from, &args, yes)?;
        }
        // Paths alone, as in git.
        Command::History(History::Restore {
            args,
            source: None,
            staged: false,
            message,
            yes,
            ..
        }) if own_repo && ws.as_ref().is_some_and(|w| only_paths(w, &cwd, &args)) => {
            if message.is_some() {
                usage_error("`restore` makes no commit here, so it takes no message");
            }
            branch::restore_paths(&backend, in_workspace("restore")?, &cwd, None, &args, yes)?;
        }
        Command::History(History::Restore {
            args,
            source: Some(source),
            staged,
            worktree,
            message,
            yes,
            ..
        }) if own_repo
            && ws.is_some()
            && args.first().is_some_and(|typed| {
                rp(typed).is_ok_and(|p| takes_commit(&backend, ws.as_ref(), &source, &p))
            })
            && matches!(args.as_slice(), [path] if rp(path).is_ok_and(|p| {
                ws.as_ref().is_some_and(|w| w.settings().local_store_on())
                    || !is_exclusive(&backend, &p)
            })) =>
        {
            let w = in_workspace("restore")?;
            if message.is_some() {
                usage_error(
                    "`restore` makes no commit here, so it takes no message; give it to `pyn commit -m`",
                );
            }
            let source = branch::named_commit(w, &source)?;
            let which = (staged, worktree || !staged);
            let typed = args.concat();
            branch::restore_from_commit(&backend, w, &cwd, (&typed, &source), which, yes, &rp)?;
        }
        Command::History(History::Restore {
            args,
            source,
            staged,
            worktree,
            message,
            yes,
            ..
        }) if own_repo
            && ws.as_ref().is_some_and(|w| w.settings().local_store_on())
            && (!staged || source.is_some()) =>
        {
            let w = in_workspace("restore")?;
            if message.is_some() {
                usage_error(
                    "`restore` makes no commit here, so it takes no message; give it to `pyn commit -m`",
                );
            }
            let (path, revision) = restore_target(&args, source.as_deref());
            let path = rp(&path)?;
            if is_shared(&backend, &path) {
                bail!(not_exclusive(&path));
            }
            branch::restore_revision(
                &backend,
                w,
                &path,
                revision,
                (staged, worktree || !staged),
                yes,
            )?;
        }
        Command::History(History::Restore { worktree: true, .. }) => usage_error(
            "`restore --worktree` needs a git repository; on a pyn server a restore makes an older revision the new head",
        ),
        Command::History(History::Restore {
            args,
            source,
            staged: true,
            ..
        }) => {
            if source.is_some() {
                usage_error(
                    "`restore --staged --source` needs a git repository; a pyn server has no commit to restore the index from",
                );
            }
            let w = in_workspace("restore --staged")?;
            if let [_, revision] = args.as_slice()
                && revision_number(revision).is_ok()
                && !w.abs(&rp(revision)?).exists()
            {
                usage_error(
                    "`restore --staged` takes paths; to stage a revision's content use \
                     `restore --staged --source <revision> <path>`",
                );
            }
            staging::unstage(w, &cwd, &args, true)?;
        }
        Command::History(History::Restore {
            args,
            source,
            message,
            yes,
            ..
        }) => {
            let mut from = None;
            let removed = match (&source, args.as_slice()) {
                (Some(source), [path])
                    if rp(path).is_ok_and(|p| takes_commit(&backend, ws.as_ref(), source, &p)) =>
                {
                    let path = rp(path)?;
                    let asked = (path.as_str(), source.as_str());
                    let exclusive = is_exclusive(&backend, &path);
                    let removed =
                        exclusive && restore_removal(&backend, asked, message.clone(), yes)?;
                    if exclusive && !removed {
                        from = unnumbered_at(&backend, asked)?.map(|c| (path.clone(), c));
                    }
                    removed.then_some(path)
                }
                _ => None,
            };
            let path = match removed {
                Some(path) => path,
                None => {
                    let (path, source) = match from {
                        Some((path, commit)) => (path, RestoreFrom::Commit(commit)),
                        None => {
                            let (path, revision) = restore_target(&args, source.as_deref());
                            (rp(&path)?, RestoreFrom::Revision(revision))
                        }
                    };
                    restore(&backend, path.clone(), source, message, yes)?;
                    path
                }
            };
            if let Some(w) = &ws
                && !merging::in_progress(w)
                && branch::require_published(w, "restore").is_ok()
            {
                // The revision is restored on the server by now; a copy with changes of its own stays.
                match sync::update(&backend, w, std::slice::from_ref(&path), None) {
                    Err(e) if e.is::<local_sync::Rejected>() => {
                        let tracked = w.load_state()?.contains_key(&path);
                        let staged = staging::Index::load(w)?.entries.contains_key(&path);
                        eprintln!(
                            "warning: the revision was restored on the server, but the workspace's {path} has changes of \
                             its own and was left as it is; to get the restored one, {}, then run `pyn update {path}`",
                            incoming::Held::of(tracked, staged)
                                .way_out()
                                .replace("<path>", &path)
                        );
                    }
                    Err(e) if e.is::<git_home::Exits>() => {
                        eprintln!("warning: the revision was restored on the server, but {e}")
                    }
                    other => other?,
                }
            }
        }
        Command::Locking(Locking::Unlock {
            paths,
            force: false,
            ..
        }) => {
            let api = backend.pyn_server("unlock")?;
            agents::refuse_read_only(api, "release locks")?;
            each_path(&paths, "unlocked", |path| {
                let path = rp(path)?;
                let body = api::ReleaseRequest { path: path.clone() };
                api.send(
                    api.request(Method::POST, &api.repo_route("/release")?)
                        .json(&body),
                )?;
                if let Some(w) = &ws {
                    sync::after_unlock(w, &path)?;
                }
                if json_out::on() {
                    json_out::print(serde_json::json!({ "unlocked": path }));
                } else {
                    println!("unlocked {path}");
                }
                Ok(())
            })?;
        }
        Command::Locking(Locking::Unlock {
            all: true,
            reason: Some(reason),
            filters,
            yes,
            ..
        }) => owner_locks::force_release(
            backend.pyn_server("unlock")?,
            &filters,
            repo_flag.as_deref(),
            &reason,
            yes,
        )?,
        Command::Locking(Locking::Unlock {
            paths,
            reason: Some(reason),
            ..
        }) => {
            let api = backend.pyn_server("unlock")?;
            each_path(&paths, "unlocked", |path| {
                let path = rp(path)?;
                let body = api::ForceUnlockRequest {
                    path: path.clone(),
                    reason: reason.clone(),
                };
                let lock: api::Lock = api
                    .send(
                        api.request(Method::POST, &api.repo_route("/force-unlock")?)
                            .json(&body),
                    )?
                    .json()?;
                if json_out::on() {
                    json_out::print(serde_json::json!({ "removed": lock }));
                } else {
                    println!("removed {}'s lock on {path}", lock.holder());
                }
                Ok(())
            })?;
        }
        Command::Locking(Locking::Unlock { .. }) => usage_error("`--force` needs a `--reason`"),
        Command::History(History::Activity {
            owner,
            repo,
            kind,
            before,
            limit,
        }) => activity::activity(
            backend.pyn_server("activity")?,
            activity::Filter {
                owner,
                repo,
                kind,
                before,
                limit,
            },
        )?,
        Command::History(History::Audit {
            collisions: true, ..
        }) => collisions::report(backend.pyn_server("audit")?)?,
        Command::History(History::Audit {
            collisions: false,
            path,
            actor,
            action,
            request_id,
            operation_id,
            before,
            limit,
        }) => {
            let api = backend.pyn_server("audit")?;
            let path = path.map(|p| rp(&p)).transpose()?;
            let mut req = api
                .get(&api.repo_route("/audit")?)
                .query(&[("limit", limit)]);
            for (key, value) in [("path", path), ("actor", actor), ("action", action)] {
                if let Some(v) = value {
                    req = req.query(&[(key, v)]);
                }
            }
            if let Some(b) = before {
                req = req.query(&[("before", b)]);
            }
            let ids = IdFilter {
                request_id,
                operation_id,
            };
            req = ids.apply(req);
            let page: api::AuditPage = api.send(req)?.json()?;
            ids.check(&page)?;
            let rows: Vec<Vec<String>> = page
                .entries
                .iter()
                .map(|e| {
                    vec![
                        e.id.to_string(),
                        time::local(e.at),
                        commit_format::actor_with_admin(e),
                        e.action.clone(),
                        e.path.clone().unwrap_or_else(|| "-".into()),
                        commit_format::audit_detail(e),
                    ]
                })
                .collect();
            table::show(
                &["ID", "WHEN", "ACTOR", "ACTION", "PATH", "DETAIL"],
                &rows,
                "no audit entries",
            );
            if let Some(next) = page.next_before {
                eprintln!("more: --before {next}");
            }
        }
        Command::Identity(Identity::Profile(cmd)) => {
            profile::run(backend.pyn_server("profile")?, cmd)?
        }
        Command::History(History::Token(cmd)) => token_command(backend.pyn_server("token")?, cmd)?,
        Command::Administration(Administration::Member(MemberCommand::List)) => {
            let api = backend.pyn_server("member")?;
            let req = api.get(&api.repo_route("/members")?);
            let members = api.all_pages(&req, "after", |p: api::MemberPage| {
                (p.members, p.next_after)
            })?;
            let rows: Vec<Vec<String>> = members
                .into_iter()
                .map(|m| vec![m.role, m.source, m.user])
                .collect();
            table::show(&["ROLE", "SOURCE", "USER"], &rows, "no members");
        }
        Command::Administration(Administration::Member(MemberCommand::Set { user, role })) => {
            let api = backend.pyn_server("member")?;
            let body = api::SetMemberRequest { role: role.clone() };
            api.send(
                api.request(
                    Method::PUT,
                    &api.repo_route(route("/members/{}", &[&user]))?,
                )
                .json(&body),
            )?;
            println!("{user} is now {role}");
        }
        Command::Administration(Administration::Member(MemberCommand::Remove { user })) => {
            let api = backend.pyn_server("member")?;
            let route = api.repo_route(route("/members/{}", &[&user]))?;
            api.send(api.request(Method::DELETE, &route))?;
            println!("{user} no longer has a direct role");
        }
        Command::Administration(Administration::Role(RoleCommand::List)) => {
            let api = backend.pyn_server("role")?;
            let grants: Vec<api::RoleGrant> =
                api.send(api.get(&api.repo_route("/roles")?))?.json()?;
            let rows: Vec<Vec<String>> = grants
                .into_iter()
                .map(|g| vec![g.role, g.permissions.join(",")])
                .collect();
            table::show(&["ROLE", "PERMISSIONS"], &rows, "no roles");
        }
        Command::Administration(Administration::Role(RoleCommand::Set { role, permissions })) => {
            let api = backend.pyn_server("role")?;
            let body = api::SetRoleRequest { permissions };
            api.send(
                api.request(Method::PUT, &api.repo_route(route("/roles/{}", &[&role]))?)
                    .json(&body),
            )?;
            println!("updated {role}");
        }
    }
    Ok(())
}

/// With `--json`, attaches the live lock on `path` to a `lock_held` refusal.
/// Runs `act` on each path. One path fails as itself; with several, each refusal is reported and the rest still run.
fn each_path(paths: &[String], done: &str, mut act: impl FnMut(&str) -> Result<()>) -> Result<()> {
    if let [one] = paths {
        return act(one);
    }
    if json_out::on() {
        usage_error("--json takes one path at a time");
    }
    let mut failed = 0;
    for path in paths {
        if let Err(e) = act(path) {
            failed += 1;
            eprintln!("error: {path}: {}", sanitize::text(&fatal_message(&e)));
        }
    }
    if failed > 0 {
        bail!("{failed} of {} paths not {done}", paths.len());
    }
    Ok(())
}

/// What `list` gives, asked for once; after a failed request the later paths go without a listing.
fn listed_once(
    cell: &OnceCell<Option<Vec<String>>>,
    list: impl FnOnce() -> Result<Option<Vec<String>>>,
) -> Result<Option<&[String]>> {
    if cell.get().is_none() {
        match list() {
            Ok(files) => _ = cell.set(files),
            Err(e) => {
                _ = cell.set(None);
                return Err(e);
            }
        }
    }
    Ok(cell.get().and_then(|files| files.as_deref()))
}

/// The paths that have a file on the branch, or on the default one if the server lacks it; none if not readable.
fn branch_files(api: &client::Api) -> Result<Option<Vec<String>>> {
    let files = match api.list_files() {
        Err(e) if is_missing_branch(&e) => api.files_on(None),
        files => files,
    };
    match files {
        Ok(files) => {
            let present = files.into_iter().filter(|f| f.content.is_some());
            Ok(Some(present.map(|f| f.path).collect()))
        }
        Err(e) if e.downcast_ref::<client::ApiError>().is_some() => Ok(None),
        Err(e) => Err(e),
    }
}

fn held_by(api: &client::Api, path: &str, e: anyhow::Error) -> anyhow::Error {
    if !json_out::on()
        || e.downcast_ref::<client::ApiError>()
            .is_none_or(|a| a.code != "lock_held")
    {
        return e;
    }
    // The blocking lock may be on another spelling of the path.
    let held = api.list_locks().ok().and_then(|locks| {
        let key = pyn_object::fold_key(path);
        let spelled = |l: &api::Lock| pyn_object::fold_key(&l.path) == key;
        let exact = locks.iter().find(|l| l.path == path);
        exact.or_else(|| locks.iter().find(|l| spelled(l))).cloned()
    });
    match held {
        Some(lock) => e.context(json_out::HeldBy(lock)),
        None => e,
    }
}

/// Prints lock changes until the output closes; a closed pipe ends the watch quietly.
fn watch_locks(api: &client::Api, after: Option<String>, interval: u64) -> Result<()> {
    use std::io::Write;
    let json = json_out::on();
    reader_gone::end_when_stdout_closes();
    let mut out = std::io::stdout().lock();
    let mut emit = |c: &lock_watch::Change| {
        let line = if json {
            c.document().to_string()
        } else {
            c.line()
        };
        writeln!(out, "{line}").and_then(|()| out.flush()).is_ok()
    };
    lock_watch::run(
        api,
        after,
        std::time::Duration::from_secs(interval),
        &mut emit,
        &std::thread::sleep,
    )
}

fn files_command(backend: &dyn Backend) -> Result<()> {
    if json_out::on() {
        json_out::print_as("files", &backend.listed_files()?);
        return Ok(());
    }
    let files = backend.listed_files()?;
    if let Ok(api) = backend.pyn_server("files") {
        lock_view::learn_viewer(api, files.iter().filter_map(|f| f.lock.as_ref()));
    }
    let rows: Vec<Vec<String>> = files
        .iter()
        .map(|f| {
            vec![
                sync::mode_name(f.mode).to_string(),
                f.revision.map_or("-".to_string(), |r| format!("r{r}")),
                f.lock.as_ref().map_or("-".to_string(), |l| l.who()),
                f.path.clone(),
            ]
        })
        .collect();
    let me = || backend.whoami().unwrap_or_default();
    let held: Vec<Option<&api::Lock>> = files.iter().map(|f| f.lock.as_ref()).collect();
    lock_view::show(
        &["MODE", "REV", "LOCKED BY", "PATH"],
        &rows,
        &held,
        &me,
        2,
        None,
        "no files",
    );
    Ok(())
}

/// The LAST CHANGE cell: the commit that last changed the entry, with its revision number if it made one.
fn last_change(entry: &api::TreeEntry, commits: &[api::CommitSubject]) -> String {
    let revision = entry.last_change.as_ref();
    let later = entry
        .last_commit
        .as_ref()
        .filter(|c| revision.is_none_or(|r| r.commit != **c))
        .and_then(|c| commits.iter().find(|s| s.id == *c));
    if let Some(c) = later {
        return format!("{} ({})", c.subject, c.author.name);
    }
    revision.map_or("-".to_string(), |r| {
        format!(
            "{} ({}{})",
            commit_format::subject_and_body(r.message.as_deref().unwrap_or_default()).0,
            commit_format::shown_name(&r.author, r.author_current.as_deref()),
            r.id.map_or_else(String::new, |id| format!(", r{id}"))
        )
    })
}

fn ls_command(backend: &dyn Backend, path: Option<&str>, at: Option<&str>) -> Result<()> {
    let listing = match at {
        Some(r) => pyn_server::tree_at(backend.pyn_server("ls --ref")?, path, Some(r))?,
        None => backend.tree(path)?,
    };
    if json_out::on() {
        json_out::print(serde_json::json!({
            "path": listing.path,
            "entries": listing.entries,
            "submodules": listing.submodules,
            "ref": listing.at,
        }));
        return Ok(());
    }
    if let Ok(api) = backend.pyn_server("ls") {
        lock_view::learn_viewer(api, listing.entries.iter().filter_map(|e| e.lock.as_ref()));
    }
    let mut rows: Vec<Vec<String>> = listing
        .entries
        .iter()
        .map(|e| {
            let slash = if e.kind == api::TreeEntryKind::Folder {
                "/"
            } else {
                ""
            };
            vec![
                format!("{:?}", e.mode).to_lowercase(),
                e.lock.as_ref().map_or("-".to_string(), |l| l.who()),
                format!("{}{slash}", e.name),
                last_change(e, &listing.commits),
            ]
        })
        .collect();
    // As `ls-tree` names one: a link to a commit, not a file.
    rows.extend(listing.submodules.iter().map(|s| {
        vec![
            "submodule".to_string(),
            "-".to_string(),
            s.name.clone(),
            s.commit.clone(),
        ]
    }));
    let me = || backend.whoami().unwrap_or_default();
    let mut held: Vec<Option<&api::Lock>> =
        listing.entries.iter().map(|e| e.lock.as_ref()).collect();
    held.resize(rows.len(), None);
    lock_view::show(
        &["MODE", "LOCKED BY", "NAME", "LAST CHANGE"],
        &rows,
        &held,
        &me,
        1,
        None,
        "empty",
    );
    Ok(())
}

/// A commit reference that is not also the name of something in the current directory.
fn is_commit_arg(arg: &str) -> bool {
    snapshot::parse_commit(arg).is_some() && !std::path::Path::new(arg).exists()
}

/// The commits of `a..b`, where a side left out is `HEAD`.
fn range_sides(arg: &str) -> Option<(&str, &str)> {
    let (a, b) = arg.split_once("..")?;
    if a.is_empty() && b.is_empty() {
        return None;
    }
    let [a, b] = [a, b].map(|s| if s.is_empty() { "HEAD" } else { s });
    (is_commit_arg(a) && is_commit_arg(b)).then_some((a, b))
}

/// An argument written as a range that is neither a pathspec nor a file here.
fn is_unread_range(arg: &str) -> bool {
    arg.contains("..")
        && !arg.starts_with(':')
        && arg.split('/').all(|part| part != "..")
        && !std::path::Path::new(arg).exists()
}

/// What `pyn diff` was asked to compare: the commits and paths named, and whether it is the staged changes.
struct DiffArgs<'a> {
    args: &'a [String],
    paths: &'a [String],
    cached: bool,
    cwd: &'a std::path::Path,
}

/// Splits the leading commit references from the paths and prints the comparison; true if anything differs.
fn diff_command(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    named: &DiffArgs,
    format: &diff::Format,
    quiet: bool,
) -> Result<bool> {
    let DiffArgs {
        args,
        paths,
        cached,
        cwd,
    } = *named;
    let expanded = local_tags::expand_args(ws, args)?;
    let args = expanded.as_slice();
    let mut refs: Vec<String> = Vec::new();
    let mut rest = args;
    while refs.len() < 2
        && let Some((first, tail)) = rest.split_first()
    {
        if let Some((a, b)) = range_sides(first)
            && refs.is_empty()
        {
            refs.extend([a.to_string(), b.to_string()]);
        } else if is_unread_range(first) {
            usage_error(&format!(
                "{first}: a pyn server takes `a..b` between two commits (HEAD, HEAD~N or a hash), \
                 not `a...b`; put a path after `--`"
            ));
        } else if is_commit_arg(first) {
            refs.push(first.clone());
        } else {
            break;
        }
        rest = tail;
    }
    let named_paths: Vec<String> = rest.iter().chain(paths).cloned().collect();
    let spec = match ws {
        Some(w) => pathspec::parse(w, cwd, &named_paths, Default::default(), false, usage_error)?,
        None => pathspec::parse_from_root(&named_paths, usage_error)?,
    };
    let ws_needed = || -> Result<&Workspace> {
        ws.context(
            "`pyn diff` with fewer than two commits compares the workspace; run it inside one",
        )
    };
    let store = ws.and_then(local_store::LocalStore::open);
    let snapshot_tree = |r: &str| -> Result<diff::Tree> {
        let commit = snapshot::resolve(backend, r)?;
        let mut tree = diff::tree_of_snapshot(&backend.snapshot(Some(&commit))?.1);
        links::add_to(store.as_ref(), &commit, &mut tree)?;
        Ok(tree)
    };
    let (old, new) = match refs.as_slice() {
        [] if cached => {
            let ws = ws_needed()?;
            let index = staging::Index::load(ws)?;
            let staged = diff::tree_of_staged(ws, &index);
            let mut old = diff::tree_of_state(&ws.load_state()?);
            old.retain(|p, _| index.entries.contains_key(p));
            (old, staged)
        }
        [_] | [_, _] if cached => {
            bail!(
                "`pyn diff --cached` compares the staged changes with the last commit and takes no commit"
            )
        }
        [] => {
            let ws = ws_needed()?;
            let index = staging::Index::load(ws)?;
            let mut old = diff::tree_of_state(&ws.load_state()?);
            old.extend(diff::tree_of_staged(ws, &index));
            old.retain(|p, _| !index.entries.get(p).is_some_and(|e| e.deleted));
            let new = diff::tree_of_disk(ws, old.keys())?;
            (old, new)
        }
        [one] => {
            let ws = ws_needed()?;
            let old = snapshot_tree(one)?;
            let tracked: std::collections::BTreeSet<String> = old
                .keys()
                .cloned()
                .chain(ws.load_state()?.into_keys())
                .collect();
            let mut new = diff::tree_of_disk(ws, tracked.iter())?;
            // An unpopulated submodule shows the commit the branch records.
            if let Some(head) = backend.head()? {
                links::add_to(store.as_ref(), &head, &mut new)?;
            }
            (old, new)
        }
        [a, b] => (snapshot_tree(a)?, snapshot_tree(b)?),
        _ => bail!("pyn diff takes at most two commits"),
    };
    let (mut old, mut new) = (old, new);
    old.retain(|p, _| spec.matches(p.as_bytes()));
    new.retain(|p, _| spec.matches(p.as_bytes()));
    let mut out = String::new();
    let differs = diff::compare(backend, &old, &new, &[], format, &mut out)?;
    if !quiet {
        print!("{out}");
        diff::note_check_failed(format, &out);
    }
    Ok(differs)
}

/// `log` with a format on a pyn server: the unpublished local commits, then the server's, newest first.
fn log_formatted(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    limit: usize,
    rendering: &commit_format::Rendering,
    parts: &diff::DiffParts,
    narrow: &log_filter::CommitFilter,
) -> Result<()> {
    let store = ws.and_then(local_store::LocalStore::open);
    let here = branch::name(ws);
    let commits = log_list::commits(backend, store.as_ref(), &here, narrow, limit)?;
    let mut out = String::new();
    for (i, listed) in commits.iter().enumerate() {
        let c = &listed.commit;
        if i > 0 && !rendering.pretty.terminated() {
            out.push('\n');
        }
        out.push_str(&commit_format::render_api(rendering, c)?);
        if parts.any()
            && c.parents.len() < 2
            && let Some((body, dashes)) =
                commit_sections(backend, store.as_ref(), listed.stored, c, parts)?
        {
            if rendering.pretty.blank_before_diff() {
                out.push_str(if dashes { "---\n" } else { "\n" });
            }
            out.push_str(&body);
        }
    }
    print!("{out}");
    Ok(())
}

/// The diff sections of one commit against its first parent, from the local store when unpublished.
fn commit_sections(
    backend: &dyn Backend,
    store: Option<&local_store::LocalStore>,
    unpublished: bool,
    c: &api::Commit,
    parts: &diff::DiffParts,
) -> Result<Option<(String, bool)>> {
    let (old, new, only) = match store.filter(|_| unpublished) {
        Some(store) => local_view::commit_trees(store, c, 0)?,
        None => server_trees(backend, store, c, 0)?,
    };
    diff::sections(backend, &old, &new, (&only, &[]), parts)
}

/// The trees before and after a published commit (against its `parent`th parent) and the paths it changed.
fn server_trees(
    backend: &dyn Backend,
    store: Option<&local_store::LocalStore>,
    c: &api::Commit,
    parent: usize,
) -> Result<(diff::Tree, diff::Tree, Vec<String>)> {
    let mut new = diff::tree_of_snapshot(&backend.snapshot(Some(&c.id))?.1);
    let mut old = match c.parents.get(parent) {
        Some(parent) => diff::tree_of_snapshot(&backend.snapshot(Some(parent))?.1),
        None => diff::Tree::new(),
    };
    let mut only: Vec<String> = c.revisions.iter().map(|r| r.path.clone()).collect();
    only.extend(links::add_to_commit(
        backend,
        store,
        c,
        parent,
        (&mut old, &mut new),
    )?);
    Ok((old, new, only))
}

/// What `show` prints besides the commit's diff format: a pretty format, and whether to leave the diff out.
struct ShowOpts {
    diff: diff::Format,
    rendering: Option<commit_format::Rendering>,
    no_patch: bool,
    /// Print the server's verification of the commit's signature after the `commit` line.
    signature: bool,
}

impl ShowOpts {
    /// The commit's text and whether a blank line sets the diff off from it.
    fn head(&self, c: &api::Commit) -> Result<(String, bool)> {
        let (mut text, blank) = match &self.rendering {
            Some(r) => (
                commit_format::render_api(r, c)?,
                r.pretty.blank_before_diff(),
            ),
            None => (diff::commit_header(c), true),
        };
        if let Some(line) = self
            .signature
            .then(|| commit_format::signature_line(c.verification.as_ref()))
            .flatten()
        {
            let at = text.find('\n').map_or(0, |i| i + 1);
            text.insert_str(at, &format!("{line}\n"));
        }
        Ok((text, blank))
    }
}

fn show_command(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    commit: Option<&str>,
    opts: &ShowOpts,
) -> Result<()> {
    let store = ws.and_then(local_store::LocalStore::open);
    let tagged = match (&store, commit) {
        (Some(store), Some(text)) => local_tags::expand(store, text)?,
        _ => None,
    };
    if let Some(note) = tagged.as_ref().and_then(|t| t.annotation.as_deref()) {
        print!("{note}");
    }
    let commit = tagged.as_ref().map_or(commit, |t| Some(t.rev.as_str()));
    if let Some(store) = &store
        && local_view::show(backend, store, &branch::name(ws), commit, opts)?
    {
        return Ok(());
    }
    let id = match commit {
        Some(c) if snapshot::parse_commit(c).is_none() => named_commit(backend, c)?,
        Some(c) => snapshot::resolve(backend, c)?,
        None => snapshot::resolve(backend, "HEAD")?,
    };
    let found = backend.commit(&id)?;
    if opts.no_patch {
        print!("{}", opts.head(&found)?.0);
        return Ok(());
    }
    let format = &opts.diff;
    let mut body = String::new();
    let mut differs = false;
    for n in 0..found.parents.len().max(1) {
        let (old, new, only) = server_trees(backend, store.as_ref(), &found, n)?;
        let only = if found.parents.len() > 1 {
            vec![]
        } else {
            only
        };
        let mut part = String::new();
        differs |= diff::compare(backend, &old, &new, &only, format, &mut part)?;
        diff::parent_heading(&found, n, &part, &mut body);
        body.push_str(&part);
    }
    let (head, blank) = opts.head(&found)?;
    print!("{head}");
    if diff::has_body(format, differs, &body) {
        if blank {
            println!();
        }
        print!("{body}");
    }
    diff::exit_if_check_failed(format, &body);
    Ok(())
}

/// The commit a branch or tag name points at on the server.
fn named_commit(backend: &dyn Backend, name: &str) -> Result<String> {
    let target = pyn_server::resolve_ref(backend.pyn_server("show <branch or tag>")?, name)?;
    target
        .commit
        .ok_or_else(|| anyhow::anyhow!("{name} has no commits yet"))
}

/// `pyn show <rev>:<path>`: a file's bytes at a commit, branch or tag; `HEAD` is the workspace's branch.
fn show_file(backend: &dyn Backend, ws: Option<&Workspace>, rev: &str, path: &str) -> Result<()> {
    if rev.is_empty() {
        usage_error("`pyn show :<path>` needs a revision before the colon on a pyn server");
    }
    read_at_commit(
        backend,
        ws,
        rev,
        path,
        "show <rev>:<path>",
        &mut closed_pipe::stdout(),
    )
}

/// Writes a file's bytes at a commit, branch or tag: an unpublished commit (and `HEAD` over local commits) from the
/// local store, anything else from the server.
fn read_at_commit(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    rev: &str,
    path: &str,
    feature: &str,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let store = ws.and_then(local_store::LocalStore::open);
    let tagged = match &store {
        Some(store) => local_tags::expand(store, rev)?,
        None => None,
    };
    let rev = tagged.as_ref().map_or(rev, |t| t.rev.as_str());
    if let Some(store) = &store
        && let Some(id) = local_view::resolve(store, &branch::name(ws), rev)?
    {
        out.write_all(&local_view::read_file(backend, store, &id, path)?)?;
        return Ok(out.flush()?);
    }
    let api = backend.pyn_server(feature)?;
    let at = match rev {
        r if snapshot::parse_commit(r).is_some() => Some(snapshot::resolve(backend, r)?),
        r => Some(r.to_string()),
    };
    pyn_server::read_at(api, path, at.as_deref(), out)
}

/// Whatever the pyn server forms of `fetch`, `pull` and `push` did not take is a usage error.
fn require_bare<T: std::fmt::Debug>(given: &T, name: &str) {
    let bare = Cli::try_parse_from(["pyn", name])
        .ok()
        .map(|c| match c.command {
            Command::Syncing(Syncing::Fetch(a)) => format!("{a:?}"),
            Command::Syncing(Syncing::Pull(a)) => format!("{a:?}"),
            Command::Syncing(Syncing::Push(a)) => format!("{a:?}"),
            _ => String::new(),
        });
    if bare.as_deref() != Some(&format!("{given:?}")) {
        usage_error(&format!(
            "`pyn {name}` does not take this option or argument in a pyn server workspace; see `pyn {name} --help`"
        ));
    }
}

fn update_as_remote(backend: &dyn Backend, w: &Workspace, ws: Option<&Workspace>) -> Result<()> {
    if let Some(w) = ws {
        merging::refuse_during_merge(w, "update")?;
    }
    workspace_lock::take(w)?;
    sync::update(backend, w, &[], None)
}

/// Ends a refusal for want of a pyn server: a `no_server` error document under `--json`, else `message` on stderr.
pub(crate) fn no_server_exit(feature: &str, message: &str, json: bool, code: i32) -> ! {
    if json {
        let e = anyhow::Error::from(backend::NeedsPynServer {
            feature: feature.to_string(),
        });
        json_out::print_error(&e, message);
    } else {
        eprintln!("{message}");
    }
    crate::workspace_lock::exit(code);
}

/// What a write says of the path: its new number, or for a shared file the commit that holds it.
pub(crate) fn now_at(r: &api::Revision) -> String {
    match r.id {
        Some(id) => format!("{} is now at revision {id}", r.path),
        None => format!("{} is now at commit {}", r.path, snapshot::short(&r.commit)),
    }
}

/// A usage error, reported and exited as the argument parser does.
fn usage_error(message: &str) -> ! {
    let e = Cli::command().error(clap::error::ErrorKind::InvalidValue, message);
    let _ = e.print();
    crate::workspace_lock::exit(129);
}

/// A file revision as listings print it, `r3`, or as the bare number.
fn revision_number(text: &str) -> std::result::Result<u64, String> {
    text.strip_prefix('r')
        .unwrap_or(text)
        .parse()
        .map_err(|_| format!("'{text}' is not a revision: use r<N> or <N>"))
}

#[derive(Debug, Clone)]
enum CopyBase {
    Revision(u64),
    Commit(String),
}

fn copy_base(text: &str) -> std::result::Result<CopyBase, String> {
    match revision_number(text) {
        Ok(revision) => Ok(CopyBase::Revision(revision)),
        Err(_) if text.len() >= 4 && text.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(CopyBase::Commit(text.to_string()))
        }
        Err(_) => Err(format!(
            "'{text}' is not a revision or a commit: use r<N>, <N> or a commit id"
        )),
    }
}

/// The paths whose newest revision in `revs` is exclusive: their rows show `rN`, which rollbacks and per-file
/// checkouts name; every other row is named by its commit alone.
fn exclusive_paths(rows: &[log_list::Row]) -> std::collections::HashSet<String> {
    let mut newest: std::collections::HashMap<&str, &api::Revision> =
        std::collections::HashMap::new();
    for row in rows {
        let log_list::Row::Server(r, _) = row else {
            continue;
        };
        // Newest first; a shared version has no number to compare.
        newest.entry(r.path.as_str()).or_insert(r);
    }
    newest
        .into_iter()
        .filter(|(_, r)| r.mode == Some(api::Mode::Exclusive))
        .map(|(p, _)| p.to_string())
        .collect()
}

/// A row of the revisions view, with the path last in the repository's, and the message body shown under it.
fn revision_row(
    row: &log_list::Row,
    exclusive: &std::collections::HashSet<String>,
    alone: bool,
    repo_wide: bool,
) -> (Vec<String>, String) {
    let (commit, rev, author, at, message, note, path) = match row {
        log_list::Row::Local(r) => (
            &r.commit.id,
            if r.published || alone { "-" } else { "local" }.to_string(),
            r.commit.author.name.clone(),
            Some(r.commit.created_at),
            r.commit.message.as_str(),
            if r.deleted { " (deleted)" } else { "" }.to_string(),
            &r.path,
        ),
        log_list::Row::Server(r, _) => (
            &r.commit,
            match r.id.filter(|_| exclusive.contains(&r.path)) {
                Some(id) => format!("r{id}"),
                None => "-".to_string(),
            },
            commit_format::shown_name(&r.author, r.author_current.as_deref()),
            r.created_at,
            r.message.as_deref().unwrap_or_default(),
            match (r.deleted, r.restored_from) {
                (true, _) => " (deleted)".to_string(),
                (false, Some(n)) => format!(" (restored from r{n})"),
                (false, None) => String::new(),
            },
            &r.path,
        ),
    };
    let (subject, body) = commit_format::subject_and_body(message);
    let mut cells = vec![
        snapshot::short(commit).to_string(),
        rev,
        author,
        at.map(time::local).unwrap_or_default(),
        format!("{subject}{note}"),
    ];
    if repo_wide {
        cells.push(path.clone());
    }
    (cells, body.to_string())
}

/// Whether `restore` was given paths alone: of two words, the second names the older revision unless it is a tracked
/// file or folder, and always when it reads as one.
fn only_paths(ws: &Workspace, cwd: &Path, args: &[String]) -> bool {
    let [_, second] = args else {
        return true;
    };
    let tracked = || -> Result<bool> {
        let path = ws.repo_prefix(cwd, second)?;
        if path.is_empty() {
            return Ok(true);
        }
        let folder = format!("{path}/");
        let files = rm_mv::tracked(&ws.load_state()?, &staging::Index::load(ws)?);
        Ok(files.iter().any(|f| *f == path || f.starts_with(&folder)))
    };
    revision_number(second).is_err() && tracked().unwrap_or(false)
}

/// The path and the older revision a `restore` names, as `<path> <revision>` or `<path> --source <revision>`.
fn restore_target(args: &[String], source: Option<&str>) -> (String, u64) {
    let revision =
        |text: &str| -> u64 { revision_number(text).unwrap_or_else(|e| usage_error(&e)) };
    match (args, source) {
        ([path], Some(source)) => (path.clone(), revision(source)),
        ([path, rev], None) => (path.clone(), revision(rev)),
        ([_], None) => usage_error(
            "a revision is required: `restore <path> <REVISION>` or `--source <revision>`",
        ),
        _ => usage_error("`restore` takes one path and one revision, or one path with --source"),
    }
}

fn is_missing_branch(e: &anyhow::Error) -> bool {
    local_sync::is_code(e, "branch_not_found")
}

/// Whether a `--source` can only be a commit: not `r<N>`, and not a number too short to abbreviate one.
fn names_commit(source: &str) -> bool {
    let number = revision_number(source).is_ok();
    !number || (!source.starts_with('r') && source.len() >= 4)
}

/// Whether `--source` is taken as a commit: a number that resolves to none is a revision, unless the path is shared.
fn takes_commit(backend: &dyn Backend, ws: Option<&Workspace>, source: &str, path: &str) -> bool {
    if !names_commit(source) {
        return false;
    }
    if revision_number(source).is_err() || is_shared(backend, path) {
        return true;
    }
    let named = ws.and_then(|w| branch::named_commit(w, source).ok());
    let found = branch::source_commit(backend, named.as_deref().unwrap_or(source));
    !found.is_err_and(|e| local_sync::is_code(&e, "commit_not_found"))
}

/// Whether the listing says `path` is shared; a path it does not list is left for the server to judge.
fn is_shared(backend: &dyn Backend, path: &str) -> bool {
    listed_as(backend, path, api::TreeMode::Shared)
}

fn is_exclusive(backend: &dyn Backend, path: &str) -> bool {
    listed_as(backend, path, api::TreeMode::Exclusive)
}

fn listed_as(backend: &dyn Backend, path: &str, mode: api::TreeMode) -> bool {
    let (folder, name) = path
        .rsplit_once('/')
        .map_or((None, path), |(f, n)| (Some(f), n));
    backend.tree(folder).is_ok_and(|listing| {
        listing
            .entries
            .iter()
            .any(|e| e.name == name && e.kind != api::TreeEntryKind::Folder && e.mode == mode)
    })
}

fn not_exclusive(path: &str) -> String {
    format!(
        "not_exclusive: {path} is shared and has no revisions to restore; \
         take an older version with `pyn restore --source <commit> {path}`"
    )
}

enum RestoreFrom {
    Revision(u64),
    Commit(String),
}

/// The commit `source` names, when its version of `path` has no revision number to name it by.
fn unnumbered_at(backend: &dyn Backend, (path, source): (&str, &str)) -> Result<Option<String>> {
    let commit = branch::source_commit(backend, source)?;
    let (_, files) = backend.snapshot(Some(&commit))?;
    let unnumbered = files.iter().any(|f| f.path == path && f.revision.is_none());
    Ok(unnumbered.then_some(commit))
}

fn restore(
    backend: &dyn Backend,
    path: String,
    from: RestoreFrom,
    message: Option<String>,
    yes: bool,
) -> Result<()> {
    if is_shared(backend, &path) {
        bail!(not_exclusive(&path));
    }
    let revs = backend.path_history(&path)?;
    let head = revs
        .last()
        .with_context(|| format!("{path} has no revisions"))?;
    let (named, revision, commit) = match &from {
        RestoreFrom::Revision(revision) => {
            let source = revs
                .iter()
                .find(|r| r.id == Some(*revision))
                .with_context(|| format!("{path} has no revision {revision}"))?;
            println!(
                "Restore {path} to r{revision} ({}, \"{}\").",
                commit_format::shown_name(&source.author, source.author_current.as_deref()),
                commit_format::subject_and_body(source.message.as_deref().unwrap_or_default()).0
            );
            (format!("r{revision}"), Some(*revision), None)
        }
        RestoreFrom::Commit(commit) => {
            let short = snapshot::short(commit);
            println!("Restore {path} as commit {short} has it.");
            (format!("commit {short}"), None, Some(commit.clone()))
        }
    };
    println!(
        "The current head r{} ({}, \"{}\") stays in history; the restore becomes r{}.",
        head.id.unwrap_or_default(),
        commit_format::shown_name(&head.author, head.author_current.as_deref()),
        commit_format::subject_and_body(head.message.as_deref().unwrap_or_default()).0,
        head.id.unwrap_or_default().saturating_add(1)
    );
    if !yes {
        eprint!("Type the path to confirm: ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != path {
            bail!("not confirmed");
        }
    }
    let body = api::RestoreRequest {
        path: path.clone(),
        revision,
        commit,
        base_revision: head.id.unwrap_or_default(),
        confirm: format!("{path}@r{}", head.id.unwrap_or_default()),
        message,
        branch: None,
    };
    let r = backend.restore(&body)?;
    println!(
        "{} is now at revision {}, restored from {named}",
        r.path,
        r.id.unwrap_or_default()
    );
    Ok(())
}

/// Restoring an exclusive file from a commit that lacks it commits its deletion on the server; false, having done
/// nothing, when the commit has the file.
fn restore_removal(
    backend: &dyn Backend,
    (path, source): (&str, &str),
    message: Option<String>,
    yes: bool,
) -> Result<bool> {
    let commit = branch::source_commit(backend, source)?;
    if backend
        .snapshot(Some(&commit))?
        .1
        .iter()
        .any(|e| e.path == path)
    {
        return Ok(false);
    }
    let revs = backend.path_history(path)?;
    let Some(head) = revs.last().filter(|r| !r.deleted) else {
        bail!("pathspec '{path}' did not match any file known to pyn");
    };
    let at = head.id.unwrap_or_default();
    let short = snapshot::short(&commit);
    println!(
        "Restore {path} as commit {short} has it: it is not there, so this commits its deletion."
    );
    println!(
        "The current head r{at} ({}, \"{}\") stays in history.",
        commit_format::shown_name(&head.author, head.author_current.as_deref()),
        commit_format::subject_and_body(head.message.as_deref().unwrap_or_default()).0
    );
    if !yes {
        eprint!("Type the path to confirm: ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != path {
            bail!("not confirmed");
        }
    }
    let made = backend.commit_changeset(&api::ChangesetRequest {
        entries: Vec::new(),
        deletions: vec![api::ChangesetDeletion {
            path: path.to_string(),
            base_revision: head.id,
            base_commit: None,
        }],
        message: message.unwrap_or_else(|| format!("Restore {path} from {short}")),
        branch: None,
    })?;
    println!(
        "{path} is deleted in commit {}",
        snapshot::short(&made.changeset)
    );
    Ok(true)
}

const POLICY_PATH: &str = ".pyn/pyn.toml";

/// Checks in the repository's first policy file, which the server accepts without a lock; returns what it stranded.
fn submit_policy(api: &Api, repo: &Route, bytes: Vec<u8>) -> Result<Vec<api::StrandedVersion>> {
    submit_file(api, repo, POLICY_PATH, bytes, "Initial policy")
}

/// Checks in a file that is new on the default branch; returns what it stranded.
fn submit_file(
    api: &Api,
    repo: &Route,
    path: &str,
    bytes: Vec<u8>,
    message: &str,
) -> Result<Vec<api::StrandedVersion>> {
    let put: api::PutObjectResponse = api
        .send(api.request(Method::PUT, repo.join("/objects")).body(bytes))?
        .json()?;
    let body = api::CheckinRequest {
        base_commit: None,
        path: path.into(),
        content: put.content,
        file_mode: None,
        base_revision: None,
        message: message.into(),
        branch: None,
    };
    let made: api::Revision = api
        .send(api.request(Method::POST, repo.join("/checkin")).json(&body))?
        .json()?;
    Ok(made.stranded)
}

fn explain_create_refusal(err: anyhow::Error, org: &str) -> anyhow::Error {
    match err.downcast_ref::<client::ApiError>() {
        Some(e) if e.code == "repo_create_forbidden" => anyhow::anyhow!(
            "{} ({}); owners of {org} can change this with `pyn org policy`",
            e.message,
            e.code
        ),
        Some(e) if e.code == "not_org_member" => {
            anyhow::anyhow!("you are not a member of {org} ({})", e.code)
        }
        _ => err,
    }
}

fn parse_visibility(v: &str) -> Result<api::Visibility> {
    match v {
        "public" => Ok(api::Visibility::Public),
        "private" => Ok(api::Visibility::Private),
        other => bail!("unknown visibility {other:?}: use public or private"),
    }
}

fn set_star(api: &Api, name: &str, on: bool) -> Result<()> {
    let (owner, short) = address::split_repo(name)?;
    let method = if on { Method::PUT } else { Method::DELETE };
    let state: api::StarState = api
        .send(api.request(
            method,
            route("/v1/repos/{owner}/{name}/star", &[&owner, &short]),
        ))?
        .json()?;
    let verb = if on { "starred" } else { "unstarred" };
    println!(
        "{verb} {name} ({})",
        table::count(state.count, "star", "stars")
    );
    Ok(())
}

/// `Rust 62.5%, C++ 37.5%`, or `-` when nothing was recognised.
fn language_line(languages: &[api::LanguageShare]) -> String {
    let total: u64 = languages.iter().map(|l| l.bytes).sum();
    if total == 0 {
        return "-".into();
    }
    languages
        .iter()
        .map(|l| format!("{} {:.1}%", l.name, l.bytes as f64 * 100.0 / total as f64))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `NAME=URL`, split at the first `=`; the server checks both parts.
fn parse_link(raw: &str) -> Result<api::RepoLink, String> {
    let (name, url) = raw
        .split_once('=')
        .ok_or_else(|| format!("expected NAME=URL, got {raw:?}"))?;
    Ok(api::RepoLink {
        name: name.to_string(),
        url: url.to_string(),
    })
}

fn show_repo(r: &api::RepoInfo) {
    let visibility = match r.visibility {
        api::Visibility::Public => "public",
        api::Visibility::Private => "private",
    };
    println!("repository   {}/{}", r.owner, r.name);
    if !r.default_branch.is_empty() {
        println!("default      {}", r.default_branch);
    }
    println!("description  {}", r.description.as_deref().unwrap_or("-"));
    match r.links.split_first() {
        None => println!("links        -"),
        Some((first, rest)) => {
            println!("links        {}: {}", first.name, first.url);
            for l in rest {
                println!("             {}: {}", l.name, l.url);
            }
        }
    }
    let topics = if r.topics.is_empty() {
        "-".to_string()
    } else {
        r.topics.join(", ")
    };
    println!("topics       {topics}");
    println!("icon         {}", r.icon_url.as_deref().unwrap_or("-"));
    println!("languages    {}", language_line(&r.languages));
    let updated = r.updated_at.map_or_else(|| "-".to_string(), time::local);
    println!("updated      {updated}");
    println!("visibility   {visibility}");
    if let Some(restriction) = &r.restriction {
        println!("restricted   {}", freeze::restriction_line(restriction));
    }
    if let Some(src) = &r.fork_of {
        println!("forked from  {}/{}", src.owner, src.name);
    }
    println!("forks        {}", r.fork_count);
    println!("created      {}", time::local(r.created_at));
    println!("stars        {}", r.star_count);
    println!("watchers     {}", r.watcher_count);
    println!("your role    {}", r.role.as_deref().unwrap_or("-"));
}

/// An older server ignores `default_branch`, which its answer then lacks.
fn require_default_branch(r: &api::RepoInfo, wanted: Option<&str>) -> Result<()> {
    match wanted {
        Some(wanted) if r.default_branch != wanted => bail!(
            "the server did not make '{wanted}' the default branch of {}/{}; it may be too old to choose one",
            r.owner,
            r.name
        ),
        _ => Ok(()),
    }
}

fn repo_command(api: &Api, cmd: RepoCommand) -> Result<()> {
    match cmd {
        RepoCommand::Create {
            name,
            visibility,
            lease_hours,
            max_locks,
            policy,
            no_policy,
            default,
            description,
            links,
            topics,
            default_branch,
            quiet,
        } => {
            let file = match &policy {
                Some(file) => Some(
                    std::fs::read(file).with_context(|| format!("reading {}", file.display()))?,
                ),
                None => None,
            };
            let starter = file.is_none() && !no_policy;
            let starter_default = if starter {
                Some(init_pyn::choose_default(
                    default,
                    interactive(),
                    &mut std::io::stdin().lock(),
                    &mut std::io::stderr(),
                )?)
            } else {
                None
            };
            let (owner, name) = match name.split_once('/') {
                Some((owner, name)) => (
                    Some(address::stored_name(owner)),
                    address::stored_name(name),
                ),
                None => (None, address::stored_name(&name)),
            };
            let visibility = visibility.as_deref().map(parse_visibility).transpose()?;
            let body = api::CreateRepoRequest {
                owner,
                name,
                visibility,
                lease_hours,
                max_locks_per_user: max_locks,
                starter_policy: Some(starter),
                starter_default: starter_default.map(|mode| match mode {
                    init_pyn::DefaultMode::Shared => api::Mode::Shared,
                    init_pyn::DefaultMode::Exclusive => api::Mode::Exclusive,
                }),
                description,
                links: (!links.is_empty()).then_some(links),
                topics: (!topics.is_empty()).then_some(topics),
                allow_private_forks: None,
                default_branch,
                import_policy: None,
            };
            let org = body.owner.clone().unwrap_or_default();
            let made: api::RepoInfo = api
                .send(api.request(Method::POST, "/v1/repos").json(&body))
                .map_err(|e| explain_create_refusal(e, &org))?
                .json()?;
            if !quiet {
                println!("created {}/{}", made.owner, made.name);
            }
            require_default_branch(&made, body.default_branch.as_deref())?;
            if starter && !quiet {
                println!("added {POLICY_PATH}");
            }
            if let Some(bytes) = file {
                let repo = route("/v1/repos/{owner}/{name}", &[&made.owner, &made.name]);
                submit_policy(api, &repo, bytes)
                    .context("the repository was created, but its policy was not accepted")?;
                if !quiet {
                    println!("added {POLICY_PATH}");
                }
            }
        }
        RepoCommand::Show { name } => {
            let (owner, short) = address::split_repo(&name)?;
            let r: api::RepoInfo = api
                .send(api.get(route("/v1/repos/{owner}/{name}", &[&owner, &short])))?
                .json()?;
            show_repo(&r);
        }
        RepoCommand::Edit {
            name,
            description,
            links,
            no_links,
            topics,
            no_topics,
            allow_private_forks,
            default_branch,
        } => {
            let topics = (no_topics || !topics.is_empty()).then_some(topics);
            let links = (no_links || !links.is_empty()).then_some(links);
            if description.is_none()
                && links.is_none()
                && topics.is_none()
                && allow_private_forks.is_none()
                && default_branch.is_none()
            {
                bail!(
                    "nothing to change: give --description, --link, --no-links, --topic, --no-topics, --allow-private-forks or --default-branch"
                );
            }
            let (owner, short) = address::split_repo(&name)?;
            let body = api::UpdateRepoRequest {
                description: description.map(Some),
                links,
                topics,
                allow_private_forks,
                default_branch,
                ..Default::default()
            };
            let r: api::RepoInfo = api
                .send(
                    api.request(
                        Method::PATCH,
                        route("/v1/repos/{owner}/{name}", &[&owner, &short]),
                    )
                    .json(&body),
                )?
                .json()?;
            require_default_branch(&r, body.default_branch.as_deref())?;
            show_repo(&r);
        }
        RepoCommand::Icon(RepoIconCommand::Set { name, file }) => {
            let (owner, short) = address::split_repo(&name)?;
            let bytes =
                std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
            let req = api
                .request(
                    Method::PUT,
                    route("/v1/repos/{owner}/{name}/icon", &[&owner, &short]),
                )
                .header("content-type", "application/octet-stream")
                .body(bytes);
            api.send(req)?;
            println!("icon updated for {owner}/{short}");
        }
        RepoCommand::Icon(RepoIconCommand::Clear { name }) => {
            let (owner, short) = address::split_repo(&name)?;
            api.send(api.request(
                Method::DELETE,
                route("/v1/repos/{owner}/{name}/icon", &[&owner, &short]),
            ))?;
            println!("icon removed from {owner}/{short}");
        }
        RepoCommand::Fork {
            name,
            new_name,
            owner,
            all_branches,
        } => {
            let (src_owner, src_name) = address::split_repo(&name)?;
            let owner = owner.as_deref().map(address::stored_name);
            let org = owner.clone().unwrap_or_default();
            let body = api::ForkRepoRequest {
                owner,
                name: new_name.as_deref().map(address::stored_name),
                default_branch_only: Some(!all_branches),
            };
            let made: api::RepoInfo = api
                .send(
                    api.request(
                        Method::POST,
                        route("/v1/repos/{owner}/{name}/forks", &[&src_owner, &src_name]),
                    )
                    .json(&body),
                )
                .map_err(|e| explain_create_refusal(e, &org))?
                .json()?;
            println!("forked {name} to {}/{}", made.owner, made.name);
        }
        RepoCommand::Forks { name } => {
            let (owner, short) = address::split_repo(&name)?;
            let req = api.get(route("/v1/repos/{owner}/{name}/forks", &[&owner, &short]));
            let forks = api.all_pages(&req, "after", |p: api::RepoPage| (p.repos, p.next_after))?;
            let rows: Vec<Vec<String>> = forks
                .into_iter()
                .map(|r| {
                    let visibility = match r.visibility {
                        api::Visibility::Public => "public",
                        api::Visibility::Private => "private",
                    };
                    vec![
                        visibility.to_string(),
                        time::local(r.created_at),
                        format!("{}/{}", r.owner, r.name),
                    ]
                })
                .collect();
            table::show(&["VISIBILITY", "CREATED", "REPOSITORY"], &rows, "no forks");
        }
        RepoCommand::List { owner } => {
            let mut req = api.get("/v1/repos");
            if let Some(owner) = &owner {
                req = req.query(&[
                    ("owner", address::stored_name(owner).as_str()),
                    ("include", "public"),
                ]);
            }
            let repos = api.all_pages(&req, "after", |p: api::RepoPage| (p.repos, p.next_after))?;
            let rows: Vec<Vec<String>> = repos
                .into_iter()
                .map(|r| {
                    let visibility = match r.visibility {
                        api::Visibility::Public => "public",
                        api::Visibility::Private => "private",
                    };
                    vec![
                        visibility.to_string(),
                        r.role.unwrap_or_else(|| "-".into()),
                        format!("{}/{}", r.owner, r.name),
                    ]
                })
                .collect();
            table::show(
                &["VISIBILITY", "ROLE", "REPOSITORY"],
                &rows,
                "no repositories",
            );
        }
        RepoCommand::Explore { limit } => {
            let mut repos: Vec<api::RepoInfo> = Vec::new();
            let mut pager = paging::Pager::new("repository");
            while repos.len() < limit {
                let mut query = vec![("limit", (limit - repos.len()).min(200).to_string())];
                query.extend(pager.cursor().map(|a| ("after", a.to_string())));
                let page: api::RepoPage = api
                    .send(api.get("/v1/explore/repos").query(&query))?
                    .json()?;
                let more = pager.advance(page.repos.len(), page.next_after)?;
                repos.extend(page.repos);
                if !more {
                    break;
                }
            }
            let rows: Vec<Vec<String>> = repos
                .into_iter()
                .map(|r| {
                    vec![
                        r.role.unwrap_or_else(|| "-".into()),
                        format!("{}/{}", r.owner, r.name),
                    ]
                })
                .collect();
            table::show(&["ROLE", "REPOSITORY"], &rows, "no public repositories");
        }
        RepoCommand::Star { name } => set_star(api, &name, true)?,
        RepoCommand::Unstar { name } => set_star(api, &name, false)?,
        RepoCommand::Starred { user } => {
            let user = match user {
                Some(user) => user,
                None => api.send(api.get("/v1/me"))?.json::<api::Account>()?.user,
            };
            let req = api.get(route("/v1/users/{}/starred", &[&user]));
            let starred = api.all_pages(&req, "before", |p: api::StarredRepoPage| {
                (p.repos, p.next_before)
            })?;
            let rows: Vec<Vec<String>> = starred
                .into_iter()
                .map(|s| {
                    vec![
                        time::local(s.starred_at),
                        s.repo.star_count.to_string(),
                        format!("{}/{}", s.repo.owner, s.repo.name),
                    ]
                })
                .collect();
            table::show(
                &["STARRED", "STARS", "REPOSITORY"],
                &rows,
                "no starred repositories",
            );
        }
        RepoCommand::Visibility { name, visibility } => {
            let (owner, short) = address::split_repo(&name)?;
            let body = api::UpdateRepoRequest {
                visibility: Some(parse_visibility(&visibility)?),
                ..Default::default()
            };
            api.send(
                api.request(
                    Method::PATCH,
                    route("/v1/repos/{owner}/{name}", &[&owner, &short]),
                )
                .json(&body),
            )?;
            println!("{name} is now {visibility}");
        }
        RepoCommand::BaseRole { name, role } => {
            let (owner, short) = address::split_repo(&name)?;
            let route = route("/v1/repos/{owner}/{name}/base-role", &[&owner, &short]);
            let current: api::RepoBaseRole = match role {
                None => api.send(api.get(&route))?.json()?,
                Some(role) => {
                    let body = api::SetBaseRoleRequest {
                        role: (role != "none").then_some(role),
                    };
                    api.send(api.request(Method::PUT, &route).json(&body))?
                        .json()?
                }
            };
            println!(
                "{name}: base role {}",
                current.role.as_deref().unwrap_or("none")
            );
        }
        RepoCommand::Usage { name, breakdown } => {
            let (owner, short) = address::split_repo(&name)?;
            limits::repo_usage(api, &owner, &short, breakdown)?;
        }
        RepoCommand::StorageCap { name, size } => {
            let (owner, short) = address::split_repo(&name)?;
            limits::set_repo_storage_cap(api, &owner, &short, size)?;
        }
        RepoCommand::Delete { name, yes } => {
            let (owner, short) = address::split_repo(&name)?;
            let route = route("/v1/repos/{owner}/{name}", &[&owner, &short]);
            if !yes {
                may_delete_repo(api, &route, &name)?;
                eprintln!(
                    "This removes {name} with its files, history, locks and access. Its audit log is kept."
                );
                eprint!("Type the repository name to confirm: ");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if answer.trim() != name {
                    bail!("not confirmed");
                }
            }
            api.send(api.request(Method::DELETE, &route)).map_err(|e| {
                if e.to_string().starts_with("forbidden") {
                    e.context(delete_needs(&name))
                } else {
                    e
                }
            })?;
            println!("deleted {name}");
        }
    }
    Ok(())
}

/// The server's own delete rule, checked before asking to confirm.
fn may_delete_repo(api: &Api, route: &Route, name: &str) -> Result<()> {
    let me: api::Me = api.send(api.get(route.join("/me")))?.json()?;
    if !me.can_delete {
        bail!("{} may not delete {name}: {}", me.user, delete_needs(name));
    }
    Ok(())
}

fn delete_needs(name: &str) -> String {
    format!(
        "deleting {name} takes its owner, or an owner of the organization that owns it, holding the admin role there and \
         not frozen; a token also needs administration:write"
    )
}

fn org_command(api: &Api, cmd: OrgCommand) -> Result<()> {
    match cmd {
        OrgCommand::Webhook { org, command } => {
            webhook::run_owned(api, command, webhook::Scope::Organization(org))?
        }
        OrgCommand::Create { name } => {
            let body = api::CreateOrgRequest { name };
            let made: api::OrgInfo = api
                .send(api.request(Method::POST, "/v1/orgs").json(&body))?
                .json()?;
            println!("created organization {}", made.name);
        }
        OrgCommand::List => {
            let orgs: Vec<api::OrgInfo> = api.send(api.get("/v1/orgs"))?.json()?;
            let rows: Vec<Vec<String>> = orgs
                .into_iter()
                .map(|o| {
                    vec![
                        o.role.unwrap_or_else(|| "-".into()),
                        time::local(o.created_at),
                        o.name,
                    ]
                })
                .collect();
            table::show(
                &["ROLE", "CREATED", "ORGANIZATION"],
                &rows,
                "no organizations",
            );
        }
        OrgCommand::Show { name } => {
            let org: api::OrgInfo = api
                .send(api.get(route("/v1/orgs/{owner}", &[&name])))?
                .json()?;
            println!("organization  {}", org.name);
            println!("created       {}", time::local(org.created_at));
            println!("your role     {}", org.role.as_deref().unwrap_or("-"));
            if org.role.is_some() {
                println!();
                org_members(api, &org.name)?;
            }
        }
        OrgCommand::Delete { name, yes } => {
            if !yes {
                eprintln!(
                    "This removes the organization {name} and its memberships. It must own no repositories. Its audit log is kept."
                );
                eprint!("Type the organization name to confirm: ");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if answer.trim() != name {
                    bail!("not confirmed");
                }
            }
            api.send(api.request(Method::DELETE, route("/v1/orgs/{owner}", &[&name])))?;
            println!("deleted organization {name}");
        }
        OrgCommand::Audit {
            name,
            request_id,
            operation_id,
            before,
            limit,
        } => {
            let mut req = api
                .get(route("/v1/orgs/{owner}/audit", &[&name]))
                .query(&[("limit", limit)]);
            if let Some(b) = before {
                req = req.query(&[("before", b)]);
            }
            let ids = IdFilter {
                request_id,
                operation_id,
            };
            req = ids.apply(req);
            let page: api::AuditPage = api.send(req)?.json()?;
            ids.check(&page)?;
            let rows: Vec<Vec<String>> = page
                .entries
                .iter()
                .map(|e| {
                    vec![
                        e.id.to_string(),
                        time::local(e.at),
                        commit_format::shown_name(&e.actor, e.actor_current.as_deref()),
                        e.action.clone(),
                        commit_format::audit_detail(e),
                    ]
                })
                .collect();
            table::show(
                &["ID", "WHEN", "ACTOR", "ACTION", "DETAIL"],
                &rows,
                "no audit entries",
            );
            if let Some(next) = page.next_before {
                eprintln!("more: --before {next}");
            }
        }
        OrgCommand::Member(cmd) => org_member_command(api, cmd)?,
        OrgCommand::Invitation(cmd) => org_invitation_command(api, cmd)?,
        OrgCommand::Policy(cmd) => org_policy_command(api, cmd)?,
        OrgCommand::Settings(cmd) => org_settings::run(api, cmd)?,
    }
    Ok(())
}

fn team_command(api: &Api, cmd: TeamCommand) -> Result<()> {
    match cmd {
        TeamCommand::Create {
            org,
            name,
            slug,
            description,
        } => {
            let body = api::CreateTeamRequest {
                name,
                slug,
                description,
            };
            let made: api::TeamInfo = api
                .send(
                    api.request(Method::POST, route("/v1/orgs/{owner}/teams", &[&org]))
                        .json(&body),
                )?
                .json()?;
            println!("created team {org}/{}", made.slug);
        }
        TeamCommand::List { org } => {
            let teams: Vec<api::TeamInfo> = api
                .send(api.get(route("/v1/orgs/{owner}/teams", &[&org])))?
                .json()?;
            let rows: Vec<Vec<String>> = teams
                .into_iter()
                .map(|t| {
                    vec![
                        t.members.len().to_string(),
                        t.repos.len().to_string(),
                        time::local(t.created_at),
                        t.name,
                        t.slug,
                    ]
                })
                .collect();
            table::show(
                &["MEMBERS", "REPOS", "CREATED", "NAME", "TEAM"],
                &rows,
                "no teams",
            );
        }
        TeamCommand::Show { team } => {
            let (org, slug) = address::split_team(&team)?;
            let t: api::TeamInfo = api
                .send(api.get(route("/v1/orgs/{owner}/teams/{}", &[&org, &slug])))?
                .json()?;
            println!("team         {org}/{}", t.slug);
            println!("name         {}", t.name);
            println!("description  {}", t.description);
            println!("created      {}", time::local(t.created_at));
            println!();
            let rows: Vec<Vec<String>> = t.members.into_iter().map(|m| vec![m]).collect();
            table::show(&["MEMBER"], &rows, "no members");
            println!();
            let rows: Vec<Vec<String>> =
                t.repos.into_iter().map(|r| vec![r.role, r.repo]).collect();
            table::show(&["ROLE", "REPOSITORY"], &rows, "no repositories");
        }
        TeamCommand::Delete { team, yes } => {
            let (org, slug) = address::split_team(&team)?;
            if !yes {
                eprintln!(
                    "This removes the team {team}, its memberships and its roles on repositories."
                );
                eprint!("Type the team name to confirm: ");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if answer.trim() != team {
                    bail!("not confirmed");
                }
            }
            api.send(api.request(
                Method::DELETE,
                route("/v1/orgs/{owner}/teams/{}", &[&org, &slug]),
            ))?;
            println!("deleted team {team}");
        }
        TeamCommand::Member(TeamMemberCommand::Add { team, user }) => {
            let (org, slug) = address::split_team(&team)?;
            api.send(api.request(
                Method::PUT,
                route(
                    "/v1/orgs/{owner}/teams/{}/members/{}",
                    &[&org, &slug, &user],
                ),
            ))?;
            println!("added {user} to {team}");
        }
        TeamCommand::Member(TeamMemberCommand::Remove { team, user }) => {
            let (org, slug) = address::split_team(&team)?;
            api.send(api.request(
                Method::DELETE,
                route(
                    "/v1/orgs/{owner}/teams/{}/members/{}",
                    &[&org, &slug, &user],
                ),
            ))?;
            println!("removed {user} from {team}");
        }
        TeamCommand::Grant { team, repo, role } => {
            let (_, slug) = address::split_team(&team)?;
            address::split_repo(&repo)?;
            let body = api::SetTeamRoleRequest { role: role.clone() };
            api.send(
                api.request(
                    Method::PUT,
                    route("/v1/repos/{repo}/teams/{}", &[&repo, &slug]),
                )
                .json(&body),
            )?;
            println!("{team} is now {role} on {repo}");
        }
        TeamCommand::Revoke { team, repo } => {
            let (_, slug) = address::split_team(&team)?;
            address::split_repo(&repo)?;
            api.send(api.request(
                Method::DELETE,
                route("/v1/repos/{repo}/teams/{}", &[&repo, &slug]),
            ))?;
            println!("{team} no longer has a role on {repo}");
        }
        TeamCommand::Access { repo } => {
            let route = match repo {
                Some(r) => {
                    address::split_repo(&r)?;
                    route("/v1/repos/{repo}/teams", &[&r])
                }
                None => api.repo_route("/teams")?,
            };
            let teams: Vec<api::RepoTeam> = api.send(api.get(&route))?.json()?;
            let rows: Vec<Vec<String>> = teams.into_iter().map(|t| vec![t.role, t.slug]).collect();
            table::show(&["ROLE", "TEAM"], &rows, "no teams");
        }
    }
    Ok(())
}

fn org_policy_command(api: &Api, cmd: OrgPolicyCommand) -> Result<()> {
    match cmd {
        OrgPolicyCommand::Show { org } => {
            let policy: api::RepoPolicyInfo = api
                .send(api.get(route("/v1/orgs/{owner}/repo-policy", &[&org])))?
                .json()?;
            println!("members can create  {}", policy.member_creation);
            println!();
            let rows: Vec<Vec<String>> = policy
                .rules
                .into_iter()
                .map(|r| vec![r.effect, r.kind, r.scope, r.subject])
                .collect();
            table::show(&["EFFECT", "KIND", "SCOPE", "SUBJECT"], &rows, "no rules");
        }
        OrgPolicyCommand::Set { org, members } => {
            let body = api::SetRepoPolicyRequest {
                member_creation: members,
            };
            let set: api::RepoPolicyInfo = api
                .send(
                    api.request(Method::PUT, route("/v1/orgs/{owner}/repo-policy", &[&org]))
                        .json(&body),
                )?
                .json()?;
            println!("members of {org} can create: {}", set.member_creation);
        }
        OrgPolicyCommand::Allow {
            org,
            kind,
            subject,
            scope,
        } => set_creation_rule(api, &org, "allow", &kind, &subject, scope)?,
        OrgPolicyCommand::Deny {
            org,
            kind,
            subject,
            scope,
        } => set_creation_rule(api, &org, "deny", &kind, &subject, scope)?,
        OrgPolicyCommand::Remove {
            org,
            effect,
            kind,
            subject,
        } => {
            api.send(api.request(
                Method::DELETE,
                route(
                    "/v1/orgs/{owner}/repo-policy/rules/{}/{}/{}",
                    &[&org, &effect, &kind, &subject],
                ),
            ))?;
            println!("removed the {effect} rule for {kind} {subject} in {org}");
        }
    }
    Ok(())
}

fn set_creation_rule(
    api: &Api,
    org: &str,
    effect: &str,
    kind: &str,
    subject: &str,
    scope: String,
) -> Result<()> {
    let body = api::SetCreationRuleRequest { scope };
    let rule: api::CreationRuleInfo = api
        .send(
            api.request(
                Method::PUT,
                route(
                    "/v1/orgs/{owner}/repo-policy/rules/{}/{}/{}",
                    &[&org, &effect, &kind, &subject],
                ),
            )
            .json(&body),
        )?
        .json()?;
    println!(
        "{org}: {} {} {} ({} repositories)",
        rule.effect, rule.kind, rule.subject, rule.scope
    );
    Ok(())
}

fn org_members(api: &Api, org: &str) -> Result<()> {
    let req = api.get(route("/v1/orgs/{owner}/members", &[&org]));
    let members = api.all_pages(&req, "after", |p: api::OrgMemberPage| {
        (p.members, p.next_after)
    })?;
    let rows: Vec<Vec<String>> = members.into_iter().map(|m| vec![m.role, m.user]).collect();
    table::show(&["ROLE", "USER"], &rows, "no members");
    Ok(())
}

fn org_member_command(api: &Api, cmd: OrgMemberCommand) -> Result<()> {
    match cmd {
        OrgMemberCommand::List { org } => org_members(api, &org)?,
        OrgMemberCommand::Add { org, user, role } => {
            let body = api::AddOrgMemberRequest {
                user: user.clone(),
                role,
            };
            let reply = api.send(
                api.request(Method::POST, route("/v1/orgs/{owner}/members", &[&org]))
                    .json(&body),
            )?;
            if reply.status == 202 {
                let invited: api::OrgInvitation = reply.json()?;
                println!(
                    "invited {user} to {org} as {}; expires {}",
                    invited.role,
                    time::local(invited.expires_at)
                );
            } else {
                let added: api::OrgMember = reply.json()?;
                println!("added {user} to {org} as {}", added.role);
            }
        }
        OrgMemberCommand::Set { org, user, role } => {
            let body = api::SetOrgRoleRequest { role: role.clone() };
            api.send(
                api.request(
                    Method::PATCH,
                    route("/v1/orgs/{owner}/members/{}", &[&org, &user]),
                )
                .json(&body),
            )?;
            println!("{user} is now {role} of {org}");
        }
        OrgMemberCommand::Remove { org, user } => {
            api.send(api.request(
                Method::DELETE,
                route("/v1/orgs/{owner}/members/{}", &[&org, &user]),
            ))?;
            println!("removed {user} from {org}");
        }
    }
    Ok(())
}

fn invitation_rows(
    invitations: Vec<api::OrgInvitation>,
    last: fn(&api::OrgInvitation) -> String,
) -> Vec<Vec<String>> {
    invitations
        .into_iter()
        .map(|i| {
            vec![
                i.role.clone(),
                time::local(i.expires_at),
                i.invited_by.clone(),
                last(&i),
            ]
        })
        .collect()
}

fn org_invitation_command(api: &Api, cmd: OrgInvitationCommand) -> Result<()> {
    match cmd {
        OrgInvitationCommand::List { org } => {
            let found: Vec<api::OrgInvitation> = api
                .send(api.get(route("/v1/orgs/{owner}/invitations", &[&org])))?
                .json()?;
            let rows = invitation_rows(found, |i| i.user.clone());
            table::show(
                &["ROLE", "EXPIRES", "INVITED BY", "USER"],
                &rows,
                "no pending invitations",
            );
        }
        OrgInvitationCommand::Cancel { org, user } => {
            api.send(api.request(
                Method::DELETE,
                route("/v1/orgs/{owner}/invitations/{}", &[&org, &user]),
            ))?;
            println!("cancelled the invitation of {user} to {org}");
        }
    }
    Ok(())
}

fn invitation_command(api: &Api, cmd: InvitationCommand) -> Result<()> {
    match cmd {
        InvitationCommand::List => {
            let found: Vec<api::OrgInvitation> = api.send(api.get("/v1/me/invitations"))?.json()?;
            let rows = invitation_rows(found, |i| i.org.clone());
            table::show(
                &["ROLE", "EXPIRES", "INVITED BY", "ORG"],
                &rows,
                "no pending invitations",
            );
        }
        InvitationCommand::Accept { org } => {
            let joined: api::OrgInfo = api
                .send(api.request(
                    Method::POST,
                    route("/v1/me/invitations/{owner}/accept", &[&org]),
                ))?
                .json()?;
            println!("joined {org} as {}", joined.role.unwrap_or_default());
        }
        InvitationCommand::Decline { org } => {
            api.send(api.request(
                Method::POST,
                route("/v1/me/invitations/{owner}/decline", &[&org]),
            ))?;
            println!("declined the invitation to {org}");
        }
    }
    Ok(())
}

fn agent_token(api: &Api, choice: token_args::AgentChoice) -> Result<()> {
    agents::require_support(api)?;
    if agents::caller(api).is_some() {
        return Err(agents::Coded {
            code: "agent_cannot_make_agents",
            message: "an agent cannot make agents; the person it belongs to makes one with \
                      `pyn token create <name> --agent --read-write`"
                .into(),
        }
        .into());
    }
    let body = token_args::agent_request(
        &choice,
        api.repo.as_deref().ok_or(if api.on_git {
            "this is a git repository, so name the repositories the agent is for with --repos owner/name, or use --all-repos"
        } else {
            "name the repositories the agent is for with --repos owner/name, or use --all-repos"
        }),
    )?;
    if choice.full_access && !choice.yes {
        confirm_full_access(&choice.name)?;
    }
    let made: api::CreatedToken = api
        .send_sensitive(api.request(Method::POST, "/v1/tokens").json(&body))?
        .json()?;
    println!("{}", made.token);
    eprintln!(
        "agent {} created ({}); this is the only time its token is shown",
        made.info.name,
        agents::describe(made.info.full_access, &made.info.permissions)
    );
    Ok(())
}

fn confirm_full_access(name: &str) -> Result<()> {
    let mut err = std::io::stderr();
    use std::io::Write;
    writeln!(
        err,
        "Full access lets agent {name} do everything in the daily work on its repositories, now and later, as far as you may, \
         including their ordinary settings and webhooks. It never deletes, transfers, renames, archives or changes the \
         visibility of a repository, and never touches organizations, people, roles, teams, credentials or secrets."
    )?;
    if !can_ask() {
        return Err(agents::Coded {
            code: "confirmation_required",
            message:
                "--full-access needs your confirmation: pass --yes to give it without a terminal"
                    .into(),
        }
        .into());
    }
    if !pr::ask(
        "Give it full access? [y/N] ",
        &mut std::io::stdin().lock(),
        &mut err,
    )? {
        bail!("not confirmed; no agent was created");
    }
    Ok(())
}

fn token_command(api: &Api, cmd: TokenCommand) -> Result<()> {
    match cmd {
        TokenCommand::Create {
            name,
            permissions,
            owner,
            access,
            repos,
            agent,
            all_repos,
            read_write,
            full_access,
            yes,
            expires_days,
            expires,
            never,
        } => {
            let (expires_at, never) =
                token_args::expiry(expires_days, expires.as_deref(), never, chrono::Utc::now())?;
            if agent {
                return agent_token(
                    api,
                    token_args::AgentChoice {
                        name,
                        repos,
                        all_repos,
                        permissions,
                        read_write,
                        full_access,
                        yes,
                        expires_at,
                        never,
                    },
                );
            }
            let permissions = token_args::permissions(&permissions)?;
            let (repository_access, owner) = token_args::access(
                access.as_deref(),
                repos,
                owner,
                &permissions,
                api.repo.as_deref().ok_or(if api.on_git {
                    "this is a git repository, so name the repositories the token is for with --repos owner/name"
                } else {
                    "name the repositories the token is for with --repos owner/name"
                }),
            )?;
            token_args::check_owner_kind(owner.as_deref(), &permissions)?;
            let body = api::CreateTokenRequest {
                agent: false,
                full_access: false,
                name,
                description: None,
                owner,
                expires_at,
                never,
                repository_access,
                permissions,
            };
            let made: api::CreatedToken = api
                .send_sensitive(api.request(Method::POST, "/v1/tokens").json(&body))?
                .json()?;
            println!("{}", made.token);
            eprintln!(
                "token {} created; this is the only time it is shown",
                made.info.id
            );
        }
        TokenCommand::List { for_user } => {
            let mut req = api.get("/v1/tokens");
            if let Some(user) = &for_user {
                req = req.query(&[("user", user)]);
            }
            let tokens: Vec<api::TokenInfo> = api.send(req)?.json()?;
            let rows: Vec<Vec<String>> = tokens
                .into_iter()
                .map(|t| {
                    let state = if t.revoked_at.is_some() {
                        "revoked"
                    } else {
                        "active"
                    };
                    let access = match (t.sign_in, t.repository_access.mode.as_str()) {
                        (true, _) => "full-scope".to_string(),
                        (_, "selected") => {
                            format!("selected:{}", t.repository_access.repos.join(","))
                        }
                        (_, mode) => mode.to_string(),
                    };
                    let kind = match (t.agent, t.full_access) {
                        (_, true) => "agent (full access)",
                        (true, _) => "agent",
                        _ => "token",
                    };
                    vec![
                        t.id.to_string(),
                        state.to_string(),
                        kind.to_string(),
                        t.owner,
                        t.expires_at.map_or("never".to_string(), time::local),
                        access,
                        t.name,
                        t.permissions
                            .iter()
                            .map(|p| format!("{}:{}", p.resource, p.level))
                            .collect::<Vec<_>>()
                            .join(","),
                    ]
                })
                .collect();
            table::show(
                &[
                    "ID",
                    "STATE",
                    "KIND",
                    "OWNER",
                    "EXPIRES",
                    "ACCESS",
                    "NAME",
                    "PERMISSIONS",
                ],
                &rows,
                "no tokens",
            );
        }
        TokenCommand::Revoke { id } => {
            api.send_sensitive(api.request(Method::DELETE, route("/v1/tokens/{}", &[&id])))?;
            println!("revoked {id}");
        }
    }
    Ok(())
}

/// What a lock request names as its copy's base: the commit the server works the base out from, or a bare revision
/// when no commit is known for it.
#[derive(Default)]
struct LockBase {
    commit: Option<String>,
    revision: Option<u64>,
    /// The history of the path on the branch, when finding the commit read it whole.
    history: Option<Vec<api::Revision>>,
    /// The revision that `commit` made, when it was looked up by its number.
    found: Option<api::Revision>,
}

impl LockBase {
    /// The commit that made `revision` on the branch; the bare revision when the history does not have it or cannot
    /// be read (a locks-only token).
    fn at_revision(backend: &PynServer, path: &str, revision: Option<u64>) -> Result<Self> {
        // Revision 0 is a file the server has never had.
        let Some(rev) = revision.filter(|&r| r != 0) else {
            return Ok(Self::default());
        };
        let (found, history) = match backend.path_revision(path, rev) {
            Ok(found) => found,
            Err(e) if e.downcast_ref::<client::ApiError>().is_some() => (None, None),
            Err(e) => return Err(e),
        };
        Ok(match found {
            Some(r) => Self {
                commit: Some(r.commit.clone()),
                revision: None,
                history,
                found: Some(r),
            },
            None => Self {
                commit: None,
                revision: Some(rev),
                history,
                found: None,
            },
        })
    }
}

/// The base a lock names, and whether a local commit changed the path: the newest server commit the local work has
/// taken in once the branch or a merge in progress reached it, otherwise the commit of the working file's revision.
fn local_base(
    backend: &PynServer,
    ws: Option<&Workspace>,
    path: &str,
    known: Option<u64>,
) -> Result<(LockBase, bool)> {
    let Some((ws, store)) = ws.and_then(|w| Some((w, local_store::LocalStore::open(w)?))) else {
        return Ok((LockBase::at_revision(backend, path, known)?, false));
    };
    let branch = branch::name(Some(ws));
    if !store.unpublished(&branch)?.paths.contains_key(path) {
        return Ok((LockBase::at_revision(backend, path, known)?, false));
    }
    let Some(tip) = store.tip(&branch)? else {
        return Ok((LockBase::at_revision(backend, path, known)?, true));
    };
    let api = backend.pyn_server("lock")?;
    let server = match store.base_on_server(api, api.branch.as_deref(), tip) {
        Ok((_, at)) => at,
        // A token for locks alone may not read the branches.
        Err(_) => store.published(&branch)?,
    };
    let Some(server) = server else {
        return Ok((LockBase::at_revision(backend, path, known)?, true));
    };
    let mut heads = vec![tip];
    if let Some(merge) = merging::load(ws)?
        && let Ok(id) = local_store::parse_id(&merge.source_commit)
        && store.has(&id)?
    {
        heads.push(id);
    }
    // The commit may have been made on a revision that a lock brought in, which the branch does not have yet.
    let ahead = match known {
        Some(rev) => lines::Lines::new(backend, ws, Some(&store)).came_after(path, rev, &server)?,
        None => false,
    };
    if ahead || !store.reach(heads)?.contains(&server) {
        return Ok((LockBase::at_revision(backend, path, known)?, true));
    }
    let base = LockBase {
        commit: Some(server.to_hex()),
        ..Default::default()
    };
    Ok((base, true))
}

/// The commit of the head revision of `path` on the server's branch: outside a workspace there is no local copy to be
/// stale. No base when the listing is refused (a missing folder, a locks-only token): the lock request gets the real answer.
fn server_head(backend: &PynServer, path: &str) -> Result<LockBase> {
    let entry = server_head_entry(backend, path)?;
    Ok(LockBase {
        // A version without a number has only its commit.
        commit: entry.and_then(|e| e.last_change.map(|r| r.commit).or(e.last_commit)),
        ..Default::default()
    })
}

/// The head revision of `path` on the server's branch; none when the path has none or the listing is refused.
fn server_head_revision(backend: &PynServer, path: &str) -> Result<Option<api::Revision>> {
    Ok(server_head_entry(backend, path)?.and_then(|e| e.last_change))
}

/// The server's listing of the file at `path`, if it can be read.
fn server_head_entry(backend: &PynServer, path: &str) -> Result<Option<api::TreeEntry>> {
    let folder = path.rsplit_once('/').map(|(dir, _)| dir);
    let listing = match backend.tree(folder) {
        Ok(listing) => listing,
        Err(e) if e.downcast_ref::<client::ApiError>().is_some() => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(listing
        .entries
        .into_iter()
        .find(|e| e.path == path && e.kind == api::TreeEntryKind::File))
}

/// Prints the granted lock once: before a prompt, or else after any line that brought the copy up to date.
fn say_locked(l: &api::Lock, announced: &mut bool) {
    if !*announced && !json_out::on() {
        println!("locked {} until {}", l.path, l.until());
        *announced = true;
    }
}

fn is_stale_base(err: &anyhow::Error) -> bool {
    err.downcast_ref::<client::ApiError>()
        .is_some_and(|a| a.code == "stale_base")
}

/// A stale-base refusal for a path a local commit changed: the newer revision has to be pulled in and resolved first.
fn stale_local_hint(err: anyhow::Error) -> anyhow::Error {
    if err.to_string().starts_with("stale_base") {
        err.context(
            "your local commit changed an older revision of the file; run `pyn pull` and resolve it first",
        )
    } else {
        err
    }
}

/// A stale-base refusal means the file moved on: in a workspace say how to catch up, outside one how to name a base.
/// When the server has no revision of the path, neither helps.
fn behind_hint(err: anyhow::Error, in_workspace: bool) -> anyhow::Error {
    let text = err.to_string();
    if !text.starts_with("stale_base") || text.ends_with("head is none") {
        err
    } else if in_workspace {
        err.context("the server has a newer revision; run `pyn update` first")
    } else {
        err.context("pass `--base <revision>` with the revision your copy is at, or lock it from a workspace")
    }
}

/// A stale lock on a changed copy is left only when the head could not be read or moved again in between.
fn changed_copy_hint(err: anyhow::Error) -> anyhow::Error {
    let text = err.to_string();
    if !text.starts_with("stale_base") || text.ends_with("head is none") {
        return err;
    }
    err.context("the server has a newer revision; run `pyn lock` again to take the lock at it")
}

/// Whether the command records commits, publishes, or moves branches and tags, which a workspace does locally.
fn records(command: &Command) -> bool {
    // Unstaging records nothing, so it works in a workspace that cannot adopt yet.
    if let Command::History(History::Restore { staged, source, .. }) = command {
        return !*staged || source.is_some();
    }
    if let Command::Syncing(Syncing::Reset(args)) = command
        && args.names_paths()
    {
        return false;
    }
    matches!(
        command,
        Command::Editing(Editing::Commit { .. })
            | Command::Syncing(
                Syncing::Push(_)
                    | Syncing::CherryPick(_)
                    | Syncing::Revert(_)
                    | Syncing::Reset(_)
                    | Syncing::Rebase(_)
            )
            | Command::Branching(
                Branching::Merge(_)
                    | Branching::Branch(_)
                    | Branching::Switch(_)
                    | Branching::Checkout(_)
                    | Branching::Tag(_)
            )
    )
}

/// Whether the command changes what the workspace records, so that it runs alone in it. Fetching, pushing and locking
/// take the workspace's lock themselves for the part that does.
fn changes_workspace(command: &Command) -> bool {
    match command {
        Command::Editing(editing) => matches!(
            editing,
            Editing::Add { .. } | Editing::Rm(_) | Editing::Mv(_) | Editing::Commit { .. }
        ),
        Command::Syncing(syncing) => matches!(
            syncing,
            Syncing::Rebase(_)
                | Syncing::Migrate
                | Syncing::CherryPick(_)
                | Syncing::Revert(_)
                | Syncing::Reset(_)
                | Syncing::Pull(_)
        ),
        Command::Branching(Branching::Branch(args)) => args.writes(),
        Command::Branching(Branching::Stash(args)) => args.writes(),
        Command::Branching(Branching::Tag(args)) => args.writes(),
        Command::Branching(Branching::Reflog(args)) => args.writes(),
        Command::Branching(Branching::Worktree(args)) => args.writes(),
        Command::Branching(branching) => matches!(
            branching,
            Branching::Switch(_) | Branching::Checkout(_) | Branching::Merge(_)
        ),
        Command::Workspaces(Workspaces::Convert(_)) => true,
        Command::History(History::Restore { .. })
        | Command::Workspaces(Workspaces::Update { .. }) => true,
        Command::Identity(Identity::Config(args)) => matches!(
            args.cmd,
            Some(
                ConfigCommand::Set { global: false, .. }
                    | ConfigCommand::Unset { global: false, .. }
            )
        ),
        _ => false,
    }
}

fn interactive() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Whether a question can be put to someone: the answer is read from stdin and the question goes to stderr.
fn can_ask() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn config_command(
    cmd: ConfigCommand,
    ws: Option<&Workspace>,
    yours: &Settings,
    user_config: &std::path::Path,
) -> Result<()> {
    let mine = ws.map(Workspace::raw_settings).unwrap_or_default();
    let pending = ws.map_or_else(Vec::new, |w| approvals::pending(w, yours.server.as_deref()));
    let waiting = |key: &str, value: &str| {
        pending.iter().any(|(item, _)| match (key, item.kind) {
            ("server", approvals::Kind::Server) | ("editor", approvals::Kind::Editor) => {
                item.value == value
            }
            ("allow_plaintext", approvals::Kind::AllowPlaintext) => value == "true",
            _ => false,
        })
    };
    let show = |name: &str, s: &Settings, rows: &mut Vec<Vec<String>>| -> Result<()> {
        for key in workspace::SETTING_KEYS {
            if let Some(v) = s.get(key)? {
                let scope = match name == "workspace" && waiting(key, v) {
                    true => "workspace (not approved)",
                    false => name,
                };
                rows.push(vec![key.to_string(), scope.to_string(), v.to_string()]);
            }
        }
        Ok(())
    };
    let user_only = match &cmd {
        ConfigCommand::Init => true,
        ConfigCommand::Trust => false,
        ConfigCommand::List { global, .. }
        | ConfigCommand::Get { global, .. }
        | ConfigCommand::Set { global, .. }
        | ConfigCommand::Unset { global, .. } => *global,
    };
    if let Some(w) = ws.filter(|_| !user_only) {
        Settings::load(&w.config_path())
            .context("the workspace settings cannot be read; nothing was changed")?;
    }
    match cmd {
        ConfigCommand::Init => {
            if !interactive() {
                bail!(
                    "`pyn config init` asks questions and needs a terminal; use `pyn config set --global <key> <value>` instead"
                );
            }
            let answers =
                userconfig::prompt(yours, &mut std::io::stdin().lock(), &mut std::io::stderr())?;
            let settings = userconfig::save_answers(user_config, answers)?;
            warn_stored_server("server", &settings);
            println!("wrote {}", user_config.display());
        }
        ConfigCommand::List { global, local } => {
            let mut rows = Vec::new();
            if global {
                show("user", yours, &mut rows)?;
            } else {
                show("workspace", &mine, &mut rows)?;
                if !local {
                    show("user", yours, &mut rows)?;
                }
                for (item, _) in pending
                    .iter()
                    .filter(|(i, _)| i.kind == approvals::Kind::Config)
                {
                    let (key, value) = item.shown().split_once('=').map_or_else(
                        || (item.shown(), String::new()),
                        |(k, v)| (k.to_string(), v.to_string()),
                    );
                    rows.push(vec![key, "store (not approved)".to_string(), value]);
                }
            }
            table::show(&["KEY", "SCOPE", "VALUE"], &rows, "no settings");
        }
        ConfigCommand::Get { key, global, local } => {
            let value = match (global, local) {
                (true, _) => yours.get(&key)?.cloned(),
                (_, true) => mine.get(&key)?.cloned(),
                _ => resolve(
                    None,
                    mine.get(&key)?.filter(|v| !waiting(&key, v)),
                    yours.get(&key)?,
                    (key == "server").then_some(DEFAULT_SERVER),
                ),
            };
            match value {
                Some(v) => println!("{v}"),
                None => bail!("{key} is not set"),
            }
        }
        ConfigCommand::Set {
            key, value, global, ..
        } => {
            if global {
                let _lock = credentials::lock_beside(user_config)?;
                let mut settings = Settings::load(user_config)?;
                settings.set(&key, value)?;
                settings.save(user_config)?;
                warn_stored_server(&key, &settings);
            } else {
                let w =
                    ws.context("not in a workspace; run `pyn clone <dir>` first, or use --global")?;
                if key == "local_store" && value == "false" && standalone::is(w) {
                    bail!(
                        "this repository has no server, so its local store holds the only copy of its history; \
                         it cannot be turned off"
                    );
                }
                // The work trees of a repository share the file, and each has its own workspace lock.
                let _lock = credentials::lock_beside(&w.config_path())?;
                let mut settings = Settings::load(&w.config_path())?;
                settings.set(&key, value)?;
                settings.save(&w.config_path())?;
                warn_stored_server(&key, &settings);
                approve_set(&key, &settings, yours);
            }
        }
        ConfigCommand::Trust => {
            let w = ws.context("not in a workspace; there is nothing to approve")?;
            if pending.is_empty() {
                println!("nothing to approve");
                return Ok(());
            }
            let rows: Vec<Vec<String>> = pending
                .iter()
                .map(|(item, from)| {
                    vec![
                        item.label().to_string(),
                        item.shown(),
                        approvals::escaped(&from.display().to_string()),
                    ]
                })
                .collect();
            table::show(&["KIND", "VALUE", "FROM"], &rows, "nothing to approve");
            let items: Vec<approvals::Item> = pending.into_iter().map(|(item, _)| item).collect();
            approvals::approve(&items)?;
            println!(
                "approved {} value(s) on this machine for {}",
                items.len(),
                w.root.display()
            );
        }
        ConfigCommand::Unset { key, global, .. } => {
            let lock = match (global, ws) {
                (true, _) => Some(credentials::lock_beside(user_config)?),
                (false, Some(w)) => Some(credentials::lock_beside(&w.config_path())?),
                (false, None) => None,
            };
            let (mut settings, path) = if global {
                (Settings::load(user_config)?, user_config.to_path_buf())
            } else {
                let w =
                    ws.context("not in a workspace; run `pyn clone <dir>` first, or use --global")?;
                if key == "repo" && mine.repo.is_some() {
                    standalone::check_removable(w)?;
                }
                (Settings::load(&w.config_path())?, w.config_path())
            };
            if !settings.unset(&key)? {
                drop(lock);
                eprintln!("error: {key} is not set");
                crate::workspace_lock::exit(5);
            }
            settings.save(&path)?;
        }
    }
    Ok(())
}

/// A value the person typed with `pyn config set` is approved with it.
fn approve_set(key: &str, settings: &Settings, yours: &Settings) {
    let server = settings.server.as_deref().or(yours.server.as_deref());
    let item = match key {
        "server" => settings.server.as_deref().and_then(approvals::Item::server),
        "editor" => settings.editor.as_deref().map(approvals::Item::editor),
        "allow_plaintext" if settings.allow_plaintext.as_deref() == Some("true") => {
            server.and_then(approvals::Item::plaintext_for)
        }
        _ => None,
    };
    approvals::approve_given(item);
}

fn warn_stored_server(key: &str, settings: &Settings) {
    if let ("server", Some(server)) = (key, &settings.server) {
        match plaintext::refusal(server) {
            Ok(Some(refused)) => {
                eprintln!("warning: NOT using TLS, so pyn will refuse it: {refused}")
            }
            _ => credentials::warn_cleartext(server, true),
        }
    }
}

/// Whether the account's password is one-time and must be replaced before anything else works.
fn one_time_password(api: &Api, token: &str) -> Result<bool> {
    match api.send(api.get("/v1/me").bearer_auth(token)) {
        Ok(reply) => Ok(reply.json::<api::Account>()?.password_change_required),
        Err(e)
            if e.downcast_ref::<client::ApiError>()
                .is_some_and(|e| e.code == "account_pending_deletion") =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Asks for a new password, sets it with the sign-in token and signs in again, since a password change ends the
/// sign-in tokens.
fn replace_one_time_password(
    api: &Api,
    username: &str,
    current: &str,
    token: &str,
    from_stdin: bool,
) -> Result<api::CreatedToken> {
    eprintln!("this password is one-time; choose a new one to finish signing in");
    let new = credentials::read_new_password(from_stdin)?;
    let body = api::ChangePasswordRequest {
        current: Some(current.to_string()),
        new: new.clone(),
    };
    let reply = api.send(
        api.request(Method::PUT, "/v1/me/password")
            .bearer_auth(token)
            .json(&body),
    )?;
    println!("password changed");
    two_factor::keep_changed_proof(api, username, &reply);
    two_factor::login(api, username, &new)
}

/// The server ends the sign-in tokens `pyn login` issued when a password changes. If this CLI's token was one,
/// forget it and say so rather than leave a dead token stored.
fn report_ended_sign_in(api: &Api) -> Result<()> {
    let Some(token) = &api.token else {
        return Ok(());
    };
    let ended = matches!(
        api.send(api.get("/v1/me")),
        Err(e) if e.downcast_ref::<client::ApiError>().is_some_and(|e| e.status == 401)
    );
    if !ended {
        return Ok(());
    }
    let saved = credentials::load(&api.base)?.filter(|e| &e.token == token);
    match saved {
        Some(entry) => {
            credentials::remove(&api.base)?;
            println!(
                "your sign-in on {} ended with the password change; run `pyn login {}` to sign in again",
                api.base, entry.user
            );
        }
        None => println!(
            "the token this command used ended with the password change; sign in again with `pyn login`"
        ),
    }
    Ok(())
}

fn default_public_key() -> Result<std::path::PathBuf> {
    let home =
        platform::home_dir().context("cannot find your home directory; name the key file")?;
    ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"]
        .iter()
        .map(|name| home.join(".ssh").join(name))
        .find(|p| p.is_file())
        .context("no public key found in ~/.ssh; name the key file, or create one with `ssh-keygen -t ed25519`")
}

#[cfg(test)]
mod fatal_formatter_tests {
    use super::fatal_message;

    #[test]
    fn flat_error() {
        assert_eq!(fatal_message(&anyhow::anyhow!("flat")), "flat");
    }

    #[test]
    fn distinct_context_and_source() {
        let error = anyhow::anyhow!("source").context("context");
        assert_eq!(fatal_message(&error), "context: source");
    }

    #[test]
    fn source_embedded_in_display() {
        let error = anyhow::Error::new(pyn_gitwork::Error::Io {
            path: "path".into(),
            source: std::io::Error::other("source"),
        });
        assert_eq!(fatal_message(&error), "path: source");
    }

    #[test]
    fn short_cause_that_is_a_suffix_of_its_context() {
        let error = anyhow::anyhow!("file").context("reading file");
        assert_eq!(fatal_message(&error), "reading file: file");
    }

    #[test]
    fn overlapping_suffix_text() {
        let error = anyhow::anyhow!("inner shared tail").context("outer shared tail");
        assert_eq!(
            fatal_message(&error),
            "outer shared tail: inner shared tail"
        );
    }
}

#[cfg(test)]
mod cli_tests {
    use clap::CommandFactory;

    #[test]
    fn every_command_passes_clap_definition_checks() {
        // Catches two flattened groups that define one argument, such as `--abbrev` in `show`.
        super::Cli::command().debug_assert();
    }
}
