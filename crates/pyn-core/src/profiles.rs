//! Public profiles and avatars: what a viewer may see of an account, and storing avatar bytes.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::io::AsyncReadExt;

use crate::access::{AccountRecord, Identity, OrgRole, Role};
use crate::access_service::AccessService;
use crate::clean_image::CleanImage;
use crate::deletion::Removal;
use crate::error::{PynError, Result};
use crate::object::ObjectStore;
use crate::object_space::{ObjectBackend, Space};
use crate::profile::{Avatar, OrgProfile, Profile, check_avatar};
use crate::repo::RepoRecord;
use crate::repositories::Repositories;
use crate::types::{AccountId, UserId};

/// An account's profile as one viewer may see it. Never carries an email address.
#[derive(Debug, Clone)]
pub struct PublicProfile {
    pub id: AccountId,
    pub user: UserId,
    pub created_at: DateTime<Utc>,
    pub profile: Profile,
    /// Whether the viewer is the account itself, who sees every field whatever its visibility.
    pub own: bool,
    /// The repositories the user owns that the viewer may see, each with the viewer's role.
    pub repositories: Vec<(RepoRecord, Option<Role>)>,
    /// How many repositories `starred` lists in all for the viewer.
    pub starred_count: u64,
    /// The organizations the user belongs to that the viewer belongs to as well, with the viewer's role.
    pub organizations: Vec<(AccountRecord, OrgRole)>,
}

/// The viewer is the account itself through a full-scope credential.
fn is_owner(viewer: Option<&Identity>, user: &UserId) -> bool {
    viewer.is_some_and(|v| v.is_full_scope() && v.user == *user)
}

pub struct Profiles<'a> {
    pub access: &'a AccessService,
    pub repos: &'a Repositories,
    pub objects: &'a Arc<dyn ObjectBackend>,
}

impl Profiles<'_> {
    /// The profile of the active user `user` for `viewer` (signed out when `None`). A missing user, an
    /// organization and a disabled or unapproved account are all `UserNotFound`.
    pub async fn public(&self, user: &str, viewer: Option<&Identity>) -> Result<PublicProfile> {
        let user = UserId::new(user);
        let account = self.access.active_user(&user).await?;
        let repositories = self.repos.visible_to(&account.user, viewer).await?;
        let mut organizations = Vec::new();
        if let Some(viewer) = viewer.filter(|v| v.is_full_scope()) {
            for (org, _) in self.access.orgs_of(&account.user).await? {
                if let Some(role) = self.access.org_role(&org.user, &viewer.user).await? {
                    organizations.push((org, role));
                }
            }
        }
        let own = is_owner(viewer, &account.user);
        let profile = self.access.profile_of(&account.user).await?;
        let starred_count = if own || profile.visibility.starred {
            self.repos
                .starred_count_visible_to(&account.user, viewer)
                .await?
        } else {
            0
        };
        Ok(PublicProfile {
            starred_count,
            profile: if own { profile } else { profile.public_view() },
            own,
            id: account.id,
            user: account.user,
            created_at: account.created_at,
            repositories,
            organizations,
        })
    }

    /// One page of the repositories `user` starred that `viewer` may see, newest first, with when, after the `before`
    /// cursor. A profile that hides its stars from the viewer lists none, like an account with none.
    pub async fn starred(
        &self,
        user: &str,
        viewer: Option<&Identity>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<crate::repositories::StarredPage> {
        let account = self.access.active_user(&UserId::new(user)).await?;
        let shown = is_owner(viewer, &account.user)
            || self
                .access
                .profile_of(&account.user)
                .await?
                .visibility
                .starred;
        if !shown {
            return Ok((Vec::new(), None));
        }
        self.repos
            .starred_visible_to(&account.user, viewer, before, limit)
            .await
    }

    /// Cleans the image, stores it under its SHA-256 in the actor's avatar space and makes it the actor's avatar.
    /// Replaced bytes are queued for removal.
    pub async fn set_avatar(&self, actor: &Identity, bytes: Vec<u8>) -> Result<Profile> {
        actor.require_account_grant(crate::access::needs::ACCOUNT_PROFILE_WRITE)?;
        let owner = self.access.account_id(&actor.user).await?;
        let kind = check_avatar(&bytes)?;
        // Counted before the decoding, which is the costly part.
        self.access.limit_avatar_changes(&actor.user).await?;
        let image = CleanImage::new(kind, bytes, "avatar").await?;
        let removal = Removal::Avatars(owner.clone());
        self.access.queue_removal(&removal).await?;
        let avatar = self.store_avatar(&owner, image.clone()).await?;
        let saved = self.access.update_avatar(actor, Some(avatar)).await;
        self.settle_upload(&owner, image, saved.is_ok()).await?;
        saved
    }

    pub async fn remove_avatar(&self, actor: &Identity) -> Result<Profile> {
        actor.require_account_grant(crate::access::needs::ACCOUNT_PROFILE_WRITE)?;
        let removal = Removal::Avatars(self.access.account_id(&actor.user).await?);
        self.access.limit_avatar_changes(&actor.user).await?;
        self.access.queue_removal(&removal).await?;
        let saved = self.access.update_avatar(actor, None).await?;
        self.access.queue_removal(&removal).await?;
        Ok(saved)
    }

    /// After an avatar upload: rewrites recorded bytes a collection may have taken, restarts the grace period of the
    /// replaced ones, and drops everything when the owner was deleted meanwhile.
    async fn settle_upload(&self, owner: &AccountId, image: CleanImage, saved: bool) -> Result<()> {
        if saved {
            self.store_avatar(owner, image).await?;
        }
        self.access
            .queue_removal(&Removal::Avatars(owner.clone()))
            .await?;
        self.access.drop_orphaned_avatars(owner).await
    }

    /// The active user's avatar and its bytes; `AvatarNotFound` when there is none or `viewer` may not see it.
    pub async fn avatar(&self, user: &str, viewer: Option<&Identity>) -> Result<(Avatar, Vec<u8>)> {
        let user = UserId::new(user);
        let account = self.access.active_user(&user).await?;
        let none = || PynError::AvatarNotFound(account.user.to_string());
        let profile = self.access.profile_of(&account.user).await?;
        let profile = if is_owner(viewer, &account.user) {
            profile
        } else {
            profile.public_view()
        };
        let avatar = profile.avatar.ok_or_else(none)?;
        let bytes = self
            .avatar_bytes(&account.id, &avatar)
            .await?
            .ok_or_else(none)?;
        Ok((avatar, bytes))
    }

    fn avatar_store(&self, owner: &AccountId) -> Arc<dyn ObjectStore> {
        self.objects.store(&Space::Avatars(owner.clone()))
    }

    async fn avatar_bytes(&self, owner: &AccountId, avatar: &Avatar) -> Result<Option<Vec<u8>>> {
        image_bytes(self.avatar_store(owner).as_ref(), avatar).await
    }

    async fn store_avatar(&self, owner: &AccountId, image: CleanImage) -> Result<Avatar> {
        store_image(self.avatar_store(owner).as_ref(), image).await
    }

    /// The organization's description and avatar record.
    pub async fn org_profile(&self, org: &str) -> Result<OrgProfile> {
        self.access.org_profile_of(&UserId::new(org)).await
    }

    /// Cleans and stores the image and makes it the organization's avatar; owners only.
    pub async fn set_org_avatar(
        &self,
        actor: &Identity,
        org: &str,
        bytes: Vec<u8>,
    ) -> Result<OrgProfile> {
        let org = UserId::new(org);
        self.access.require_org_edit(actor, &org).await?;
        let owner = self.access.account_id(&org).await?;
        let kind = check_avatar(&bytes)?;
        self.access.limit_org_avatar_changes(&org).await?;
        let image = CleanImage::new(kind, bytes, "avatar").await?;
        let removal = Removal::Avatars(owner.clone());
        self.access.queue_removal(&removal).await?;
        let avatar = self.store_avatar(&owner, image.clone()).await?;
        let saved = self
            .access
            .update_org_avatar(actor, &org, Some(avatar))
            .await;
        self.settle_upload(&owner, image, saved.is_ok()).await?;
        saved
    }

    pub async fn remove_org_avatar(&self, actor: &Identity, org: &str) -> Result<OrgProfile> {
        let org = UserId::new(org);
        self.access.require_org_edit(actor, &org).await?;
        let removal = Removal::Avatars(self.access.account_id(&org).await?);
        self.access.limit_org_avatar_changes(&org).await?;
        self.access.queue_removal(&removal).await?;
        let saved = self.access.update_org_avatar(actor, &org, None).await?;
        self.access.queue_removal(&removal).await?;
        Ok(saved)
    }

    /// The organization's avatar and its bytes; `AvatarNotFound` when there is none.
    pub async fn org_avatar(&self, org: &str) -> Result<(Avatar, Vec<u8>)> {
        let org = UserId::new(org);
        let none = || PynError::AvatarNotFound(org.to_string());
        let avatar = self
            .access
            .org_profile_of(&org)
            .await?
            .avatar
            .ok_or_else(none)?;
        let owner = self.access.account_id(&org).await?;
        let bytes = self.avatar_bytes(&owner, &avatar).await?.ok_or_else(none)?;
        Ok((avatar, bytes))
    }
}

/// Reads a stored image's bytes; `None` when the object store no longer has them.
pub(crate) async fn image_bytes(
    objects: &dyn ObjectStore,
    image: &Avatar,
) -> Result<Option<Vec<u8>>> {
    let Some(read) = objects.read(&image.content, None).await? else {
        return Ok(None);
    };
    let cap = image.size.min(crate::profile::MAX_AVATAR_BYTES + 1);
    let mut bytes = Vec::with_capacity(usize::try_from(cap).unwrap_or(0));
    read.reader
        .take(crate::profile::MAX_AVATAR_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| PynError::Storage(e.to_string()))?;
    Ok(Some(bytes))
}

/// Stores a cleaned image under its SHA-256.
pub(crate) async fn store_image(objects: &dyn ObjectStore, image: CleanImage) -> Result<Avatar> {
    let size = image.bytes.len() as u64;
    Ok(Avatar {
        content: objects.put_chunk(image.bytes).await?,
        kind: image.kind,
        size,
    })
}
