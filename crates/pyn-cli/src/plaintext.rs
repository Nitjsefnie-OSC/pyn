//! The opt-out for a pyn server reached over plain `http` on another machine.

use std::fmt;

use anyhow::{Result, bail};

use crate::credentials::is_cleartext_remote;
use crate::userconfig;
use crate::workspace::{Settings, Workspace};

pub const VARIABLE: &str = "PYN_ALLOW_PLAINTEXT";
/// The `--json` error code of a refusal.
pub const CODE: &str = "plaintext_refused";

#[derive(Debug, Clone)]
pub struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is http:// to another machine, which sends passwords, tokens and content unencrypted; use an \
             https:// address, or allow it with {VARIABLE}=true or `pyn config set --global allow_plaintext true`",
            self.0
        )
    }
}

impl std::error::Error for Refused {}

/// `PYN_ALLOW_PLAINTEXT`, else the workspace's `allow_plaintext` for `server` once approved, else the user's.
pub fn allowed(server: &str) -> Result<bool> {
    match std::env::var(VARIABLE).as_deref() {
        Ok("true") => return Ok(true),
        Ok("false") => return Ok(false),
        Ok("") | Err(std::env::VarError::NotPresent) => {}
        _ => bail!("{VARIABLE} must be true or false"),
    }
    let mine = match std::env::current_dir()
        .ok()
        .and_then(|cwd| Workspace::discover(&cwd))
    {
        Some(ws) => ws.held().plaintext(server)?,
        None => None,
    };
    if let Some(value) = mine {
        return Ok(value);
    }
    let yours = Settings::load(&userconfig::path()?).unwrap_or_default();
    Ok(yours.allow_plaintext.as_deref() == Some("true"))
}

/// The refusal for `server`, when it is remote plain `http` and nothing allows it.
pub fn refusal(server: &str) -> Result<Option<Refused>> {
    Ok((is_cleartext_remote(server) && !allowed(server)?).then(|| Refused(server.to_string())))
}
