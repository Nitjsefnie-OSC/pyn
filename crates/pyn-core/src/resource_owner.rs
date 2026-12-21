//! Resource owners: named groups of owners that share one storage budget. An owner in no group is its own.

use chrono::{DateTime, Utc};

use crate::error::{PynError, Result};

/// The longest resource owner name.
pub const MAX_RESOURCE_OWNER_NAME: usize = 64;

/// A group of owners (users and organizations) whose stored bytes are counted together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceOwner {
    /// Stable across renames.
    pub id: String,
    /// Lowercase, unique.
    pub name: String,
    /// Bytes the members may use together; `None` is unlimited.
    pub storage_bytes: Option<u64>,
    pub created_at: DateTime<Utc>,
}

/// What moving an owner into a resource owner did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceOwnerMove {
    /// The group the owner left, if it was in one.
    Moved(Option<ResourceOwner>),
    NoResourceOwner,
}

/// What deleting a resource owner did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceOwnerDelete {
    Deleted,
    NotFound,
    /// Members still belong to it; nothing changed.
    NotEmpty,
}

/// Lowercases `name` and checks it: 2 to 64 letters, digits, `-` or `_`, starting with a letter or digit.
pub fn validate_resource_owner_name(name: &str) -> Result<String> {
    let name = name.trim().to_lowercase();
    let ok = (2..=MAX_RESOURCE_OWNER_NAME).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(name)
    } else {
        Err(PynError::InvalidRequest(format!(
            "a resource owner name is 2 to {MAX_RESOURCE_OWNER_NAME} letters, digits, '-' or '_', starting with a letter or digit"
        )))
    }
}
