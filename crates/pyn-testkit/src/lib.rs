//! Test helpers shared by the workspace's tests (docs/ci.md). Only ever a dev-dependency: it spawns git and binds
//! ports, which no shipped crate may do.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    reason = "test support crate, never in a runtime build"
)]

pub mod front;
pub mod fs;
pub mod gitsrv;
pub mod lfssrv;
pub mod lockssrv;
pub mod logs;
#[cfg(unix)]
pub mod script;
pub mod server;
pub mod tls;
