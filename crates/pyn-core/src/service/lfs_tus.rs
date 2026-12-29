//! Resumable LFS uploads for the tus transfer adapter: each append is kept as a raw chunk in the object store and the
//! sessions are recorded in the metadata store. A finished upload is joined and verified by `lfs_upload`.

use std::pin::Pin;
use std::task::{Context, Poll};

use chrono::{DateTime, Duration, SubsecRound, Utc};
use tokio::io::{AsyncRead, ReadBuf};

use super::RepoService;
use crate::chunking::ChainReader;
use crate::error::{PynError, Result};
use std::sync::Arc;

use crate::object::{Keying, ObjectReader, ObjectStore};
use crate::object_space::{Area, Space, UploadId};
use crate::types::{LfsObject, TusCancel, TusClaim, TusSession, UserId};

/// How long an upload may sit untouched before it is dropped.
pub const TUS_SESSION_TTL_HOURS: i64 = 24;
/// How long one append may hold its upload before another request can take over.
pub const TUS_APPEND_LEASE_MINUTES: i64 = 60;
/// How long a removal waits for whoever still works on the folder to renew it, and before a failed one is tried again.
pub const TUS_REMOVAL_HOLD_SECS: i64 = 600;
/// The wait after a failed folder removal; shorter than the sweep's interval, so every pass tries it and reports it.
pub const TUS_REMOVAL_RETRY_SECS: i64 = 300;
/// How often the server that joins a finished upload renews the hold on its folder.
const TUS_JOIN_RENEW_SECS: u64 = 120;
/// Open uploads one user may hold at a time.
pub const TUS_MAX_SESSIONS_PER_USER: usize = 32;

/// What the client needs to resume: where the upload stands and when it lapses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TusStatus {
    pub offset: u64,
    pub size: u64,
    pub expires: DateTime<Utc>,
}

/// The outcome of one append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TusAppended {
    pub status: TusStatus,
    /// The object, once the last byte arrived and it verified.
    pub completed: Option<LfsObject>,
}

#[derive(Debug, thiserror::Error)]
pub enum TusError {
    #[error("no such upload")]
    NotFound,
    #[error("the upload is at offset {expected}")]
    OffsetMismatch { expected: u64 },
    #[error("another request is appending to this upload")]
    Busy,
    #[error("the body runs past the declared upload length")]
    TooLong,
    #[error(transparent)]
    Pyn(#[from] PynError),
}

impl TusStatus {
    fn of(s: &TusSession) -> Self {
        Self {
            offset: s.offset,
            size: s.size,
            expires: s.expires,
        }
    }
}

/// Ends a body that fails as if it were short, so what arrived is kept.
struct Lenient(ObjectReader);

impl AsyncRead for Lenient {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.0.as_mut().poll_read(cx, buf) {
            Poll::Ready(Err(_)) => Poll::Ready(Ok(())),
            other => other,
        }
    }
}

impl RepoService {
    fn upload_store(&self, id: UploadId) -> Arc<dyn ObjectStore> {
        self.backend
            .store(&Space::repo(&self.scope, Area::Upload(id)))
    }

    /// Removes an ended upload's folder; a failure is logged and the row held back for a later sweep.
    async fn remove_upload_folder(&self, id: UploadId) {
        let space = Space::repo(&self.scope, Area::Upload(id));
        let done = match self.backend.delete_root(&space).await {
            Ok(()) => self.meta.tus_removal_done(&self.repo, &id).await,
            Err(e) => {
                let hold = Duration::seconds(TUS_REMOVAL_RETRY_SECS);
                let _ = self.meta.tus_removal_hold(&self.repo, &id, hold).await;
                Err(e)
            }
        };
        if let Err(e) = done {
            tracing::warn!(repo = %self.repo, upload = %id, error = %e, "could not remove an upload folder; it will be retried");
        }
    }

    /// Keeps the pending removal of a joining upload's folder from being taken, for as long as it is polled.
    async fn renew_removal(&self, upload: Option<UploadId>) -> std::convert::Infallible {
        let Some(id) = upload else {
            match std::future::pending::<std::convert::Infallible>().await {}
        };
        let hold = Duration::seconds(TUS_REMOVAL_HOLD_SECS);
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(TUS_JOIN_RENEW_SECS));
        tick.tick().await;
        loop {
            tick.tick().await;
            let _ = self.meta.tus_removal_hold(&self.repo, &id, hold).await;
        }
    }

    /// Drops this repository's uploads that lapsed and removes the folders of ended ones; returns how many lapsed.
    pub async fn sweep_lapsed_uploads(&self) -> Result<usize> {
        let taken = self
            .meta
            .tus_take_expired(Some(&self.repo), self.clock.now())
            .await?;
        for (_, id) in self.meta.tus_removals_due(Some(&self.repo)).await? {
            self.remove_upload_folder(id).await;
        }
        Ok(taken.len())
    }

    /// Where the upload of `oid` stands, if one is open.
    pub async fn lfs_tus_status(&self, oid: &str) -> Result<Option<TusStatus>> {
        let live = self
            .meta
            .tus_session(&self.repo, oid)
            .await?
            .filter(|s| s.expires > self.clock.now());
        Ok(live.as_ref().map(TusStatus::of))
    }

    /// Opens an upload of `size` bytes for `oid`, or returns the one already open for the same size.
    pub async fn lfs_tus_create(
        &self,
        by: &UserId,
        oid: &str,
        size: u64,
        max: u64,
    ) -> Result<TusStatus> {
        if !super::lfs::is_lfs_oid(oid) {
            return Err(PynError::InvalidRequest(format!("{oid:?} is not an oid")));
        }
        if size > max {
            return Err(PynError::ObjectTooLarge { limit: max });
        }
        self.meta
            .tus_take_expired(Some(&self.repo), self.clock.now())
            .await?;
        if let Some(have) = self.meta.tus_session(&self.repo, oid).await? {
            if have.size != size {
                return Err(PynError::LengthMismatch {
                    declared: size,
                    actual: have.size,
                });
            }
            return Ok(TusStatus::of(&have));
        }
        if let Some(have) = self.lfs_object(oid).await? {
            self.ensure_writable().await?;
            if have.size != size {
                return Err(PynError::LengthMismatch {
                    declared: size,
                    actual: have.size,
                });
            }
        } else {
            self.lfs_admit(size).await?;
        }
        let session = TusSession {
            repo: self.repo.clone(),
            oid: oid.to_string(),
            owner: by.clone(),
            size,
            offset: 0,
            parts: Vec::new(),
            created: Vec::new(),
            expires: self.clock.now() + Duration::hours(TUS_SESSION_TTL_HOURS),
            busy_until: None,
            upload: Some(UploadId::random()?),
        };
        let opened = self
            .meta
            .tus_open(&session, TUS_MAX_SESSIONS_PER_USER)
            .await?;
        if opened.size != size {
            return Err(PynError::LengthMismatch {
                declared: size,
                actual: opened.size,
            });
        }
        Ok(TusStatus::of(&opened))
    }

    /// Abandons the upload and removes what it stored.
    pub async fn lfs_tus_cancel(
        &self,
        by: &UserId,
        oid: &str,
    ) -> std::result::Result<(), TusError> {
        match self
            .meta
            .tus_cancel(&self.repo, oid, by, self.clock.now())
            .await?
        {
            TusCancel::Removed(s) => {
                if let Some(id) = s.upload {
                    self.remove_upload_folder(id).await;
                }
                Ok(())
            }
            TusCancel::Busy => Err(TusError::Busy),
            TusCancel::Missing => Err(TusError::NotFound),
        }
    }

    /// Appends up to `len` bytes of `reader` at `offset`. A body that ends early (a dropped connection) keeps what
    /// arrived; the last byte completes the upload, which `lfs_upload` verifies against `oid`.
    pub async fn lfs_tus_append(
        &self,
        by: &UserId,
        oid: &str,
        offset: u64,
        reader: ObjectReader,
        len: u64,
        max: u64,
    ) -> std::result::Result<TusAppended, TusError> {
        let now = self.clock.now();
        let lease = (now + Duration::minutes(TUS_APPEND_LEASE_MINUTES)).trunc_subsecs(6);
        let end = offset.checked_add(len).ok_or(TusError::TooLong)?;
        let upload = match self
            .meta
            .tus_claim(&self.repo, oid, by, offset..end, now, lease)
            .await?
        {
            TusClaim::Claimed(s) => s.upload,
            TusClaim::Missing => return Err(TusError::NotFound),
            TusClaim::Busy => return Err(TusError::Busy),
            TusClaim::Offset { expected } => return Err(TusError::OffsetMismatch { expected }),
            TusClaim::TooLong => return Err(TusError::TooLong),
        };
        let parts: Arc<dyn ObjectStore> = match upload {
            Some(id) => self.upload_store(id),
            None => self.lfs.clone(),
        };
        let (reader, read) = super::uploads::Counted::wrap(Box::pin(Lenient(reader)));
        let stored = parts
            .put_stream_tracked(reader, Keying::Raw, Some(len))
            .await;
        if matches!(&stored, Ok(st) if st.created.is_empty()) {
            read.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        let got = match &stored {
            Ok(st) => parts
                .size(&st.id)
                .await
                .and_then(|n| n.ok_or_else(|| PynError::ObjectMissing(st.id.to_string()))),
            Err(_) => Ok(0),
        };
        let expires = self.clock.now() + Duration::hours(TUS_SESSION_TTL_HOURS);
        let (st, got) = match (stored, got) {
            (Ok(st), Ok(got)) => (st, got),
            (Err(e), _) | (_, Err(e)) => {
                let _ = self
                    .meta
                    .tus_commit(&self.repo, oid, lease, None, &[], expires)
                    .await;
                if upload.is_none() {
                    self.note_failed_upload(read.load(std::sync::atomic::Ordering::Relaxed))
                        .await;
                }
                return Err(e.into());
            }
        };
        let part = (got > 0).then_some((st.id, got));
        let created = !st.created.is_empty();
        let committed = self
            .meta
            .tus_commit(&self.repo, oid, lease, part, &st.created, expires)
            .await;
        let committed = match committed {
            Ok(c) => c,
            Err(e) => {
                if created && upload.is_none() {
                    self.note_failed_upload(got).await;
                }
                return Err(e.into());
            }
        };
        let Some(s) = committed else {
            match upload {
                Some(id) => {
                    // A lapsed lease may have let another append take the live session over: keep its folder.
                    // A pending removal means whoever ended the session owns the folder.
                    let live = self.meta.tus_session(&self.repo, oid).await;
                    let taken_over = matches!(&live, Ok(Some(s)) if s.upload == Some(id));
                    let owned = self.meta.tus_removal_pending(&self.repo, &id).await;
                    if live.is_ok() && !taken_over && matches!(owned, Ok(false)) {
                        self.remove_upload_folder(id).await;
                    }
                }
                None if created => self.note_failed_upload(got).await,
                None => {}
            }
            return Err(TusError::NotFound);
        };
        if s.offset != s.size {
            return Ok(TusAppended {
                status: TusStatus::of(&s),
                completed: None,
            });
        }
        let status = TusStatus::of(&s);
        let pieces = s.parts.iter().map(|(id, n)| (*id, 0..*n)).collect();
        let joined = ChainReader::new(parts, pieces);
        let joined_read = std::sync::atomic::AtomicU64::new(s.size);
        let join = self.lfs_store(by, oid, Box::pin(joined), s.size, Some(max), &joined_read);
        let result = tokio::select! {
            r = join => r,
            never = self.renew_removal(upload) => match never {},
        };
        if result.is_err() {
            self.note_failed_upload(joined_read.load(std::sync::atomic::Ordering::Relaxed))
                .await;
        }
        if let Some(id) = upload {
            self.remove_upload_folder(id).await;
        }
        let (object, _) = result?;
        Ok(TusAppended {
            status,
            completed: Some(object),
        })
    }
}
