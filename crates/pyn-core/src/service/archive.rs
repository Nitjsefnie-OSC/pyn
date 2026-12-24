//! The files of a branch, tag or commit for an archive: measured against limits first, then read page by page.

use pyn_object::ObjectId;

use super::RepoService;
use crate::error::{PynError, Result};
use crate::object::ObjectRead;
use crate::read_at::ReadAt;
use crate::types::{HeadFile, RepoPath};

/// Files read per page while measuring or listing an archive.
pub const ARCHIVE_PAGE: usize = 1_000;
pub const DEFAULT_ARCHIVE_MAX_FILES: u64 = 100_000;
pub const DEFAULT_ARCHIVE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The most files and content bytes one archive may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    pub max_files: u64,
    pub max_bytes: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_ARCHIVE_MAX_FILES,
            max_bytes: DEFAULT_ARCHIVE_MAX_BYTES,
        }
    }
}

/// What an archive of a read target holds, before compression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArchiveSize {
    pub files: u64,
    pub bytes: u64,
}

impl RepoService {
    /// The files and content bytes `at` holds; `ArchiveTooLarge` as soon as either passes its limit.
    pub async fn archive_size(&self, at: &ReadAt, limits: ArchiveLimits) -> Result<ArchiveSize> {
        let mut size = ArchiveSize::default();
        let Some(tip) = at.commit else {
            return Ok(size);
        };
        let files = self.meta.head_counts(&self.repo, &tip).await?.files;
        if files > limits.max_files {
            return Err(too_many_files(files, limits));
        }
        let mut after = None;
        loop {
            let page = self
                .tree_files(&tip, None, after.as_ref(), ARCHIVE_PAGE)
                .await?;
            let Some(last) = page.last() else { break };
            after = Some(last.path.clone());
            size.files += page.len() as u64;
            if size.files > limits.max_files {
                return Err(too_many_files(size.files, limits));
            }
            let ids: Vec<ObjectId> = page.iter().map(|r| r.content).collect();
            let recorded = self.meta.content_sizes(&self.repo, &ids).await?;
            for rev in &page {
                let len = match recorded.get(&rev.content) {
                    Some(len) => *len,
                    None => self
                        .objects
                        .size(&rev.content)
                        .await?
                        .ok_or_else(|| PynError::ObjectMissing(rev.content.to_string()))?,
                };
                size.bytes = size.bytes.saturating_add(len);
            }
            if size.bytes > limits.max_bytes {
                return Err(PynError::ArchiveTooLarge(format!(
                    "the files hold more than the {} byte limit",
                    limits.max_bytes
                )));
            }
        }
        Ok(size)
    }

    /// Up to `limit` files of `at` sorting after `after`, by path, each checked against its hash.
    pub async fn archive_page(
        &self,
        at: &ReadAt,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<HeadFile>> {
        self.heads_page(at.commit.as_ref(), None, after, limit.max(1))
            .await
    }

    /// The content of a file `archive_page` returned, streamed from the object store.
    pub async fn archive_read(&self, file: &HeadFile) -> Result<ObjectRead> {
        self.objects
            .read(&file.content, None)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(file.content.to_string()))
    }
}

fn too_many_files(files: u64, limits: ArchiveLimits) -> PynError {
    PynError::ArchiveTooLarge(format!(
        "{files} files is more than the {} file limit",
        limits.max_files
    ))
}
