//! Repository icons: an image per repository, cleaned, stored and served like an account avatar.

use super::*;
use crate::clean_image::CleanImage;
use crate::profile::{Avatar, check_image};
use crate::profiles::{image_bytes, store_image};

impl Repositories {
    /// Stores the image and makes it the repository's icon, or removes the icon when `bytes` is `None`. Who may do it
    /// is who may edit the repository; the change is a `repo_updated` audit event naming `icon`.
    pub async fn set_icon(
        &self,
        actor: &Identity,
        record: &RepoRecord,
        bytes: Option<Vec<u8>>,
    ) -> Result<RepoRecord> {
        self.require_owner_admin(actor, record).await?;
        record.ensure_writable()?;
        self.access.ensure_owner_writable(&record.owner).await?;
        let icon = match bytes {
            Some(bytes) => {
                let kind = check_image(&bytes, "icon")?;
                self.access.limit_icon_changes(&record.id).await?;
                let image = CleanImage::new(kind, bytes, "icon").await?;
                let store = self.content_store(record).await?;
                Some(store_image(store.as_ref(), image).await?)
            }
            None if record.about.icon.is_none() => return Ok(record.clone()),
            None => {
                self.access.limit_icon_changes(&record.id).await?;
                None
            }
        };
        let update = RepoUpdate {
            icon: Some(icon),
            ..RepoUpdate::default()
        };
        self.update(actor, record, update).await
    }

    /// The repository's icon and its bytes; `IconNotFound` when it has none. Reading the record is the access check.
    pub async fn icon(&self, record: &RepoRecord) -> Result<(Avatar, Vec<u8>)> {
        let none = || PynError::IconNotFound(record.address());
        let icon = record.about.icon.clone().ok_or_else(none)?;
        let store = self.content_store(record).await?;
        let bytes = image_bytes(store.as_ref(), &icon).await?.ok_or_else(none)?;
        Ok((icon, bytes))
    }
}
