//! Renewing a lease without a new slot, the policy cap on how long one lock is held, and the once-per-lease claim
//! behind `lock.expiring`.

use chrono::Duration;

use super::{Store, harness, harness_with, limited_service, other_repo, path, user};
use crate::clock::Clock;
use crate::{PynError, RepoId};

const CAPPED: &str =
    "[meta]\ndefault = \"shared\"\nmax_lease_hours = 10\n[exclusive]\npaths = [\"Content/\"]\n";

pub async fn renewing_extends_held_leases_and_takes_no_slot(store: Store) {
    let h = harness(store.clone());
    let svc = limited_service(&store, &h, "game", 2);
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    let alice = user("alice");
    let first = svc.checkout(&a, &alice, None).await.unwrap();
    svc.checkout(&b, &alice, None).await.unwrap();
    h.clock.advance(Duration::hours(3));

    let one = svc.renew(std::slice::from_ref(&a), &alice).await.unwrap();
    assert_eq!(one.renewed.len(), 1);
    assert_eq!(one.renewed[0].acquired_at, first.acquired_at);
    assert_eq!(
        one.renewed[0].expires_at,
        h.clock.now() + Duration::hours(8)
    );
    assert!(one.at_limit.is_empty());
    assert_eq!(
        svc.lock_of(&b).await.unwrap().unwrap().expires_at,
        first.expires_at,
        "a lock not named keeps its lease"
    );

    h.clock.advance(Duration::hours(1));
    let all = svc.renew(&[], &alice).await.unwrap();
    let paths: Vec<_> = all.renewed.iter().map(|l| l.path.clone()).collect();
    assert_eq!(paths, [a, b]);
    let until = h.clock.now() + Duration::hours(8);
    assert!(all.renewed.iter().all(|l| l.expires_at == until));
    assert_eq!(
        svc.locks().await.unwrap().len(),
        2,
        "renewing at the lock limit takes no slot"
    );
    let none = svc.renew(&[], &user("bob")).await.unwrap();
    assert!(none.renewed.is_empty() && none.at_limit.is_empty());
}

pub async fn renewing_a_lock_the_caller_does_not_hold_changes_nothing(store: Store) {
    let h = harness(store);
    let (mine, theirs, free) = (
        path("Content/mine.umap"),
        path("Content/theirs.umap"),
        path("Content/free.umap"),
    );
    h.svc.checkout(&mine, &user("alice"), None).await.unwrap();
    h.svc.checkout(&theirs, &user("bob"), None).await.unwrap();
    let before = h.svc.locks().await.unwrap();
    h.clock.advance(Duration::hours(1));

    for named in [
        vec![theirs.clone()],
        vec![free.clone()],
        vec![mine.clone(), theirs.clone()],
    ] {
        let err = h.svc.renew(&named, &user("alice")).await.unwrap_err();
        assert!(matches!(err, PynError::NotLockHolder(_)), "{err}");
    }
    assert_eq!(
        h.svc.locks().await.unwrap(),
        before,
        "a refusal renews nothing"
    );
    assert!(h.svc.lock_of(&free).await.unwrap().is_none());

    h.clock.advance(Duration::hours(8));
    let err = h.svc.renew(&[mine], &user("alice")).await.unwrap_err();
    assert!(
        matches!(err, PynError::NotLockHolder(_)),
        "a lapsed lease is not renewed: {err}"
    );
    assert!(h.svc.locks().await.unwrap().is_empty());
}

pub async fn the_policy_cap_stops_renewal_at_the_longest_hold(store: Store) {
    let h = harness_with(store, CAPPED);
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    let alice = user("alice");
    let t0 = h.clock.now();
    let cap = t0 + Duration::hours(10);
    h.svc.checkout(&a, &alice, None).await.unwrap();
    h.svc.checkout(&b, &alice, None).await.unwrap();
    h.clock.advance(Duration::hours(4));

    let r = h.svc.renew(std::slice::from_ref(&a), &alice).await.unwrap();
    assert_eq!(r.renewed[0].expires_at, cap, "a renewal stops at the cap");
    let err = h
        .svc
        .renew(std::slice::from_ref(&a), &alice)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::LeaseLimitReached { ref path, until } if path == &a && until == cap),
        "{err}"
    );
    assert_eq!(err.code(), "lease_limit_reached");

    let all = h.svc.renew(&[], &alice).await.unwrap();
    let renewed: Vec<_> = all.renewed.iter().map(|l| l.path.clone()).collect();
    let at_limit: Vec<_> = all.at_limit.iter().map(|l| l.path.clone()).collect();
    assert_eq!((renewed, at_limit), (vec![b.clone()], vec![a.clone()]));
    assert_eq!(all.renewed[0].expires_at, cap);

    let again = h.svc.checkout(&a, &alice, None).await.unwrap();
    assert_eq!(
        again.expires_at, cap,
        "locking again as the holder does not pass the cap"
    );

    h.svc
        .force_unlock(&a, &user("maya"), "needed for review")
        .await
        .unwrap();
    let fresh = h.svc.checkout(&a, &alice, None).await.unwrap();
    assert_eq!(
        fresh.expires_at,
        h.clock.now() + Duration::hours(8),
        "a new lock starts a new hold"
    );
}

pub async fn a_cap_shorter_than_the_lease_shortens_the_first_lease(store: Store) {
    let h = harness_with(
        store,
        "[meta]\ndefault = \"shared\"\nmax_lease_hours = 2\n[exclusive]\npaths = [\"Content/\"]\n",
    );
    let a = path("Content/a.umap");
    let lock = h.svc.checkout(&a, &user("alice"), None).await.unwrap();
    assert_eq!(lock.expires_at, lock.acquired_at + Duration::hours(2));
}

pub async fn an_expiring_lease_is_claimed_once_per_lease(store: Store) {
    let h = harness(store.clone());
    let repo = RepoId::new("game");
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    let lead = Duration::minutes(30);
    h.svc.checkout(&a, &user("alice"), None).await.unwrap();
    h.clock.advance(Duration::hours(1));
    h.svc.checkout(&b, &user("bob"), None).await.unwrap();
    assert!(
        store
            .expiring_locks(h.clock.now(), lead, 100, &[])
            .await
            .unwrap()
            .is_empty()
    );

    h.clock.advance(Duration::minutes(6 * 60 + 40));
    let now = h.clock.now();
    let due = store.expiring_locks(now, lead, 100, &[]).await.unwrap();
    let due: Vec<_> = due
        .iter()
        .map(|(r, l)| (r.clone(), l.path.clone()))
        .collect();
    assert_eq!(due, [(repo.clone(), a.clone())]);
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let (store, repo, a) = (store.clone(), repo.clone(), a.clone());
            tokio::spawn(async move {
                store
                    .warn_expiring_lock_with_events(&repo, &a, now, lead, None)
                    .await
                    .unwrap()
                    .is_some()
            })
        })
        .collect();
    let mut claims = 0;
    for t in tasks {
        claims += usize::from(t.await.unwrap());
    }
    assert_eq!(claims, 1, "one caller claims each lease");
    assert!(
        store
            .expiring_locks(now, lead, 100, &[])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .warn_expiring_lock_with_events(&repo, &b, now, lead, None)
            .await
            .unwrap()
            .is_none(),
        "a lease outside the lead is not claimed"
    );

    h.svc
        .renew(std::slice::from_ref(&a), &user("alice"))
        .await
        .unwrap();
    h.clock.advance(Duration::minutes(7 * 60 + 45));
    let now = h.clock.now();
    let due = store.expiring_locks(now, lead, 100, &[]).await.unwrap();
    assert_eq!(due.len(), 1, "a renewal makes the new lease claimable");
    assert_eq!(due[0].1.path, a);
    assert!(
        store
            .warn_expiring_lock_with_events(&repo, &a, now, lead, None)
            .await
            .unwrap()
            .is_some()
    );

    h.clock.advance(Duration::hours(1));
    let now = h.clock.now();
    assert!(
        store
            .expiring_locks(now, lead, 100, &[])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .warn_expiring_lock_with_events(&repo, &a, now, lead, None)
            .await
            .unwrap()
            .is_none(),
        "a lapsed lease is not warned"
    );
}

pub async fn a_new_lock_on_a_warned_path_can_be_warned_again(store: Store) {
    let h = harness(store.clone());
    let repo = RepoId::new("game");
    let a = path("Content/a.umap");
    let lead = Duration::hours(9);
    h.svc.checkout(&a, &user("alice"), None).await.unwrap();
    let now = h.clock.now();
    assert!(
        store
            .warn_expiring_lock_with_events(&repo, &a, now, lead, None)
            .await
            .unwrap()
            .is_some()
    );
    h.svc.release(&a, &user("alice")).await.unwrap();
    h.svc.checkout(&a, &user("bob"), None).await.unwrap();
    assert!(
        store
            .warn_expiring_lock_with_events(&repo, &a, now, lead, None)
            .await
            .unwrap()
            .is_some(),
        "the same expiry on a new lock is a new lease"
    );
}

pub async fn expiring_locks_of_a_person_are_counted_as_the_warning_finds_them(store: Store) {
    let h = harness(store.clone());
    let other = other_repo(&h);
    let repos = [h.svc.repo().clone(), other.svc.repo().clone()];
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    let alice = user("alice");
    let lead = Duration::minutes(30);
    let lock = h.svc.checkout(&a, &alice, None).await.unwrap();
    other.svc.checkout(&a, &alice, None).await.unwrap();
    h.svc.checkout(&b, &user("bob"), None).await.unwrap();
    let count = async |repos: &[RepoId], now| {
        store
            .count_expiring_locks_of(&crate::Holder::person(alice.clone()), repos, now, lead)
            .await
            .unwrap()
    };
    let edge = lock.expires_at - lead;
    let micro = Duration::microseconds(1);
    for (now, expected) in [
        (edge - micro, 0),
        (edge, 1),
        (lock.expires_at - micro, 1),
        (lock.expires_at, 0),
    ] {
        assert_eq!(count(&repos[..1], now).await, expected, "{now}");
        let warned = store.expiring_locks(now, lead, 100, &[]).await.unwrap();
        let mine = warned
            .iter()
            .filter(|(r, l)| *r == repos[0] && l.holder.account() == &alice)
            .count();
        assert_eq!(mine as u64, expected, "the warning agrees at {now}");
    }
    assert_eq!(count(&repos, edge).await, 2);
    assert_eq!(count(&[], edge).await, 0);

    store
        .warn_expiring_lock_with_events(&repos[0], &a, edge, lead, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        count(&repos[..1], edge).await,
        1,
        "a warned lease still counts"
    );
}
