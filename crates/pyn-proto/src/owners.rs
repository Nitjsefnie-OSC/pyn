//! What an owner name belongs to.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::OwnerKind;

/// A user or an organization, by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicOwner {
    /// The canonical name.
    pub name: String,
    pub kind: OwnerKind,
}
