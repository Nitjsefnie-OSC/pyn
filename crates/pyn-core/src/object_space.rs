//! Where objects live (decision #1393): one space per repository area and one per owner's avatars, inside a single
//! store. Keys carry ids, never names, so a rename moves nothing: `<owner>/<repo>/chunks|manifests|lfs/<hash>` and
//! `<owner>/avatars/<hash>`.

use std::sync::Arc;

use async_trait::async_trait;

use crate::error::{PynError, Result};
use crate::object::{KeyPage, ObjectStore, StoredKey, StoredKind};
use crate::types::{AccountId, RepoId};

/// The object every store root holds once it uses this layout.
pub const LAYOUT_MARKER: &str = ".pyn-layout";

/// What the layout marker holds; the number is the layout's version.
pub const LAYOUT_BODY: &[u8] = b"pyn-object-layout 1\n";

/// The record of the hash a store's keys are derived with. Separate from the marker, whose bytes earlier releases compare.
pub const HASH_RECORD: &str = ".pyn-hash";

pub const HASH_BODY: &[u8] = b"pyn-object-hash sha256\n";

/// Why a store with objects and no marker is refused.
pub const FLAT_LAYOUT_REFUSAL: &str =
    "flat-layout store from an earlier release; use a new bucket or data directory";

const AVATARS: &str = "avatars";
const CHUNKS: &str = "chunks";
const MANIFESTS: &str = "manifests";
const LFS: &str = "lfs";
const UPLOADS: &str = "uploads";

/// A repository's place in the store: its owner's account id and its repository id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoScope {
    pub owner: AccountId,
    pub repo: RepoId,
}

impl RepoScope {
    pub fn new(owner: AccountId, repo: RepoId) -> Self {
        Self { owner, repo }
    }
}

/// The name of one resumable upload's folder: 128 random bits the server draws, never a client's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UploadId([u8; 16]);

impl UploadId {
    pub fn random() -> Result<Self> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|e| PynError::Storage(format!("no randomness: {e}")))?;
        Ok(Self(bytes))
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(text: &str) -> Option<Self> {
        let bytes: [u8; 16] = hex::decode(text).ok()?.try_into().ok()?;
        Some(Self(bytes))
    }
}

impl std::fmt::Display for UploadId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// What a repository keeps apart: file content (chunks and manifests), Git LFS objects, and the parts of one
/// unfinished resumable upload, which are never content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Area {
    Content,
    Lfs,
    Upload(UploadId),
}

/// One key space inside the store.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Space {
    Repo(RepoScope, Area),
    Avatars(AccountId),
}

/// Where a stored key sits: a directory under the store root and a file name in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub dir: String,
    pub name: String,
}

impl Location {
    /// The key without a shard directory, as an S3 key relative to the store prefix.
    pub fn flat(&self) -> String {
        format!("{}/{}", self.dir, self.name)
    }
}

impl Space {
    pub fn repo(scope: &RepoScope, area: Area) -> Self {
        Self::Repo(scope.clone(), area)
    }

    /// The prefix every key of the space (and of the repository's other area) starts with, ending in `/`.
    pub fn root(&self) -> String {
        match self {
            Self::Repo(scope, _) => format!(
                "{}/{}/",
                segment(scope.owner.as_str()),
                segment(scope.repo.as_str())
            ),
            Self::Avatars(owner) => format!("{}/{AVATARS}/", segment(owner.as_str())),
        }
    }

    /// The prefix a removal of the space takes: its own folder for one upload, else the whole `root`.
    pub fn folder(&self) -> String {
        match self {
            Self::Repo(_, Area::Upload(id)) => format!("{}{UPLOADS}/{id}/", self.root()),
            _ => self.root(),
        }
    }

    /// The directory and file name `key` has in this space; `None` for a manifest in a space that keeps none.
    pub fn locate(&self, key: &StoredKey) -> Option<Location> {
        let root = self.root();
        let hex = key.id.to_hex();
        let (dir, name) = match (self, key.kind) {
            (Self::Repo(_, Area::Content), StoredKind::Object) => (CHUNKS, hex),
            (Self::Repo(_, Area::Content), StoredKind::Manifest) => (MANIFESTS, hex),
            (Self::Repo(_, Area::Lfs), StoredKind::Object) => (LFS, hex),
            (Self::Repo(_, Area::Lfs), StoredKind::Manifest) => (LFS, format!("{hex}.cm")),
            (Self::Repo(_, Area::Upload(id)), StoredKind::Object) => {
                return Some(Location {
                    dir: format!("{root}{UPLOADS}/{id}"),
                    name: hex,
                });
            }
            (Self::Repo(_, Area::Upload(id)), StoredKind::Manifest) => {
                return Some(Location {
                    dir: format!("{root}{UPLOADS}/{id}"),
                    name: format!("{hex}.cm"),
                });
            }
            (Self::Avatars(_), StoredKind::Object) => {
                return Some(Location {
                    dir: root.trim_end_matches('/').to_string(),
                    name: hex,
                });
            }
            (Self::Avatars(_), StoredKind::Manifest) => return None,
        };
        Some(Location {
            dir: format!("{root}{dir}"),
            name,
        })
    }

    /// The space and key a path under the store root names; a shard directory (`ab/cdef...`) is accepted.
    pub fn parse(path: &str) -> Option<(Self, StoredKey)> {
        let parts: Vec<&str> = path.split('/').collect();
        let owner = AccountId::new(unsegment(parts.first()?)?);
        let second = parts.get(1)?;
        if *second == AVATARS {
            let name = join_shard(parts.get(2..)?)?;
            let key = StoredKey::from_name(&name).filter(|k| k.kind == StoredKind::Object)?;
            return Some((Self::Avatars(owner), key));
        }
        let scope = RepoScope::new(owner, RepoId::new(unsegment(second)?));
        let kind = *parts.get(2)?;
        if kind == UPLOADS {
            let id = UploadId::from_hex(parts.get(3)?)?;
            let key = StoredKey::from_name(&join_shard(parts.get(4..)?)?)?;
            return Some((Self::Repo(scope, Area::Upload(id)), key));
        }
        let name = join_shard(parts.get(3..)?)?;
        let key = StoredKey::from_name(&name)?;
        let (area, key) = match (kind, key.kind) {
            (CHUNKS, StoredKind::Object) => (Area::Content, key),
            (MANIFESTS, StoredKind::Object) => (
                Area::Content,
                StoredKey {
                    id: key.id,
                    kind: StoredKind::Manifest,
                },
            ),
            (LFS, _) => (Area::Lfs, key),
            _ => return None,
        };
        Some((Self::Repo(scope, area), key))
    }
}

fn join_shard(rest: &[&str]) -> Option<String> {
    match rest {
        [name] => Some((*name).to_string()),
        [shard, name] if shard.len() == 2 => Some(format!("{shard}{name}")),
        _ => None,
    }
}

/// An id as one path segment: letters, digits, `_` and `-` as they are, anything else as `%XX`, nothing as `%`.
pub fn segment(id: &str) -> String {
    if id.is_empty() {
        return "%".into();
    }
    if id == AVATARS {
        return "%61vatars".into();
    }
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The id a `segment` stands for.
pub fn unsegment(segment: &str) -> Option<String> {
    if segment == "%" {
        return Some(String::new());
    }
    let mut out = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hi = bytes.next()?;
            let lo = bytes.next()?;
            let pair = [hi, lo];
            let hex = std::str::from_utf8(&pair).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
        } else if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            out.push(b);
        } else {
            return None;
        }
    }
    String::from_utf8(out).ok()
}

/// One page of `ObjectBackend::list_all`; `next` is the cursor for the following page, `None` after the last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacePage {
    pub keys: Vec<(Space, StoredKey)>,
    pub next: Option<String>,
}

/// An object store laid out by `Space`. `store` hands out the `ObjectStore` over one space; the other calls work on
/// whole prefixes, on the server side where the backend can.
#[async_trait]
pub trait ObjectBackend: Send + Sync {
    fn store(&self, space: &Space) -> Arc<dyn ObjectStore>;

    /// Up to `limit` stored keys of every space after the opaque cursor `after`; each key once, in no promised order.
    async fn list_all(&self, after: Option<&str>, limit: usize) -> Result<SpacePage>;

    /// Copies the raw `keys` from one space to another; a key the destination already holds is left alone.
    async fn copy_keys(&self, from: &Space, to: &Space, keys: &[StoredKey]) -> Result<()>;

    /// Removes everything under the space's root, which for a repository is both of its areas.
    async fn delete_root(&self, space: &Space) -> Result<()>;

    async fn read_marker(&self) -> Result<Option<Vec<u8>>>;

    async fn write_marker(&self, body: &[u8]) -> Result<()>;

    async fn read_hash_record(&self) -> Result<Option<Vec<u8>>>;

    /// Writes the record unless there is one.
    async fn write_hash_record(&self, body: &[u8]) -> Result<()>;

    /// Whether the store holds anything besides its marker and hash record.
    async fn holds_objects(&self) -> Result<bool>;

    /// Removes a repository's objects.
    async fn delete_repo(&self, scope: &RepoScope) -> Result<()> {
        self.delete_root(&Space::repo(scope, Area::Content)).await
    }

    /// Copies every key of both areas of `from` into `to`.
    async fn copy_repo(&self, from: &RepoScope, to: &RepoScope) -> Result<()> {
        for area in [Area::Content, Area::Lfs] {
            let (src, dst) = (Space::repo(from, area), Space::repo(to, area));
            let store = self.store(&src);
            let mut after: Option<String> = None;
            loop {
                let KeyPage { keys, next } = store.list_keys(after.as_deref(), 500).await?;
                self.copy_keys(&src, &dst, &keys).await?;
                match next {
                    Some(n) => after = Some(n),
                    None => break,
                }
            }
        }
        Ok(())
    }

    /// A transfer to another owner: copies the repository's keys, then removes the old ones.
    async fn move_repo(&self, from: &RepoScope, to: &RepoScope) -> Result<()> {
        if from == to {
            return Ok(());
        }
        self.copy_repo(from, to).await?;
        self.delete_repo(from).await
    }
}

type StoreMap = Box<dyn Fn(Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore> + Send + Sync>;

/// A backend whose stores are the inner backend's, each passed through `map`: a way to wrap every space's store.
pub struct MappedBackend {
    inner: Arc<dyn ObjectBackend>,
    map: StoreMap,
}

impl MappedBackend {
    pub fn new(
        inner: Arc<dyn ObjectBackend>,
        map: impl Fn(Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner,
            map: Box::new(map),
        }
    }
}

#[async_trait]
impl ObjectBackend for MappedBackend {
    fn store(&self, space: &Space) -> Arc<dyn ObjectStore> {
        (self.map)(self.inner.store(space))
    }

    async fn list_all(&self, after: Option<&str>, limit: usize) -> Result<SpacePage> {
        self.inner.list_all(after, limit).await
    }

    async fn copy_keys(&self, from: &Space, to: &Space, keys: &[StoredKey]) -> Result<()> {
        self.inner.copy_keys(from, to, keys).await
    }

    async fn delete_root(&self, space: &Space) -> Result<()> {
        self.inner.delete_root(space).await
    }

    async fn read_marker(&self) -> Result<Option<Vec<u8>>> {
        self.inner.read_marker().await
    }

    async fn write_marker(&self, body: &[u8]) -> Result<()> {
        self.inner.write_marker(body).await
    }

    async fn read_hash_record(&self) -> Result<Option<Vec<u8>>> {
        self.inner.read_hash_record().await
    }

    async fn write_hash_record(&self, body: &[u8]) -> Result<()> {
        self.inner.write_hash_record(body).await
    }

    async fn holds_objects(&self) -> Result<bool> {
        self.inner.holds_objects().await
    }
}

/// What a store root holds, as far as the layout marker tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Marked,
    Empty,
    /// Objects without a marker: a store of an earlier release.
    Flat,
}

/// Reads the marker; a marker this release does not know is an error, so a newer layout is never half-read.
pub async fn layout_of(backend: &dyn ObjectBackend) -> Result<Layout> {
    let known = |body: Option<Vec<u8>>| match body {
        Some(b) if b == LAYOUT_BODY => Ok(Some(Layout::Marked)),
        Some(_) => Err(PynError::Storage(
            "the object store's layout marker is from a layout this release does not know".into(),
        )),
        None => Ok(None),
    };
    if let Some(found) = known(backend.read_marker().await?)? {
        return Ok(found);
    }
    if !backend.holds_objects().await? {
        return Ok(Layout::Empty);
    }
    // Another copy may have written the marker and its first objects since the first read.
    Ok(known(backend.read_marker().await?)?.unwrap_or(Layout::Flat))
}

/// Whether the store records its hash; a record this release does not know is an error.
async fn hash_recorded(backend: &dyn ObjectBackend) -> Result<bool> {
    match backend.read_hash_record().await? {
        Some(body) if body == HASH_BODY => Ok(true),
        Some(_) => Err(PynError::Storage(
            "the object store records a hash this release does not know".into(),
        )),
        None => Ok(false),
    }
}

/// Writes the marker into an empty store and accepts a marked one, recording the hash if absent; a flat store is refused.
pub async fn ensure_layout(backend: &dyn ObjectBackend) -> Result<()> {
    let layout = layout_of(backend).await?;
    if layout == Layout::Flat {
        return Err(PynError::Storage(FLAT_LAYOUT_REFUSAL.into()));
    }
    let recorded = hash_recorded(backend).await?;
    // The marker goes first: earlier releases count the record as an object in an unmarked bucket.
    if layout == Layout::Empty {
        backend.write_marker(LAYOUT_BODY).await?;
    }
    if !recorded {
        backend.write_hash_record(HASH_BODY).await?;
    }
    Ok(())
}

/// Like `ensure_layout` for a store that is only read: nothing is written, and no record means SHA-256.
pub async fn require_layout(backend: &dyn ObjectBackend) -> Result<()> {
    match layout_of(backend).await? {
        Layout::Marked | Layout::Empty => hash_recorded(backend).await.map(|_| ()),
        Layout::Flat => Err(PynError::Storage(FLAT_LAYOUT_REFUSAL.into())),
    }
}

#[cfg(test)]
mod tests {
    use pyn_object::ObjectId;

    use super::*;
    use crate::REPO_ALGORITHM;

    fn scope() -> RepoScope {
        RepoScope::new(AccountId::new("u0123"), RepoId::new("r4567"))
    }

    fn id() -> ObjectId {
        ObjectId::from_hex(REPO_ALGORITHM, &"ab".repeat(32)).unwrap()
    }

    fn key(kind: StoredKind) -> StoredKey {
        StoredKey { id: id(), kind }
    }

    #[test]
    fn keys_sit_under_owner_repository_and_kind() {
        let content = Space::repo(&scope(), Area::Content);
        let hex = id().to_hex();
        let at = content.locate(&key(StoredKind::Object)).unwrap();
        assert_eq!(at.flat(), format!("u0123/r4567/chunks/{hex}"));
        let at = content.locate(&key(StoredKind::Manifest)).unwrap();
        assert_eq!(at.flat(), format!("u0123/r4567/manifests/{hex}"));
        let lfs = Space::repo(&scope(), Area::Lfs);
        let at = lfs.locate(&key(StoredKind::Object)).unwrap();
        assert_eq!(at.flat(), format!("u0123/r4567/lfs/{hex}"));
        let at = lfs.locate(&key(StoredKind::Manifest)).unwrap();
        assert_eq!(at.flat(), format!("u0123/r4567/lfs/{hex}.cm"));
        let avatars = Space::Avatars(AccountId::new("u0123"));
        let at = avatars.locate(&key(StoredKind::Object)).unwrap();
        assert_eq!(at.flat(), format!("u0123/avatars/{hex}"));
        assert!(avatars.locate(&key(StoredKind::Manifest)).is_none());
    }

    #[test]
    fn a_located_key_parses_back_with_or_without_a_shard() {
        let hex = id().to_hex();
        for space in [
            Space::repo(&scope(), Area::Content),
            Space::repo(&scope(), Area::Lfs),
            Space::Avatars(AccountId::new("o9")),
        ] {
            for kind in [StoredKind::Object, StoredKind::Manifest] {
                let key = key(kind);
                let Some(at) = space.locate(&key) else {
                    continue;
                };
                let flat = at.flat();
                assert_eq!(Space::parse(&flat), Some((space.clone(), key)));
                let (shard, rest) = at.name.split_at(2);
                let sharded = format!("{}/{shard}/{rest}", at.dir);
                assert_eq!(Space::parse(&sharded), Some((space.clone(), key)), "{hex}");
            }
        }
    }

    #[test]
    fn an_upload_folder_is_its_own_space_and_parses_back() {
        let id = UploadId::from_hex(&"0f".repeat(16)).unwrap();
        let space = Space::repo(&scope(), Area::Upload(id));
        let hex = self::id().to_hex();
        let at = space.locate(&key(StoredKind::Object)).unwrap();
        assert_eq!(
            at.flat(),
            format!("u0123/r4567/uploads/{}/{hex}", "0f".repeat(16))
        );
        assert_eq!(
            space.folder(),
            format!("u0123/r4567/uploads/{}/", "0f".repeat(16))
        );
        assert_eq!(
            Space::parse(&at.flat()),
            Some((space.clone(), key(StoredKind::Object)))
        );
        let (shard, rest) = at.name.split_at(2);
        let sharded = format!("{}/{shard}/{rest}", at.dir);
        assert_eq!(
            Space::parse(&sharded),
            Some((space, key(StoredKind::Object)))
        );
        assert_eq!(Space::parse("u0123/r4567/uploads/nothex/ab"), None);
        assert_eq!(Space::parse(&format!("u0123/r4567/uploads/{hex}")), None);
    }

    #[test]
    fn strays_do_not_parse() {
        let hex = id().to_hex();
        for path in [
            ".pyn-layout".to_string(),
            "u1/r1/other/".to_string() + &hex,
            format!("u1/r1/chunks/{hex}.cm"),
            format!("u1/r1/manifests/{hex}.cm"),
            format!("u1/avatars/{hex}.cm"),
            "u1/r1/chunks/short".into(),
            format!("ab/{}", &hex[2..]),
        ] {
            assert_eq!(Space::parse(&path), None, "{path}");
        }
    }

    #[test]
    fn no_id_can_name_the_avatar_space() {
        assert_ne!(segment("avatars"), "avatars");
        assert_eq!(unsegment(&segment("avatars")).as_deref(), Some("avatars"));
        let repo = Space::repo(
            &RepoScope::new(AccountId::new("u1"), RepoId::new("avatars")),
            Area::Content,
        );
        let at = repo.locate(&key(StoredKind::Object)).unwrap();
        assert!(matches!(
            Space::parse(&at.flat()),
            Some((Space::Repo(_, _), _))
        ));
    }

    #[test]
    fn ids_become_safe_segments_and_back() {
        for raw in ["u0123", "default", "", "a.b", "../x", "a/b", "ünï", "%41"] {
            let seg = segment(raw);
            assert!(
                !seg.contains('/') && !seg.contains('.') && seg != "..",
                "{seg}"
            );
            assert_eq!(unsegment(&seg).as_deref(), Some(raw));
        }
        assert_eq!(unsegment("a.b"), None);
        assert_eq!(unsegment("%4"), None);
    }
}
