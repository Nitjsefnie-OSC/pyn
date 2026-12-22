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

mod access_memory;
mod access_service;
mod account_deletion;
mod account_deletion_memory;
mod accounts;
mod agents_memory;
mod audit_memory;
mod bootstrap;
mod chunking;
mod commit_signatures;
mod default_branch;
mod deleted_content;
mod deleted_repository;
mod external_sign_in;
mod fork_source;
mod freeze;
mod hardening;
mod integrity;
mod invite_scope;
mod known_devices;
mod limit_events;
mod limits;
mod locks;
mod object_layout;
mod object_store_memory;
mod objects;
mod org_invitations;
mod organizations;
mod owner_locks;
mod passkeys;
mod password_reset;
mod path_events_memory;
mod policy;
mod profiles;
mod ratelimit_memory;
mod repo_storage;
mod repo_storage_cap;
mod repositories;
mod self_service;
mod server_invitations;
mod service_credentials;
mod sessions;
mod setup;
mod signature_vectors;
mod signup;
mod ssh_keys;
mod starter_policy;
mod teams;
mod two_factor;
mod two_factor_required;
mod webhook_admin;
mod webhook_memory;
mod webhook_outbox;
mod welcome;
