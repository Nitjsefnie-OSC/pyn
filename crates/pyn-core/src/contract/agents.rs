//! Agent tokens and their locks, for every `MetadataStore` and access store pair.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};

use super::push::{Files, build, objects};
use super::{Access, Store, Webhooks, path, user};
use crate::access::fixtures;
use crate::enforce::WritePath;
use crate::memory::{MemoryAuditStore, MemoryObjectStore};
use crate::merge::{FastForward, MergeRequest};
use crate::service::{MergePull, OpenPull};
use crate::{
    AccessService, AgentAccess, AuditAction, AuditQuery, AuditScope, AuditStore, ChangeEntry,
    Clock, Credential, Deletion, FileMode, GrantLevel, Holder, Identity, LockView, ManualClock,
    MemoryLimitEvents, NewSubscription, NewToken, ObjectId, Permission, Principal, PynError,
    RepoAbout, RepoAccess, RepoId, RepoPath, RepoRecord, RepoService, Repositories, RevisionId,
    Role, Rules, Taking, TokenExpiry, TokenId, TokenRecord, TokenResource, WebhookScope,
    WebhookSettings,
};

const RULES: &str =
    "[meta]\ndefault = \"shared\"\nmax_locks_per_user = 3\n[exclusive]\npaths = [\"Content/\"]\n";

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap()
}

fn session(name: &str) -> Identity {
    Identity {
        user: user(name),
        credential: Credential::Session,
    }
}

fn write() -> BTreeMap<TokenResource, GrantLevel> {
    [
        (TokenResource::Contents, GrantLevel::Write),
        (TokenResource::Locks, GrantLevel::Write),
    ]
    .into()
}

fn with_locks_admin() -> BTreeMap<TokenResource, GrantLevel> {
    let mut grants = write();
    grants.insert(TokenResource::Locks, GrantLevel::Admin);
    grants
}

/// An administrator acting as alice, whose agents they are not told of.
fn acting_as_alice() -> Identity {
    Identity {
        user: user("alice"),
        credential: Credential::AccessSession(crate::AccessSessionRecord {
            id: TokenId("s".into()),
            secret_hash: "00".repeat(32),
            admin_session: "11".repeat(32),
            admin_id: crate::AccountId::new("u-root"),
            admin: user("root"),
            account_id: crate::AccountId::new("u-alice"),
            user: user("alice"),
            reason: crate::AccessSessionReason::Other,
            notes: None,
            started_at: t0(),
            expires_at: t0() + Duration::hours(1),
            ended_at: None,
            end: None,
        }),
    }
}

struct World {
    store: Access,
    meta: Store,
    clock: Arc<ManualClock>,
    access: Arc<AccessService>,
    repos: Arc<Repositories>,
    audit: Arc<dyn AuditStore>,
    hooks: Webhooks,
    game: RepoRecord,
    svc: Arc<RepoService>,
}

/// The four callers of the lock table: alice, two of her agents and bob, all able to write and lock.
struct Callers {
    person: Principal,
    one: Principal,
    two: Principal,
    other: Principal,
}

async fn world(meta: Store, store: Access, hooks: Webhooks) -> World {
    world_logging_to(meta, store, hooks, Arc::new(MemoryAuditStore::new())).await
}

async fn world_logging_to(
    meta: Store,
    store: Access,
    hooks: Webhooks,
    audit: Arc<dyn AuditStore>,
) -> World {
    let clock = Arc::new(ManualClock::new(t0()));
    for name in ["alice", "bob", "root"] {
        store.ensure_user(&user(name), t0()).await.unwrap();
    }
    store.set_admin(&user("root"), true).await.unwrap();
    let access = Arc::new(
        AccessService::new(
            store.clone(),
            clock.clone(),
            Arc::new(MemoryLimitEvents::new()),
        )
        .with_registry(meta.clone())
        .with_audit(audit.clone())
        .with_webhooks(hooks.clone(), WebhookSettings::default()),
    );
    let repos = Arc::new(Repositories::new(
        meta.clone(),
        Arc::new(MemoryObjectStore::new()),
        audit.clone(),
        access.clone(),
        clock.clone(),
        Rules::from_toml(RULES).unwrap(),
    ));
    let game = create(&repos, "alice", "game").await;
    store
        .set_role(&game.id, &user("bob"), Role::Maintainer)
        .await
        .unwrap();
    store
        .set_role(&game.id, &user("root"), Role::Admin)
        .await
        .unwrap();
    let svc = repos.open("alice", "game").await.unwrap().service;
    World {
        store,
        meta,
        clock,
        access,
        repos,
        audit,
        hooks,
        game,
        svc,
    }
}

async fn create(repos: &Repositories, owner: &str, name: &str) -> RepoRecord {
    repos
        .create_with_starter(
            &session(owner),
            &user(owner),
            name,
            None,
            None,
            None,
            RepoAbout::default(),
            None,
            None,
        )
        .await
        .unwrap()
}

impl World {
    fn request(&self, name: &str) -> NewToken {
        NewToken {
            grants: write(),
            agent: Some(AgentAccess::Granted),
            expiry: TokenExpiry::Default,
            ..fixtures::new_token(name, "alice", &[], vec![self.game.id.clone()])
        }
    }

    async fn mint(&self, req: NewToken) -> (TokenRecord, Identity) {
        let (record, raw) = self
            .access
            .create_token(&session("alice"), req)
            .await
            .unwrap();
        let who = self.access.identify(&raw).await.unwrap();
        (record, who)
    }

    async fn agent(&self, name: &str) -> (TokenId, Principal) {
        let (record, who) = self.mint(self.request(name)).await;
        (record.id, self.principal(&who).await)
    }

    async fn principal(&self, who: &Identity) -> Principal {
        self.access.principal_in(&self.game.id, who).await.unwrap()
    }

    async fn callers(&self) -> Callers {
        Callers {
            person: self.principal(&session("alice")).await,
            one: self.agent("agent-1").await.1,
            two: self.agent("agent-2").await.1,
            other: self.principal(&session("bob")).await,
        }
    }

    async fn blob(&self, text: &str) -> ObjectId {
        self.svc
            .upload_blob(text.as_bytes().to_vec())
            .await
            .unwrap()
    }

    /// Two revisions of an exclusive file, so that r1 can be restored over r2.
    async fn seeded(&self, p: &str) -> RepoPath {
        let p = path(p);
        let person = self.principal(&session("alice")).await;
        for (text, base) in [("one", None), ("two", Some(RevisionId(1)))] {
            if base.is_some() {
                self.svc.checkout(&p, &person, base).await.unwrap();
            }
            let content = self.blob(text).await;
            self.svc
                .checkin(&person, &p, content, base, text.into())
                .await
                .unwrap();
        }
        p
    }

    async fn holder(&self, p: &RepoPath) -> Option<Holder> {
        self.svc.lock_of(p).await.unwrap().map(|l| l.holder)
    }

    /// The lock events queued since the last call, as type and payload.
    async fn lock_events(&self) -> Vec<String> {
        let due = self
            .hooks
            .claim_due(1000, Duration::minutes(1), t0() + Duration::days(400))
            .await
            .unwrap();
        let mut events: Vec<_> = due.into_iter().map(|d| d.event).collect();
        events.sort_by_key(|e| e.id);
        events
            .into_iter()
            .map(|e| e.event_type)
            .filter(|t| t.starts_with("lock."))
            .collect()
    }

    async fn all_tokens_ended(&self) -> bool {
        let tokens = self.store.list_tokens(&user("alice")).await.unwrap();
        tokens.iter().all(|t| t.revoked_at.is_some())
    }

    async fn watch_events(&self) {
        self.hooks
            .create_subscription(
                NewSubscription {
                    scope: WebhookScope::Repository(self.game.id.clone()),
                    name: "all".into(),
                    url: "https://example.test/hook".into(),
                    event_types: vec![],
                    enabled: true,
                    created_by: user("alice"),
                },
                t0(),
            )
            .await
            .unwrap();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Checkout,
    Renew,
    Checkin,
    Delete,
    Rename,
    Restore,
    Push,
}

async fn run(w: &World, op: Op, who: &Principal, p: &RepoPath) -> crate::Result<()> {
    let head = Some(RevisionId(2));
    let changes = |entries, deletions| {
        w.svc
            .checkin_changes_on("main", who, entries, deletions, "m".into())
    };
    let gone = Deletion {
        path: p.clone(),
        base: head,
    };
    match op {
        Op::Checkout => w.svc.checkout(p, who, head).await.map(drop),
        Op::Renew => w.svc.renew(std::slice::from_ref(p), who).await.map(drop),
        Op::Checkin => {
            let content = w.blob("three").await;
            let done = w.svc.checkin(who, p, content, head, "m".into()).await;
            done.map(drop)
        }
        Op::Delete => changes(Vec::new(), vec![gone]).await.map(drop),
        Op::Rename => {
            let moved = ChangeEntry {
                path: path(&format!("{p}.moved")),
                content: w.blob("two").await,
                file_mode: FileMode::Regular,
                base: None,
            };
            changes(vec![moved], vec![gone]).await.map(drop)
        }
        Op::Restore => {
            let (from, over) = (RevisionId(1), RevisionId(2));
            let confirm = format!("{p}@r2");
            let done = w.svc.restore(who, p, from, over, &confirm, None).await;
            done.map(drop)
        }
        Op::Push => {
            let tip = w.svc.branch("main").await?.head.unwrap();
            let mut files: Files = w
                .svc
                .snapshot_on("main")
                .await?
                .entries
                .into_iter()
                .map(|e| {
                    let r = e.revision;
                    (r.path.to_string(), (r.file_mode, r.content))
                })
                .collect();
            files.insert(p.to_string(), (FileMode::Regular, w.blob("pushed").await));
            let commit = build(&files, Some(tip), "push", 9);
            let done = w
                .svc
                .push_commits_recorded(who, "main", objects(&[&commit]));
            done.await.map(drop)
        }
    }
}

/// The lock table: who may use a lock, who is refused, and what each refusal says.
pub async fn a_lock_is_its_holders_alone(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let (person, one, two, other) = (&c.person, &c.one, &c.two, &c.other);
    let ops = [
        Op::Checkout,
        Op::Renew,
        Op::Checkin,
        Op::Delete,
        Op::Rename,
        Op::Restore,
        Op::Push,
    ];
    for op in ops {
        for (held_by, holder) in [("person", person), ("one", one)] {
            for (asks, caller) in [
                ("person", person),
                ("one", one),
                ("two", two),
                ("bob", other),
            ] {
                let case = format!("{op:?}: held by {held_by}, asked by {asks}");
                let p = w
                    .seeded(&format!("Content/{op:?}-{held_by}-{asks}.umap"))
                    .await;
                let head = Some(RevisionId(2));
                let lock = w.svc.checkout(&p, holder, head).await.unwrap();
                let done = run(&w, op, caller, &p).await;
                if caller == holder {
                    done.unwrap_or_else(|e| panic!("{case}: {e}"));
                    w.svc.release(&p, holder).await.ok();
                    continue;
                }
                let err = done.expect_err(&case);
                if op == Op::Renew {
                    assert!(matches!(err, PynError::NotLockHolder(_)), "{case}: {err}");
                } else {
                    let PynError::LockHeld { owner, agent, .. } = &err else {
                        panic!("{case}: {err}");
                    };
                    assert_eq!(owner, &user("alice"), "{case}");
                    let told = held_by == "one" && asks != "bob";
                    let name = agent.as_ref().map(|a| a.name.as_str());
                    assert_eq!(name, told.then_some("agent-1"), "{case}");
                    assert_eq!(err.to_string().contains("agent"), told, "{case}: {err}");
                }
                assert_eq!(w.svc.lock_of(&p).await.unwrap(), Some(lock), "{case}");
                let revisions = w.svc.history(&p).await.unwrap().len();
                assert_eq!(revisions, 2, "{case}");
                w.svc.release(&p, holder).await.unwrap();
            }
        }
    }
}

/// Releasing: the person commands their agents' locks, and no agent commands anyone's.
pub async fn only_the_person_releases_an_agents_lock(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let (person, one, two, other) = (&c.person, &c.one, &c.two, &c.other);
    let p = w.seeded("Content/a.umap").await;
    for (holder, caller, allowed) in [
        (person, person, true),
        (person, one, false),
        (person, other, false),
        (one, person, true),
        (one, one, true),
        (one, two, false),
        (one, other, false),
    ] {
        let case = format!("{:?} by {:?}", holder.agent, caller.agent);
        w.svc
            .checkout(&p, holder, Some(RevisionId(2)))
            .await
            .unwrap();
        match w.svc.release(&p, caller).await {
            Ok(()) => assert!(allowed, "{case}"),
            Err(PynError::NotLockHolder(_)) => {
                assert!(!allowed, "{case}");
                w.svc.release(&p, holder).await.unwrap();
            }
            Err(e) => panic!("{case}: {e}"),
        }
        assert_eq!(w.holder(&p).await, None, "{case}");
    }
}

/// A merge and a pull request's merge are held to the same rule as a push.
pub async fn merges_need_the_callers_own_lock(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let (person, one, two, other) = (&c.person, &c.one, &c.two, &c.other);
    let p = w.seeded("Content/a.umap").await;
    let head = Some(RevisionId(2));
    w.svc.create_branch(person, "side", None).await.unwrap();
    w.svc.checkout_on("side", &p, person, head).await.unwrap();
    let content = w.blob("side").await;
    w.svc
        .checkin_on(
            "side",
            person,
            &p,
            content,
            FileMode::Regular,
            head,
            "side".into(),
        )
        .await
        .unwrap();
    let pull = w
        .svc
        .open_pull(
            person,
            OpenPull {
                title: "side".into(),
                body: String::new(),
                draft: false,
                base: None,
                head: "side".into(),
            },
        )
        .await
        .unwrap()
        .number;
    let merge = || MergeRequest {
        source: "side".into(),
        target: None,
        fast_forward: FastForward::default(),
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    for (holder, refused) in [(person, [one, two, other]), (one, [person, two, other])] {
        w.svc.checkout(&p, holder, head).await.unwrap();
        for caller in refused {
            let err = w.svc.merge(caller, merge()).await.unwrap_err();
            assert!(matches!(err, PynError::LockHeld { .. }), "{err}");
            let err = w
                .svc
                .merge_pull(caller, pull, MergePull::default())
                .await
                .unwrap_err();
            let PynError::PullLocksHeld(held) = &err else {
                panic!("{err}");
            };
            let told = holder == one && caller != other;
            assert_eq!(held[0].owner, user("alice"));
            assert_eq!(held[0].agent.is_some(), told, "{err}");
            assert_eq!(err.to_string().contains("agent"), told, "{err}");
        }
        assert_eq!(
            w.holder(&p).await.as_ref(),
            Some(holder.claimant().holder())
        );
        w.svc.release(&p, holder).await.unwrap();
    }
    w.svc.checkout(&p, one, head).await.unwrap();
    w.svc
        .merge_pull(one, pull, MergePull::default())
        .await
        .unwrap();
    assert_eq!(
        w.svc.head(&p).await.unwrap().unwrap().author,
        user("alice"),
        "an agent's work is the account's"
    );
}

/// `lists` of a person has their agents' locks, of an agent only its own.
pub async fn lists_of_a_person_include_their_agents(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let (mine, its) = (path("Content/mine.umap"), path("Content/its.umap"));
    w.svc.checkout(&mine, &c.person, None).await.unwrap();
    w.svc.checkout(&its, &c.one, None).await.unwrap();
    let repos = [w.game.id.clone()];
    for (who, paths) in [
        (&c.person, vec![&its, &mine]),
        (&c.one, vec![&its]),
        (&c.two, vec![]),
        (&c.other, vec![]),
    ] {
        let holder = who.claimant().holder().clone();
        let listed = w.meta.list_locks_of(&holder, w.clock.now()).await.unwrap();
        let found: Vec<_> = listed.iter().map(|(_, l)| &l.path).collect();
        assert_eq!(found, paths);
        let lead = Duration::days(2);
        let counted = w
            .meta
            .count_expiring_locks_of(&holder, &repos, w.clock.now(), lead)
            .await
            .unwrap();
        assert_eq!(counted, paths.len() as u64);
        let view = LockView::HeldBy(holder);
        let (page, _) = w.svc.lock_page(&view, None, None, 50).await.unwrap();
        assert_eq!(page.iter().map(|l| &l.path).collect::<Vec<_>>(), paths);
    }
}

/// Taking over replaces only a lock of one's own agent, as a new lease, with the events of a release and a lock.
pub async fn a_take_over_replaces_only_ones_own_agents_lock(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    w.watch_events().await;
    let c = w.callers().await;
    let p = w.seeded("Content/a.umap").await;
    w.lock_events().await;
    let head = Some(RevisionId(2));
    let take = |who: &Principal| {
        let (svc, p, who) = (w.svc.clone(), p.clone(), who.clone());
        async move { svc.checkout_as("main", &p, &who, head, Taking::Over).await }
    };
    let first = w.svc.checkout(&p, &c.one, head).await.unwrap();
    for refused in [&c.two, &c.other] {
        let err = take(refused).await.unwrap_err();
        assert!(matches!(err, PynError::LockHeld { .. }), "{err}");
    }
    w.clock.advance(Duration::minutes(5));
    let taken = take(&c.person).await.unwrap();
    assert_eq!(taken.holder, Holder::person(user("alice")));
    assert!(taken.acquired_at > first.acquired_at);
    assert_eq!(
        w.lock_events().await,
        ["lock.acquired", "lock.released", "lock.acquired"]
    );
    let again = take(&c.person).await.unwrap();
    assert_eq!(again.acquired_at, taken.acquired_at, "repeating it renews");
    assert!(w.lock_events().await.is_empty());
    for refused in [&c.one, &c.other] {
        let err = take(refused).await.unwrap_err();
        assert!(matches!(err, PynError::LockHeld { .. }), "{err}");
    }
    w.svc.release(&p, &c.person).await.unwrap();
    let stale = w.svc.checkout(&p, &c.one, head).await.unwrap();
    let err = w
        .svc
        .checkout_as("main", &p, &c.person, None, Taking::Over)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");
    assert_eq!(w.holder(&p).await, Some(stale.holder));
}

/// Over the account's limit nobody gets another lock, and two agents racing for the last slot get one between them.
pub async fn the_lock_limit_counts_a_person_and_their_agents(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    w.svc.checkout(&a, &c.person, None).await.unwrap();
    w.svc.checkout(&b, &c.one, None).await.unwrap();
    for round in 0..12 {
        let race = |who: &Principal, name: &str| {
            let (svc, who) = (w.svc.clone(), who.clone());
            let p = path(&format!("Content/{name}-{round}.umap"));
            tokio::spawn(async move {
                let got = svc.checkout(&p, &who, None).await;
                (p, who, got)
            })
        };
        let mut won = Vec::new();
        for task in [race(&c.one, "one"), race(&c.two, "two")] {
            let (p, who, got) = task.await.unwrap();
            match got {
                Ok(_) => won.push((p, who)),
                Err(PynError::LockLimitReached { limit: 3 }) => {}
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(won.len(), 1, "round {round}");
        let err = w
            .svc
            .checkout(&path("Content/more.umap"), &c.person, None)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::LockLimitReached { .. }), "{err}");
        // Taking one over needs no slot.
        let (p, who) = won.pop().unwrap();
        w.svc
            .checkout_as("main", &p, &c.person, None, Taking::Over)
            .await
            .unwrap();
        w.svc.release(&p, &c.person).await.unwrap();
        assert!(who.agent.is_some());
    }
}

/// A lease and its renewals end no later than the agent token does, and an expired token writes nothing.
pub async fn a_lease_never_outlasts_the_agent_token(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    let end = t0() + Duration::hours(1);
    let req = NewToken {
        expiry: TokenExpiry::At(end),
        ..w.request("short")
    };
    let (_, who) = w.mint(req).await;
    let agent = w.principal(&who).await;
    let p = path("Content/a.umap");
    let lock = w.svc.checkout(&p, &agent, None).await.unwrap();
    assert_eq!(lock.expires_at, end);
    w.clock.advance(Duration::minutes(30));
    let again = w.svc.checkout(&p, &agent, None).await.unwrap();
    assert_eq!(again.expires_at, end);
    let err = w
        .svc
        .renew(std::slice::from_ref(&p), &agent)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::LeaseLimitReached { until, .. } if until == end),
        "{err}"
    );
    let all = w.svc.renew(&[], &agent).await.unwrap();
    assert!(all.renewed.is_empty());
    assert_eq!(all.at_limit.len(), 1);

    // The account with its agents ignored renews it under the token that holds it.
    let veiled = w.principal(&acting_as_alice()).await;
    let err = w
        .svc
        .renew(std::slice::from_ref(&p), &veiled)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::LeaseLimitReached { until, .. } if until == end),
        "{err}"
    );
    let again = w.svc.checkout(&p, &veiled, None).await.unwrap();
    assert_eq!(again.expires_at, end);

    // The request was authenticated before the token ran out.
    w.clock.advance(Duration::minutes(30));
    let err = w.svc.checkout(&p, &agent, None).await.unwrap_err();
    assert!(matches!(err, PynError::Unauthenticated(_)), "{err}");
    let shared = path("Source/a.cpp");
    let content = w.blob("x").await;
    let err = w
        .svc
        .checkin(&agent, &shared, content, None, "m".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::Unauthenticated(_)), "{err}");
    assert_eq!(w.holder(&p).await, None);
}

/// Every way an agent token stops working releases its locks with it, and nobody else's. Its person revoking it is a
/// release by hand; any other way looks like a lapsed lease.
pub async fn an_ended_agent_token_releases_its_locks(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    w.watch_events().await;
    let (mine, its) = (path("Content/mine.umap"), path("Content/its.umap"));
    let person = w.principal(&session("alice")).await;
    w.svc.checkout(&mine, &person, None).await.unwrap();
    let root = session("root");
    for how in ["own", "all", "recovery", "disable"] {
        let (id, agent) = w.agent("worker").await;
        w.svc.checkout(&its, &agent, None).await.unwrap();
        w.lock_events().await;
        match how {
            "own" => {
                let alice = session("alice");
                w.access.revoke_token(&alice, &id).await.unwrap();
                w.access.revoke_token(&alice, &id).await.unwrap();
            }
            "all" => {
                w.access.revoke_all_sessions_from_host(false).await.unwrap();
                assert!(w.holder(&its).await.is_some(), "created tokens stay");
                w.access.revoke_all_sessions_from_host(true).await.unwrap();
            }
            "recovery" => {
                w.access
                    .recover_admin("alice", "a new long password")
                    .await
                    .unwrap();
            }
            _ => {
                w.access
                    .disable_account(&root, &user("alice"), None)
                    .await
                    .unwrap();
            }
        }
        assert_eq!(w.holder(&its).await, None, "{how}");
        let event = if how == "own" {
            "lock.released"
        } else {
            "lock.expired"
        };
        assert_eq!(w.lock_events().await, [event], "{how}");
        let err = w.svc.checkout(&its, &agent, None).await.unwrap_err();
        assert!(matches!(err, PynError::Unauthenticated(_)), "{how}: {err}");
        assert_eq!(
            w.holder(&mine).await,
            Some(Holder::person(user("alice"))),
            "{how}: the person's own lock stays"
        );
        let released = AuditQuery {
            action: Some(AuditAction::Release),
            limit: 20,
            ..AuditQuery::default()
        };
        let log = w
            .audit
            .list(&AuditScope::Repo(w.game.id.clone()), &released)
            .await
            .unwrap();
        assert_eq!(
            log.len(),
            1,
            "{how}: only the person's own revoking is a release by hand"
        );
        assert_eq!(log[0].path.as_ref(), Some(&its), "{how}");
        assert_eq!(log[0].actor, user("alice"), "{how}");
    }
}

/// `refuse` makes the log refuse release entries and `mend` undoes that: revoking an agent token must then leave the
/// token working and its lock held, and once mended release both with their entry.
pub async fn revoking_an_agent_token_lands_with_its_audit_entries_or_not_at_all(
    meta: Store,
    access: Access,
    hooks: Webhooks,
    audit: Arc<dyn AuditStore>,
    refuse: impl AsyncFn(),
    mend: impl AsyncFn(),
) {
    let w = world_logging_to(meta, access, hooks, audit).await;
    let its = path("Content/its.umap");
    let (id, agent) = w.agent("worker").await;
    w.svc.checkout(&its, &agent, None).await.unwrap();
    let scope = AuditScope::Repo(w.game.id.clone());
    let released = AuditQuery {
        action: Some(AuditAction::Release),
        limit: 20,
        ..AuditQuery::default()
    };
    let alice = session("alice");

    refuse().await;
    w.access.revoke_token(&alice, &id).await.unwrap_err();
    assert!(w.holder(&its).await.is_some());
    assert!(w.audit.list(&scope, &released).await.unwrap().is_empty());
    w.svc.checkout(&its, &agent, None).await.unwrap();
    mend().await;

    w.access.revoke_token(&alice, &id).await.unwrap();
    assert_eq!(w.holder(&its).await, None);
    let log = w.audit.list(&scope, &released).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].path.as_ref(), Some(&its));
}

/// An administrator acting as the account takes over an agent's lock with the trace it leaves on the person's own.
pub async fn a_take_over_from_an_access_session_leaves_no_trace_of_the_agent(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    w.watch_events().await;
    let veiled = w.principal(&acting_as_alice()).await;
    let c = w.callers().await;
    let p = w.seeded("Content/a.umap").await;
    let head = Some(RevisionId(2));
    let released = AuditQuery {
        action: Some(AuditAction::Release),
        limit: 20,
        ..AuditQuery::default()
    };
    let scope = AuditScope::Repo(w.game.id.clone());
    for holder in [&c.person, &c.one] {
        w.svc.checkout(&p, holder, head).await.unwrap();
        w.lock_events().await;
        let before = w.audit.list(&scope, &released).await.unwrap().len();
        w.clock.advance(Duration::minutes(5));
        let lock = w
            .svc
            .checkout_as("main", &p, &veiled, head, Taking::Over)
            .await
            .unwrap();
        let after = w.audit.list(&scope, &released).await.unwrap().len();
        assert_eq!(
            &lock.holder,
            holder.claimant().holder(),
            "{:?}",
            holder.agent
        );
        assert!(w.lock_events().await.is_empty(), "{:?}", holder.agent);
        assert_eq!(before, after, "{:?}", holder.agent);
        w.svc.release(&p, holder).await.unwrap();
    }
}

/// A write of an account with its agents ignored releases the lock on another spelling of a new file as it does the
/// person's own, whoever holds it.
pub async fn a_veiled_write_releases_the_lock_on_another_spelling(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let veiled = w.principal(&acting_as_alice()).await;
    let c = w.callers().await;
    for (n, holder) in [&c.person, &c.one].into_iter().enumerate() {
        let held = path(&format!("Content/Fresh{n}.umap"));
        let written = path(&format!("Content/fresh{n}.umap"));
        w.svc.checkout(&held, holder, None).await.unwrap();
        let entry = ChangeEntry {
            path: written,
            content: w.blob("new").await,
            file_mode: FileMode::Regular,
            base: None,
        };
        let landed = w
            .svc
            .checkin_changes_on("main", &veiled, vec![entry], Vec::new(), "m".into())
            .await;
        landed.unwrap();
        assert_eq!(w.holder(&held).await, None, "{:?}", holder.agent);
    }
}

/// Revoking everything and recovering an administrator still end the agents, but their counts are of ordinary tokens.
pub async fn ending_everything_counts_ordinary_tokens_only(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let ordinary = |name: &str| NewToken {
        grants: write(),
        ..fixtures::new_token(name, "alice", &[], vec![w.game.id.clone()])
    };
    let alice = session("alice");
    w.mint(w.request("worker")).await;
    w.access.create_token(&alice, ordinary("ci")).await.unwrap();
    let done = w.access.revoke_all_sessions_from_host(true).await.unwrap();
    assert_eq!(done.tokens, 1, "{done:?}");
    assert!(w.all_tokens_ended().await);
    let log = w
        .audit
        .list(
            &AuditScope::Server,
            &AuditQuery {
                action: Some(AuditAction::AllSessionsRevoked),
                limit: 5,
                ..AuditQuery::default()
            },
        )
        .await
        .unwrap();
    assert!(
        log[0].detail.contains(", 1 access tokens"),
        "{}",
        log[0].detail
    );

    w.mint(w.request("worker")).await;
    w.access
        .create_token(&alice, ordinary("ci-2"))
        .await
        .unwrap();
    let done = w
        .access
        .recover_admin("alice", "a new long password")
        .await
        .unwrap();
    assert_eq!(done.tokens_revoked, 1);
    assert!(w.all_tokens_ended().await);
}

/// Enabling an account brings its agents back without their locks; removing it ends them for good.
pub async fn agents_come_back_with_their_account(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    let (root, alice) = (session("root"), user("alice"));
    let (_, agent) = w.agent("worker").await;
    let p = path("Content/a.umap");
    w.svc.checkout(&p, &agent, None).await.unwrap();
    w.access.disable_account(&root, &alice, None).await.unwrap();
    assert_eq!(w.holder(&p).await, None);
    w.access.enable_account(&root, &alice).await.unwrap();
    assert_eq!(w.holder(&p).await, None);
    w.svc.checkout(&p, &agent, None).await.unwrap();

    w.access.disable_account(&root, &alice, None).await.unwrap();
    w.store
        .purge_account_with_events(&alice, t0(), t0(), &[], None)
        .await
        .unwrap();
    let err = w.svc.checkout(&p, &agent, None).await.unwrap_err();
    assert!(matches!(err, PynError::Unauthenticated(_)), "{err}");
}

/// A write under way when its agent token is revoked lands whole before the release, or not at all.
pub async fn a_revoked_agents_push_lands_whole_or_not_at_all(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let alice = session("alice");
    // Revoked between the check and the write.
    for via in [WritePath::Changeset, WritePath::Push] {
        let p = w.seeded(&format!("Content/{}.umap", via.as_str())).await;
        let (id, agent) = w.agent("worker").await;
        let head = Some(RevisionId(2));
        w.svc.checkout(&p, &agent, head).await.unwrap();
        let (access, who) = (w.access.clone(), alice.clone());
        w.svc.before_next_write(via, async move {
            access.revoke_token(&who, &id).await.unwrap();
        });
        let op = match via {
            WritePath::Push => Op::Push,
            _ => Op::Delete,
        };
        let err = run(&w, op, &agent, &p).await.unwrap_err();
        assert!(
            matches!(err, PynError::Unauthenticated(_)),
            "{via:?}: {err}"
        );
        assert_eq!(w.svc.history(&p).await.unwrap().len(), 2, "{via:?}");
        assert_eq!(w.holder(&p).await, None, "{via:?}");
    }
    let (mut landed, mut refused) = (0, 0);
    for round in 0..16 {
        let p = w.seeded(&format!("Content/race-{round}.umap")).await;
        let (id, agent) = w.agent("worker").await;
        w.svc
            .checkout(&p, &agent, Some(RevisionId(2)))
            .await
            .unwrap();
        let later = path(&format!("Content/later-{round}.umap"));
        let revoke = {
            let (access, who) = (w.access.clone(), alice.clone());
            tokio::spawn(async move { access.revoke_token(&who, &id).await })
        };
        let lock = {
            let (svc, later, agent) = (w.svc.clone(), later.clone(), agent.clone());
            tokio::spawn(async move { svc.checkout(&later, &agent, None).await })
        };
        let pushed = run(&w, Op::Delete, &agent, &p).await;
        revoke.await.unwrap().unwrap();
        lock.await.unwrap().ok();
        let revisions = w.svc.history(&p).await.unwrap().len();
        match pushed {
            Ok(()) => {
                landed += 1;
                assert_eq!(revisions, 3, "round {round}");
            }
            Err(PynError::Unauthenticated(_)) => {
                refused += 1;
                assert_eq!(revisions, 2, "round {round}");
            }
            Err(e) => panic!("round {round}: {e}"),
        }
        assert_eq!(w.holder(&p).await, None, "round {round}");
        assert_eq!(w.holder(&later).await, None, "round {round}: left behind");
    }
    assert_eq!(landed + refused, 16);
}

/// A take-over and a renewal of the same lock: the person has it afterwards, as a lease of their own.
pub async fn a_take_over_and_a_renewal_leave_one_holder(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let p = w.seeded("Content/a.umap").await;
    let head = Some(RevisionId(2));
    for round in 0..16 {
        w.svc.checkout(&p, &c.one, head).await.unwrap();
        let renew = {
            let (svc, p, agent) = (w.svc.clone(), p.clone(), c.one.clone());
            tokio::spawn(async move { svc.renew(&[p], &agent).await })
        };
        let take = {
            let (svc, p, person) = (w.svc.clone(), p.clone(), c.person.clone());
            tokio::spawn(async move {
                svc.checkout_as("main", &p, &person, head, Taking::Over)
                    .await
            })
        };
        match renew.await.unwrap() {
            Ok(_) | Err(PynError::NotLockHolder(_)) => {}
            Err(e) => panic!("round {round}: {e}"),
        }
        take.await.unwrap().unwrap();
        assert_eq!(
            w.holder(&p).await,
            Some(Holder::person(user("alice"))),
            "round {round}"
        );
        let err = w
            .svc
            .renew(std::slice::from_ref(&p), &c.one)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::NotLockHolder(_)), "{err}");
        w.svc.release(&p, &c.person).await.unwrap();
    }
}

/// A take-over and a push under the same lock: the push lands first and the take-over finds another base, or the push is
/// refused and the person has the lock. Nobody else ever gets it in between.
pub async fn a_take_over_and_a_push_never_both_use_the_lock(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let head = Some(RevisionId(2));
    for round in 0..16 {
        let p = w.seeded(&format!("Content/{round}.umap")).await;
        w.svc.checkout(&p, &c.one, head).await.unwrap();
        let take = {
            let (svc, p, person) = (w.svc.clone(), p.clone(), c.person.clone());
            tokio::spawn(async move {
                svc.checkout_as("main", &p, &person, head, Taking::Over)
                    .await
            })
        };
        let steal = {
            let (svc, p, bob) = (w.svc.clone(), p.clone(), c.other.clone());
            tokio::spawn(async move { svc.checkout(&p, &bob, head).await })
        };
        let pushed = run(&w, Op::Delete, &c.one, &p).await;
        let taken = take.await.unwrap();
        assert!(steal.await.unwrap().is_err(), "round {round}");
        match (&pushed, &taken) {
            (Ok(()), Err(PynError::StaleBase { .. })) => {
                assert_eq!(w.holder(&p).await, None, "round {round}");
            }
            (Err(PynError::LockHeld { .. }), Ok(lock)) => {
                assert_eq!(w.svc.lock_of(&p).await.unwrap().as_ref(), Some(lock));
                w.svc.release(&p, &c.person).await.unwrap();
            }
            other => panic!("round {round}: {other:?}"),
        }
    }
}

/// With `locks:admin` and a person who holds `force_unlock` an agent forces a lock as anyone does: never as a release.
pub async fn an_agent_forces_a_lock_only_by_grant_and_role(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let p = w.seeded("Content/a.umap").await;
    w.svc
        .checkout(&p, &c.person, Some(RevisionId(2)))
        .await
        .unwrap();
    let req = NewToken {
        grants: with_locks_admin(),
        ..w.request("admin")
    };
    let (_, who) = w.mint(req).await;
    let admin = w.principal(&who).await;
    assert!(!c.one.has(Permission::ForceUnlock));
    assert!(admin.has(Permission::ForceUnlock));
    let err = w.svc.release(&p, &admin).await.unwrap_err();
    assert!(matches!(err, PynError::NotLockHolder(_)), "{err}");
    w.svc.force_unlock(&p, &admin, "stuck").await.unwrap();
    let query = AuditQuery {
        action: Some(AuditAction::ForceUnlock),
        limit: 5,
        ..AuditQuery::default()
    };
    let log = w.svc.audit(&query).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].actor, user("alice"));
    assert!(!log[0].detail.contains("agent"), "{}", log[0].detail);

    let theirs = create(&w.repos, "bob", "theirs").await;
    for (role, forces) in [(Role::Maintainer, true), (Role::Writer, false)] {
        w.store
            .set_role(&theirs.id, &user("alice"), role)
            .await
            .unwrap();
        let everywhere = NewToken {
            repo_access: RepoAccess::All,
            repos: Vec::new(),
            grants: with_locks_admin(),
            ..w.request(role.as_str())
        };
        let (_, who) = w.mint(everywhere).await;
        let there = w.access.principal_in(&theirs.id, &who).await.unwrap();
        assert_eq!(there.has(Permission::ForceUnlock), forces, "{role}");
    }
}

/// Names are unique among an account's working agents whatever their case, and free again when one ends.
pub async fn agent_names_are_unique_while_they_work(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    let alice = session("alice");
    let (id, _) = w.agent("Builder").await;
    let taken = |name: &str| w.access.create_token(&alice, w.request(name));
    let err = taken("bUILDER").await.unwrap_err();
    assert_eq!(err.code(), "agent_token_exists");
    let ordinary = NewToken {
        agent: None,
        ..w.request("builder")
    };
    w.access.create_token(&alice, ordinary).await.unwrap();
    w.access.revoke_token(&alice, &id).await.unwrap();
    let short = NewToken {
        expiry: TokenExpiry::At(t0() + Duration::minutes(1)),
        ..w.request("builder")
    };
    w.access.create_token(&alice, short).await.unwrap();
    assert!(taken("builder").await.is_err());
    w.clock.advance(Duration::minutes(1));
    taken("builder").await.unwrap();

    let races: Vec<_> = (0..6)
        .map(|_| {
            let (access, alice, req) = (w.access.clone(), alice.clone(), w.request("racer"));
            tokio::spawn(async move { access.create_token(&alice, req).await.is_ok() })
        })
        .collect();
    let mut won = 0;
    for race in races {
        won += usize::from(race.await.unwrap());
    }
    assert_eq!(won, 1);
    for bad in [
        " padded",
        "padded ",
        "tab\tbed",
        "line\nbreak",
        "bell\u{7}",
        "",
    ] {
        let err = taken(bad).await.unwrap_err();
        assert_eq!(err.code(), "invalid_request", "{bad:?}");
    }
}

/// What an agent token may be asked for, and what it then holds.
pub async fn agent_requests_are_validated(meta: Store, access: Access, hooks: Webhooks) {
    let w = world(meta, access, hooks).await;
    let alice = session("alice");
    let refused = [
        NewToken {
            repo_access: RepoAccess::Public,
            repos: Vec::new(),
            ..w.request("x")
        },
        NewToken {
            repos: Vec::new(),
            ..w.request("x")
        },
        NewToken {
            owner: user("bob"),
            ..w.request("x")
        },
        NewToken {
            agent: Some(AgentAccess::Full),
            ..w.request("x")
        },
        NewToken {
            grants: BTreeMap::new(),
            ..w.request("x")
        },
        NewToken {
            grants: [(TokenResource::OrgAdministration, GrantLevel::Write)].into(),
            ..w.request("x")
        },
        NewToken {
            grants: [
                (TokenResource::Contents, GrantLevel::Write),
                (TokenResource::AccountSshKeys, GrantLevel::Write),
            ]
            .into(),
            ..w.request("x")
        },
    ];
    for req in refused {
        let what = format!("{req:?}");
        let err = w.access.create_token(&alice, req).await.unwrap_err();
        assert_eq!(err.code(), "invalid_request", "{what}: {err}");
    }
    let (record, _) = w.mint(w.request("agent")).await;
    assert_eq!(record.expires_at, Some(t0() + Duration::days(30)));
    let stored = w.store.get_token(&record.id).await.unwrap().unwrap();
    let unused = TokenRecord {
        last_used_at: None,
        ..stored
    };
    assert_eq!(unused, record);
    let full = NewToken {
        agent: Some(AgentAccess::Full),
        grants: BTreeMap::new(),
        repo_access: RepoAccess::All,
        repos: Vec::new(),
        ..w.request("full")
    };
    let (record, who) = w.mint(full).await;
    assert_eq!(record.agent, Some(AgentAccess::Full));
    assert!(!who.is_full_scope());
    let minted = w.access.create_token(&who, w.request("child")).await;
    assert!(matches!(minted, Err(PynError::FullSignInRequired)));
}

/// One agent across owners has in each repository its grants cut off by what its person may do there at that moment.
pub async fn the_persons_rights_are_an_agents_ceiling(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let shared = create(&w.repos, "bob", "shared").await;
    let other = create(&w.repos, "bob", "other").await;
    let hidden = create(&w.repos, "bob", "hidden").await;
    let alice = user("alice");
    w.store
        .set_role(&shared.id, &alice, Role::Reader)
        .await
        .unwrap();
    w.store
        .set_role(&other.id, &alice, Role::Writer)
        .await
        .unwrap();
    let selected = NewToken {
        repos: vec![w.game.id.clone(), shared.id.clone(), other.id.clone()],
        ..w.request("chosen")
    };
    let everywhere = NewToken {
        repo_access: RepoAccess::All,
        repos: Vec::new(),
        ..w.request("everywhere")
    };
    let full = NewToken {
        agent: Some(AgentAccess::Full),
        grants: BTreeMap::new(),
        ..selected.clone()
    };
    let full = NewToken {
        name: "full".into(),
        ..full
    };
    let outside = NewToken {
        repos: vec![hidden.id.clone()],
        ..w.request("outside")
    };
    let err = w
        .access
        .create_token(&session("alice"), outside)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::Forbidden(_)), "{err}");
    let agents = [
        w.mint(selected).await.1,
        w.mint(everywhere).await.1,
        w.mint(full).await.1,
    ];
    let held = |who: &Identity, repo: &RepoId| {
        let (access, who, repo) = (w.access.clone(), who.clone(), repo.clone());
        async move { access.principal_or_none(&repo, &who).await.unwrap() }
    };
    for who in &agents {
        for mine in [&w.game.id, &other.id] {
            assert!(held(who, mine).await.has(Permission::Checkin));
        }
        let there = held(who, &shared.id).await;
        assert!(there.has(Permission::Read));
        assert!(!there.has(Permission::Checkin) && !there.has(Permission::Lock));
        assert!(held(who, &hidden.id).await.permissions.is_empty());
    }
    // Promoted, the agents may write there too; demoted or removed, no longer.
    w.store
        .set_role(&shared.id, &alice, Role::Writer)
        .await
        .unwrap();
    for who in &agents {
        assert!(held(who, &shared.id).await.has(Permission::Checkin));
    }
    w.store
        .set_role(&shared.id, &alice, Role::Reader)
        .await
        .unwrap();
    for who in &agents {
        assert!(!held(who, &shared.id).await.has(Permission::Checkin));
    }
    w.store
        .set_role(&other.id, &alice, Role::Reader)
        .await
        .unwrap();
    w.store
        .remove_role_with_events(&shared.id, &alice, Role::Reader, None)
        .await
        .unwrap();
    for who in &agents {
        let here = held(who, &other.id).await;
        assert!(here.has(Permission::Read) && !here.has(Permission::Checkin));
        assert!(held(who, &shared.id).await.permissions.is_empty());
    }
    // A repository made later is covered by `all` and not by a list.
    let later = create(&w.repos, "alice", "later").await;
    assert!(held(&agents[1], &later.id).await.has(Permission::Checkin));
    assert!(held(&agents[0], &later.id).await.permissions.is_empty());
}

/// Nobody but the account is told an agent token exists: no listing, revocation or log of anyone else has it.
pub async fn nobody_else_is_told_an_agent_token_exists(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let foreign = create(&w.repos, "bob", "shared").await;
    let alice = user("alice");
    w.store
        .set_role(&foreign.id, &alice, Role::Writer)
        .await
        .unwrap();
    let req = NewToken {
        repos: vec![w.game.id.clone(), foreign.id.clone()],
        ..w.request("agent-zebra")
    };
    let (record, _) = w.mint(req).await;
    let full = NewToken {
        agent: Some(AgentAccess::Full),
        grants: BTreeMap::new(),
        ..w.request("agent-quagga")
    };
    let (full, _) = w.mint(full).await;
    let own = w
        .access
        .list_tokens(&session("alice"), &alice)
        .await
        .unwrap();
    assert_eq!(own.len(), 2);
    for who in ["root", "bob"] {
        let seen = w.access.list_tokens(&session(who), &alice).await;
        assert!(seen.is_ok_and(|s| s.is_empty()), "{who}");
        let err = w.access.revoke_token(&session(who), &full.id).await;
        assert!(matches!(err, Err(PynError::TokenNotFound(_))), "{who}");
    }

    w.access
        .revoke_token(&session("alice"), &record.id)
        .await
        .unwrap();
    let account = w.access.account_id(&alice).await.unwrap();
    let query = AuditQuery {
        limit: 50,
        ..AuditQuery::default()
    };
    let log = w
        .audit
        .list(&AuditScope::Account(account), &query)
        .await
        .unwrap();
    let mut actions: Vec<_> = log.iter().map(|e| e.action.as_str()).collect();
    actions.sort_unstable();
    assert_eq!(actions, ["token_created", "token_created", "token_revoked"]);
    assert!(log.iter().any(|e| e.detail.contains("agent-zebra")));
    for scope in [
        AuditScope::Repo(w.game.id.clone()),
        AuditScope::Repo(foreign.id.clone()),
        AuditScope::Server,
    ] {
        for e in w.audit.list(&scope, &query).await.unwrap() {
            assert!(!e.action.as_str().starts_with("token"), "{scope:?}");
            for name in ["zebra", "quagga", record.id.0.as_str(), full.id.0.as_str()] {
                assert!(!e.detail.contains(name), "{}", e.detail);
            }
        }
    }
}

/// The sweep that clears what an ended token left behind touches no working agent's lock.
pub async fn the_sweep_leaves_the_locks_of_working_agents(
    meta: Store,
    access: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access, hooks).await;
    let c = w.callers().await;
    let p = path("Content/a.umap");
    w.svc.checkout(&p, &c.one, None).await.unwrap();
    assert_eq!(w.repos.sweep_expired_locks().await.unwrap(), 0);
    assert!(w.holder(&p).await.is_some());
    assert_eq!(w.access.release_orphaned_agent_locks().await.unwrap(), 0);
    assert_eq!(w.holder(&p).await.as_ref(), Some(c.one.claimant().holder()));
}

/// An organization that turns agent tokens off ends their reach and their locks; a write racing the change is whole or refused.
pub async fn an_organization_can_refuse_agent_tokens(meta: Store, access: Access, hooks: Webhooks) {
    use crate::org_settings::OrgSettings;
    let w = world(meta, access, hooks).await;
    let alice = session("alice");
    w.access.create_org(&alice, "acme").await.unwrap();
    let lab = create(&w.repos, "acme", "lab").await;
    let svc = w.repos.open("acme", "lab").await.unwrap().service;
    let req = NewToken {
        grants: write(),
        agent: Some(AgentAccess::Granted),
        expiry: TokenExpiry::Default,
        ..fixtures::new_token(
            "worker",
            "alice",
            &[],
            vec![lab.id.clone(), w.game.id.clone()],
        )
    };
    let (_, raw) = w.access.create_token(&alice, req).await.unwrap();
    let who = w.access.identify(&raw).await.unwrap();
    let agent = w.access.principal_in(&lab.id, &who).await.unwrap();
    let (held, mine) = (path("Content/held.umap"), path("Content/mine.umap"));
    svc.checkout(&held, &agent, None).await.unwrap();
    let person = w.access.principal_in(&lab.id, &alice).await.unwrap();
    svc.checkout(&mine, &person, None).await.unwrap();

    let off = OrgSettings {
        agent_tokens: false,
        ..OrgSettings::default()
    };
    let err = w
        .access
        .set_org_settings(&who, &user("acme"), off)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::AgentNotAllowed), "{err}");
    w.access
        .set_org_settings(&alice, &user("acme"), off)
        .await
        .unwrap();
    assert_eq!(svc.lock_of(&held).await.unwrap(), None, "released");
    assert!(
        svc.lock_of(&mine).await.unwrap().is_some(),
        "the person's stays"
    );
    let released = AuditQuery {
        action: Some(AuditAction::Release),
        limit: 20,
        ..AuditQuery::default()
    };
    let log = w
        .audit
        .list(&AuditScope::Repo(lab.id.clone()), &released)
        .await
        .unwrap();
    assert!(log.is_empty(), "no audit entry, as for a lapsed lease");

    let err = svc.checkout(&held, &agent, None).await.unwrap_err();
    assert!(matches!(err, PynError::AgentTokensBlocked(_)), "{err}");
    let now = w.access.identify(&raw).await.unwrap();
    let err = w.access.principal_in(&lab.id, &now).await.unwrap_err();
    assert!(matches!(err, PynError::AgentTokensBlocked(_)), "{err}");
    assert!(!w.access.covers(&lab.id, &now).await.unwrap());
    let another = NewToken {
        grants: write(),
        agent: Some(AgentAccess::Granted),
        expiry: TokenExpiry::Default,
        ..fixtures::new_token("second", "alice", &[], vec![lab.id.clone()])
    };
    let err = w.access.create_token(&alice, another).await.unwrap_err();
    assert!(
        matches!(&err, PynError::AgentTokensBlocked(org) if org == &user("acme")),
        "{err}"
    );
    assert!(err.to_string().contains("acme"), "{err}");
    assert!(
        w.access.covers(&w.game.id, &now).await.unwrap(),
        "others are untouched"
    );
    assert!(w.access.principal_in(&w.game.id, &now).await.is_ok());

    let on = OrgSettings::default();
    w.access
        .set_org_settings(&alice, &user("acme"), on)
        .await
        .unwrap();
    let again = w.access.identify(&raw).await.unwrap();
    let agent = w.access.principal_in(&lab.id, &again).await.unwrap();
    svc.checkout(&held, &agent, None).await.unwrap();

    // Turned off between the check and the write.
    let file = ChangeEntry {
        path: path("notes.txt"),
        content: svc.upload_blob(b"notes".to_vec()).await.unwrap(),
        file_mode: FileMode::Regular,
        base: None,
    };
    let (access, by) = (w.access.clone(), alice.clone());
    svc.before_next_write(WritePath::Changeset, async move {
        access
            .set_org_settings(&by, &user("acme"), off)
            .await
            .unwrap();
    });
    let err = svc
        .checkin_changes_on("main", &agent, vec![file], Vec::new(), "m".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::AgentTokensBlocked(_)), "{err}");
    assert!(svc.history(&path("notes.txt")).await.unwrap().is_empty());
    assert_eq!(svc.lock_of(&held).await.unwrap(), None);
}

/// A blocked agent holds what anyone holds in a public repository, and in a private one what its person's role allows
/// it to learn: the same answer as a missing name where the person has no part.
pub async fn a_blocked_agent_holds_what_anyone_holds(meta: Store, access: Access, hooks: Webhooks) {
    use crate::org_settings::OrgSettings;
    let w = world(meta, access, hooks).await;
    let alice = session("alice");
    w.access.create_org(&alice, "acme").await.unwrap();
    let lab = create(&w.repos, "acme", "lab").await;
    let req = NewToken {
        grants: write(),
        agent: Some(AgentAccess::Granted),
        expiry: TokenExpiry::Default,
        ..fixtures::new_token("worker", "alice", &[], vec![lab.id.clone()])
    };
    let (_, raw) = w.access.create_token(&alice, req).await.unwrap();
    let off = OrgSettings {
        agent_tokens: false,
        ..OrgSettings::default()
    };
    w.access
        .set_org_settings(&alice, &user("acme"), off)
        .await
        .unwrap();
    let agent = w.access.identify(&raw).await.unwrap();

    let err = w.repos.principal_for(&lab, Some(&agent)).await.unwrap_err();
    assert!(matches!(err, PynError::AgentTokensBlocked(_)), "{err}");
    let err = w.repos.open_visible("acme", "lab", Some(&agent)).await;
    assert!(matches!(err, Err(PynError::AgentTokensBlocked(_))));

    let public = RepoRecord {
        visibility: crate::Visibility::Public,
        ..lab.clone()
    };
    let seen = w.repos.principal_for(&public, Some(&agent)).await.unwrap();
    let seen = seen.expect("a public repository is readable");
    assert!(seen.outsider && seen.has(Permission::Read) && !seen.has(Permission::Checkin));
    let err = seen.require(Permission::Lock).unwrap_err();
    assert!(matches!(err, PynError::AgentTokensBlocked(_)), "{err}");

    w.store.create_user(&user("bob"), t0()).await.unwrap();
    w.store
        .add_org_member(&user("acme"), &user("bob"), crate::OrgRole::Owner)
        .await
        .unwrap();
    w.store
        .remove_org_member(&user("acme"), &user("alice"), std::slice::from_ref(&lab.id))
        .await
        .unwrap();
    assert!(
        w.repos
            .principal_for(&lab, Some(&agent))
            .await
            .unwrap()
            .is_none()
    );
    let hidden = w.repos.open_visible("acme", "lab", Some(&agent)).await;
    let missing = w.repos.open_visible("acme", "nothing", Some(&agent)).await;
    assert!(matches!(hidden, Err(PynError::RepoNotFound(_))));
    assert!(matches!(missing, Err(PynError::RepoNotFound(_))));
}

/// Generates one `#[tokio::test]` per case for the metadata, access and webhook stores built by `$factory`.
#[macro_export]
macro_rules! agent_contract_tests {
    ($factory:expr $(, #[$attr:meta])*) => {
        $crate::agent_contract_tests!(@all $factory; [$(#[$attr])*];
            a_lock_is_its_holders_alone
            only_the_person_releases_an_agents_lock
            merges_need_the_callers_own_lock
            lists_of_a_person_include_their_agents
            a_take_over_replaces_only_ones_own_agents_lock
            the_lock_limit_counts_a_person_and_their_agents
            a_lease_never_outlasts_the_agent_token
            an_ended_agent_token_releases_its_locks
            agents_come_back_with_their_account
            a_revoked_agents_push_lands_whole_or_not_at_all
            a_take_over_and_a_renewal_leave_one_holder
            a_take_over_and_a_push_never_both_use_the_lock
            an_agent_forces_a_lock_only_by_grant_and_role
            agent_names_are_unique_while_they_work
            agent_requests_are_validated
            the_persons_rights_are_an_agents_ceiling
            nobody_else_is_told_an_agent_token_exists
            the_sweep_leaves_the_locks_of_working_agents
            an_organization_can_refuse_agent_tokens
            a_blocked_agent_holds_what_anyone_holds
            ending_everything_counts_ordinary_tokens_only
            a_take_over_from_an_access_session_leaves_no_trace_of_the_agent
            a_veiled_write_releases_the_lock_on_another_spelling
        );
    };
    (@all $factory:expr; $attrs:tt; $($name:ident)*) => {
        $( $crate::agent_contract_tests!(@one $factory; $attrs; $name); )*
    };
    (@one $factory:expr; [$(#[$attr:meta])*]; $name:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn $name() {
            let (meta, access, hooks) = $factory.await;
            $crate::contract::$name(meta, access, hooks).await;
        }
    };
}
