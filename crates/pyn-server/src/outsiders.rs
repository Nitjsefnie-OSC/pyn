//! What a caller with no role in a public repository (`Principal::outsider`) is not shown: who holds a lock and since
//! when, and who did what. Every response carrying a lock holder or an actor passes through here; the fields are left
//! out, never blanked.

use pyn_proto as api;

pub(crate) trait Hide {
    fn hide_people(&mut self);
}

impl Hide for api::Lock {
    fn hide_people(&mut self) {
        self.owner = None;
        self.identity = None;
        self.acquired_at = None;
        self.expires_at = None;
        self.unmerged_changes.clear();
        self.yours = None;
        self.agent = None;
    }
}

impl Hide for api::ActivityEntry {
    fn hide_people(&mut self) {
        self.actor = None;
        self.actor_current = None;
        self.actor_public = None;
    }
}

impl Hide for api::RecentActivity {
    fn hide_people(&mut self) {
        self.actor = None;
        self.actor_current = None;
        self.actor_public = None;
        self.acting_admin = None;
        // A forced unlock's detail names the holder and carries a free-text reason.
        if self.action == pyn_core::AuditAction::ForceUnlock.to_string() {
            self.detail = "lock removed".to_string();
        }
    }
}

impl Hide for api::Event {
    fn hide_people(&mut self) {
        // The ids join an event to one person's other work.
        self.request_id = None;
        self.operation_id = None;
        match &mut self.data {
            api::EventData::LockAcquired(d) => {
                d.holder = None;
                d.acting_admin = None;
            }
            api::EventData::LockReleased(d) => {
                d.holder = None;
                d.acting_admin = None;
            }
            api::EventData::LockExpiring(d) => d.holder = None,
            api::EventData::LockExpired(d) => d.holder = None,
            api::EventData::LockForced(d) => {
                d.holder = None;
                d.actor = None;
                d.acting_admin = None;
                d.reason = None;
            }
            // Only lock events reach an outsider; each variant is listed so a new one has to be placed.
            api::EventData::AccountCreated(_)
            | api::EventData::AccountApproved(_)
            | api::EventData::AccountDisabled(_)
            | api::EventData::AccountEnabled(_)
            | api::EventData::AccountDeletionScheduled(_)
            | api::EventData::AccountDeletionRestored(_)
            | api::EventData::AccountDeleted(_)
            | api::EventData::AccountRenamed(_)
            | api::EventData::OrganizationCreated(_)
            | api::EventData::OrganizationDeleted(_)
            | api::EventData::RepositoryCreated(_)
            | api::EventData::RepositoryRenamed(_)
            | api::EventData::RepositoryDeleted(_)
            | api::EventData::RepositoryStorageCapChanged(_)
            | api::EventData::RevisionCreated(_)
            | api::EventData::PolicyChanged(_)
            | api::EventData::MemberChanged(_)
            | api::EventData::BranchCreated(_)
            | api::EventData::BranchDeleted(_)
            | api::EventData::BranchRenamed(_)
            | api::EventData::PullOpened(_)
            | api::EventData::PullClosed(_)
            | api::EventData::PullReopened(_)
            | api::EventData::PullMerged(_)
            | api::EventData::PullReviewed(_)
            | api::EventData::Ping(_)
            | api::EventData::OwnerLimitsChanged(_)
            | api::EventData::OwnerFrozen(_)
            | api::EventData::OwnerUnfrozen(_)
            | api::EventData::OwnerLimitReached(_)
            | api::EventData::Other { .. } => {}
        }
    }
}
