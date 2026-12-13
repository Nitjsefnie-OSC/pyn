//! Receiving client-built commits, listing what a client lacks, and reading a blob by id.

use crate::extract::Path;
use crate::json::Json;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pyn_core::repositories::OpenRepo;
use pyn_core::{FetchQuery, ObjectId, Principal, PushObjects, Pushed, PynError};
use pyn_proto as api;

use crate::caller::{RepoCaller, RepoReader};
use crate::request_limits::WriteSlots;
use crate::self_service_api::{annotate, annotate_revisions};
use crate::{
    ApiResult, AppState, FileContent, RepoAddress, lock_dto, parse_object_id, parse_range,
    range_not_satisfiable, revision_dto, stranded_dto,
};

/// The largest push body: the encoded commits and trees, never file content.
pub(crate) const MAX_PUSH_BYTES: usize = 64 * 1024 * 1024;

/// Reads and parses a body only after the caller is authorized; over `limit` bytes is `object_too_large`.
async fn read_json<T: serde::de::DeserializeOwned>(
    body: Body,
    limit: usize,
) -> Result<T, PynError> {
    let bytes = axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| PynError::ObjectTooLarge {
            limit: limit as u64,
        })?;
    serde_json::from_slice(&bytes)
        .map_err(|e| PynError::InvalidRequest(format!("the request body is not valid: {e}")))
}

/// `api::PushRequest` with each object decoded as it is parsed, so no base64 copy is held.
#[derive(serde::Deserialize)]
struct DecodedPush {
    branch: Option<String>,
    commits: Vec<DecodedObject>,
    trees: Vec<DecodedObject>,
}

#[derive(serde::Deserialize)]
struct DecodedObject {
    id: String,
    data: Base64,
}

/// The bytes of a base64 string, `None` when it is not base64: refused once the whole body has parsed.
struct Base64(Option<Vec<u8>>);

impl<'de> serde::Deserialize<'de> for Base64 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Decode;
        impl serde::de::Visitor<'_> for Decode {
            type Value = Base64;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Base64, E> {
                Ok(Base64(STANDARD.decode(text).ok()))
            }
        }
        d.deserialize_str(Decode)
    }
}

fn objects_of(
    algorithm: pyn_core::Algorithm,
    objects: Vec<DecodedObject>,
) -> Result<Vec<(ObjectId, Vec<u8>)>, PynError> {
    objects
        .into_iter()
        .map(|o| {
            let bytes = o.data.0.ok_or_else(|| {
                PynError::InvalidRequest(format!("the data of {} is not base64", o.id))
            })?;
            Ok((parse_object_id(algorithm, &o.id)?, bytes))
        })
        .collect()
}

/// Push commits to a branch
///
/// Append client-built commits to a branch, all or none. A branch the server lacks is created by the push.
#[utoipa::path(post, tag = "Data transfer", path = "/v1/repos/{owner}/{name}/push", params(RepoAddress), request_body = api::PushRequest, responses(
    (status = 200, body = api::PushResponse),
    (status = 409, body = api::ErrorBody, description = "path_collision when the write adds another spelling of a path the branch has; branch_exists when a new branch name clashes with an existing branch; not_fast_forward when the pushed history does not contain the branch's head, or its first commit is not on the branch (or a racing push won); merge_conflict when a merge commit leaves a diverged exclusive path unresolved; lock_required for an existing exclusive file the push changes without the pusher's live lock; lock_held for an exclusive path someone else holds a live lock on, or that a merge commit or a move onto known commits takes while someone else holds it; stale_base; storage_limit_reached; review_required when the default branch needs approvals and the caller is not a repository administrator; policy_changed when a policy commit or a review rule change landed while the write was checked (send it again)"),
    (status = 400, body = api::ErrorBody, description = "invalid_request for an invalid new branch name; push_invalid when the first commit of a new branch is not a child of a commit the repository has on a repository with history, for an id that does not match its bytes, bytes that are not a git object, a missing tree, a merge of a commit the repository does not have and the push does not carry, a commit no merge of the push reaches, or a commit already stored; object_missing for a blob that was not uploaded; invalid_path for a path no client can write (docs/concepts/enforcement.md); invalid_request for an empty push or bad base64; invalid_rules for a policy file on the default branch that does not validate"),
    (status = 413, body = api::ErrorBody, description = "push_too_large: a commit changes more than 10000 files, or the commits of the push change more than 50000 in all; object_too_large for a body over 64 MiB"),
    (status = 422, body = api::ErrorBody, description = "push_unsupported: a commit with more than two parents or the same parent twice, a submodule, an empty commit, the removal of the policy file from the default branch, or a policy change on a merged branch"),
    (status = 404, body = api::ErrorBody, description = "commit_not_found for an unknown parent"),
    (status = 403, body = api::ErrorBody, description = "forbidden without the checkin permission, or without the policy permission for a commit that changes the policy file on the default branch"),
    (status = 429, body = api::ErrorBody, description = "uploads_busy: too many uploads by this user or on the server; Retry-After says how many seconds to wait"),
))]
pub(crate) async fn push(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Extension(slots): Extension<WriteSlots>,
    body: Body,
) -> ApiResult<Json<api::PushResponse>> {
    let _permit = s.repos.upload_permit(&who.user)?;
    let req = read_json::<DecodedPush>(body, MAX_PUSH_BYTES).await?;
    let branch = &repo
        .service
        .branch_or_default(req.branch.as_deref())
        .await?;
    let objects = PushObjects {
        commits: objects_of(repo.service.algorithm(), req.commits)?,
        trees: objects_of(repo.service.algorithm(), req.trees)?,
    };
    let _slot = slots.acquire().await?;
    let pushed = repo
        .service
        .push_commits_recorded(&who, branch, objects)
        .await?;
    push_response(&s, (&repo, &who), branch, pushed, api::PushRevisions::All).await
}

/// The answer to an accepted push: the branch's head and the revisions, stranded versions and locks it made, the
/// revisions in full or as each path's last one.
pub(crate) async fn push_response(
    s: &AppState,
    (repo, who): (&OpenRepo, &Principal),
    branch: &str,
    pushed: Pushed,
    listed: api::PushRevisions,
) -> ApiResult<Json<api::PushResponse>> {
    let head = repo
        .service
        .head_of(branch)
        .await?
        .ok_or_else(|| PynError::BranchNotFound(branch.to_string()))?;
    let (mut revisions, mut paths, mut counts) = (Vec::new(), Vec::new(), None);
    match listed {
        api::PushRevisions::All => {
            revisions = pushed.revisions.into_iter().map(revision_dto).collect();
            annotate_revisions(s, &mut revisions).await?;
        }
        api::PushRevisions::Paths => {
            counts = Some(api::PushCounts {
                commits: pushed.commits as u64,
                revisions: pushed.revisions.len() as u64,
            });
            paths = last_per_path(pushed.revisions);
        }
    }
    let viewer = who.claimant();
    let mut stranded: Vec<_> = pushed.stranded.into_iter().map(stranded_dto).collect();
    annotate(s, &mut stranded).await?;
    Ok(Json(api::PushResponse {
        branch: branch.to_string(),
        head: head.to_hex(),
        created: pushed.created,
        revisions,
        stranded,
        released_locks: pushed
            .released_locks
            .into_iter()
            .map(|l| lock_dto(l, &viewer))
            .collect(),
        paths,
        counts,
    }))
}

/// Each path's last revision, by path, with the mode it was made under (exclusive, the default, if unrecorded).
fn last_per_path(revisions: Vec<pyn_core::Revision>) -> Vec<api::PushedPath> {
    let mut last = std::collections::BTreeMap::new();
    for rev in revisions {
        let mode = rev.mode.unwrap_or(pyn_core::Mode::Exclusive);
        last.insert(rev.path.to_string(), (rev.id.0, rev.deleted, mode));
    }
    last.into_iter()
        .map(|(path, (revision, deleted, mode))| api::PushedPath {
            path,
            revision,
            mode: crate::mode_dto(mode),
            deleted,
        })
        .collect()
}

/// The commits and trees a client lacks, oldest first, a page at a time
#[utoipa::path(post, tag = "Data transfer", path = "/v1/repos/{owner}/{name}/fetch", params(RepoAddress), request_body = api::FetchRequest, responses(
    (status = 200, body = api::FetchResponse),
    (status = 400, body = api::ErrorBody, description = "invalid_request for a malformed id, a cursor this fetch did not give or too many haves"),
    (status = 404, body = api::ErrorBody, description = "branch_not_found for a branch the repository does not have"),
))]
pub(crate) async fn fetch(
    State(s): State<AppState>,
    RepoReader { repo, .. }: RepoReader,
    Json(req): Json<api::FetchRequest>,
) -> ApiResult<Json<api::FetchResponse>> {
    let query = FetchQuery {
        branches: req.branches,
        haves: req
            .haves
            .iter()
            .map(|h| parse_object_id(repo.service.algorithm(), h))
            .collect::<Result<_, _>>()?,
        cursor: req.cursor,
        limit: req.limit.map(|l| l as usize),
    };
    let page = repo.service.fetch(&query).await?;
    let encode = |bytes: &[u8]| STANDARD.encode(bytes);
    let mut commits = Vec::new();
    for c in page.commits {
        let mut pointers: Vec<_> = c.pointers.into_iter().map(revision_dto).collect();
        annotate_revisions(&s, &mut pointers).await?;
        commits.push(api::FetchCommit {
            id: c.id.to_hex(),
            data: encode(&c.raw),
            pointers,
            trees: c
                .trees
                .iter()
                .map(|(id, body)| api::PushObject {
                    id: id.to_hex(),
                    data: encode(body),
                })
                .collect(),
        });
    }
    Ok(Json(api::FetchResponse {
        refs: page
            .refs
            .into_iter()
            .map(|(branch, head)| api::FetchRef {
                branch,
                head: head.map(|h| h.to_hex()),
            })
            .collect(),
        commits,
        next: page.next,
    }))
}

/// Download a stored object
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Data transfer", path = "/v1/repos/{owner}/{name}/objects/{id}",
    params(RepoAddress, ("id" = String, Path, description = "the blob's git id")),
    responses((status = 200, content_type = "application/octet-stream", body = inline(FileContent)),
              (status = 206, content_type = "application/octet-stream", body = inline(FileContent), description = "the part named by a single-range `Range: bytes=` header"),
              (status = 416, description = "the range lies outside the content; `Content-Range: bytes */<length>`"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a malformed id"),
              (status = 404, body = api::ErrorBody, description = "object_not_found when no revision of the repository has the blob")))]
pub(crate) async fn get_object(
    headers: HeaderMap,
    RepoReader { repo, .. }: RepoReader,
    Path((_, _, id)): Path<(String, String, String)>,
) -> ApiResult<Response> {
    let id = parse_object_id(repo.service.algorithm(), &id)?;
    let wanted = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok());
    let range = match wanted {
        Some(text) => {
            let found = repo.service.read_blob(&id, Some(0..0)).await?;
            match parse_range(text, found.total) {
                Some(r) => Some(r),
                None => return Ok(range_not_satisfiable(found.total)),
            }
        }
        None => None,
    };
    let found = repo.service.read_blob(&id, range.clone()).await?;
    let mut res = Response::new(axum::body::Body::from_stream(
        tokio_util::io::ReaderStream::new(found.reader),
    ));
    if range.is_some() {
        *res.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    let h = res.headers_mut();
    h.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static(crate::content_type::BINARY),
    );
    crate::content_type::harden(h);
    h.insert(
        axum::http::HeaderName::from_static(api::CONTENT_HASH_HEADER),
        crate::content_type::ascii_header(&id.to_hex()),
    );
    h.insert(
        axum::http::header::ACCEPT_RANGES,
        HeaderValue::from_static("bytes"),
    );
    h.insert(
        axum::http::header::CONTENT_LENGTH,
        HeaderValue::from(found.range.end.saturating_sub(found.range.start)),
    );
    if range.is_some() {
        let content_range = format!(
            "bytes {}-{}/{}",
            found.range.start,
            found.range.end.saturating_sub(1),
            found.total
        );
        h.insert(
            axum::http::header::CONTENT_RANGE,
            crate::content_type::ascii_header(&content_range),
        );
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<DecodedPush, PynError> {
        serde_json::from_str(json).map_err(|e| PynError::InvalidRequest(e.to_string()))
    }

    #[test]
    fn the_wire_type_parses_with_its_objects_decoded() {
        let object = |data: &[u8]| api::PushObject {
            id: "ab".repeat(32),
            data: STANDARD.encode(data),
        };
        let sent = api::PushRequest {
            branch: Some("topic".into()),
            commits: vec![object(b"commit")],
            trees: vec![object(&[0, 255, 63, 62])],
        };
        // `\/` is an escaped slash, which serde cannot borrow from the body.
        let text = serde_json::to_string(&sent).unwrap().replace('/', "\\/");
        let got = parse(&text).unwrap();
        assert_eq!(got.branch.as_deref(), Some("topic"));
        assert_eq!(
            objects_of(pyn_core::Algorithm::Sha256, got.commits).unwrap()[0].1,
            b"commit"
        );
        assert_eq!(
            objects_of(pyn_core::Algorithm::Sha256, got.trees).unwrap()[0].1,
            [0, 255, 63, 62]
        );
    }

    #[test]
    fn bad_base64_names_its_object_after_the_body_parses() {
        let got = parse(r#"{"commits":[{"id":"c1","data":"!"}],"trees":[]}"#).unwrap();
        let refused = objects_of(pyn_core::Algorithm::Sha256, got.commits)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("the data of c1 is not base64"),
            "{refused}"
        );
        assert!(parse(r#"{"commits":[{"id":"c1","data":1}],"trees":[]}"#).is_err());
    }
}
