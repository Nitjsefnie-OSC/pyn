//! Forks: a copy of a repository's content and history under another owner, linked to its source (decision #1282).

use crate::deletion::Removal;
use std::collections::BTreeSet;

use super::*;
use crate::{ForkCopy, MetadataStore, RepoId, StoredKey};

/// How many objects a fork copies at once.
const FORK_COPY_JOBS: usize = 8;

impl Repositories {
    /// Forks `source_owner/source_name` into `owner` as `name` (the source's name by default). The caller needs read
    /// access, and a private source must allow forks; the fork takes the source's visibility, a copy of its history
    /// (only the default branch's with `default_branch_only`) and policy, no locks, and what it copies counts in full
    /// against `owner`'s limits.
    pub async fn fork(
        &self,
        actor: &Identity,
        source_owner: &str,
        source_name: &str,
        owner: &UserId,
        name: Option<&str>,
        default_branch_only: bool,
    ) -> Result<RepoRecord> {
        actor.require_new_repository(owner)?;
        let (open, principal) = self
            .open_visible(source_owner, source_name, Some(actor))
            .await?;
        principal.require(Permission::Read)?;
        principal.require_unblocked()?;
        let source = open.record;
        // Seeing a private repository is not enough to copy its files.
        if source.visibility != Visibility::Public {
            actor.require_grant(crate::access::needs::CONTENTS_READ)?;
        }
        let target = self
            .creation_target(actor, owner, source.visibility)
            .await?;
        if source.visibility == Visibility::Private && !source.settings.allow_private_forks {
            return Err(PynError::ForkForbidden(
                source.address(),
                "its owner does not allow forks of this private repository".into(),
            ));
        }
        let record = RepoRecord {
            id: repo::generate_id()?,
            owner: owner.clone(),
            name: repo::validate_name(name.unwrap_or(&source.name))?,
            visibility: source.visibility,
            settings: RepoSettings {
                allow_private_forks: false,
                ..source.settings
            },
            storage_cap: None,
            object_format: source.object_format,
            initial_policy: source.initial_policy.clone(),
            import_policy: source.import_policy.clone(),
            created_at: self.clock.now(),
            about: RepoAbout {
                description: source.about.description.clone(),
                ..RepoAbout::default()
            },
            fork_of: Some(source.id.clone()),
            restriction: None,
        };
        let limits = self.access.effective_limits(owner).await?;
        let (per_repository, per_owner) = self.fork_caps;
        let caps = ForkLimits {
            repositories: limits.repositories,
            storage_bytes: limits.storage_bytes,
            group: self.access.group_cap(owner).await?,
            per_repository: Some(per_repository),
            per_owner: Some(per_owner),
        };
        let owner_id = self.access.account_id(owner).await?;
        let created = self.access.draft(DomainEvent::RepositoryCreated {
            repo_id: record.id.clone(),
            owner: owner.clone(),
            owner_id,
            name: record.name.clone(),
            visibility: record.visibility,
            actor: actor.user.clone(),
        })?;
        let copy = if default_branch_only {
            self.default_branch_copy(&source).await?
        } else {
            ForkCopy::All
        };
        let result = self
            .meta
            .fork_repo_with_events(record, &copy, caps, &[created])
            .await;
        let record = self
            .access
            .limit_result(owner, result, self.clock.now())
            .await?;
        self.copy_fork_objects(&source, &record, &actor.user)
            .await?;
        // The fork's log is readable without access to the source.
        let from = match source.visibility {
            Visibility::Public => source.address(),
            Visibility::Private => "a private repository".to_string(),
        };
        let detail = format!(
            "forked {from} to {} ({})",
            record.address(),
            record.visibility
        );
        self.finish_create(actor, &record, target, detail).await?;
        Ok(record)
    }

    /// Copies the fork's objects in a task of its own, so a dropped request neither stops the copy nor skips the
    /// cleanup: a failed copy removes the fork again.
    async fn copy_fork_objects(
        &self,
        source: &RepoRecord,
        fork: &RepoRecord,
        actor: &UserId,
    ) -> Result<()> {
        let (meta, access, objects) =
            (self.meta.clone(), self.access.clone(), self.objects.clone());
        let (source, fork, actor) = (source.clone(), fork.clone(), actor.clone());
        tokio::spawn(
            crate::correlation::carry(async move {
                let scopes = async {
                    let from =
                        RepoScope::new(access.account_id(&source.owner).await?, source.id.clone());
                    let to = RepoScope::new(access.account_id(&fork.owner).await?, fork.id.clone());
                    Ok::<_, PynError>((from, to))
                }
                .await;
                let (copied, to) = match scopes {
                    Ok((from, to)) => (
                        copy_fork_objects(meta.as_ref(), objects.as_ref(), &from, &to, &fork.id)
                            .await,
                        Some(to),
                    ),
                    Err(e) => (Err(e), None),
                };
                // A fork that stays registered keeps the objects it has.
                if copied.is_err()
                    && super::undo_create(&meta, &access, &fork, &actor).await
                    && let Some(to) = &to
                {
                    let _ = access.queue_removal(&Removal::Repo(to.clone())).await;
                    let _ = objects.delete_repo(to).await;
                }
                copied
            })
            .instrument(tracing::Span::current()),
        )
        .await
        .map_err(|e| PynError::Storage(e.to_string()))?
    }

    /// The default branch of `source` at its head now, with the LFS objects the pointer files in the history kept name.
    async fn default_branch_copy(&self, source: &RepoRecord) -> Result<ForkCopy> {
        let (name, head) = match self.meta.default_branch(&source.id).await? {
            Some(b) => (b.name, b.head),
            None => (crate::branch::DEFAULT_BRANCH.to_string(), None),
        };
        let mut lfs = BTreeSet::new();
        let source_store = self.content_store(source).await?;
        if let Some(head) = &head
            && self.meta.lfs_bytes(&source.id).await? > 0
        {
            for (content, size) in self.meta.fork_contents(&source.id, head).await? {
                if size >= crate::service::LFS_POINTER_MAX_BYTES {
                    continue;
                }
                if let Some(bytes) = source_store.get(&content).await?
                    && let Some(oid) = crate::service::lfs_pointer_oid(&bytes)
                {
                    lfs.insert(oid.to_string());
                }
            }
        }
        Ok(ForkCopy::DefaultBranch {
            name,
            head,
            lfs: lfs.into_iter().collect(),
        })
    }

    /// One page of the forks of `source` the viewer may see, by the same rule as `open_visible`, ordered by address after
    /// `after` (`owner/name`), with the viewer's role in each.
    pub async fn forks_visible(
        &self,
        source: &RepoRecord,
        who: Option<&Identity>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<(RepoRecord, Option<Role>)>, Option<String>)> {
        let limit = limit.max(1);
        let after = after.map(crate::paging::repo_cursor).transpose()?;
        let mut from = after.map(|(o, n)| (o, n.to_string()));
        let mut seen = Vec::new();
        while seen.len() <= limit {
            let batch = self
                .meta
                .list_forks_page(
                    &source.id,
                    from.as_ref().map(|(o, n)| (o, n.as_str())),
                    limit + 1,
                )
                .await?;
            let done = batch.len() <= limit;
            from = batch.last().map(|r| (r.owner.clone(), r.name.clone()));
            let held = self.principals_for(&batch, who).await?;
            seen.extend(
                batch
                    .into_iter()
                    .zip(held)
                    .filter_map(|(r, p)| p.map(|_| r)),
            );
            if done {
                break;
            }
        }
        let (seen, next) = crate::paging::cut(seen, limit, RepoRecord::address);
        Ok((self.with_roles(seen, who).await?, next))
    }

    /// How many repositories were forked from this one, whoever owns them.
    pub async fn fork_count(&self, record: &RepoRecord) -> Result<u64> {
        self.meta.count_forks(&record.id).await
    }

    /// A fork of a private repository may not be made public while its source is still private.
    pub(super) async fn require_public_source(&self, record: &RepoRecord) -> Result<()> {
        let Some(id) = &record.fork_of else {
            return Ok(());
        };
        match self.meta.get_repo(id).await? {
            Some(source) if source.visibility == Visibility::Private => {
                Err(PynError::InvalidRequest(format!(
                    "{} is a fork of a private repository and stays private while its source is private",
                    record.address()
                )))
            }
            _ => Ok(()),
        }
    }
}

/// Copies the objects `fork`'s records name from the source's prefix to the fork's, on the store's side.
pub(crate) async fn copy_fork_objects(
    meta: &dyn MetadataStore,
    objects: &dyn ObjectBackend,
    from: &RepoScope,
    to: &RepoScope,
    fork: &RepoId,
) -> Result<()> {
    use futures_util::TryStreamExt as _;
    let copy_one = |found: crate::Referenced| {
        let (src, dst) = (Space::repo(from, found.area), Space::repo(to, found.area));
        async move {
            let store = objects.store(&src);
            if !store.exists(&found.id).await? {
                return Err(PynError::ObjectMissing(found.id.to_string()));
            }
            let chunks = store.chunks_of(&found.id).await?;
            let mut keys = Vec::with_capacity(chunks.len() + 1);
            if chunks.is_empty() {
                keys.push(StoredKey::object(found.id));
            } else {
                keys.push(StoredKey::manifest(found.id));
                keys.extend(chunks.into_iter().map(StoredKey::object));
            }
            objects.copy_keys(&src, &dst, &keys).await
        }
    };
    meta.referenced_objects(Some(fork))
        .map_ok(copy_one)
        .try_buffer_unordered(FORK_COPY_JOBS)
        .try_collect::<Vec<()>>()
        .await?;
    Ok(())
}
