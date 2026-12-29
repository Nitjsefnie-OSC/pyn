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

#[path = "common/cred.rs"]
mod cred;
#[path = "common/failing_webhooks.rs"]
mod failing_webhooks;
#[path = "common/logs.rs"]
mod logs;
#[path = "common/stock_git.rs"]
mod stock_git;

mod access_mode;
mod access_mode_log;
mod access_session_audit;
mod access_sessions;
mod account_deletion;
mod activity;
mod admin_listings;
mod agents;
mod announcements;
mod api;
mod archive;
mod backup_objects;
mod bootstrap;
mod cert_check;
mod check_config;
mod credential_kinds;
mod dev_auth;
mod dev_clock;
mod enforcement;
mod fine_grained_tokens;
mod forks;
mod freeze;
mod hardening;
mod history_cost;
mod host_admin;
mod invite_scope;
mod invocation;
mod issues;
mod lfs_anonymous;
mod lfs_locks;
mod lfs_objects;
mod lfs_tus;
mod limit_events;
mod limits;
mod lock_events;
mod lock_stream;
mod mailer;
mod me_scope;
mod metrics;
mod migrate_objects;
mod oidc;
mod openapi;
mod org_webhooks;
mod orgs;
mod outbox_events;
mod outsiders;
mod owner_locks;
mod passkeys;
mod password_change_required;
mod profiles;
mod push;
mod reach;
mod readyz;
mod rejections;
mod repo_about;
mod repo_icon;
mod repo_restriction;
mod repo_storage_cap;
mod repo_webhooks;
mod revoke_all;
mod role_scope;
mod s3_store;
mod self_service;
mod server_invitations;
mod service_credentials;
mod setup;
mod shutdown;
mod signed_commits;
mod signup;
mod stable_ids;
mod stars;
mod structured_logs;
mod tags;
mod teams;
mod tls;
mod tls_listener;
mod two_copies;
mod two_factor;
mod two_factor_required;
mod update_check;
mod uploads;
mod verify;
mod watching;
mod webhook_delivery;
mod webhook_e2e;
mod webhook_event_types;
mod webhooks;
