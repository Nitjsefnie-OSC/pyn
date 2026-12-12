//! Recent repository activity: the repository audit events a reader may see and pull request changes, grouped into kinds.

use std::fmt;
use std::str::FromStr;

use crate::audit::{AuditAction, AuditEvent};
use crate::error::{PynError, Result};
use crate::pull::PullActivity;
use crate::repo::RepoRecord;
use crate::types::UserId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivityKind {
    Push,
    Branch,
    Tag,
    Lock,
    Access,
    Pull,
}

impl ActivityKind {
    pub const ALL: [ActivityKind; 6] = [
        Self::Push,
        Self::Branch,
        Self::Tag,
        Self::Lock,
        Self::Access,
        Self::Pull,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Branch => "branch",
            Self::Tag => "tag",
            Self::Lock => "lock",
            Self::Access => "access",
            Self::Pull => "pull",
        }
    }

    /// The audit actions of the kind; none for `Pull`, which is read from the pull requests themselves.
    pub fn actions(self) -> &'static [AuditAction] {
        use AuditAction::*;
        match self {
            Self::Push => &[Checkin, Delete, Restore],
            Self::Branch => &[BranchCreated, BranchDeleted, BranchRenamed, BranchMerged],
            Self::Tag => &[TagCreated, TagDeleted],
            Self::Lock => &[Checkout, Release, ForceUnlock],
            Self::Access => &[
                MemberAdded,
                MemberRemoved,
                RoleChanged,
                RolePermissionsChanged,
                TeamAccessSet,
                TeamAccessRemoved,
                BaseRoleChanged,
            ],
            Self::Pull => &[],
        }
    }

    /// The kind an action belongs to; `None` for an action the activity feed leaves out.
    pub fn of(action: AuditAction) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|k| k.actions().contains(&action))
    }
}

impl fmt::Display for ActivityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ActivityKind {
    type Err = PynError;
    fn from_str(s: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| {
                let names: Vec<_> = Self::ALL.iter().map(|k| k.as_str()).collect();
                PynError::InvalidRequest(format!(
                    "unknown activity kind {s:?}; use {}",
                    names.join(", ")
                ))
            })
    }
}

/// Which activity to list: newest first, older than `before`, at most `limit`.
#[derive(Debug, Clone, Default)]
pub struct ActivityQuery {
    pub owner: Option<UserId>,
    /// A repository name; needs `owner`.
    pub name: Option<String>,
    pub kind: Option<ActivityKind>,
    pub before: Option<i64>,
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub enum ActivityEvent {
    Audit(AuditEvent),
    Pull(PullActivity),
}

impl ActivityEvent {
    /// Unique across both, and what `ActivityQuery::before` takes.
    pub fn id(&self) -> i64 {
        match self {
            Self::Audit(e) => e.id,
            Self::Pull(p) => p.id,
        }
    }
}

/// One event, with the repository it happened in as that repository is now.
#[derive(Debug, Clone)]
pub struct Activity {
    pub repo: RepoRecord,
    pub kind: ActivityKind,
    pub event: ActivityEvent,
    /// The caller reads the repository only because it is public, so the actor is not theirs to see.
    pub outsider: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_round_trips_and_no_action_is_in_two_kinds() {
        for kind in ActivityKind::ALL {
            assert_eq!(kind.as_str().parse::<ActivityKind>().unwrap(), kind);
            for action in kind.actions() {
                assert_eq!(ActivityKind::of(*action), Some(kind));
            }
        }
        assert_eq!(ActivityKind::of(AuditAction::TokenCreated), None);
        assert!("pushes".parse::<ActivityKind>().is_err());
    }
}
