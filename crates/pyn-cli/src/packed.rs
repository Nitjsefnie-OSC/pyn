//! Packed transfer (decision #1545): a push or a fetch as one compressed pack of objects when the server offers it,
//! with the chunks of large files sent in parallel.

use std::collections::HashMap;
use std::io::{BufWriter, PipeReader, PipeWriter, Read};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use pyn_object::ObjectId;
use pyn_pack::{FrameKind, PackReader, PackWriter};
use pyn_proto as api;

use crate::client::{Api, HttpError};
use crate::transfer;
use crate::transport::{Method, Reply};

/// Chunk uploads and large-file downloads at once.
pub const PARALLEL: usize = 4;
/// The most blobs one pack carries, so the server answers within the client's wait however small they are.
pub const PACK_BLOBS: usize = 2_000;
/// The largest frame the client accepts from a server.
const MAX_FRAME: u64 = 64 << 20;

/// Whether the server advertises packed transfer.
pub fn offered(api: &Api) -> bool {
    capabilities(api).is_some_and(|c| c.packed_transfer)
}

/// What the server says it supports, asked once per server and run.
pub fn capabilities(api: &Api) -> Option<api::ServerCapabilities> {
    static SEEN: Mutex<Option<HashMap<String, Option<api::ServerCapabilities>>>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = seen.as_ref().and_then(|m| m.get(&api.base)) {
        return known.clone();
    }
    let offered = api
        .transport
        .send(api.anonymous(Method::GET, "/v1/capabilities"))
        .ok()
        .filter(|r| r.is_success())
        .and_then(|r| r.json::<api::ServerCapabilities>().ok());
    seen.get_or_insert_default()
        .insert(api.base.clone(), offered.clone());
    offered
}

/// The pack a closure writes: frames go to the request body as they are made.
pub type Building = PackWriter<BufWriter<PipeWriter>>;

/// Sends the pack `build` writes as `send` reads it, never holding it whole. A `build` that fails cuts the pack short,
/// which the server refuses; its error is the one reported unless the request ended first.
pub fn streamed<T>(
    build: impl FnOnce(&mut Building) -> Result<()> + Send,
    send: impl FnOnce(PipeReader) -> Result<T>,
) -> Result<T> {
    let (reader, writer) = std::io::pipe()?;
    std::thread::scope(|scope| {
        let built = scope.spawn(move || -> Result<()> {
            let mut pack = PackWriter::new(BufWriter::new(writer))?;
            build(&mut pack)?;
            pack.finish()?.into_inner().map_err(|e| e.into_error())?;
            Ok(())
        });
        let sent = send(reader);
        let built = built
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("building the pack failed")));
        let closed = |e: &anyhow::Error| {
            e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
        };
        match (sent, built) {
            (Ok(sent), Ok(())) => Ok(sent),
            // The request ended first and closed the pipe: its outcome is the one to report.
            (Ok(sent), Err(b)) if closed(&b) => Ok(sent),
            (Err(e), Err(b)) if closed(&b) => Err(e),
            (_, Err(e)) | (Err(e), _) => Err(e),
        }
    })
}

/// Posts a streamed pack to `route`. A server that answers before reading the body (no permission, no upload slot, no
/// such route) cuts the stream, so the same request is sent again with an empty pack to learn the answer.
fn post(
    api: &Api,
    (route, query): (&'static str, &[(&str, &str)]),
    build: impl FnOnce(&mut Building) -> Result<()> + Send,
) -> Result<Reply> {
    let call = api
        .request(Method::POST, &api.repo_route(route)?)
        .query(&query)
        .header("content-type", pyn_pack::CONTENT_TYPE);
    let sent = streamed(build, |pack| api.transport.send(call.clone().stream(pack)));
    let Err(e) = sent else { return sent };
    let empty = PackWriter::new(Vec::new())?.finish()?;
    match api.transport.send(call.body(empty)) {
        // An empty pack is a bad request where the real one was not; only another refusal explains the failure.
        Ok(reply) if !reply.is_success() && reply.status != 400 => Ok(reply),
        _ => Err(e),
    }
}

/// A packed push, asking for each changed path's last revision rather than every revision.
pub fn push(
    api: &Api,
    branch: &str,
    build: impl FnOnce(&mut Building) -> Result<()> + Send,
) -> Result<api::PushResponse> {
    let query = [("branch", branch), ("revisions", "paths")];
    api.answer(post(api, ("/push/packed", &query), build)?)?
        .json()
}

/// Stores a pack of blobs, chunks and assemblies; `false` from a server without the route.
pub fn store(api: &Api, build: impl FnOnce(&mut Building) -> Result<()> + Send) -> Result<bool> {
    let reply = post(api, ("/objects/packed", &[]), build)?;
    // An unknown route answers without a JSON error body.
    let json = reply
        .header("content-type")
        .is_some_and(|t| t.contains("json"));
    if matches!(reply.status, 404 | 405) && !json {
        return Ok(false);
    }
    api.answer(reply)?;
    Ok(true)
}

/// The most bytes to put in a pack: uncompressed sizes with a margin over zstd's worst-case growth keep the compressed
/// pack within the part size.
pub fn budget(api: &Api) -> usize {
    api.part_size - api.part_size / 64
}

/// Splits `items` in order into packs of at most `budget` bytes before compression and `PACK_BLOBS` items.
fn pack_groups<T>(items: &[T], len: impl Fn(&T) -> usize, budget: usize) -> Vec<Vec<&T>> {
    let mut groups: Vec<Vec<&T>> = Vec::new();
    let mut size = 0;
    for item in items {
        let framed = len(item) + pyn_pack::FRAME_HEAD;
        match groups.last_mut() {
            Some(group) if size + framed <= budget && group.len() < PACK_BLOBS => {
                group.push(item);
                size += framed;
            }
            _ => {
                groups.push(vec![item]);
                size = pyn_pack::MAGIC.len() + 1 + framed;
            }
        }
    }
    groups
}

/// Stores blobs of at most `SMALL_OBJECT` bytes in packs; a server without the route takes them one request each. A blob
/// is its id, what an error calls it and its length. `sent` hears how many of them went out so far.
pub fn store_small<N: AsRef<str> + Sync>(
    api: &Api,
    blobs: &[(ObjectId, N, usize)],
    read: impl Fn(&ObjectId) -> Result<Vec<u8>> + Sync,
    sent: &(dyn Fn(usize) + Sync),
) -> Result<()> {
    let sent = rising(sent);
    let groups = pack_groups(blobs, |blob| blob.2, budget(api));
    let mut before = 0;
    for (n, group) in groups.iter().enumerate() {
        let stored = transfer::retrying(|| {
            store(api, |pack| {
                for (at, (id, name, _)) in group.iter().enumerate() {
                    let found = ObjectId::sha256(pack.object(FrameKind::Blob, &read(id)?)?);
                    if found != *id {
                        bail!("{} hashed as {found}, not {id}", name.as_ref());
                    }
                    sent(before + at + 1);
                }
                Ok(())
            })
        })?;
        if stored {
            before += group.len();
            continue;
        }
        let rest: Vec<_> = groups.iter().skip(n).flatten().copied().collect();
        let done = AtomicUsize::new(before);
        return in_parallel(&rest, |(id, name, len)| {
            let name = name.as_ref();
            let stored = transfer::upload_bytes(api, read(id)?)
                .map_err(|e| transfer::naming(e, name, *len as u64))?;
            if stored != id.to_hex() {
                bail!("the server stored {name} as {stored}, not {id}");
            }
            sent(done.fetch_add(1, Ordering::SeqCst) + 1);
            Ok(())
        });
    }
    Ok(())
}

/// Passes on only counts above the last: retries repeat them and parallel uploads report out of order.
fn rising(sent: &(dyn Fn(usize) + Sync)) -> impl Fn(usize) + Sync {
    let shown = Mutex::new(0);
    move |done| {
        let mut shown = shown.lock().unwrap_or_else(|e| e.into_inner());
        if done > *shown {
            *shown = done;
            sent(done);
        }
    }
}

/// Says what helps when something in front of the server refused a pack of [`store_small`].
pub fn explain(err: anyhow::Error) -> anyhow::Error {
    match err.downcast_ref::<HttpError>() {
        Some(e) if e.status == 413 => anyhow::anyhow!(
            "{}; {}",
            transfer::refused_by_front("the pyn server", "a pack of files"),
            transfer::lower_part_size()
        ),
        _ => err,
    }
}

/// Starts a packed fetch; the frames are read and verified as they arrive.
pub fn fetch(
    api: &Api,
    request: &api::PackedFetchRequest,
) -> Result<(api::PackedFetchMeta, PackReader<Box<dyn Read + Send>>)> {
    let reply = api.send(
        api.request(Method::POST, &api.repo_route("/fetch/packed")?)
            .json(request),
    )?;
    let mut pack = PackReader::new(reply.into_reader(), MAX_FRAME)?;
    let first = pack
        .next_frame()?
        .context("the server's pack ended before its branch heads")?;
    if first.kind != pyn_pack::FrameKind::Meta {
        bail!("the server's pack does not start with its branch heads");
    }
    let meta = serde_json::from_slice(&first.body).context("the server's branch heads")?;
    Ok((meta, pack))
}

/// Runs `work` on every item with at most `PARALLEL` at once, stopping at the first error.
pub fn in_parallel<T: Sync>(items: &[T], work: impl Fn(&T) -> Result<()> + Sync) -> Result<()> {
    let next = AtomicUsize::new(0);
    let failed = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL.min(items.len()) {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::SeqCst);
                    let Some(item) = items.get(at) else { return };
                    if let Err(e) = work(item) {
                        next.store(items.len(), Ordering::SeqCst);
                        failed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert(e);
                        return;
                    }
                }
            });
        }
    });
    match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_work_covers_every_item_and_reports_a_failure() {
        let seen = Mutex::new(Vec::new());
        in_parallel(&(0..50).collect::<Vec<_>>(), |i| {
            seen.lock().unwrap().push(*i);
            Ok(())
        })
        .unwrap();
        let mut seen = seen.into_inner().unwrap();
        seen.sort();
        assert_eq!(seen, (0..50).collect::<Vec<_>>());
        let err = in_parallel(&[1, 2, 3], |i| match i {
            2 => bail!("two failed"),
            _ => Ok(()),
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "two failed");
        in_parallel::<u8>(&[], |_| bail!("no items")).unwrap();
    }

    #[test]
    fn the_count_shown_never_goes_backwards() {
        let heard = Mutex::new(Vec::new());
        let sent = |done| heard.lock().unwrap().push(done);
        let report = rising(&sent);
        for done in [1, 2, 1, 2, 3, 5, 4] {
            report(done);
        }
        assert_eq!(*heard.lock().unwrap(), [1, 2, 3, 5]);
    }

    #[test]
    fn packs_of_small_blobs_are_bounded_by_bytes_and_by_count() {
        let sizes = |items: &[usize], budget| -> Vec<usize> {
            pack_groups(items, |n| *n, budget)
                .iter()
                .map(Vec::len)
                .collect()
        };
        let tiny = vec![1; PACK_BLOBS * 2 + 1];
        assert_eq!(sizes(&tiny, 1 << 30), [PACK_BLOBS, PACK_BLOBS, 1]);
        assert_eq!(sizes(&[600, 600, 600], 1500), [2, 1]);
    }
}
