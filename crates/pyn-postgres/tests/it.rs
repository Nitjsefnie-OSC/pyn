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

mod access;
mod account_deletion;
mod agents;
mod audit;
mod bootstrap;
mod commit_index;
mod contract;
mod database_time;
mod default_branch;
mod deleted_repository;
mod fork_source;
mod history_listing;
mod import_lock;
mod large_push;
mod lock_order;
mod memory_bound;
mod newer_values;
mod object_record;
mod org_audit;
mod owner_keys;
mod pool;
mod ratelimit;
mod repo_keys;
mod repo_numbers;
mod repository_delete;
mod resource_owner_moves;
mod scratch;
mod starter_policy;
mod tls;
mod webhook;
mod webhook_admin;
mod webhook_outbox;
