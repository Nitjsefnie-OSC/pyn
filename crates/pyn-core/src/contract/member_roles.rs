//! Direct roles on an organization's repository given while something else changes the person's role or membership.

use std::sync::Arc;

use super::{Access, HookedMeta, at, session, user};
use crate::access::{OrgRole, Principal, Role};
use crate::memory::{MemoryAuditStore, MemoryObjectStore};
use crate::repo_policy::MemberCreation;
use crate::{
    AccessService, AuditAction, AuditQuery, AuditScope, AuditStore, ManualClock, MetadataStore,
    PynError, RepoId, Repositories, RoleReplace, Rules,
};

struct World {
    access: Arc<AccessService>,
    repos: Arc<Repositories>,
    meta: Arc<HookedMeta>,
    audit: Arc<MemoryAuditStore>,
    repo: RepoId,
    alice: Principal,
}

/// alice owns acme with the repository game; bob is a member.
async fn world(store: &Access) -> World {
    let meta = HookedMeta::new();
    let clock = Arc::new(ManualClock::new(at(0)));
    let audit = Arc::new(MemoryAuditStore::new());
    let events = Arc::new(crate::MemoryLimitEvents::new());
    let access = Arc::new(
        AccessService::new(store.clone(), clock.clone(), events)
            .with_registry(meta.clone())
            .with_audit(audit.clone()),
    );
    let repos = Arc::new(Repositories::new(
        meta.clone(),
        Arc::new(MemoryObjectStore::new()),
        audit.clone(),
        access.clone(),
        clock,
        Rules::empty(),
    ));
    let (alice, acme, bob) = (session("alice"), user("acme"), user("bob"));
    access.create_org(&alice, "acme").await.unwrap();
    store.create_user(&bob, at(0)).await.unwrap();
    store
        .add_org_member(&acme, &bob, OrgRole::Member)
        .await
        .unwrap();
    let game = repos.create(&alice, &acme, "game", None, None).await;
    let repo = game.unwrap().id;
    World {
        alice: access.principal_in(&repo, &alice).await.unwrap(),
        access,
        repos,
        meta,
        audit,
        repo,
    }
}

impl World {
    /// Gives bob `role` with `hook` run after the `skip`th repository read; `None` when there are fewer reads.
    async fn give(&self, role: Role, skip: usize, hook: super::Hook) -> Option<crate::Result<()>> {
        self.meta.after_repo_read(skip, hook);
        let given = self
            .access
            .set_user_role(&self.alice, &self.repo, &user("bob"), role)
            .await;
        let unused = self.meta.after_repo_read.lock().unwrap().take();
        unused.is_none().then_some(given)
    }
}

pub async fn a_role_never_outlives_the_membership_it_was_given_under(store: Access) {
    let w = world(&store).await;
    let (acme, bob) = (user("acme"), user("bob"));
    let join = async || {
        let joined = store.add_org_member(&acme, &bob, OrgRole::Member).await;
        joined.unwrap();
    };
    let held = async || store.role_of(&w.repo, &bob).await.unwrap();

    for skip in 0.. {
        let access = w.access.clone();
        let leave: super::Hook = Box::new(move || {
            Box::pin(async move {
                let (alice, acme, bob) = (session("alice"), user("acme"), user("bob"));
                access.remove_org_member(&alice, &acme, &bob).await.unwrap();
            })
        });
        let Some(given) = w.give(Role::Writer, skip, leave).await else {
            assert!(skip > 1, "the removal never landed between the checks");
            break;
        };
        let err = given.unwrap_err();
        assert!(matches!(err, PynError::UserNotOrgMember { .. }), "{err}");
        assert_eq!(held().await, None, "removed after read {skip}");
        join().await;
    }

    for round in 0..50 {
        let (a, b) = (w.access.clone(), w.access.clone());
        let (alice, repo) = (w.alice.clone(), w.repo.clone());
        let give = tokio::spawn(async move {
            a.set_user_role(&alice, &repo, &user("bob"), Role::Writer)
                .await
        });
        let leave = tokio::spawn(async move {
            b.remove_org_member(&session("alice"), &user("acme"), &user("bob"))
                .await
        });
        let given = give.await.unwrap();
        leave.await.unwrap().unwrap();
        assert!(
            matches!(given, Ok(()) | Err(PynError::UserNotOrgMember { .. })),
            "{given:?}"
        );
        assert_eq!(held().await, None, "round {round}");
        join().await;
    }

    let outsider = user("carol");
    store.create_user(&outsider, at(0)).await.unwrap();
    let refused = store
        .replace_role_with_events(&w.repo, &outsider, Some(&acme), None, Role::Reader, None)
        .await
        .unwrap();
    assert_eq!(refused, RoleReplace::NotMember);
    assert_eq!(store.role_of(&w.repo, &outsider).await.unwrap(), None);
}

pub async fn a_repository_created_during_a_removal_leaves_the_former_member_no_role(store: Access) {
    let w = world(&store).await;
    let (alice, acme, bob) = (session("alice"), user("acme"), user("bob"));
    let creation = w
        .access
        .set_member_creation(&alice, &acme, MemberCreation::Both)
        .await;
    creation.unwrap();

    let (access, repos) = (w.access.clone(), w.repos.clone());
    w.meta.after_repo_list(Box::new(move || {
        Box::pin(async move {
            let (alice, bob, acme) = (session("alice"), session("bob"), user("acme"));
            let given = repos.create(&alice, &acme, "given", None, None).await;
            let given = given.unwrap().id;
            let owner = access.principal_in(&given, &alice).await.unwrap();
            access
                .set_user_role(&owner, &given, &user("bob"), Role::Writer)
                .await
                .unwrap();
            let own = repos.create(&bob, &acme, "own", None, None).await;
            let own = own.unwrap().id;
            let held = access.role_in(&own, &user("bob")).await.unwrap();
            assert_eq!(held, Some(Role::Admin));
        })
    }));
    w.access
        .remove_org_member(&alice, &acme, &bob)
        .await
        .unwrap();

    let names: Vec<_> = {
        let all = w.meta.list_repos(Some(&acme)).await.unwrap();
        all.into_iter().map(|r| r.name).collect()
    };
    assert_eq!(names, ["game", "given", "own"], "both were created");
    assert_eq!(store.repos_of(&bob).await.unwrap(), []);
    let query = AuditQuery {
        action: Some(AuditAction::OrgMemberRemoved),
        limit: 1,
        ..AuditQuery::default()
    };
    let logged = w.audit.list(&AuditScope::Org(acme), &query).await.unwrap();
    assert!(
        logged[0].detail.contains("acme/given, acme/own"),
        "{}",
        logged[0].detail
    );
}

pub async fn a_role_someone_else_just_gave_is_a_success_when_it_is_the_one_asked_for(
    store: Access,
) {
    let w = world(&store).await;
    let bob = user("bob");
    let other = |role: Role| -> super::Hook {
        let (access, alice, repo) = (w.access.clone(), w.alice.clone(), w.repo.clone());
        Box::new(move || {
            Box::pin(async move {
                let given = access
                    .set_user_role(&alice, &repo, &user("bob"), role)
                    .await;
                given.unwrap();
            })
        })
    };
    let reset = async || {
        let removed = w.access.remove_user_role(&w.alice, &w.repo, &bob).await;
        removed.unwrap();
    };
    let held = async || store.role_of(&w.repo, &bob).await.unwrap();
    let query = AuditQuery {
        action: Some(AuditAction::MemberAdded),
        limit: 500,
        ..AuditQuery::default()
    };
    let scope = AuditScope::from(&w.repo);
    let added = async || w.audit.list(&scope, &query).await.unwrap().len();

    let mut refused = 0;
    for skip in 0.. {
        let before = added().await;
        let Some(same) = w.give(Role::Writer, skip, other(Role::Writer)).await else {
            assert!(skip > 1, "no other request landed between the checks");
            break;
        };
        same.unwrap();
        assert_eq!(held().await, Some(Role::Writer));
        assert_eq!(added().await, before + 1, "one request gave it");
        reset().await;

        let different = w.give(Role::Writer, skip, other(Role::Reader)).await;
        match different.unwrap() {
            Ok(()) => assert_eq!(held().await, Some(Role::Writer)),
            Err(PynError::RoleChanged) => {
                refused += 1;
                assert_eq!(held().await, Some(Role::Reader), "the other role stays");
            }
            Err(e) => panic!("{e}"),
        }
        reset().await;
    }
    assert!(refused > 0);
}
