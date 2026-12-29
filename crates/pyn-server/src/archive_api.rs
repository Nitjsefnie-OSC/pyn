//! Downloading a branch, tag or commit as a ZIP archive, streamed as it is written.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderName, HeaderValue, header};
use axum::response::Response;
use pyn_core::sync::Locked;
use pyn_core::{ARCHIVE_PAGE, FileMode, HeadFile, ReadAt, RepoPath, RepoService};
use pyn_proto as api;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::caller::RepoReader;
use crate::client::Client;
use crate::extract::Query;
use crate::request_limits::WriteSlots;
use crate::{ApiResult, AppState, RepoAddress, content_type};

const CHUNK: usize = 64 * 1024;
/// Chunks written ahead of a slow client.
const CHUNKS_AHEAD: usize = 4;
/// Entries from this size carry zip64 sizes, so a deflated one that grows past 4 GiB stays valid.
const ZIP64_FROM: u64 = 1 << 31;

#[derive(Deserialize)]
pub(crate) struct ArchiveQuery {
    branch: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
}

/// Download an archive of the files
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Files and policy", path = "/v1/repos/{owner}/{name}/archive",
    params(RepoAddress,
           ("branch" = Option<String>, Query, description = "the branch to download; the default branch if omitted"),
           ("ref" = Option<String>, Query, description = "a branch, tag or commit id (or unique abbreviation) to download, tried in that order; excludes branch")),
    responses((status = 200, content_type = "application/zip", body = inline(ArchiveBody), description = "a ZIP of every file at the ref under one folder named like the file, `Content-Disposition: attachment; filename=\"<owner>-<repo>-<ref>.zip\"` (characters other than letters, digits, `.`, `_` and `-` become `-`). Streamed: a failure after the first byte ends the response early instead of completing the archive. Carries `X-Pyn-Ref-Kind` and `X-Pyn-Ref-Commit` as `content` does"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for ref with branch, ambiguous_commit for a ref abbreviating several commits"),
              (status = 404, body = api::ErrorBody, description = "branch_not_found, or ref_not_found when ref names no branch, tag or commit"),
              (status = 413, body = api::ErrorBody, description = "archive_too_large: more files or content bytes than the server's archive limits"),
              (status = 429, body = api::ErrorBody, description = "too_many_attempts: the caller downloaded too many archives in the last minute; Retry-After says how many seconds to wait")))]
pub(crate) async fn download_archive(
    State(s): State<AppState>,
    RepoReader { repo, identity, .. }: RepoReader,
    Client(client): Client,
    Extension(slots): Extension<WriteSlots>,
    Query(q): Query<ArchiveQuery>,
) -> ApiResult<Response> {
    s.access
        .limit_archive(identity.as_ref().map(|i| &i.user), client.as_deref())
        .await?;
    let slot = slots.acquire().await?;
    let at = repo
        .service
        .read_at(q.branch.as_deref(), q.reference.as_deref())
        .await?;
    repo.service
        .archive_size(&at, s.repos.archive_limits())
        .await?;
    let stem = archive_stem(repo.record.owner.as_str(), &repo.record.name, &at.name);
    let (tx, rx) = mpsc::channel(CHUNKS_AHEAD);
    tokio::spawn(crate::observe::follow(write_archive(
        repo.service.clone(),
        at.clone(),
        stem.clone(),
        tx,
        slot,
        slots.stall_limit(),
    )));
    let body = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    let mut res = Response::new(Body::from_stream(body));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        content_type::attachment(&format!("{stem}.zip")),
    );
    content_type::harden(h);
    h.insert(
        HeaderName::from_static(api::REF_KIND_HEADER),
        HeaderValue::from_static(at.kind.as_str()),
    );
    if let Some(commit) = at.commit {
        h.insert(
            HeaderName::from_static(api::REF_COMMIT_HEADER),
            content_type::ascii_header(&commit.to_hex()),
        );
    }
    Ok(res)
}

/// The response body: ZIP bytes.
struct ArchiveBody;

impl utoipa::PartialSchema for ArchiveBody {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::ObjectBuilder::new()
            .schema_type(utoipa::openapi::schema::Type::String)
            .format(Some(utoipa::openapi::SchemaFormat::KnownFormat(
                utoipa::openapi::KnownFormat::Binary,
            )))
            .into()
    }
}

impl utoipa::ToSchema for ArchiveBody {}

/// `<owner>-<repo>-<ref>`, with every character but ASCII letters, digits, `.`, `_` and `-` replaced by `-`.
pub(crate) fn archive_stem(owner: &str, repo: &str, reference: &str) -> String {
    format!("{owner}-{repo}-{reference}")
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '-',
        })
        .collect()
}

/// The entry name for `path` under the `stem` folder; `None` for anything that could leave it.
pub(crate) fn entry_name(stem: &str, path: &RepoPath) -> Option<String> {
    let path = path.as_str();
    let safe = !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', '\0'])
        && path.split('/').all(|seg| !matches!(seg, "" | "." | ".."))
        && !path.split('/').next().is_some_and(|seg| seg.ends_with(':'));
    safe.then(|| format!("{stem}/{path}"))
}

/// Text is deflated; other content is usually compressed already and is stored. Symlinks become plain files that
/// hold their target, so extracting never follows one.
fn entry_options(
    file: &HeadFile,
    len: u64,
    committed: Option<chrono::DateTime<chrono::Utc>>,
) -> SimpleFileOptions {
    let method = if content_type::for_path(file.path.as_str()).starts_with("text/") {
        CompressionMethod::Deflated
    } else {
        CompressionMethod::Stored
    };
    let mode = match file.file_mode {
        FileMode::Executable => 0o755,
        _ => 0o644,
    };
    let options = SimpleFileOptions::default()
        .compression_method(method)
        .unix_permissions(mode)
        .large_file(len >= ZIP64_FROM);
    let written = file.revision.as_ref().map(|r| r.created_at).or(committed);
    match written.and_then(dos_time) {
        Some(t) => options.last_modified_time(t),
        None => options,
    }
}

fn dos_time(at: chrono::DateTime<chrono::Utc>) -> Option<zip::DateTime> {
    use chrono::{Datelike, Timelike};
    zip::DateTime::from_date_and_time(
        u16::try_from(at.year()).ok()?,
        u8::try_from(at.month()).ok()?,
        u8::try_from(at.day()).ok()?,
        u8::try_from(at.hour()).ok()?,
        u8::try_from(at.minute()).ok()?,
        u8::try_from(at.second()).ok()?,
    )
    .ok()
}

/// What the ZIP writer has produced and not yet sent; drained after every write, so it holds about one chunk.
#[derive(Clone, Default)]
struct Spool(Arc<Mutex<Vec<u8>>>);

impl Spool {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.locked())
    }
}

impl Write for Spool {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.locked().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn write_archive(
    service: Arc<RepoService>,
    at: ReadAt,
    stem: String,
    tx: mpsc::Sender<io::Result<Bytes>>,
    _slot: OwnedSemaphorePermit,
    stall: Option<Duration>,
) {
    if let Err(e) = build(&service, &at, &stem, &tx, stall).await {
        if tx.is_closed() {
            return;
        }
        tracing::warn!(error = %e, archive = %stem, "archive download stopped");
        let failure = tx.send(Err(e));
        match stall {
            Some(t) => drop(tokio::time::timeout(t, failure).await),
            None => drop(failure.await),
        }
    }
}

async fn build(
    service: &RepoService,
    at: &ReadAt,
    stem: &str,
    tx: &mpsc::Sender<io::Result<Bytes>>,
    stall: Option<Duration>,
) -> io::Result<()> {
    let spool = Spool::default();
    let mut zip = ZipWriter::new_stream(spool.clone());
    let mut buf = vec![0; CHUNK];
    let mut after = None;
    // The time of a file with no revision, as `git archive` stamps every file.
    let committed = match at.commit {
        Some(id) => Some(
            service
                .get_commit(&id)
                .await
                .map_err(io::Error::other)?
                .created_at,
        ),
        None => None,
    };
    loop {
        let page = service
            .archive_page(at, after.as_ref(), ARCHIVE_PAGE)
            .await
            .map_err(io::Error::other)?;
        let Some(last) = page.last() else { break };
        after = Some(last.path.clone());
        for rev in &page {
            let name = entry_name(stem, &rev.path).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} cannot be an archive entry", rev.path),
                )
            })?;
            let read = service.archive_read(rev).await.map_err(io::Error::other)?;
            zip.start_file(name, entry_options(rev, read.total, committed))
                .map_err(io::Error::other)?;
            let mut reader = read.reader;
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                let chunk = buf
                    .get(..n)
                    .ok_or_else(|| io::Error::other("a read past its buffer"))?;
                zip.write_all(chunk)?;
                send(&spool, tx, stall).await?;
            }
        }
    }
    zip.finish().map_err(io::Error::other)?;
    send(&spool, tx, stall).await
}

/// Hands a chunk to the response; a client that takes none for `stall` is cut off so it cannot hold the slot.
async fn send(
    spool: &Spool,
    tx: &mpsc::Sender<io::Result<Bytes>>,
    stall: Option<Duration>,
) -> io::Result<()> {
    let bytes = spool.take();
    if bytes.is_empty() {
        return Ok(());
    }
    let sent = tx.send(Ok(Bytes::from(bytes)));
    let sent = match stall {
        Some(t) => tokio::time::timeout(t, sent)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the client stopped reading"))?,
        None => sent.await,
    };
    sent.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the client went away"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stem_keeps_only_safe_characters() {
        assert_eq!(archive_stem("alice", "game", "main"), "alice-game-main");
        assert_eq!(
            archive_stem("acme", "game", "feature/x y\"z"),
            "acme-game-feature-x-y-z"
        );
        assert_eq!(archive_stem("a", "b", "v1.0_rc-1"), "a-b-v1.0_rc-1");
        assert_eq!(
            archive_stem("a", "b", "ünï"),
            "a-b--n-",
            "non-ASCII is replaced"
        );
    }

    #[test]
    fn entry_names_stay_inside_the_folder() {
        let named = |p: &str| entry_name("s", &RepoPath::from_stored(p).unwrap());
        assert_eq!(named("a/b.txt").as_deref(), Some("s/a/b.txt"));
        assert_eq!(named(".pyn/pyn.toml").as_deref(), Some("s/.pyn/pyn.toml"));
        assert_eq!(named("a..b/c").as_deref(), Some("s/a..b/c"));
        assert_eq!(named("C:/x"), None, "a drive letter");
        assert!(RepoPath::from_stored("../x").is_err());
        assert!(RepoPath::from_stored("/x").is_err());
        assert!(RepoPath::from_stored("a\\..\\x").is_err());
    }
}
