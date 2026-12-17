//! Resumable LFS uploads for the tus transfer adapter: each append is kept as a raw chunk in the object store and the
//! sessions are recorded in the metadata store. A finished upload is joined and verified by `lfs_upload`.

use std::pin::Pin;
use std::task::{Context, Poll};

use chrono::{DateTime, Duration, SubsecRound, Utc};
use tokio::io::{AsyncRead, ReadBuf};

use super::RepoService;
use crate::chunking::ChainReader;
use crate::error::{PynError, Result};
use crate::object::{Keying, ObjectReader};
use crate::types::{LfsObject, TusCancel, TusClaim, TusSession, UserId};

/// How long an upload may sit untouched before it is dropped.
pub const TUS_SESSION_TTL_HOURS: i64 = 24;
/// How long one append may hold its upload before another request can take over.
pub const TUS_APPEND_LEASE_MINUTES: i64 = 60;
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
    /// Drops this repository's uploads that lapsed, leaving their parts for garbage collection; returns how many.
    pub async fn sweep_lapsed_uploads(&self) -> Result<usize> {
        Ok(self
            .meta
            .tus_take_expired(Some(&self.repo), self.clock.now())
            .await?
            .len())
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
        self.sweep_lapsed_uploads().await?;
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

    /// Abandons the upload; what it stored is left for garbage collection.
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
            TusCancel::Removed(_) => Ok(()),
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
        match self
            .meta
            .tus_claim(&self.repo, oid, by, offset..end, now, lease)
            .await?
        {
            TusClaim::Claimed(_) => {}
            TusClaim::Missing => return Err(TusError::NotFound),
            TusClaim::Busy => return Err(TusError::Busy),
            TusClaim::Offset { expected } => return Err(TusError::OffsetMismatch { expected }),
            TusClaim::TooLong => return Err(TusError::TooLong),
        }
        let (reader, read) = super::uploads::Counted::wrap(Box::pin(Lenient(reader)));
        let stored = self
            .lfs
            .put_stream_tracked(reader, Keying::Raw, Some(len))
            .await;
        if matches!(&stored, Ok(st) if st.created.is_empty()) {
            read.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        let got = match &stored {
            Ok(st) => self.lfs_stored_size(&st.id).await,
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
                self.note_failed_upload(read.load(std::sync::atomic::Ordering::Relaxed))
                    .await;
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
                if created {
                    self.note_failed_upload(got).await;
                }
                return Err(e.into());
            }
        };
        let Some(s) = committed else {
            if created {
                self.note_failed_upload(got).await;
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
        let joined = ChainReader::new(self.lfs.clone(), pieces);
        let joined_read = std::sync::atomic::AtomicU64::new(s.size);
        let result = self
            .lfs_store(by, oid, Box::pin(joined), s.size, Some(max), &joined_read)
            .await;
        if result.is_err() {
            self.note_failed_upload(joined_read.load(std::sync::atomic::Ordering::Relaxed))
                .await;
        }
        let (object, _) = result?;
        Ok(TusAppended {
            status,
            completed: Some(object),
        })
    }
}
