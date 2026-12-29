//! Uploaded objects are recorded per repository: only a repository that uploaded an object, or one of whose
//! revisions names it, may reference it. The object store itself stays shared and deduplicated.

use super::RepoService;
use crate::error::{PynError, Result};
use crate::object::{Keying, ObjectReader};
use crate::store::{MetadataStore, UploadReservation};
use crate::types::RepoId;
use pyn_object::ObjectId;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};

/// Counts the bytes read through it, so a failed upload can record what it may have stored.
pub(super) struct Counted {
    inner: ObjectReader,
    read: Arc<AtomicU64>,
}

impl Counted {
    pub(super) fn wrap(inner: ObjectReader) -> (ObjectReader, Arc<AtomicU64>) {
        let read = Arc::new(AtomicU64::new(0));
        let counted = Self {
            inner,
            read: read.clone(),
        };
        (Box::pin(counted), read)
    }
}

impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = self.inner.as_mut().poll_read(cx, buf);
        let got = buf.filled().len() - before;
        self.read.fetch_add(got as u64, Ordering::Relaxed);
        polled
    }
}

/// How long a reservation holds budget if its upload never finishes or releases it.
const UPLOAD_HOLD_SECS: i64 = 6 * 3600;

/// Default ceiling on the bytes a repository holds in uploads that no revision names yet.
pub const DEFAULT_UNREFERENCED_UPLOAD_BYTES: u64 = 32 << 30;

/// Default ceiling on the bytes failed uploads may leave in a repository.
pub const DEFAULT_LEFTOVER_UPLOAD_BYTES: u64 = 32 << 30;

impl RepoService {
    /// Overrides the ceiling on unreferenced uploads (default `DEFAULT_UNREFERENCED_UPLOAD_BYTES`).
    pub fn with_unreferenced_cap(mut self, bytes: u64) -> Self {
        self.unreferenced_cap = bytes;
        self
    }

    /// Overrides the ceiling on what failed uploads leave (default `DEFAULT_LEFTOVER_UPLOAD_BYTES`).
    pub fn with_leftover_cap(mut self, bytes: u64) -> Self {
        self.leftover_cap = bytes;
        self
    }

    /// Records the `bytes` a failed upload may have stored, for the leftover ceiling and until cleanup. A
    /// failed record is logged and leaves them uncounted: the upload's own error is the one to report.
    pub(super) async fn note_failed_upload(&self, bytes: u64) {
        if bytes > 0
            && let Err(e) = self.meta.record_failed_upload(&self.repo, bytes).await
        {
            tracing::warn!(repo = %self.repo, bytes, error = %e, "could not record a failed upload");
        }
    }

    /// Reserves `expect` bytes of the unreferenced budget, stores what `reader` yields and records it. The bytes this
    /// call newly wrote stay for GC when recording fails, and are failed-upload bytes meanwhile.
    pub async fn upload(
        &self,
        reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
        expect: u64,
    ) -> Result<ObjectId> {
        self.admit_upload().await?;
        let (reader, read) = Counted::wrap(reader);
        let hold = self
            .meta
            .reserve_upload(
                &self.repo,
                expect,
                self.unreferenced_cap,
                self.clock.now(),
                UPLOAD_HOLD_SECS,
            )
            .await?;
        let guard = ReservationGuard::new(self.meta.clone(), self.repo.clone(), hold);
        let mut failed = FailedOnDrop::new(self.meta.clone(), self.repo.clone(), read.clone());
        let stored = self.objects.put_stream_tracked(reader, keying, max).await;
        let stored = match stored {
            Ok(stored) => stored,
            Err(e) => {
                guard.release().await;
                failed.disarm();
                self.note_failed_upload(read.load(Ordering::Relaxed)).await;
                return Err(e);
            }
        };
        if stored.created.is_empty() {
            read.store(0, Ordering::Relaxed);
        }
        // The reservation rides along so recording can consume it; a failed record leaves it
        // in place for the guard below (or the drop path) to release.
        let recorded = self.record_stored(&stored.id, expect, hold).await;
        guard.release().await;
        failed.disarm();
        if recorded.is_err() {
            self.note_failed_upload(read.load(Ordering::Relaxed)).await;
        }
        recorded.map(|()| stored.id)
    }

    async fn record_stored(
        &self,
        id: &ObjectId,
        expect: u64,
        hold: UploadReservation,
    ) -> Result<()> {
        self.ensure_writable().await?;
        let size = self.stored_size(id).await?;
        if size > expect {
            return Err(PynError::LengthMismatch {
                declared: expect,
                actual: size,
            });
        }
        let pieces = self.objects.pieces_of(id).await?;
        self.meta
            .record_upload_pieces(&self.repo, id, size, &pieces, self.unreferenced_cap, hold)
            .await
    }

    /// Joins chunks this repository knows into one object and records it; an unknown chunk is `ObjectMissing`.
    /// An empty list is `InvalidRequest`: an empty object is uploaded as a blob.
    pub async fn assemble(&self, chunks: &[ObjectId], max: Option<u64>) -> Result<ObjectId> {
        self.ensure_writable().await?;
        if chunks.is_empty() {
            return Err(PynError::InvalidRequest("no chunks to assemble".into()));
        }
        if let Some(c) = self.meta.unknown_objects(&self.repo, chunks).await?.first() {
            return Err(PynError::ObjectMissing(c.to_string()));
        }
        let id = self.objects.assemble(chunks, max).await?;
        let size = self.stored_size(&id).await?;
        let recorded = self
            .meta
            .record_assembled(&self.repo, &id, size, chunks, self.unreferenced_cap)
            .await;
        recorded.map(|()| id)
    }

    /// Stores `bytes` as a blob and records it for this repository.
    pub async fn upload_blob(&self, bytes: Vec<u8>) -> Result<ObjectId> {
        let len = bytes.len() as u64;
        self.upload(
            Box::pin(std::io::Cursor::new(bytes)),
            Keying::Blob { len },
            None,
            len,
        )
        .await
    }

    /// The ids among `ids` this repository cannot reference yet, so the client uploads them.
    pub async fn missing_objects(&self, ids: &[ObjectId]) -> Result<Vec<ObjectId>> {
        self.meta.unknown_objects(&self.repo, ids).await
    }

    /// The stored length of `id`, if this repository may reference it and the store holds it.
    pub(super) async fn referenced_size(&self, id: &ObjectId) -> Result<u64> {
        if !self
            .meta
            .unknown_objects(&self.repo, &[*id])
            .await?
            .is_empty()
        {
            return Err(PynError::ObjectMissing(id.to_string()));
        }
        self.stored_size(id).await
    }

    pub(super) async fn stored_size(&self, id: &ObjectId) -> Result<u64> {
        self.objects
            .size(id)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(id.to_string()))
    }

    pub(super) async fn lfs_stored_size(&self, id: &ObjectId) -> Result<u64> {
        self.lfs
            .size(id)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(id.to_string()))
    }
}

/// Releases an upload's reservation when dropped, including when the upload future is cancelled.
struct ReservationGuard {
    meta: Arc<dyn MetadataStore>,
    repo: RepoId,
    hold: Option<UploadReservation>,
}

impl ReservationGuard {
    fn new(meta: Arc<dyn MetadataStore>, repo: RepoId, hold: UploadReservation) -> Self {
        Self {
            meta,
            repo,
            hold: Some(hold),
        }
    }

    async fn release(mut self) {
        if let Some(hold) = self.hold.take() {
            let _ = self.meta.release_upload(&self.repo, hold).await;
        }
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        let Some(hold) = self.hold.take() else {
            return;
        };
        let (meta, repo) = (self.meta.clone(), self.repo.clone());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(crate::correlation::carry(async move {
                let _ = meta.release_upload(&repo, hold).await;
            }));
        }
    }
}

/// Records the bytes an upload read when its future is dropped before it finished, as `ReservationGuard` does for
/// the reservation.
struct FailedOnDrop {
    meta: Arc<dyn MetadataStore>,
    repo: RepoId,
    read: Arc<AtomicU64>,
    armed: bool,
}

impl FailedOnDrop {
    fn new(meta: Arc<dyn MetadataStore>, repo: RepoId, read: Arc<AtomicU64>) -> Self {
        Self {
            meta,
            repo,
            read,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FailedOnDrop {
    fn drop(&mut self) {
        let bytes = self.read.load(Ordering::Relaxed);
        if !self.armed || bytes == 0 {
            return;
        }
        let (meta, repo) = (self.meta.clone(), self.repo.clone());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(crate::correlation::carry(async move {
                let _ = meta.record_failed_upload(&repo, bytes).await;
            }));
        }
    }
}
