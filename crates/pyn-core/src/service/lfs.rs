//! Objects served through the Git LFS API: uploaded with a declared sha256 oid, recorded per repository, kept in the
//! object store under their blob id.

use std::ops::Range;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, ReadBuf};

use super::RepoService;
use crate::error::{PynError, Result};
use crate::limits::StorageCap;
use crate::object::{Keying, ObjectReader};
use crate::sync::Locked;
use crate::types::{LfsObject, UserId};

/// A valid LFS oid: 64 lowercase hex digits.
pub fn is_lfs_oid(oid: &str) -> bool {
    oid.len() == 64 && oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Git LFS pointer files are shorter than this.
pub(crate) const LFS_POINTER_MAX_BYTES: u64 = 1024;

/// The oid a Git LFS pointer file names, when `bytes` is one.
pub(crate) fn lfs_pointer_oid(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    if !lines
        .next()?
        .starts_with("version https://git-lfs.github.com/spec/")
    {
        return None;
    }
    lines
        .find_map(|l| l.strip_prefix("oid sha256:"))
        .filter(|oid| is_lfs_oid(oid))
}

type Mismatch = Arc<Mutex<Option<String>>>;

/// Hashes what passes through and fails the read at the end of a body of `size` bytes whose sha256 is not `oid`.
struct Verifying {
    inner: ObjectReader,
    hasher: Option<Sha256>,
    read: u64,
    size: u64,
    oid: String,
    mismatch: Mismatch,
}

impl AsyncRead for Verifying {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        std::task::ready!(self.inner.as_mut().poll_read(cx, buf))?;
        let fresh = buf.filled().get(before..).unwrap_or_default();
        if !fresh.is_empty() {
            self.read += fresh.len() as u64;
            if let Some(h) = self.hasher.as_mut() {
                h.update(fresh);
            }
            return Poll::Ready(Ok(()));
        }
        if self.read == self.size
            && let Some(h) = self.hasher.take()
        {
            let actual = hex::encode(h.finalize());
            if actual != self.oid {
                *self.mismatch.locked() = Some(actual);
                return Poll::Ready(Err(std::io::Error::other("content digest mismatch")));
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl RepoService {
    /// The LFS object recorded under `oid`, if any.
    pub async fn lfs_object(&self, oid: &str) -> Result<Option<LfsObject>> {
        self.meta.lfs_object(&self.repo, oid).await
    }

    /// Whether `size` more bytes may be uploaded: the owner is not frozen and neither the owner's nor the
    /// repository's storage cap would pass, counting revisions, LFS objects and the bytes of open resumable uploads. An early check; the record is atomic.
    pub async fn lfs_admit(&self, size: u64) -> Result<()> {
        self.admit_upload(size, false).await
    }

    /// `lfs_admit`; with `after_failures` a cap applies only where failed uploads left bytes, so an upload that
    /// the commit would still check is refused early only once failed bytes are what holds the space.
    pub(super) async fn admit_upload(&self, size: u64, after_failures: bool) -> Result<()> {
        self.ensure_writable().await?;
        let Some(cap) = self.storage_cap().await? else {
            return Ok(());
        };
        if after_failures && !self.any_failed_bytes(&cap).await? {
            return Ok(());
        }
        if let Some(limit) = cap.repo_max_bytes {
            let used = self.meta.repo_usage(&self.repo).await?;
            let failed = used.failed_bytes;
            let used = used.stored_bytes
                + used.lfs_bytes
                + used.failed_bytes
                + self.meta.tus_held_bytes(&self.repo).await?;
            if used.saturating_add(size) > limit && (failed > 0 || !after_failures) {
                return Err(PynError::RepoStorageLimitReached {
                    repository: cap.repository,
                    limit,
                    used,
                });
            }
        }
        if let Some(limit) = cap.max_bytes {
            let used = self.meta.owner_usage(&cap.owner).await?;
            let failed = used.failed_bytes;
            let used = used.stored_bytes
                + used.lfs_bytes
                + used.failed_bytes
                + self.meta.tus_held_bytes_by_owner(&cap.owner).await?;
            if used.saturating_add(size) > limit && (failed > 0 || !after_failures) {
                return Err(PynError::StorageLimitReached {
                    owner: cap.owner.to_string(),
                    limit,
                    used,
                });
            }
        }
        if let Some(group) = &cap.group {
            let (mut used, mut failed) = (0u64, 0u64);
            for member in &group.owners {
                let usage = self.meta.owner_usage(member).await?;
                failed = failed.saturating_add(usage.failed_bytes);
                used = used
                    .saturating_add(usage.stored_bytes)
                    .saturating_add(usage.lfs_bytes)
                    .saturating_add(usage.failed_bytes)
                    .saturating_add(self.meta.tus_held_bytes_by_owner(member).await?);
            }
            if used.saturating_add(size) > group.max_bytes && (failed > 0 || !after_failures) {
                return Err(group.refusal(used));
            }
        }
        Ok(())
    }

    /// Whether failed uploads hold bytes in any scope `cap` covers.
    async fn any_failed_bytes(&self, cap: &StorageCap) -> Result<bool> {
        if self.meta.repo_failed_bytes(&self.repo).await? > 0
            || self.meta.owner_failed_bytes(&cap.owner).await? > 0
        {
            return Ok(true);
        }
        if let Some(group) = &cap.group {
            for member in &group.owners {
                if self.meta.owner_failed_bytes(member).await? > 0 {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Stores `size` bytes from `reader` as the object `oid`, which must be their sha256; a body that is shorter,
    /// longer or hashes otherwise is refused and no object is recorded (its chunks stay for GC). An oid the repository has already is left alone (`false`).
    pub async fn lfs_upload(
        &self,
        by: &UserId,
        oid: &str,
        reader: ObjectReader,
        size: u64,
        max: Option<u64>,
    ) -> Result<(LfsObject, bool)> {
        let (reader, read) = super::uploads::Counted::wrap(reader);
        let result = self.lfs_store(by, oid, reader, size, max, &read).await;
        if result.is_err() {
            self.note_failed_upload(read.load(std::sync::atomic::Ordering::Relaxed))
                .await;
        }
        result
    }

    /// `lfs_upload` without recording the bytes of a failure; `read` is zeroed once the store reports that it
    /// created nothing, so only newly created bytes count as failed.
    pub(super) async fn lfs_store(
        &self,
        by: &UserId,
        oid: &str,
        reader: ObjectReader,
        size: u64,
        max: Option<u64>,
        read: &std::sync::atomic::AtomicU64,
    ) -> Result<(LfsObject, bool)> {
        if !is_lfs_oid(oid) {
            return Err(PynError::InvalidRequest(format!("{oid:?} is not an oid")));
        }
        if let Some(have) = self.lfs_object(oid).await? {
            self.ensure_writable().await?;
            if have.size != size {
                return Err(PynError::LengthMismatch {
                    declared: size,
                    actual: have.size,
                });
            }
            return Ok((have, false));
        }
        self.lfs_admit(size).await?;
        let mismatch = Mismatch::default();
        let reader = Verifying {
            inner: reader,
            hasher: Some(Sha256::new()),
            read: 0,
            size,
            oid: oid.to_string(),
            mismatch: mismatch.clone(),
        };
        let stored = self
            .lfs
            .put_stream_tracked(Box::pin(reader), Keying::Blob { len: size }, max)
            .await;
        let stored = match stored {
            Ok(stored) => stored,
            Err(e) => {
                let actual = mismatch.locked().take();
                return Err(match actual {
                    Some(actual) => PynError::DigestMismatch {
                        expected: oid.to_string(),
                        actual,
                    },
                    None => e,
                });
            }
        };
        if stored.created.is_empty() {
            read.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        let object = stored.id;
        let have = self.lfs_stored_size(&object).await?;
        if have > size {
            return Err(PynError::LengthMismatch {
                declared: size,
                actual: have,
            });
        }
        let record = LfsObject {
            oid: oid.to_string(),
            size,
            object,
            created_at: self.clock.now(),
            created_by: by.clone(),
        };
        let cap = self.storage_cap().await?;
        let pieces = self.lfs.pieces_of(&object).await?;
        let fresh = self
            .meta
            .record_lfs_object_pieces(&self.repo, &record, &pieces, cap)
            .await?;
        Ok((record, fresh))
    }

    /// The object `oid` or the byte `range` of it; `ObjectNotFound` when the repository has no such LFS object.
    pub async fn lfs_read(
        &self,
        oid: &str,
        range: Option<Range<u64>>,
    ) -> Result<(LfsObject, crate::ObjectRead)> {
        let object = self
            .lfs_object(oid)
            .await?
            .ok_or_else(|| PynError::ObjectNotFound(oid.to_string()))?;
        let read = self
            .lfs
            .read(&object.object, range)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(oid.to_string()))?;
        Ok((object, read))
    }
}

#[cfg(test)]
mod tests {
    use super::lfs_pointer_oid;

    #[test]
    fn a_pointer_file_names_its_oid() {
        let oid = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
        let pointer =
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 12345\n");
        assert_eq!(lfs_pointer_oid(pointer.as_bytes()), Some(oid));
        assert_eq!(
            lfs_pointer_oid(format!("oid sha256:{oid}\n").as_bytes()),
            None
        );
        let short = "version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 1\n";
        assert_eq!(lfs_pointer_oid(short.as_bytes()), None);
        assert_eq!(lfs_pointer_oid(b"\xff\xfe"), None);
    }
}
