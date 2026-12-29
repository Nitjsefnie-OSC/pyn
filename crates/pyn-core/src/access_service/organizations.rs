//! Organizations: namespaces that own repositories and are run by their owners.

use std::collections::HashSet;

use super::*;
use crate::audit::LogStart;
use crate::deletion::Removal;
use crate::repo::RepoRecord;

/// A trimmed, lowercase search term; blank is none, and one over `MAX_PEOPLE_QUERY_CHARS` is refused.
pub(crate) fn search_term(query: Option<&str>) -> Result<Option<String>> {
    let query = query.map(str::trim).filter(|q| !q.is_empty());
    if query.is_some_and(|q| q.chars().count() > super::profile::MAX_PEOPLE_QUERY_CHARS) {
        return Err(PynError::InvalidRequest(format!(
            "a search is at most {} characters",
            super::profile::MAX_PEOPLE_QUERY_CHARS
        )));
    }
    Ok(query.map(str::to_lowercase))
}

const EARLIER_TOKENS_PAGE: usize = 1_000;

/// The token id a token entry's detail names: `token <id> ...`.
fn token_of(event: &AuditEvent) -> Option<&str> {
    let token = matches!(
        event.action.known(),
        Some(AuditAction::TokenCreated | AuditAction::TokenRevoked)
    );
    let rest = event.detail.strip_prefix("token ").filter(|_| token)?;
    rest.split(' ').next()
}

pub(super) fn not_org_member(org: &UserId, user: &UserId) -> PynError {
    PynError::UserNotOrgMember {
        org: org.to_string(),
        user: user.to_string(),
    }
}

impl AccessService {
    /// One page of every organization by name, for a server administrator: each with its member count, and the
    /// name to pass back as `after` for the next page.
    pub async fn list_orgs_page(
        &self,
        actor: &Identity,
        query: Option<&str>,
        after: Option<&UserId>,
        limit: usize,
    ) -> Result<(Vec<(AccountRecord, u64)>, Option<String>)> {
        actor.require_full_scope()?;
        if !self.is_server_admin(actor).await? {
            return Err(PynError::ServerAdminRequired);
        }
        let query = search_term(query)?;
        let limit = limit.max(1);
        let mut found = self
            .store
            .list_orgs(query.as_deref(), after, limit.saturating_add(1))
            .await?;
        let next = (found.len() > limit)
            .then(|| {
                found.truncate(limit);
                found.last().map(|f| f.0.user.to_string())
            })
            .flatten();
        Ok((found, next))
    }

    /// Whether `name` is an organization.
    pub async fn is_org(&self, name: &UserId) -> Result<bool> {
        Ok(self
            .store
            .account(name)
            .await?
            .is_some_and(|a| a.kind == AccountKind::Org))
    }

    /// The organization `name`; `OrgNotFound` if there is none, or the name belongs to a user.
    pub async fn org(&self, name: &UserId) -> Result<AccountRecord> {
        self.store
            .account(name)
            .await?
            .filter(|a| a.kind == AccountKind::Org)
            .ok_or_else(|| PynError::OrgNotFound(name.to_string()))
    }

    /// The caller's role in the organization, withheld from a credential that is not full-scope.
    pub async fn org_role_for(&self, who: &Identity, org: &UserId) -> Result<Option<OrgRole>> {
        if !who.is_full_scope() {
            return Ok(None);
        }
        self.org_role(org, &who.user).await
    }

    pub async fn org_role(&self, org: &UserId, user: &UserId) -> Result<Option<OrgRole>> {
        self.store.org_role(org, user).await
    }

    /// The organizations the actor belongs to with their role, ordered by name. Full-scope credentials only.
    pub async fn orgs_for(&self, actor: &Identity) -> Result<Vec<(AccountRecord, OrgRole)>> {
        actor.require_full_scope()?;
        self.orgs_of(&actor.user).await
    }

    /// The organizations the user belongs to with their role, ordered by name.
    pub async fn orgs_of(&self, user: &UserId) -> Result<Vec<(AccountRecord, OrgRole)>> {
        let mut out = Vec::new();
        for (name, role) in self.store.orgs_of(user).await? {
            out.push((self.org(&name).await?, role));
        }
        Ok(out)
    }

    /// `NotOrgOwner` unless `user` owns the organization.
    pub async fn require_org_owner(&self, org: &UserId, user: &UserId) -> Result<()> {
        match self.store.org_role(org, user).await? {
            Some(OrgRole::Owner) => Ok(()),
            _ => Err(PynError::NotOrgOwner(org.to_string())),
        }
    }

    /// Keeps the typed form of a new organization's name as its display name when it differs from the slug.
    async fn keep_typed_name(&self, org: &UserId, typed: &str, now: DateTime<Utc>) -> Result<()> {
        let typed = typed.split_whitespace().collect::<Vec<_>>().join(" ");
        if typed == org.as_str() {
            return Ok(());
        }
        let fields = OrgProfileFields {
            display_name: Some(typed),
            ..OrgProfileFields::default()
        };
        if let Ok(fields) = fields.validated() {
            self.store.set_org_fields(org, &fields, now).await?;
        }
        Ok(())
    }

    /// Creates the organization, dated as its `org_created` entry, which is written with it where the store can.
    async fn create_org_recorded(
        &self,
        org: &UserId,
        id: &AccountId,
        owner: &UserId,
        max_owned: Option<u64>,
        events: &[EventDraft],
        entry: NewAuditEvent,
    ) -> Result<()> {
        let (store, at) = (&self.store, entry.at);
        let logged = if self.audit_with_accounts {
            store
                .create_org_logged(org, id, owner, at, max_owned, events, &entry)
                .await?
        } else {
            let created = store
                .create_org_with_events(org, id, owner, at, max_owned, events)
                .await?;
            created.then_some(false)
        };
        let Some(logged) = logged else {
            return Err(PynError::UserExists(org.clone()));
        };
        if let Some(audit) = &self.audit {
            let scope = AuditScope::Org(org.clone());
            if logged {
                audit.appended(&scope, &[entry]);
            } else {
                audit.record(&scope, entry).await?;
            }
        }
        Ok(())
    }

    /// Creates an organization with the actor as its first owner. The server may limit this to administrators.
    pub async fn create_org(&self, actor: &Identity, name: &str) -> Result<AccountRecord> {
        actor.refuse_agent()?;
        actor.require_namespace_management()?;
        if self.config.org_creation == OrgCreation::AdminsOnly {
            self.require_server_admin(actor).await?;
        }
        let org = account::validate_org_name(name)?;
        self.ensure_name_free(&org).await?;
        let now = self.clock.now();
        let owner_id = self.account_id(&actor.user).await?;
        let max_owned = self.owned_org_cap(&actor.user).await?;
        let id = AccountId::generate(AccountKind::Org)?;
        let created = self.draft(DomainEvent::OrganizationCreated {
            name: org.clone(),
            org_id: id.clone(),
            owner: actor.user.clone(),
            owner_id,
            actor: actor.user.clone(),
        })?;
        let detail = format!("{org} created, owner {}", actor.user);
        let entry = self.audit_entry(actor.into(), AuditAction::OrgCreated, detail);
        self.create_org_recorded(&org, &id, &actor.user, max_owned, &[created], entry)
            .await?;
        self.keep_typed_name(&org, name, now).await?;
        self.org(&org).await
    }

    /// Creates an organization owned by an existing active user, on behalf of a server administrator or a
    /// service credential with `manage_organizations`. Recorded in the organization's and the server's log.
    pub async fn admin_create_org(
        &self,
        actor: &Identity,
        name: &str,
        owner: &UserId,
    ) -> Result<AccountRecord> {
        self.require_admin_scope(actor, ServiceScope::ManageOrganizations)
            .await?;
        let org = account::validate_org_name(name)?;
        self.ensure_name_free(&org).await?;
        let account = self.existing_account(owner).await?;
        Self::refuse_service_on_admin(actor, &account)?;
        self.require_active(owner).await?;
        let owner_id = self.account_id(owner).await?;
        let max_owned = self.owned_org_cap(owner).await?;
        let id = AccountId::generate(AccountKind::Org)?;
        let created = self.draft(DomainEvent::OrganizationCreated {
            name: org.clone(),
            org_id: id.clone(),
            owner: owner.clone(),
            owner_id,
            actor: actor.user.clone(),
        })?;
        let detail = format!("{org} created, owner {owner}");
        let entry = self.audit_entry(actor.into(), AuditAction::OrgCreated, detail.clone());
        self.create_org_recorded(&org, &id, owner, max_owned, &[created], entry)
            .await?;
        self.keep_typed_name(&org, name, self.clock.now()).await?;
        self.record_server(actor.into(), AuditAction::OrgCreated, detail)
            .await?;
        self.org(&org).await
    }

    /// Deletes an organization that owns no repositories, without being one of its owners. Same authority and
    /// logging as `admin_create_org`.
    pub async fn admin_delete_org(&self, actor: &Identity, name: &UserId) -> Result<()> {
        self.require_admin_scope(actor, ServiceScope::ManageOrganizations)
            .await?;
        self.org(name).await?;
        self.delete_org_unchecked(actor, name).await?;
        self.record_server(
            actor.into(),
            AuditAction::OrgDeleted,
            format!("{name} deleted"),
        )
        .await
    }

    /// `OrgNotFound` if the organization is gone, `OrgDeleting` while a delete holds a fresh mark on it.
    pub async fn require_org_open(&self, name: &UserId) -> Result<()> {
        if self.org(name).await?.is_deleting(self.clock.now()) {
            return Err(PynError::OrgDeleting(name.to_string()));
        }
        Ok(())
    }

    /// Deletes an organization that owns no repositories. Owners only; its audit log stays.
    /// A fresh mark from another delete refuses with `OrgDeleting`; a stale one is taken over.
    pub async fn delete_org(&self, actor: &Identity, name: &UserId) -> Result<()> {
        actor.require_org_grant(name, ORG_ADMINISTRATION_WRITE)?;
        self.org(name).await?;
        self.require_org_owner(name, &actor.user).await?;
        self.ensure_owner_writable(name).await?;
        self.delete_org_unchecked(actor, name).await
    }

    async fn delete_org_unchecked(&self, actor: &Identity, name: &UserId) -> Result<()> {
        let now = self.clock.now();
        let stale_before = now - Duration::seconds(ORG_DELETE_MARK_SECONDS);
        match self
            .store
            .mark_org_deleting(name, now, stale_before)
            .await?
        {
            OrgDeleteMark::Set => {}
            OrgDeleteMark::Held => return Err(PynError::OrgDeleting(name.to_string())),
            OrgDeleteMark::NotFound => return Err(PynError::OrgNotFound(name.to_string())),
        }
        let result = self.delete_marked_org(actor, name).await;
        if result.is_err() {
            let _ = self.store.clear_org_deleting(name).await;
        }
        result
    }

    async fn delete_marked_org(&self, actor: &Identity, name: &UserId) -> Result<()> {
        let org_id = self.org(name).await?.id;
        if let Some(registry) = &self.registry
            && !registry.list_repos(Some(name)).await?.is_empty()
        {
            return Err(PynError::OrgNotEmpty(name.to_string()));
        }
        let detail = format!("{name} deleted");
        self.record(
            AuditScope::Org(name.clone()),
            actor.into(),
            AuditAction::OrgDeleted,
            detail,
        )
        .await?;
        let deleted = self.draft(DomainEvent::OrganizationDeleted {
            name: name.clone(),
            org_id: org_id.clone(),
            actor: actor.user.clone(),
        })?;
        self.queue_removal(&Removal::Avatars(org_id.clone()))
            .await?;
        let now = self.clock.now();
        if self
            .store
            .delete_org_with_events(name, now, &[deleted])
            .await?
        {
            self.drop_avatars(&org_id).await;
        }
        Ok(())
    }

    /// The organization's audit log, newest first. Owners only.
    pub async fn org_audit(
        &self,
        actor: &Identity,
        name: &UserId,
        query: &AuditQuery,
    ) -> Result<Vec<AuditEvent>> {
        actor.require_org_grant(name, ORG_AUDIT_READ)?;
        let org = self.org(name).await?;
        self.require_org_owner(name, &actor.user).await?;
        match &self.audit {
            Some(store) => {
                let scope = AuditScope::Org(name.clone());
                let start = Self::org_log_start(&**store, &org).await?;
                let events = Self::org_log_page(&**store, &scope, start, query).await?;
                crate::integrity::check_events(&scope, events)
            }
            None => Ok(Vec::new()),
        }
    }

    /// Past the deletion of the name's previous holder. Every deletion is logged before it happens, so a creation
    /// with none after it is this organization's; one followed by a deletion is only if it is no older.
    async fn org_log_start(store: &dyn AuditStore, org: &AccountRecord) -> Result<LogStart> {
        let scope = AuditScope::Org(org.user.clone());
        let newest = |action, before| AuditQuery {
            action: Some(action),
            before,
            limit: 1,
            ..AuditQuery::default()
        };
        let query = newest(AuditAction::OrgCreated, None);
        let created = store.list(&scope, &query).await?.pop();
        let query = newest(AuditAction::OrgDeleted, None);
        let mut deleted = store.list(&scope, &query).await?.pop();
        let created = created
            .filter(|c| deleted.as_ref().is_none_or(|d| d.id < c.id) || c.at >= org.created_at);
        if let Some(c) = &created {
            let query = newest(AuditAction::OrgDeleted, Some(c.id));
            deleted = store.list(&scope, &query).await?.pop();
        }
        Ok(deleted.map_or(LogStart::Whole, |d| LogStart::After {
            deleted: d.id,
            created: created.map(|c| (c.id, org.created_at)),
        }))
    }

    /// One page from `start` on, without the entries v0.4.7 wrote for tokens of an earlier holder of the name.
    async fn org_log_page(
        store: &dyn AuditStore,
        scope: &AuditScope,
        start: LogStart,
        query: &AuditQuery,
    ) -> Result<Vec<AuditEvent>> {
        let earlier = Self::earlier_tokens(store, scope, start).await?;
        let (mut query, mut events) = (query.clone(), Vec::new());
        loop {
            let page = store.list(scope, &query).await?;
            let last = page.len() < query.limit || page.iter().any(|e| start.passed(e));
            query.before = page.last().map(|e| e.id);
            events.extend(page.into_iter().filter(|e| {
                start.includes(e) && !token_of(e).is_some_and(|t| earlier.contains(t))
            }));
            if last || events.len() >= query.limit {
                events.truncate(query.limit);
                return Ok(events);
            }
        }
    }

    /// The tokens whose creation this log holds from before the name's previous holder was deleted.
    async fn earlier_tokens(
        store: &dyn AuditStore,
        scope: &AuditScope,
        start: LogStart,
    ) -> Result<HashSet<String>> {
        let mut found = HashSet::new();
        let LogStart::After { deleted: id, .. } = start else {
            return Ok(found);
        };
        let mut query = AuditQuery {
            action: Some(AuditAction::TokenCreated),
            before: Some(id),
            limit: EARLIER_TOKENS_PAGE,
            ..AuditQuery::default()
        };
        loop {
            let page = store.list(scope, &query).await?;
            found.extend(page.iter().filter_map(token_of).map(str::to_string));
            if page.len() < query.limit {
                return Ok(found);
            }
            query.before = page.last().map(|e| e.id);
        }
    }

    /// One step of checking the organization log's hashes and links. Owners only.
    pub async fn verify_org_audit(
        &self,
        actor: &Identity,
        name: &UserId,
        cursor: Option<&str>,
        budget: usize,
    ) -> Result<VerifyReport> {
        actor.require_org_grant(name, ORG_AUDIT_READ)?;
        let org = self.org(name).await?;
        self.require_org_owner(name, &actor.user).await?;
        self.limit_verify(actor).await?;
        let start = match &self.audit {
            Some(store) => Self::org_log_start(&**store, &org).await?,
            None => LogStart::Whole,
        };
        self.verify_log(&AuditScope::Org(name.clone()), start, cursor, budget)
            .await
    }

    /// The organization's members with their role. Any member may list them.
    pub async fn org_members(
        &self,
        actor: &Identity,
        org: &UserId,
    ) -> Result<Vec<(UserId, OrgRole)>> {
        actor.require_org_grant(org, ORG_MEMBERS_READ)?;
        self.org(org).await?;
        if self.store.org_role(org, &actor.user).await?.is_none() {
            return Err(PynError::NotOrgMember(org.to_string()));
        }
        self.store.org_members(org).await
    }

    /// One page of `org_members`, after the user named `after`, and the name to pass back for the next page.
    pub async fn org_members_page(
        &self,
        actor: &Identity,
        org: &UserId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<(UserId, OrgRole)>, Option<String>)> {
        let mut all = self.org_members(actor, org).await?;
        all.retain(|(u, _)| after.is_none_or(|a| u.as_str() > a));
        all.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        Ok(crate::paging::cut(all, limit, |(u, _)| u.to_string()))
    }

    /// Changes a member's role. Owners only; the last owner cannot be demoted.
    pub async fn set_org_member_role(
        &self,
        actor: &Identity,
        org: &UserId,
        user: &UserId,
        role: OrgRole,
    ) -> Result<()> {
        actor.require_org_grant(org, ORG_MEMBERS_WRITE)?;
        self.org(org).await?;
        self.require_org_owner(org, &actor.user).await?;
        self.ensure_owner_writable(org).await?;
        let max_owned = self.owned_org_cap(user).await?;
        let change = self.store.set_org_role(org, user, role, max_owned).await?;
        let old = self.member_change(org, user, change)?;
        if old != MaybeKnown::Known(role) {
            let detail = format!("{user}: {old} -> {role}");
            self.record(
                AuditScope::Org(org.clone()),
                actor.into(),
                AuditAction::OrgMemberRoleChanged,
                detail,
            )
            .await?;
        }
        Ok(())
    }

    /// Removes a member, their team memberships and their direct grants on the organization's repositories. A member may remove
    /// themselves; otherwise owners only. The last owner cannot leave.
    pub async fn remove_org_member(
        &self,
        actor: &Identity,
        org: &UserId,
        user: &UserId,
    ) -> Result<()> {
        actor.refuse_agent()?;
        actor.require_org_grant(org, ORG_MEMBERS_WRITE)?;
        self.org(org).await?;
        if actor.user != *user {
            self.require_org_owner(org, &actor.user).await?;
        }
        self.ensure_owner_writable(org).await?;
        let (mut granted, mut ids) = (Vec::new(), Vec::new());
        if let Some(registry) = &self.registry {
            for repo in registry.list_repos(Some(org)).await? {
                ids.push(repo.id.clone());
                if self.store.direct_role(&repo.id, user).await?.is_some() {
                    granted.push(repo);
                }
            }
        }
        let teams = self.store.teams_of(org, user).await?;
        let rules = self
            .rules_note(
                org,
                &crate::repo_policy::CreationSubject::User(user.clone()),
            )
            .await?;
        let change = self.store.remove_org_member(org, user, &ids).await?;
        self.member_change(org, user, change)?;
        granted.extend(self.drop_late_roles(org, user).await?);
        let mut detail = if actor.user == *user {
            format!("{user} left")
        } else {
            format!("{user} removed")
        };
        if !granted.is_empty() {
            let repos = join(granted.iter().map(|r| r.address()));
            detail.push_str(&format!("; direct access dropped in {repos}"));
        }
        if !teams.is_empty() {
            detail.push_str(&format!("; removed from teams {}", join(teams.iter())));
        }
        detail.push_str(&rules);
        self.record(
            AuditScope::Org(org.clone()),
            actor.into(),
            AuditAction::OrgMemberRemoved,
            detail,
        )
        .await
    }

    /// Takes away direct roles in repositories created while `user` was being removed, which the removal did not list.
    /// No new one can follow: giving a role and creating a repository both check the membership that is now gone.
    async fn drop_late_roles(&self, org: &UserId, user: &UserId) -> Result<Vec<RepoRecord>> {
        let mut dropped = Vec::new();
        if let Some(registry) = &self.registry {
            for repo in registry.list_repos(Some(org)).await? {
                let Some(role) = self.store.direct_role(&repo.id, user).await? else {
                    continue;
                };
                match self
                    .store
                    .remove_role_with_events(&repo.id, user, role, None)
                    .await
                {
                    Ok(true) => dropped.push(repo),
                    // A repository deleted meanwhile took its roles with it.
                    Ok(false) | Err(PynError::RepoNotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(dropped)
    }

    fn member_change(
        &self,
        org: &UserId,
        user: &UserId,
        change: OrgMemberChange,
    ) -> Result<MaybeKnown<OrgRole>> {
        match change {
            OrgMemberChange::Done(old) => Ok(old),
            OrgMemberChange::NotMember => Err(PynError::OrgMemberNotFound {
                org: org.to_string(),
                user: user.to_string(),
            }),
            OrgMemberChange::LastOwner => Err(PynError::LastOrgOwner(org.to_string())),
        }
    }

    /// A direct grant on an organization's repository goes only to a member of that organization, which is returned.
    pub(super) async fn require_grantable(
        &self,
        repo: &RepoId,
        user: &UserId,
    ) -> Result<Option<UserId>> {
        let Some(registry) = &self.registry else {
            return Ok(None);
        };
        let Some(record) = registry.get_repo(repo).await? else {
            return Ok(None);
        };
        if !self.is_org(&record.owner).await? {
            return Ok(None);
        }
        if self.store.org_role(&record.owner, user).await?.is_none() {
            return Err(not_org_member(&record.owner, user));
        }
        Ok(Some(record.owner))
    }

    pub(super) async fn is_org_repo(&self, repo: &RepoId) -> Result<bool> {
        let Some(registry) = &self.registry else {
            return Ok(false);
        };
        match registry.get_repo(repo).await? {
            Some(record) => self.is_org(&record.owner).await,
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemoryAccessStore, MemoryMetadataStore};
    use crate::{Role, SystemClock};

    #[tokio::test]
    async fn a_repository_deleted_while_late_roles_are_dropped_is_skipped() {
        let (acme, bob) = (UserId::new("acme"), UserId::new("bob"));
        let store = Arc::new(MemoryAccessStore::new());
        let meta = Arc::new(MemoryMetadataStore::new());
        for name in ["game", "tools"] {
            let record = RepoRecord {
                id: RepoId::new(name),
                owner: acme.clone(),
                name: name.into(),
                visibility: crate::Visibility::Private,
                settings: Default::default(),
                storage_cap: None,
                object_format: Default::default(),
                initial_policy: None,
                import_policy: None,
                created_at: chrono::Utc::now(),
                about: Default::default(),
                fork_of: None,
                restriction: None,
            };
            store
                .set_role(&record.id, &bob, Role::Reader)
                .await
                .unwrap();
            meta.create_repo(record).await.unwrap();
        }
        store.mark_deleted(&RepoId::new("game"));
        let events = Arc::new(crate::MemoryLimitEvents::new());
        let access = AccessService::new(store, Arc::new(SystemClock), events).with_registry(meta);
        let dropped = access.drop_late_roles(&acme, &bob).await.unwrap();
        let names: Vec<_> = dropped.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["tools"]);
    }
}
