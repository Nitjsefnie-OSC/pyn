//! The object record of the memory store: one row per stored piece of content, kept as `repo_objects` is.

use std::collections::HashMap;

use pyn_object::ObjectId;

use super::State;
use crate::error::{PynError, Result};
use crate::types::{NewRevision, RepoId, RepoStorage};

/// One stored piece: its length, the path that first made the repository keep it and the pieces of a large file.
#[derive(Clone, Debug)]
pub(super) struct ObjectRow {
    pub size: u64,
    /// A commit names it.
    pub named: bool,
    pub first_path: Option<String>,
    pub chunks: Option<Vec<ObjectId>>,
}

impl ObjectRow {
    fn new(size: u64) -> Self {
        Self {
            size,
            named: false,
            first_path: None,
            chunks: None,
        }
    }

    /// What it adds to the totals: nothing for a file kept in pieces.
    pub(super) fn counted(&self) -> u64 {
        match self.chunks {
            Some(_) => 0,
            None => self.size,
        }
    }

    /// Whether it counts against the ceiling on uploads no commit names.
    pub(super) fn is_unnamed_upload(&self) -> bool {
        !self.named && self.first_path.is_none() && self.chunks.is_none()
    }
}

/// What a commit's revision tells the naming step.
pub(super) struct Naming {
    pub path: String,
    pub content: ObjectId,
    pub size: u64,
    pub from_client: bool,
    pub pieces: Vec<(ObjectId, u64)>,
}

impl Naming {
    pub(super) fn of<'a>(items: impl Iterator<Item = &'a NewRevision>) -> Vec<Self> {
        items
            .filter(|r| !r.deleted)
            .map(|r| Self {
                path: r.path.as_str().to_string(),
                content: r.content,
                size: r.size,
                from_client: r.from_client,
                pieces: r.pieces.clone(),
            })
            .collect()
    }
}

impl State {
    /// Inserts the row of `id` and of each piece that has none; a row without a list takes `pieces` as its list.
    pub(super) fn note_object(
        &mut self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        pieces: &[(ObjectId, u64)],
    ) {
        self.objects
            .entry((repo.clone(), *id))
            .or_insert_with(|| ObjectRow::new(size));
        for (piece, len) in pieces {
            self.objects
                .entry((repo.clone(), *piece))
                .or_insert_with(|| ObjectRow::new(*len));
        }
        let list: Vec<ObjectId> = pieces.iter().map(|(p, _)| *p).collect();
        self.note_assembled(repo, id, &list);
    }

    /// Sets the list of `id`, whose pieces are rows already, when it has none; the pieces take the path of a file that
    /// is already kept. A file whose only piece is itself has no list.
    pub(super) fn note_assembled(&mut self, repo: &RepoId, id: &ObjectId, chunks: &[ObjectId]) {
        let mut path = None;
        if let Some(row) = self.objects.get_mut(&(repo.clone(), *id))
            && row.chunks.is_none()
            && !chunks.is_empty()
            && !chunks.contains(id)
        {
            row.chunks = Some(chunks.to_vec());
            path = row.first_path.clone();
        }
        if let Some(path) = path {
            self.name_pieces(repo, chunks, &path);
        }
    }

    fn name_pieces(&mut self, repo: &RepoId, pieces: &[ObjectId], path: &str) {
        for piece in pieces {
            if let Some(row) = self.objects.get_mut(&(repo.clone(), *piece)) {
                row.first_path.get_or_insert_with(|| path.to_string());
            }
        }
    }

    /// Refuses a commit that names a client's id the repository has no row for; changes nothing.
    pub(super) fn check_names(&self, repo: &RepoId, names: &[Naming]) -> Result<()> {
        for n in names {
            if n.from_client && !self.objects.contains_key(&(repo.clone(), n.content)) {
                return Err(PynError::ObjectMissing(n.content.to_string()));
            }
        }
        Ok(())
    }

    /// Names the content of a commit: rows the server made itself are inserted, `first_path` is set where empty, on
    /// the pieces of a list too.
    pub(super) fn name_objects(&mut self, repo: &RepoId, names: &[Naming]) -> Result<()> {
        self.check_names(repo, names)?;
        for n in names {
            if !n.from_client {
                self.note_object(repo, &n.content, n.size, &n.pieces);
            }
            let key = (repo.clone(), n.content);
            let mut pieces = Vec::new();
            if let Some(row) = self.objects.get_mut(&key) {
                row.named = true;
                row.first_path.get_or_insert_with(|| n.path.clone());
                pieces = row.chunks.clone().unwrap_or_default();
            }
            self.name_pieces(repo, &pieces, &n.path);
        }
        Ok(())
    }

    /// The totals of `repo` as a full sum over its rows.
    pub(super) fn storage_of(&self, repo: &RepoId) -> RepoStorage {
        let mut out = RepoStorage::default();
        for ((r, _), row) in &self.objects {
            if r != repo || row.chunks.is_some() {
                continue;
            }
            match row.first_path {
                Some(_) => out.named += row.size,
                None => out.unnamed += row.size,
            }
        }
        let mut pieces: HashMap<ObjectId, u64> = HashMap::new();
        for ((r, _), list) in &self.lfs_lists {
            if r == repo {
                pieces.extend(list.iter().copied());
            }
        }
        out.lfs = self
            .lfs
            .iter()
            .filter(|((r, oid), _)| {
                r == repo && !self.lfs_lists.contains_key(&(r.clone(), oid.clone()))
            })
            .map(|(_, o)| o.size)
            .sum::<u64>()
            + pieces.values().sum::<u64>();
        out.leftover = self
            .failed
            .iter()
            .filter(|(r, _, _)| r == repo)
            .map(|(_, bytes, _)| bytes)
            .sum();
        out
    }
}
