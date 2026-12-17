//! Account self-service: email addresses and username changes (#982, decisions #983 and #986).

use chrono::{DateTime, Utc};

use crate::types::{AccountId, RepoId, UserId};

/// One address an account holds; the primary is the one the server uses for the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountEmail {
    /// Lowercase.
    pub address: String,
    pub verified_at: Option<DateTime<Utc>>,
    pub primary: bool,
    pub added_at: DateTime<Utc>,
}

/// The outcome of adding an address to an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailAdd {
    Added,
    /// Another account holds or has pending the address; the caller must not say which.
    Taken,
    /// The account already holds it.
    Own,
}

/// The outcome of removing an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailRemove {
    Removed,
    NotFound,
    /// It is the only verified address and the server requires one.
    LastVerified,
}

/// The outcome of choosing a primary address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryChange {
    Changed,
    NotFound,
    Unverified,
}

/// The account's stable id and the verified address it chose for its commits; `None` keeps its email private.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitEmailChoice {
    pub account: AccountId,
    pub chosen: Option<String>,
}

/// The outcome of choosing the commit email.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitEmailChange {
    Changed,
    NotFound,
    Unverified,
}

/// The domain of private commit addresses: `users.noreply.<host>` of the public URL, or `users.noreply.pyn.invalid`
/// when its host is an IP address or missing.
pub fn noreply_domain(public_url: &str) -> String {
    let rest = public_url.split_once("://").map_or(public_url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host_port.starts_with('[') {
        ""
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let usable = !host.is_empty()
        && host.parse::<std::net::IpAddr>().is_err()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    format!(
        "users.noreply.{}",
        if usable { host.as_str() } else { "pyn.invalid" }
    )
}

/// The account's private commit address, `<id>+<name>@<noreply domain>`.
pub fn private_commit_address(account: &AccountId, user: &UserId, public_url: &str) -> String {
    format!("{account}+{user}@{}", noreply_domain(public_url))
}

/// The outcome of renaming an account in the access store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameOutcome {
    Renamed {
        account: AccountId,
        /// The repositories the store moved with the account; empty when the registry holds them apart.
        repositories: Vec<RepoId>,
        /// The store also moved the owner rows (repositories, redirects, locks), so the registry has nothing to rename.
        owner_rows_moved: bool,
    },
    /// An account or organization already holds the new name.
    NameTaken,
    NoAccount,
}

/// One name an account held, and the span it held it for; how history resolves an author to the current name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameSpan {
    pub account: AccountId,
    pub name: UserId,
    pub held_from: DateTime<Utc>,
    pub held_until: DateTime<Utc>,
    /// The name the account took when this span ended.
    pub next: UserId,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_noreply_domain_is_the_public_hosts_or_the_invalid_fallback() {
        for (url, domain) in [
            ("https://git.example.com", "users.noreply.git.example.com"),
            (
                "https://Git.Example.com:8443/pyn/",
                "users.noreply.git.example.com",
            ),
            ("http://user@localhost:5173", "users.noreply.localhost"),
            ("http://127.0.0.1:7878", "users.noreply.pyn.invalid"),
            ("http://[::1]:7878", "users.noreply.pyn.invalid"),
            ("", "users.noreply.pyn.invalid"),
        ] {
            assert_eq!(noreply_domain(url), domain, "{url}");
        }
        assert_eq!(
            private_commit_address(
                &AccountId::new("u1a2b"),
                &UserId::new("alice"),
                "https://pyn.example.org"
            ),
            "u1a2b+alice@users.noreply.pyn.example.org"
        );
    }
}
