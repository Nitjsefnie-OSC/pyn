//! Sends a request with a large body, giving up only after a time without progress, not after a total.

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use reqwest::blocking::{RequestBuilder, Response};

const CHUNK: usize = 64 * 1024;

/// When a request last moved, shared with the body being sent.
#[derive(Clone)]
pub struct Progress {
    began: Instant,
    last: Arc<AtomicU64>,
    given_up: Arc<AtomicBool>,
    body: Arc<Mutex<Option<Box<dyn Read + Send>>>>,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            began: Instant::now(),
            last: Arc::default(),
            given_up: Arc::default(),
            body: Arc::default(),
        }
    }

    fn touch(&self) {
        let now = u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last.store(now, Ordering::Relaxed);
    }

    fn idle(&self) -> Duration {
        let last = Duration::from_millis(self.last.load(Ordering::Relaxed));
        self.began.elapsed().saturating_sub(last)
    }

    /// Drops the body, so what writes into it fails rather than waits on a connection that takes no more.
    fn give_up(&self) {
        self.given_up.store(true, Ordering::SeqCst);
        match self.body.try_lock() {
            Ok(mut body) => *body = None,
            Err(TryLockError::Poisoned(body)) => *body.into_inner() = None,
            // Being read: the reader drops it.
            Err(TryLockError::WouldBlock) => {}
        }
    }

    fn drop_body_if_given_up(&self) -> bool {
        let given_up = self.given_up.load(Ordering::SeqCst);
        if given_up {
            *self.body.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        given_up
    }
}

/// A request body that notes each read, which the connection makes only when it can send more.
pub struct Watched(Progress);

impl Watched {
    pub fn new(inner: impl Read + Send + 'static, progress: Progress) -> Self {
        *progress.body.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(inner));
        Self(progress)
    }
}

impl Read for Watched {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let progress = &self.0;
        progress.touch();
        let read = progress
            .body
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .map(|inner| inner.read(buf));
        progress.touch();
        // Checked once unlocked, so a body given up on during the read is dropped here.
        if progress.drop_body_if_given_up() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        read.unwrap_or_else(|| Err(io::ErrorKind::TimedOut.into()))
    }
}

pub enum Failed {
    /// Nothing was sent and nothing answered for the whole limit.
    Stalled,
    Http(reqwest::Error),
}

pub struct Head {
    pub status: reqwest::StatusCode,
    pub headers: reqwest::header::HeaderMap,
    pub body: Box<dyn Read + Send>,
}

/// Sends `request`, whose client must have no timeout of its own, on a thread of its own.
pub fn send(request: RequestBuilder, progress: &Progress, limit: Duration) -> Result<Head, Failed> {
    let (head_tx, head_rx) = sync_channel(1);
    let (data_tx, data_rx) = sync_channel(1);
    std::thread::spawn(move || {
        let mut response: Response = match request.send() {
            Ok(response) => response,
            Err(e) => return drop(head_tx.send(Err(e))),
        };
        let head = (response.status(), response.headers().clone());
        if head_tx.send(Ok(head)).is_err() {
            return;
        }
        loop {
            let mut chunk = vec![0; CHUNK];
            let read = response.read(&mut chunk).map(|n| {
                chunk.truncate(n);
                chunk
            });
            let last = !matches!(&read, Ok(chunk) if !chunk.is_empty());
            if data_tx.send(read).is_err() || last {
                return;
            }
        }
    });
    loop {
        let left = limit.saturating_sub(progress.idle());
        if left.is_zero() {
            progress.give_up();
            return Err(Failed::Stalled);
        }
        match head_rx.recv_timeout(left) {
            Ok(Ok((status, headers))) => {
                let body = Box::new(Received {
                    chunks: data_rx,
                    limit,
                    held: io::Cursor::default(),
                    ended: false,
                });
                return Ok(Head {
                    status,
                    headers,
                    body,
                });
            }
            Ok(Err(e)) => return Err(Failed::Http(e)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Failed::Stalled),
        }
    }
}

/// The response body as the sending thread reads it; an empty chunk ends it.
struct Received {
    chunks: Receiver<io::Result<Vec<u8>>>,
    limit: Duration,
    held: io::Cursor<Vec<u8>>,
    ended: bool,
}

impl Read for Received {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.held.read(buf)?;
            if n > 0 || buf.is_empty() || self.ended {
                return Ok(n);
            }
            let chunk = self.chunks.recv_timeout(self.limit).map_err(|e| match e {
                RecvTimeoutError::Timeout => io::Error::from(io::ErrorKind::TimedOut),
                RecvTimeoutError::Disconnected => io::ErrorKind::UnexpectedEof.into(),
            })??;
            self.ended = chunk.is_empty();
            self.held = io::Cursor::new(chunk);
        }
    }
}
