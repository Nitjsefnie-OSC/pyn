//! The crate's integration tests as one binary (docs/ci.md): every tests/*.rs is a module here.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    reason = "integration tests are outside the runtime panic lints (docs/ci.md)"
)]

#[cfg(unix)]
#[path = "common/behavior.rs"]
mod behavior;
mod case_only_rename;
mod case_renames;
mod colliding_listing;
mod colliding_paths;
mod common;
#[cfg(unix)]
#[path = "common/oracle.rs"]
mod oracle;
#[cfg(unix)]
mod patchfix;
use pyn_testkit::{gitsrv, lfssrv};
#[cfg(unix)]
use pyn_testkit::{lockssrv, script};

mod account;
mod account_deletion;
mod activity;
mod admin;
mod agents;
mod approvals;
#[cfg(unix)]
mod behavior_comparator;
mod branches;
mod cleartext_warning;
mod cli_json;
mod closed_pipe;
mod colours;
mod commit_email;
mod commit_format_server;
mod commit_never_publishes;
mod commit_stage_flags;
// The git-home suite runs real git, shell scripts and Unix file modes, so it is Unix only.
#[cfg(unix)]
mod config_git_home;
#[cfg(unix)]
mod convert_histories;
#[cfg(unix)]
mod convert_home;
#[cfg(unix)]
mod convert_submodules;
#[cfg(unix)]
mod convert_to_pyn;
mod default_branch;
mod doctor;
mod e2e;
mod e2e_day_one;
mod e2e_second;
mod early_refusals;
// Driven by `/bin/sh` editor scripts.
#[cfg(unix)]
mod editor_setting;
mod exclusive_behind;
mod exclusive_refusals;
#[cfg(unix)]
mod file_for_folder;
mod filemodes;
mod folder_file;
mod freeze;
#[cfg(unix)]
mod git_abbrev;
#[cfg(unix)]
mod git_add_interactive;
#[cfg(unix)]
mod git_am;
#[cfg(unix)]
mod git_apply;
#[cfg(unix)]
mod git_apply_shapes;
#[cfg(unix)]
mod git_attributes;
#[cfg(unix)]
mod git_bare;
#[cfg(unix)]
mod git_beyond_link;
#[cfg(unix)]
mod git_bisect;
#[cfg(unix)]
mod git_blame;
#[cfg(unix)]
mod git_branch_flags;
#[cfg(unix)]
mod git_branch_track;
#[cfg(unix)]
mod git_bundle;
#[cfg(unix)]
mod git_check_attr;
#[cfg(unix)]
mod git_checkout_guess;
#[cfg(unix)]
mod git_cherry_pick;
#[cfg(unix)]
mod git_clean;
#[cfg(unix)]
mod git_clone;
#[cfg(unix)]
mod git_commit_flags;
#[cfg(unix)]
mod git_compat;
#[cfg(unix)]
mod git_config_flags;
#[cfg(unix)]
mod git_conflict_refine;
#[cfg(unix)]
mod git_detached;
#[cfg(unix)]
mod git_diff_attributes;
#[cfg(unix)]
mod git_diff_flags;
#[cfg(unix)]
mod git_diff_options;
#[cfg(unix)]
mod git_diff_unmerged_patch;
#[cfg(unix)]
mod git_exit_status;
#[cfg(unix)]
mod git_fetch;
#[cfg(unix)]
mod git_filters;
#[cfg(unix)]
mod git_fixtures_archives;
#[cfg(unix)]
mod git_format_patch;
#[cfg(unix)]
mod git_format_patch_binary;
#[cfg(unix)]
mod git_grep;
#[cfg(unix)]
mod git_home;
#[cfg(unix)]
mod git_home_server;
#[cfg(unix)]
mod git_hooks;
#[cfg(unix)]
mod git_init_git;
#[cfg(unix)]
mod git_lfs;
#[cfg(unix)]
mod git_lfs_client;
#[cfg(unix)]
mod git_lfs_commands;
#[cfg(unix)]
mod git_lfs_locks;
#[cfg(unix)]
mod git_lfs_remote;
#[cfg(unix)]
mod git_lfs_tus;
#[cfg(unix)]
mod git_local_remote;
#[cfg(unix)]
mod git_log;
#[cfg(unix)]
mod git_ls_remote;
#[cfg(unix)]
mod git_mailmap;
#[cfg(unix)]
mod git_merge_attributes;
#[cfg(unix)]
mod git_merge_diff;
#[cfg(unix)]
mod git_merge_flags;
#[cfg(unix)]
mod git_merge_renames;
#[cfg(unix)]
mod git_merge_squash;
#[cfg(unix)]
mod git_merge_stat;
#[cfg(unix)]
mod git_merge_strategies;
#[cfg(unix)]
mod git_partial;
#[cfg(unix)]
mod git_patch;
#[cfg(unix)]
mod git_pathspec;
#[cfg(unix)]
mod git_plumbing;
#[cfg(unix)]
mod git_pull;
#[cfg(unix)]
mod git_push;
#[cfg(unix)]
mod git_rebase;
#[cfg(unix)]
mod git_reflog;
#[cfg(unix)]
mod git_remote;
#[cfg(unix)]
mod git_remote_matrix;
#[cfg(unix)]
mod git_remote_query;
#[cfg(unix)]
mod git_renames;
#[cfg(unix)]
mod git_renormalize;
#[cfg(unix)]
mod git_replay_renames;
#[cfg(unix)]
mod git_replay_strategies;
#[cfg(unix)]
mod git_reset;
#[cfg(unix)]
mod git_restore_sides;
#[cfg(unix)]
mod git_revert;
#[cfg(unix)]
mod git_revision_forms;
#[cfg(unix)]
mod git_rm_mv;
#[cfg(unix)]
mod git_roundtrip;
#[cfg(unix)]
mod git_shallow;
#[cfg(unix)]
mod git_signing;
#[cfg(unix)]
mod git_sparse;
#[cfg(unix)]
mod git_sparse_replay;
#[cfg(unix)]
mod git_staging;
#[cfg(unix)]
mod git_stash;
#[cfg(unix)]
mod git_status_short;
#[cfg(unix)]
mod git_storage;
#[cfg(unix)]
mod git_submodule_lifecycle;
#[cfg(unix)]
mod git_submodules;
#[cfg(unix)]
mod git_tag_flags;
#[cfg(unix)]
mod git_unsafe_paths;
#[cfg(unix)]
mod git_verify_signatures;
#[cfg(unix)]
mod git_worktree;
#[cfg(unix)]
mod git_writes;
#[cfg(unix)]
mod git_writes_edges;
mod init_pyn;
mod keys;
#[cfg(target_os = "linux")]
mod killed_commands;
mod limits;
mod listings;
mod local_amend;
#[cfg(unix)]
mod local_blame;
mod local_branches;
mod local_commit;
mod local_content;
mod local_log;
mod local_merge_restore;
mod local_pick;
mod local_read;
mod lock_paths;
// Driven by `/bin/sh` editor scripts.
mod issues;
#[cfg(unix)]
mod local_rebase;
#[cfg(unix)]
mod local_reflog;
mod local_revert;
#[cfg(unix)]
mod local_stash;
mod local_store;
mod local_sync;
mod local_tags;
mod locks_watch;
mod log_subject_body;
mod merge;
mod migrate;
mod nested_local_state;
mod new_file_leftovers;
mod offline_exclusive;
mod orgs;
mod outsider_clone;
mod owner_locks;
mod packed_transfer;
mod paging_guard;
mod policy_lint;
mod profile;
mod pull_keeps_local_files;
mod pull_requests;
mod pyn_folder;
mod read_only_default;
mod repo_policy;
mod repos;
mod request_paths;
mod restored_database;
mod rm_mv_server;
mod s3_store;
mod server_commit_flags;
mod server_log_diff;
mod server_log_filters;
mod server_remote;
mod server_tags;
mod shared_without_numbers;
mod snapshots;
mod staging;
mod stale_edit_lock;
mod standalone;
mod starter_policy;
mod stash_leftovers;
mod status;
mod status_short;
mod switch_refusal_status;
mod taking_theirs;
mod teams;
mod tls;
mod tokens;
mod transfer;
mod two_copies;
mod two_factor;
mod unreachable_server;
mod unsafe_paths;
mod update_check;
mod update_older;
mod upload_parts;
mod userconfig;
mod verify;
mod watching;
mod webhooks;
mod work_trees;
mod work_trees_safety;
mod work_trees_server;
mod workspace;
mod workspace_state;
