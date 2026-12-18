//! The in-memory object backend: one `MemorySpaceStore` per space, so it lays content out like any other backend.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pyn_object::ObjectId;

use crate::error::{PynError, Result};
use crate::object::{
    KeyHasher, KeyPage, Keying, ObjectRead, ObjectReader, ObjectStore, Stored, StoredKey,
    StoredKind, page_of_keys,
};
use crate::object_space::{ObjectBackend, Space, SpacePage};
use crate::sync::Locked;

/// The objects and manifests of one space.
#[derive(Default)]
pub struct MemorySpaceStore {
    objects: Mutex<HashMap<ObjectId, Vec<u8>>>,
    manifests: Mutex<HashMap<ObjectId, Vec<u8>>>,
}

impl MemorySpaceStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn keys(&self) -> Vec<StoredKey> {
        let key = |kind| move |id: &ObjectId| StoredKey { id: *id, kind };
        let mut keys: Vec<_> = (self.objects.locked().keys())
            .map(key(StoredKind::Object))
            .collect();
        keys.extend((self.manifests.locked().keys()).map(key(StoredKind::Manifest)));
        keys
    }

    fn is_empty(&self) -> bool {
        self.objects.locked().is_empty() && self.manifests.locked().is_empty()
    }
}

#[async_trait]
impl ObjectStore for MemorySpaceStore {
    async fn put_stream(
        &self,
        reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
    ) -> Result<ObjectId> {
        Ok(self.put_stream_tracked(reader, keying, max).await?.id)
    }

    async fn put_stream_tracked(
        &self,
        reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
    ) -> Result<Stored> {
        let bytes = crate::object::read_limited(reader, max).await?;
        let mut hasher = KeyHasher::new(keying);
        hasher.update(&bytes)?;
        let id = hasher.finish()?;
        let fresh = self.objects.locked().insert(id, bytes).is_none();
        Ok(Stored {
            id,
            created: if fresh { vec![id] } else { Vec::new() },
        })
    }

    async fn read(
        &self,
        hash: &ObjectId,
        range: Option<std::ops::Range<u64>>,
    ) -> Result<Option<ObjectRead>> {
        let Some(bytes) = self.objects.locked().get(hash).cloned() else {
            return Ok(None);
        };
        let total = bytes.len() as u64;
        let range = crate::object::clamp_range(range, total);
        let part = usize::try_from(range.start)
            .ok()
            .zip(usize::try_from(range.end).ok())
            .and_then(|(start, end)| bytes.get(start..end))
            .ok_or_else(|| PynError::Storage(format!("range {range:?} outside object {hash}")))?
            .to_vec();
        Ok(Some(ObjectRead {
            reader: Box::pin(std::io::Cursor::new(part)),
            total,
            range,
        }))
    }

    async fn delete(&self, hash: &ObjectId) -> Result<bool> {
        Ok(self.objects.locked().remove(hash).is_some())
    }

    async fn delete_manifest(&self, key: &ObjectId) -> Result<bool> {
        Ok(self.manifests.locked().remove(key).is_some())
    }

    async fn put_manifest(&self, key: &ObjectId, bytes: Vec<u8>) -> Result<()> {
        self.manifests.locked().entry(*key).or_insert(bytes);
        Ok(())
    }

    async fn get_manifest(&self, key: &ObjectId) -> Result<Option<Vec<u8>>> {
        Ok(self.manifests.locked().get(key).cloned())
    }

    async fn list_keys(&self, after: Option<&str>, limit: usize) -> Result<KeyPage> {
        Ok(page_of_keys(self.keys(), after, limit))
    }

    async fn exists(&self, hash: &ObjectId) -> Result<bool> {
        Ok(self.objects.locked().contains_key(hash) || self.manifests.locked().contains_key(hash))
    }

    async fn size(&self, hash: &ObjectId) -> Result<Option<u64>> {
        Ok(self.objects.locked().get(hash).map(|b| b.len() as u64))
    }
}

/// An object backend that keeps everything in memory.
#[derive(Default)]
pub struct MemoryObjectStore {
    spaces: Mutex<HashMap<Space, Arc<MemorySpaceStore>>>,
    marker: Mutex<Option<Vec<u8>>>,
    hash_record: Mutex<Option<Vec<u8>>>,
}

impl MemoryObjectStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn space(&self, space: &Space) -> Arc<MemorySpaceStore> {
        self.spaces
            .locked()
            .entry(space.clone())
            .or_default()
            .clone()
    }
}

#[async_trait]
impl ObjectBackend for MemoryObjectStore {
    fn store(&self, space: &Space) -> Arc<dyn ObjectStore> {
        self.space(space)
    }

    async fn list_all(&self, after: Option<&str>, limit: usize) -> Result<SpacePage> {
        let spaces: Vec<(Space, Arc<MemorySpaceStore>)> = self
            .spaces
            .locked()
            .iter()
            .map(|(s, v)| (s.clone(), v.clone()))
            .collect();
        let mut all: Vec<(String, Space, StoredKey)> = Vec::new();
        for (space, store) in spaces {
            for key in store.keys() {
                if let Some(at) = space.locate(&key) {
                    all.push((at.flat(), space.clone(), key));
                }
            }
        }
        all.sort_by(|a, b| a.0.cmp(&b.0));
        let limit = limit.max(1);
        let rest = all
            .into_iter()
            .filter(|(path, _, _)| after.is_none_or(|a| path.as_str() > a));
        let page: Vec<_> = rest.take(limit).collect();
        let next = (page.len() == limit)
            .then(|| page.last().map(|(path, _, _)| path.clone()))
            .flatten();
        Ok(SpacePage {
            keys: page.into_iter().map(|(_, s, k)| (s, k)).collect(),
            next,
        })
    }

    async fn copy_keys(&self, from: &Space, to: &Space, keys: &[StoredKey]) -> Result<()> {
        let (src, dst) = (self.space(from), self.space(to));
        for key in keys {
            let missing = || PynError::Storage(format!("{} is not stored", key.name()));
            match key.kind {
                StoredKind::Object => {
                    let bytes = src
                        .objects
                        .locked()
                        .get(&key.id)
                        .cloned()
                        .ok_or_else(missing)?;
                    dst.objects.locked().entry(key.id).or_insert(bytes);
                }
                StoredKind::Manifest => {
                    let bytes = src
                        .manifests
                        .locked()
                        .get(&key.id)
                        .cloned()
                        .ok_or_else(missing)?;
                    dst.manifests.locked().entry(key.id).or_insert(bytes);
                }
            }
        }
        Ok(())
    }

    async fn delete_root(&self, space: &Space) -> Result<()> {
        let folder = space.folder();
        self.spaces.locked().retain(|s, store| {
            let gone = s.folder().starts_with(&folder);
            if gone {
                store.objects.locked().clear();
                store.manifests.locked().clear();
            }
            !gone
        });
        Ok(())
    }

    async fn read_marker(&self) -> Result<Option<Vec<u8>>> {
        Ok(self.marker.locked().clone())
    }

    async fn write_marker(&self, body: &[u8]) -> Result<()> {
        self.marker.locked().get_or_insert_with(|| body.to_vec());
        Ok(())
    }

    async fn read_hash_record(&self) -> Result<Option<Vec<u8>>> {
        Ok(self.hash_record.locked().clone())
    }

    async fn write_hash_record(&self, body: &[u8]) -> Result<()> {
        self.hash_record
            .locked()
            .get_or_insert_with(|| body.to_vec());
        Ok(())
    }

    async fn holds_objects(&self) -> Result<bool> {
        Ok(self.spaces.locked().values().any(|s| !s.is_empty()))
    }
}
