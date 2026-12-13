//! What listings need of many repositories, read together instead of one repository at a time.

use super::*;
use crate::RepoId;
use crate::watch::WatchState;

/// Everything a repository's listing entry shows beside its record, as one viewer sees it.
#[derive(Debug)]
pub struct RepoFacts {
    pub default_branch: String,
    pub owner_id: crate::types::AccountId,
    pub lock_limit: LockLimit,
    pub read_only: crate::ReadOnlyDefault,
    pub code: CodeFacts,
    pub stars: StarState,
    pub watch: WatchState,
    /// The fork source, when it still exists and the viewer may know about it.
    pub fork_of: Option<RepoRecord>,
    pub fork_count: u64,
}

fn targets(records: &[RepoRecord]) -> Vec<(RepoId, UserId)> {
    records
        .iter()
        .map(|r| (r.id.clone(), r.owner.clone()))
        .collect()
}

impl Repositories {
    /// `principal_for` over many repositories in a fixed number of reads, in order; no commit addresses.
    pub(super) async fn principals_for(
        &self,
        records: &[RepoRecord],
        who: Option<&Identity>,
    ) -> Result<Vec<Option<Principal>>> {
        let role_bound = who.filter(|w| {
            !matches!(
                w.credential,
                Credential::Unrestricted | Credential::Service(_)
            )
        });
        let held = match role_bound {
            Some(who) => {
                self.access
                    .permissions_in(&targets(records), &who.user)
                    .await?
            }
            None => Vec::new(),
        };
        let mut held = held.into_iter();
        Ok(records
            .iter()
            .map(|record| {
                let role = held.next().unwrap_or_default();
                let permissions = match who.map(|w| &w.credential) {
                    Some(Credential::Unrestricted) => {
                        Principal::unrestricted(UserId::new("")).permissions
                    }
                    Some(Credential::Session | Credential::AccessSession(_)) => role,
                    Some(Credential::Token(t)) if t.covers(&record.id, &record.owner) => {
                        t.permissions().intersection(&role).copied().collect()
                    }
                    _ => Default::default(),
                };
                let public = record.visibility == Visibility::Public;
                let outsider = permissions.is_empty();
                if outsider && !public {
                    return None;
                }
                let mut p = Principal {
                    user: who.map_or_else(|| UserId::new(""), |w| w.user.clone()),
                    permissions,
                    email: None,
                    acting_admin: who
                        .filter(|_| !outsider)
                        .and_then(|w| w.acting_admin().cloned()),
                    outsider,
                    narrowed: outsider
                        || match who.map(|w| &w.credential) {
                            Some(Credential::AccessSession(_)) => true,
                            Some(Credential::Token(t)) => !t.sign_in,
                            _ => false,
                        },
                    agent: who.and_then(Identity::agent).map(AgentView::to_caller),
                };
                if public {
                    p.permissions.insert(Permission::Read);
                }
                Some(p)
            })
            .collect())
    }

    /// `role_for` over many repositories, in order.
    pub(super) async fn roles_for(
        &self,
        records: &[RepoRecord],
        who: Option<&Identity>,
    ) -> Result<Vec<Option<Role>>> {
        let none = vec![None; records.len()];
        let Some(who) = who.filter(|w| !matches!(w.credential, Credential::Service(_))) else {
            return Ok(none);
        };
        let roles = self.access.roles_in(&targets(records), &who.user).await?;
        Ok(roles
            .into_iter()
            .zip(records)
            .map(|(role, r)| match &who.credential {
                Credential::Token(t) if !t.covers(&r.id, &r.owner) => None,
                _ => role,
            })
            .collect())
    }

    /// The records with the viewer's role in each.
    pub(super) async fn with_roles(
        &self,
        records: Vec<RepoRecord>,
        who: Option<&Identity>,
    ) -> Result<Vec<(RepoRecord, Option<Role>)>> {
        let roles = self.roles_for(&records, who).await?;
        Ok(records.into_iter().zip(roles).collect())
    }

    /// `owner/name` of each of `ids` the viewer may know about, in order; the others are left out.
    pub async fn known_addresses(
        &self,
        ids: &[RepoId],
        who: Option<&Identity>,
    ) -> Result<Vec<String>> {
        let known = self.known_to(ids, who).await?;
        Ok(ids
            .iter()
            .filter_map(|id| known.get(id).map(RepoRecord::address))
            .collect())
    }

    /// The records of `ids` the viewer may know about, by id.
    pub(super) async fn known_to(
        &self,
        ids: &[RepoId],
        who: Option<&Identity>,
    ) -> Result<HashMap<RepoId, RepoRecord>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let records = self.meta.repos_by_id(ids).await?;
        let held = self.principals_for(&records, who).await?;
        Ok(records
            .into_iter()
            .zip(held)
            .filter_map(|(r, p)| p.map(|_| (r.id.clone(), r)))
            .collect())
    }

    /// The facts of each record, in order. Only what comes from a repository's policy and history is read one
    /// repository at a time. Callers check access first.
    pub async fn facts(
        &self,
        records: &[RepoRecord],
        who: Option<&Identity>,
    ) -> Result<Vec<RepoFacts>> {
        let ids: Vec<RepoId> = records.iter().map(|r| r.id.clone()).collect();
        let mut owners: Vec<UserId> = records.iter().map(|r| r.owner.clone()).collect();
        owners.sort();
        owners.dedup();
        let owner_ids: HashMap<_, _> = owners
            .iter()
            .cloned()
            .zip(self.access.account_ids(&owners).await?)
            .collect();
        let viewer = who.map(|w| &w.user);
        let social = self.access.social_facts(&ids, viewer).await?;
        let forks = self.meta.fork_counts(&ids).await?;
        let mut sources: Vec<RepoId> = records.iter().filter_map(|r| r.fork_of.clone()).collect();
        sources.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        sources.dedup();
        let sources = self.known_to(&sources, who).await?;
        let mut org_read_only = HashMap::new();
        let mut out = Vec::with_capacity(records.len());
        for (record, social) in records.iter().zip(social) {
            let service = self.service_for(record).await?;
            let read_only = match service.exclusive_read_only() {
                Some(file) => crate::ReadOnlyDefault::resolve(Some(file), None),
                None => match org_read_only.get(&record.owner) {
                    Some(found) => *found,
                    None => {
                        let found = self.access.read_only_default(&record.owner, None).await?;
                        org_read_only.insert(record.owner.clone(), found);
                        found
                    }
                },
            };
            let branch = service.default_branch().await?;
            let owner_id = owner_ids
                .get(&record.owner)
                .ok_or_else(|| PynError::UserNotFound(record.owner.to_string()))?;
            out.push(RepoFacts {
                default_branch: branch.name.clone(),
                owner_id: owner_id.clone(),
                lock_limit: service.lock_limit(),
                read_only,
                code: CodeFacts {
                    languages: service.languages().await?,
                    updated_at: service.branch_updated_at(&branch).await?,
                },
                stars: StarState {
                    count: social.stars,
                    starred: social.starred,
                },
                watch: WatchState {
                    level: social.watch,
                    watchers: social.watchers,
                },
                fork_of: record
                    .fork_of
                    .as_ref()
                    .and_then(|id| sources.get(id).cloned()),
                fork_count: forks.get(&record.id).copied().unwrap_or(0),
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::access::fixtures::token_record;
    use crate::memory::{
        MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
    };
    use crate::{
        AccessSessionReason, AccessSessionRecord, AccessStore, ManualClock, MemoryLimitEvents,
        Rules, ServiceCredentialRecord, TokenId,
    };

    #[tokio::test]
    async fn batched_principals_and_roles_agree_with_the_single_ones() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let clock = Arc::new(ManualClock::new(now));
        let meta = Arc::new(MemoryMetadataStore::new());
        let store = Arc::new(MemoryAccessStore::new());
        let events = Arc::new(MemoryLimitEvents::new());
        let access =
            AccessService::new(store.clone(), clock.clone(), events).with_registry(meta.clone());
        let repos = Repositories::new(
            meta.clone(),
            Arc::new(MemoryObjectStore::new()),
            Arc::new(MemoryAuditStore::new()),
            Arc::new(access),
            clock,
            Rules::empty(),
        );
        let (alice, bob) = (UserId::new("alice"), UserId::new("bob"));
        for user in [&alice, &bob] {
            store.ensure_user(user, now).await.unwrap();
        }
        let session = |user: &UserId| Identity {
            user: user.clone(),
            credential: Credential::Session,
        };
        let mut records = Vec::new();
        for (owner, name, visibility) in [
            (&alice, "own", Visibility::Private),
            (&bob, "shared", Visibility::Private),
            (&bob, "hidden", Visibility::Private),
            (&bob, "open", Visibility::Public),
        ] {
            let made = repos
                .create(&session(owner), owner, name, Some(visibility), None)
                .await;
            records.push(made.unwrap());
        }
        store
            .set_role(&records[1].id, &alice, Role::Reader)
            .await
            .unwrap();

        let token = |sign_in: bool, selected: Vec<RepoId>| {
            let mut record = token_record(
                "t",
                "alice",
                &[Permission::Read, Permission::Checkin],
                selected,
                now,
            );
            record.sign_in = sign_in;
            Credential::Token(record)
        };
        let credentials = [
            Credential::Session,
            Credential::Unrestricted,
            token(true, Vec::new()),
            token(false, Vec::new()),
            token(false, vec![records[1].id.clone()]),
            Credential::AccessSession(AccessSessionRecord {
                id: TokenId("s".into()),
                secret_hash: "00".repeat(32),
                admin_session: "11".repeat(32),
                admin_id: crate::types::AccountId::new("u-root"),
                admin: UserId::new("root"),
                account_id: crate::types::AccountId::new("u-alice"),
                user: alice.clone(),
                reason: AccessSessionReason::Other,
                notes: None,
                started_at: now,
                expires_at: now,
                ended_at: None,
                end: None,
            }),
            Credential::Service(ServiceCredentialRecord {
                id: TokenId("c".into()),
                name: "service".into(),
                secret_hash: "00".repeat(32),
                scopes: Default::default(),
                created_by: UserId::new("root"),
                created_at: now,
                revoked_at: None,
                last_used_at: None,
                last_used_from: None,
                expires_at: None,
                allowed_sources: Vec::new(),
                rate_limit_per_minute: None,
            }),
        ];
        let mut callers = vec![None];
        callers.extend(credentials.map(|credential| {
            Some(Identity {
                user: alice.clone(),
                credential,
            })
        }));

        for who in &callers {
            let who = who.as_ref();
            let together = repos.principals_for(&records, who).await.unwrap();
            let roles = repos.roles_for(&records, who).await.unwrap();
            for ((record, found), role) in records.iter().zip(together).zip(roles) {
                let single = repos.principal_for(record, who).await.unwrap();
                let single = single.map(|p| Principal { email: None, ..p });
                let case = format!("{} as {who:?}", record.name);
                assert_eq!(format!("{found:?}"), format!("{single:?}"), "{case}");
                let one = repos.access.role_for(&record.id, who).await.unwrap();
                assert_eq!(role, one, "{case}");
            }
        }
    }
}
