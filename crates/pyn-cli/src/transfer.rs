//! Moving file content: chunked, resumable upload and verified, resumable download.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::transport::Method;
use anyhow::{Context, Result, bail};
use pyn_chunk::{MAX_CHUNK, SMALL_OBJECT, cut_point};
use pyn_object::ObjectHasher;
use pyn_proto as api;
use sha2::{Digest, Sha256};

use crate::client::{Api, ApiError, HttpError};
use crate::local_store::ALGORITHM;
use crate::route::route;
use crate::workspace::hash_of;

const HASHES_PER_REQUEST: usize = 5000;
/// The default `upload_part_size`: well under common proxy body limits, such as Cloudflare's 100 MB.
pub const DEFAULT_PART_SIZE: usize = 32 << 20;
/// Tries of one upload request that fails without an answer or with a server or busy status.
const ATTEMPTS: u32 = 3;
/// Where the CLI's messages point for body limits in front of a server.
pub const LIMITS_DOC: &str = "\"Request body limits\" in docs/deployment/operations.md";

struct Piece {
    offset: u64,
    len: usize,
    hash: String,
}

/// Reads `32MiB`, `512KiB`, `1GiB` (also `K`, `M`, `G`) or a bare byte count; at least one chunk's size.
pub fn parse_part_size(text: &str) -> Result<usize> {
    let t = text.trim();
    let digits = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (number, unit) = t.split_at(digits);
    let shift = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kib" => 10,
        "m" | "mib" => 20,
        "g" | "gib" => 30,
        _ => bail!("upload_part_size is a size such as 32MiB, not {text:?}"),
    };
    let size = number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .with_context(|| format!("upload_part_size is a size such as 32MiB, not {text:?}"))?;
    if size < MAX_CHUNK {
        bail!(
            "upload_part_size is at least {} (the largest chunk), not {text:?}",
            size_text(MAX_CHUNK as u64)
        );
    }
    Ok(size)
}

/// The part size in force: the workspace's `upload_part_size`, else the user's, else the default.
pub fn part_size(workspace: Option<&String>, user: Option<&String>) -> Result<usize> {
    crate::workspace::resolve(None, workspace, user, None)
        .map_or(Ok(DEFAULT_PART_SIZE), |v| parse_part_size(&v))
}

/// Says that a front, not `server`, answered `request` with a 413.
pub fn refused_by_front(server: &str, request: &str) -> String {
    format!(
        "a proxy or tunnel in front of {server} refused {request} with 413 Payload Too Large (the server's own error \
         body was missing, so the server never saw it)"
    )
}

/// What to do about a front that refuses a request `upload_part_size` can make smaller.
pub fn lower_part_size() -> String {
    format!(
        "lower `upload_part_size` below its request body limit (for example `pyn config set upload_part_size 16MiB`) \
         or raise the limit: see {LIMITS_DOC}"
    )
}

/// What to do about a front that refuses a request already as small as they get.
pub fn allow_a_chunk() -> String {
    format!(
        "its request body limit must allow at least {} per request: see {LIMITS_DOC}",
        size_text(MAX_CHUNK as u64)
    )
}

pub fn size_text(bytes: u64) -> String {
    if bytes < 1 << 20 {
        return format!("{bytes} bytes");
    }
    #[allow(clippy::cast_precision_loss, reason = "a size shown to one decimal")]
    let mib = bytes as f64 / f64::from(1u32 << 20);
    format!("{mib:.1} MiB")
}

/// A 413 for one upload request, from the pyn server (its message) or from something in front of it.
#[derive(Debug)]
struct TooLarge {
    sent: usize,
    server: Option<String>,
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.server {
            Some(message) => write!(f, "the pyn server refused it: {message}"),
            None => write!(
                f,
                "{}; {}",
                refused_by_front(
                    "the pyn server",
                    &format!("a {} request", size_text(self.sent as u64))
                ),
                allow_a_chunk()
            ),
        }
    }
}

impl std::error::Error for TooLarge {}

/// The status of a refusal, whether the pyn server's or a front's.
fn status_of(err: &anyhow::Error) -> Option<u16> {
    err.downcast_ref::<ApiError>()
        .map(|e| e.status)
        .or_else(|| err.downcast_ref::<HttpError>().map(|e| e.status))
}

/// Whether sending the same request again may succeed: no answer, a server error, a timeout or a busy server.
fn transient(err: &anyhow::Error) -> bool {
    match status_of(err) {
        Some(status) => status >= 500 || status == 408 || status == 429,
        None => {
            err.downcast_ref::<reqwest::Error>().is_some()
                || err.downcast_ref::<std::io::Error>().is_some()
        }
    }
}

/// Sends `call` up to `ATTEMPTS` times while it fails transiently.
pub(crate) fn send_retrying(
    api: &Api,
    call: crate::transport::Call,
) -> Result<crate::transport::Reply> {
    retrying(|| api.send(call.clone()))
}

/// Makes a request up to `ATTEMPTS` times while it fails transiently.
pub(crate) fn retrying<T>(mut request: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 1;
    loop {
        match request() {
            Err(e) if attempt < ATTEMPTS && transient(&e) => {
                std::thread::sleep(std::time::Duration::from_millis(200 * u64::from(attempt)));
                attempt += 1;
            }
            other => return other,
        }
    }
}

fn put_bytes(api: &Api, route: &'static str, bytes: Vec<u8>) -> Result<String> {
    let sent = bytes.len();
    let call = api
        .request(Method::PUT, &api.repo_route(route)?)
        .body(bytes);
    let reply = send_retrying(api, call).map_err(|e| match status_of(&e) {
        Some(413) => TooLarge {
            sent,
            server: e.downcast_ref::<ApiError>().map(ToString::to_string),
        }
        .into(),
        _ => e,
    })?;
    let put: api::PutObjectResponse = reply.json()?;
    Ok(put.content)
}

/// Names the file in a refused upload: `what` and its size.
pub fn naming(err: anyhow::Error, what: &str, size: u64) -> anyhow::Error {
    if err.downcast_ref::<TooLarge>().is_some() {
        return anyhow::anyhow!("uploading {what} ({}): {err}", size_text(size));
    }
    err
}

/// Uploads `bytes` and returns its blob id: in one request at or under 1 MiB, else as chunks and an assembly.
pub fn upload_bytes(api: &Api, bytes: Vec<u8>) -> Result<String> {
    if bytes.len() > SMALL_OBJECT {
        let (chunks, expected) = upload_chunks(api, &bytes)?;
        return assemble(api, chunks, &expected, "the content");
    }
    let expected = hash_of(&bytes);
    let stored = put_bytes(api, "/objects", bytes)?;
    if stored != expected {
        bail!("the server stored the content as {stored}, expected {expected}");
    }
    Ok(stored)
}

/// Assembles uploaded chunks into a blob and checks it is `expected`.
fn assemble(api: &Api, chunks: Vec<String>, expected: &str, what: &str) -> Result<String> {
    let body = api::AssembleObjectRequest { chunks };
    let put: api::PutObjectResponse = send_retrying(
        api,
        api.request(Method::POST, &api.repo_route("/objects/assemble")?)
            .json(&body),
    )?
    .json()?;
    if put.content != expected {
        bail!(
            "the server assembled {what} as {}, expected {expected}",
            put.content
        );
    }
    Ok(put.content)
}

/// Cuts the content into chunks, reading it once, and returns them with its blob id.
fn pieces_of(file: &mut impl Read, len: u64) -> Result<(Vec<Piece>, String)> {
    let mut whole = ObjectHasher::blob(ALGORITHM, len);
    let mut pieces = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut offset = 0u64;
    let mut eof = false;
    let mut block = vec![0u8; 256 << 10];
    while !(eof && buf.is_empty()) {
        while !eof && buf.len() < MAX_CHUNK {
            let n = file.read(&mut block)?;
            if n == 0 {
                eof = true;
            } else {
                buf.extend_from_slice(block.get(..n).context("a read past its buffer")?);
            }
        }
        let cut = cut_point(&buf);
        let piece = buf.get(..cut).context("a chunk cut past its buffer")?;
        whole.update(piece)?;
        pieces.push(Piece {
            offset,
            len: cut,
            hash: hex::encode(Sha256::digest(piece)),
        });
        offset = offset.saturating_add(u64::try_from(cut)?);
        buf.drain(..cut);
    }
    Ok((pieces, whole.finish()?.to_hex()))
}

/// Those of `hashes` the repository cannot use yet, of blobs and of chunks.
pub fn missing(api: &Api, hashes: &[&str]) -> Result<HashSet<String>> {
    let mut out = HashSet::new();
    for batch in hashes.chunks(HASHES_PER_REQUEST) {
        let body = api::MissingObjectsRequest {
            hashes: batch.iter().map(|h| h.to_string()).collect(),
        };
        let found: api::MissingObjectsResponse = send_retrying(
            api,
            api.request(Method::POST, &api.repo_route("/objects/missing")?)
                .json(&body),
        )?
        .json()?;
        out.extend(found.missing);
    }
    Ok(out)
}

/// Uploads the chunks the server lacks, several at once; `read` gives a chunk's bytes.
fn upload_pieces(
    api: &Api,
    pieces: &[Piece],
    read: impl Fn(&Piece) -> Result<Vec<u8>> + Sync,
) -> Result<()> {
    let hashes: Vec<&str> = pieces.iter().map(|p| p.hash.as_str()).collect();
    let mut need = missing(api, &hashes)?;
    let todo: Vec<&Piece> = pieces.iter().filter(|p| need.remove(&p.hash)).collect();
    crate::packed::in_parallel(&todo, |piece| {
        let stored = put_bytes(api, "/objects/chunk", read(piece)?)?;
        if stored != piece.hash {
            bail!(
                "the server stored a chunk as {stored}, expected {}",
                piece.hash
            );
        }
        Ok(())
    })
}

/// Uploads the chunks of `bytes` the server lacks and returns every chunk's digest in order, for an assembly.
pub fn upload_chunks(api: &Api, bytes: &[u8]) -> Result<(Vec<String>, String)> {
    let (pieces, id) = pieces_of(&mut &bytes[..], u64::try_from(bytes.len())?)?;
    upload_pieces(api, &pieces, |piece| {
        let at = usize::try_from(piece.offset)?;
        let piece = at
            .checked_add(piece.len)
            .and_then(|end| bytes.get(at..end))
            .context("a chunk outside the content")?;
        Ok(piece.to_vec())
    })?;
    Ok((pieces.into_iter().map(|p| p.hash).collect(), id))
}

/// Uploads `path` and returns its blob id. Small files go up whole; larger ones go up as chunks and only the
/// chunks the server lacks are sent, so repeating a failed upload continues where it stopped.
pub fn upload_file(api: &Api, path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let len = file.metadata()?.len();
    let shown = path.display().to_string();
    if let Some(small) = usize::try_from(len).ok().filter(|&l| l <= SMALL_OBJECT) {
        let mut bytes = Vec::with_capacity(small);
        file.read_to_end(&mut bytes)?;
        let expected = hash_of(&bytes);
        let stored = put_bytes(api, "/objects", bytes).map_err(|e| naming(e, &shown, len))?;
        if stored != expected {
            bail!("the server stored {shown} as {stored}, expected {expected}");
        }
        return Ok(stored);
    }
    let (pieces, expected) = pieces_of(&mut file, len)?;
    drop(file);
    upload_pieces(api, &pieces, |piece| {
        let mut file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
        file.seek(SeekFrom::Start(piece.offset))?;
        let mut bytes = vec![0u8; piece.len];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    })
    .map_err(|e| naming(e, &shown, len))?;
    let chunks = pieces.into_iter().map(|p| p.hash).collect();
    assemble(api, chunks, &expected, &shown)
}

/// The partial file of `dest`: the same on every try, and short enough for a name of the greatest length.
fn part_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().unwrap_or_default();
    let hash = hash_of(name.as_encoded_bytes());
    dest.with_file_name(format!(".pyn-part-{}", hash.get(..16).unwrap_or(&hash)))
}

/// Opens the partial file without following a link: appends to a regular file, otherwise starts a new one.
fn open_part(part: &Path, append: bool) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    let regular = std::fs::symlink_metadata(part).is_ok_and(|m| m.is_file());
    if append && regular {
        return options.append(true).open(part);
    }
    match std::fs::remove_file(part) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    options.write(true).create_new(true).open(part)
}

pub fn hash_file(path: &Path) -> Result<String> {
    if crate::localfile::is_symlink(path) {
        bail!("{} became a symbolic link", path.display());
    }
    let mut file = File::open(path)?;
    let mut hasher = ObjectHasher::blob(ALGORITHM, file.metadata()?.len());
    let mut buf = vec![0u8; 256 << 10];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hasher.finish()?.to_hex());
        }
        hasher.update(buf.get(..n).context("a read past its buffer")?)?;
    }
}

/// Downloads `path` at `revision` (the head if `None`) to `dest` through a `.pyn-part-` file, continuing a partial one,
/// and checks the content against the hash the server reports. Returns the revision and the content hash.
pub fn download(
    api: &Api,
    path: &str,
    revision: Option<u64>,
    dest: &Path,
) -> Result<(Option<u64>, String)> {
    fetch_to(api, path, Source::Path(revision), dest)
}

/// [`download`] of the content `id` of `path`, for a version that no revision number names.
pub fn download_object(
    api: &Api,
    path: &str,
    id: &str,
    dest: &Path,
) -> Result<(Option<u64>, String)> {
    fetch_to(api, path, Source::Object(id), dest)
}

enum Source<'a> {
    Path(Option<u64>),
    Object(&'a str),
}

fn fetch_to(
    api: &Api,
    path: &str,
    source: Source<'_>,
    dest: &Path,
) -> Result<(Option<u64>, String)> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let part = part_path(dest);
    for attempt in 0..2 {
        let have =
            std::fs::symlink_metadata(&part).map_or(0, |m| if m.is_file() { m.len() } else { 0 });
        let content = || api.repo_route("/content");
        let mut req = match source {
            Source::Object(id) => api.get(&api.repo_route(route("/objects/{}", &[&id]))?),
            Source::Path(Some(r)) => api
                .get(&content()?)
                .query(&[("path", path)])
                .query(&[("revision", r)]),
            Source::Path(None) => api.on_branch(api.get(&content()?).query(&[("path", path)])),
        };
        if have > 0 {
            req = req.header("range", format!("bytes={have}-"));
        }
        let mut resp = match api.send(req) {
            Ok(r) => r,
            Err(_) if have > 0 && attempt == 0 => {
                let _ = std::fs::remove_file(&part);
                continue;
            }
            Err(e) => return Err(e),
        };
        let found = resp
            .header(api::REVISION_HEADER)
            .and_then(|v| v.parse().ok());
        let expected = match source {
            Source::Object(id) => Some(id.to_string()),
            Source::Path(_) => resp.header(api::CONTENT_HASH_HEADER).map(str::to_string),
        };
        let appending = resp.status == 206;
        let mut out =
            open_part(&part, appending).with_context(|| format!("writing {}", part.display()))?;
        resp.copy_to(&mut out)?;
        out.flush()?;
        drop(out);
        let actual = hash_file(&part)?;
        if expected.as_deref().is_some_and(|e| e != actual) {
            let _ = std::fs::remove_file(&part);
            if attempt == 0 {
                continue;
            }
            bail!("the downloaded content of {path} does not match its hash");
        }
        crate::platform::replace_file(&part, dest)
            .with_context(|| format!("writing {}", dest.display()))?;
        return Ok((found, actual));
    }
    bail!("could not download {path}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{Call, Reply, Transport};

    /// Answers every request with one status, content type and body.
    struct Answer(u16, &'static str, &'static str);

    impl Transport for Answer {
        fn send(&self, _: Call) -> Result<Reply> {
            let headers = vec![("content-type".to_string(), self.1.to_string())];
            Ok(Reply::new(
                self.0,
                headers,
                Box::new(std::io::Cursor::new(self.2.as_bytes().to_vec())),
            ))
        }
    }

    fn api(answer: Answer) -> Api {
        Api {
            transport: Box::new(answer),
            base: String::new(),
            token: None,
            user: None,
            repo: Some("o/r".into()),
            branch: None,
            follows_upstream: false,
            on_git: false,
            part_size: DEFAULT_PART_SIZE,
        }
    }

    fn refusal(answer: Answer) -> String {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("huge.mp4");
        std::fs::write(&file, vec![7u8; 1000]).unwrap();
        let err = upload_file(&api(answer), &file).unwrap_err().to_string();
        assert!(err.contains("huge.mp4 (1000 bytes)"), "{err}");
        err
    }

    #[test]
    fn a_413_without_the_servers_body_is_blamed_on_the_front() {
        let err = refusal(Answer(
            413,
            "text/html",
            "<html>413 Request Entity Too Large</html>",
        ));
        assert!(
            err.contains("proxy or tunnel in front of the pyn server"),
            "{err}"
        );
        assert!(err.contains(LIMITS_DOC), "{err}");
    }

    #[test]
    fn a_413_with_the_servers_body_is_the_servers_refusal() {
        let body = r#"{"code":"object_too_large","message":"the object is over 16 GiB"}"#;
        let err = refusal(Answer(413, "application/json", body));
        assert!(
            err.contains("the pyn server refused it: object_too_large (413)"),
            "{err}"
        );
        assert!(!err.contains("in front of"), "{err}");
    }

    #[test]
    fn part_sizes_read_with_binary_units_and_hold_a_chunk() {
        assert_eq!(parse_part_size("32MiB").unwrap(), 32 << 20);
        assert_eq!(parse_part_size("8m").unwrap(), 8 << 20);
        assert_eq!(parse_part_size("1GiB").unwrap(), 1 << 30);
        assert_eq!(parse_part_size("5000000").unwrap(), 5_000_000);
        assert!(parse_part_size("1MiB").is_err());
        assert!(parse_part_size("lots").is_err());
        assert!(parse_part_size("32 TB").is_err());
    }
}
