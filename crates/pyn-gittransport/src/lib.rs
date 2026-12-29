//! The connections `pyn` makes to a git remote, with no git program involved: the system `ssh` client, smart HTTP,
//! git's credential flow, and the glue that moves objects between a repository and a remote.
//! Only `ssh` and the credential helpers a user's own configuration names are ever run.

mod connect;
pub mod credential;
mod env;
mod error;
pub mod exchange;
mod http;
pub mod lfs;
pub mod lfs_locks;
pub mod lfs_ssh;
mod local;
pub mod operation;
mod plaintext;
pub mod promisor;
mod ssh;
mod url;

pub use connect::{Connection, Connector, user_config};
pub use env::Env;
pub use error::{Error, Result};
pub use http::{HttpTransport, USER_AGENT};
pub use local::LocalTransport;
pub use ssh::{SshTransport, Variant, remote_command};
pub use url::{RemoteUrl, SshUrl, redact_text, rewrite, scoped_value};
