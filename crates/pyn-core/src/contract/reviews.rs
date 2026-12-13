//! Pull request reviews every `MetadataStore` must satisfy, through `RepoService`.

use super::{Harness, Store, harness, path, put_on, user, who};
use crate::PynError;
use crate::access::{Permission, Principal};
use crate::audit::{AuditAction, AuditQuery, AuditScope, AuditStore};
use crate::pull::PullEventKind;
use crate::review::{ReviewRule, ReviewState, Side};
use crate::service::{LineComment, MergePull, OpenPull, ReviewBlock, SubmitReview};

fn limited(name: &str, permissions: &[Permission]) -> Principal {
    Principal {
        user: user(name),
        permissions: permissions.iter().copied().collect(),
        email: None,
        acting_admin: None,
        outsider: false,
        narrowed: false,
        agent: None,
    }
}

fn writer(name: &str) -> Principal {
    limited(
        name,
        &[Permission::Read, Permission::Lock, Permission::Checkin],
    )
}

fn reader(name: &str) -> Principal {
    limited(name, &[Permission::Read])
}

fn admin(name: &str) -> Principal {
    limited(
        name,
        &[
            Permission::Read,
            Permission::Checkin,
            Permission::ManageRoles,
        ],
    )
}

fn review(state: ReviewState, body: &str) -> SubmitReview {
    SubmitReview {
        state,
        body: body.into(),
        commit: None,
        comments: Vec::new(),
    }
}

fn on_line(p: &str, side: Side, line: u32, body: &str) -> LineComment {
    LineComment {
        path: path(p),
        side,
        line,
        body: body.into(),
    }
}

/// `Source/a.txt` on main, and pull request #1 by alice from `f`, which changes `a.txt` and adds `b.txt`.
async fn proposed(store: Store) -> Harness {
    let h = harness(store);
    put_on(
        &h,
        "main",
        "alice",
        &path("Source/a.txt"),
        "1\n2\n3\n",
        None,
    )
    .await;
    h.svc
        .create_branch(&who("alice"), "f", Some("main"))
        .await
        .unwrap();
    put_on(
        &h,
        "f",
        "alice",
        &path("Source/a.txt"),
        "1\ntwo\n3\n",
        Some(1),
    )
    .await;
    put_on(&h, "f", "alice", &path("Source/b.txt"), "x\ny\nz\n", None).await;
    h.svc
        .open_pull(
            &writer("alice"),
            OpenPull {
                title: "Change a, add b".into(),
                body: String::new(),
                draft: false,
                base: None,
                head: "f".into(),
            },
        )
        .await
        .unwrap();
    h
}

async fn audited(h: &Harness) -> Vec<AuditAction> {
    let mut actions: Vec<AuditAction> = h
        .audit
        .list(
            &AuditScope::Repo(h.svc.repo().clone()),
            &AuditQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.action.known().unwrap())
        .filter(|a| {
            matches!(
                a,
                AuditAction::PullReviewSubmitted
                    | AuditAction::PullReviewDismissed
                    | AuditAction::ReviewRuleChanged
            )
        })
        .collect();
    actions.reverse();
    actions
}

pub async fn a_review_needs_the_right_permission_and_supersedes_the_reviewers_last(store: Store) {
    let h = proposed(store).await;
    let err = h
        .svc
        .submit_review(&reader("rita"), 1, review(ReviewState::Approve, ""))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::Checkin)),
        "{err}"
    );
    let err = h
        .svc
        .submit_review(&writer("alice"), 1, review(ReviewState::Approve, ""))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    for bad in [
        review(ReviewState::RequestChanges, " "),
        review(ReviewState::Comment, ""),
    ] {
        let err = h
            .svc
            .submit_review(&writer("bob"), 1, bad)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    }
    let err = h
        .svc
        .submit_review(&writer("bob"), 7, review(ReviewState::Approve, ""))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PullRequestNotFound(7)), "{err}");
    let main = h.svc.head_of("main").await.unwrap();
    let err = h
        .svc
        .submit_review(
            &writer("bob"),
            1,
            SubmitReview {
                commit: main,
                ..review(ReviewState::Approve, "")
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PullHeadMoved(1)), "{err}");

    let head = h.svc.head_of("f").await.unwrap().unwrap();
    let first = h
        .svc
        .submit_review(&reader("rita"), 1, review(ReviewState::Comment, "nice"))
        .await
        .unwrap();
    assert_eq!(
        (first.reviewer.clone(), first.state, first.commit),
        (user("rita"), ReviewState::Comment, head)
    );
    h.svc
        .submit_review(
            &writer("bob"),
            1,
            SubmitReview {
                commit: Some(head),
                ..review(ReviewState::Approve, " ship it ")
            },
        )
        .await
        .unwrap();
    h.svc
        .submit_review(&writer("bob"), 1, review(ReviewState::Comment, "one nit"))
        .await
        .unwrap();
    let reviews = h.svc.pull_reviews(1).await.unwrap();
    assert_eq!(
        reviews
            .iter()
            .map(|r| (r.reviewer.as_str(), r.state, r.body.as_str()))
            .collect::<Vec<_>>(),
        [
            ("rita", ReviewState::Comment, "nice"),
            ("bob", ReviewState::Approve, "ship it"),
            ("bob", ReviewState::Comment, "one nit"),
        ]
    );
    assert!(reviews[0].id < reviews[1].id && reviews[1].id < reviews[2].id);

    let pull = h.svc.get_pull(1).await.unwrap();
    let status = h.svc.review_status(&pull).await.unwrap();
    let standing = |s: &crate::service::ReviewStatus| {
        s.verdicts
            .iter()
            .map(|v| (v.reviewer.to_string(), v.state, v.stale))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        standing(&status),
        [
            ("rita".into(), ReviewState::Comment, false),
            ("bob".into(), ReviewState::Approve, false),
        ],
        "a comment does not take back an approval"
    );
    assert_eq!((status.approvals, status.blocked.clone()), (1, None));

    h.svc
        .submit_review(
            &writer("bob"),
            1,
            review(ReviewState::RequestChanges, "rename it"),
        )
        .await
        .unwrap();
    let status = h.svc.review_status(&pull).await.unwrap();
    assert_eq!(status.approvals, 0);
    assert_eq!(status.changes_requested, [user("bob")]);

    let events = h.svc.pull_events(1, None, None).await.unwrap();
    let reviewed: Vec<_> = events
        .iter()
        .filter(|e| e.kind == PullEventKind::Reviewed)
        .map(|e| (e.actor.to_string(), e.review_state, e.commit))
        .collect();
    assert_eq!(reviewed.len(), 4);
    assert_eq!(
        reviewed[1],
        ("bob".into(), Some(ReviewState::Approve), Some(head))
    );
    assert_eq!(
        audited(&h).await,
        [AuditAction::PullReviewSubmitted; 4],
        "every review is audited"
    );
    let detail = h.svc.pull_detail(1).await.unwrap();
    assert_eq!(
        detail.participants,
        [user("alice"), user("rita"), user("bob")]
    );
}

pub async fn the_review_rule_gates_the_merge(store: Store) {
    let h = proposed(store).await;
    assert_eq!(h.svc.review_rule().await.unwrap(), ReviewRule::default());
    let rule = ReviewRule {
        required_approvals: 1,
        dismiss_stale_approvals: true,
        block_on_requested_changes: true,
    };
    let err = h
        .svc
        .set_review_rule(&writer("bob"), rule)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::ManageRoles)),
        "{err}"
    );
    let err = h
        .svc
        .set_review_rule(
            &admin("ada"),
            ReviewRule {
                required_approvals: 11,
                ..rule
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    h.svc.set_review_rule(&admin("ada"), rule).await.unwrap();
    assert_eq!(h.svc.review_rule().await.unwrap(), rule);

    let err = h
        .svc
        .merge_pull(&writer("bob"), 1, MergePull::default())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PynError::PullApprovalsRequired {
                number: 1,
                approvals: 0,
                required: 1
            }
        ),
        "{err}"
    );

    // the author's own comment review and a stale approval do not count
    h.svc
        .submit_review(&writer("alice"), 1, review(ReviewState::Comment, "ready"))
        .await
        .unwrap();
    h.svc
        .submit_review(&writer("bob"), 1, review(ReviewState::Approve, ""))
        .await
        .unwrap();
    put_on(&h, "f", "alice", &path("Source/c.txt"), "c\n", None).await;
    let pull = h.svc.get_pull(1).await.unwrap();
    let status = h.svc.review_status(&pull).await.unwrap();
    assert_eq!((status.approvals, status.stale_approvals), (0, 1));
    assert_eq!(
        status.blocked,
        Some(ReviewBlock::ApprovalsRequired {
            approvals: 0,
            required: 1
        })
    );
    let err = h
        .svc
        .merge_pull(&writer("bob"), 1, MergePull::default())
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::PullApprovalsRequired { .. }),
        "{err}"
    );

    // without dismissing stale approvals the earlier approval counts
    h.svc
        .set_review_rule(
            &admin("ada"),
            ReviewRule {
                dismiss_stale_approvals: false,
                ..rule
            },
        )
        .await
        .unwrap();
    assert_eq!(h.svc.review_status(&pull).await.unwrap().approvals, 1);
    h.svc.set_review_rule(&admin("ada"), rule).await.unwrap();

    h.svc
        .submit_review(&writer("bob"), 1, review(ReviewState::Approve, "again"))
        .await
        .unwrap();
    let carol = h
        .svc
        .submit_review(
            &writer("carol"),
            1,
            review(ReviewState::RequestChanges, "no"),
        )
        .await
        .unwrap();
    let err = h
        .svc
        .merge_pull(&writer("bob"), 1, MergePull::default())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, PynError::PullChangesRequested { number: 1, by } if by == &[user("carol")]),
        "{err}"
    );

    let err = h
        .svc
        .dismiss_review(&writer("bob"), 1, carol.id, "outvoted")
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::ManageRoles)),
        "{err}"
    );
    let err = h
        .svc
        .dismiss_review(&admin("ada"), 1, 999, "gone")
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::ReviewNotFound(999)), "{err}");
    let first = h.svc.pull_reviews(1).await.unwrap()[0].clone();
    assert_eq!(first.state, ReviewState::Comment);
    let err = h
        .svc
        .dismiss_review(&admin("ada"), 1, first.id, "a comment")
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let dismissed = h
        .svc
        .dismiss_review(&admin("ada"), 1, carol.id, "outvoted")
        .await
        .unwrap();
    let d = dismissed.dismissed.clone().unwrap();
    assert_eq!((d.by, d.message.as_str()), (user("ada"), "outvoted"));
    let err = h
        .svc
        .dismiss_review(&admin("ada"), 1, carol.id, "twice")
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let event = h
        .svc
        .pull_events(1, None, None)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == PullEventKind::ReviewDismissed)
        .unwrap();
    assert_eq!(
        (event.review, event.subject, event.body.as_deref()),
        (Some(carol.id), Some(user("carol")), Some("outvoted"))
    );

    let merged = h
        .svc
        .merge_pull(&writer("bob"), 1, MergePull::default())
        .await
        .unwrap();
    assert!(merged.merged_at.is_some());
    assert_eq!(
        audited(&h).await,
        [
            AuditAction::ReviewRuleChanged,
            AuditAction::PullReviewSubmitted,
            AuditAction::PullReviewSubmitted,
            AuditAction::ReviewRuleChanged,
            AuditAction::ReviewRuleChanged,
            AuditAction::PullReviewSubmitted,
            AuditAction::PullReviewSubmitted,
            AuditAction::PullReviewDismissed,
        ]
    );
}

pub async fn line_comments_thread_resolve_and_go_outdated(store: Store) {
    let h = proposed(store).await;
    let a = "Source/a.txt";
    for (bad, why) in [
        (on_line(a, Side::Right, 0, "x"), "line 0"),
        (on_line(a, Side::Right, 4, "x"), "past the end"),
        (on_line("Source/b.txt", Side::Left, 1, "x"), "no left side"),
        (
            on_line("Source/zzz.txt", Side::Right, 1, "x"),
            "not changed",
        ),
        (on_line(a, Side::Right, 1, "  "), "empty"),
    ] {
        let err = h
            .svc
            .comment_line(&reader("rita"), 1, bad, None)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{why}: {err}");
    }
    let err = h
        .svc
        .comment_line(
            &limited("eve", &[]),
            1,
            on_line(a, Side::Right, 2, "x"),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::Read)),
        "{err}"
    );

    let on_two = h
        .svc
        .comment_line(
            &reader("rita"),
            1,
            on_line(a, Side::Right, 2, "why two?"),
            None,
        )
        .await
        .unwrap();
    assert_eq!((on_two.line, on_two.outdated), (Some(2), false));
    let on_three = h
        .svc
        .comment_line(
            &reader("rita"),
            1,
            on_line(a, Side::Right, 3, "and 3"),
            None,
        )
        .await
        .unwrap();
    let on_left = h
        .svc
        .comment_line(&reader("rita"), 1, on_line(a, Side::Left, 2, "was 2"), None)
        .await
        .unwrap();
    let with_review = h
        .svc
        .submit_review(
            &writer("bob"),
            1,
            SubmitReview {
                comments: vec![on_line("Source/b.txt", Side::Right, 1, "x?")],
                ..review(ReviewState::Comment, "")
            },
        )
        .await
        .unwrap();

    let reply = h
        .svc
        .reply_thread(&writer("alice"), 1, on_two.thread.id, "a typo fix")
        .await
        .unwrap();
    assert_eq!(reply.thread, on_two.thread.id);
    let err = h
        .svc
        .reply_thread(&writer("alice"), 1, 9_999, "x")
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::ReviewThreadNotFound(9_999)),
        "{err}"
    );

    let err = h
        .svc
        .resolve_thread(&reader("dave"), 1, on_two.thread.id, true)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::Forbidden(_)), "{err}");
    let resolved = h
        .svc
        .resolve_thread(&reader("rita"), 1, on_two.thread.id, true)
        .await
        .unwrap();
    assert_eq!(
        resolved.thread.resolved.as_ref().map(|(u, _)| u.clone()),
        Some(user("rita"))
    );
    let reopened = h
        .svc
        .resolve_thread(&writer("alice"), 1, on_two.thread.id, false)
        .await
        .unwrap();
    assert!(reopened.thread.resolved.is_none());
    h.svc
        .resolve_thread(&writer("bob"), 1, on_three.thread.id, true)
        .await
        .unwrap();

    // a new line above moves the third line and rewrites the second
    put_on(&h, "f", "alice", &path(a), "0\n1\nTWO\n3\n", Some(2)).await;
    let threads = h.svc.pull_threads(1).await.unwrap();
    let placed: Vec<_> = threads
        .iter()
        .map(|v| {
            (
                v.thread.id,
                v.thread.line,
                v.line,
                v.outdated,
                v.thread.comments.len(),
            )
        })
        .collect();
    let b_thread = threads
        .iter()
        .find(|v| v.thread.path == path("Source/b.txt"))
        .unwrap();
    assert_eq!(b_thread.thread.comments[0].review, Some(with_review.id));
    assert_eq!(
        placed,
        [
            (on_two.thread.id, 2, None, true, 2),
            (on_three.thread.id, 3, Some(4), false, 1),
            (on_left.thread.id, 2, Some(2), false, 1),
            (b_thread.thread.id, 1, Some(1), false, 1),
        ]
    );
    let pull = h.svc.get_pull(1).await.unwrap();
    assert_eq!(
        h.svc.review_status(&pull).await.unwrap().unresolved_threads,
        3
    );
}

pub async fn review_requests_are_listed_and_cleared_by_a_review(store: Store) {
    let h = proposed(store).await;
    let err = h
        .svc
        .request_reviews(&reader("rita"), 1, &[writer("bob")])
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::Forbidden(_)), "{err}");
    for bad in [vec![], vec![writer("alice")], vec![reader("rita")]] {
        let err = h
            .svc
            .request_reviews(&writer("alice"), 1, &bad)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    }
    let requested = h
        .svc
        .request_reviews(
            &writer("alice"),
            1,
            &[writer("bob"), writer("carol"), writer("bob")],
        )
        .await
        .unwrap();
    assert_eq!(
        requested
            .iter()
            .map(|r| (r.reviewer.to_string(), r.requested_by.to_string()))
            .collect::<Vec<_>>(),
        [
            ("bob".to_string(), "alice".to_string()),
            ("carol".to_string(), "alice".to_string())
        ]
    );
    let again = h
        .svc
        .request_reviews(&writer("dan"), 1, &[writer("bob")])
        .await
        .unwrap();
    assert_eq!(again.len(), 2, "asking again changes nothing");
    let left = h
        .svc
        .remove_review_request(&writer("alice"), 1, &user("carol"))
        .await
        .unwrap();
    assert_eq!(left.len(), 1);
    h.svc
        .remove_review_request(&writer("alice"), 1, &user("nobody"))
        .await
        .unwrap();
    h.svc
        .submit_review(&writer("bob"), 1, review(ReviewState::Approve, ""))
        .await
        .unwrap();
    let pull = h.svc.get_pull(1).await.unwrap();
    assert!(
        h.svc
            .review_status(&pull)
            .await
            .unwrap()
            .requested
            .is_empty()
    );
    let kinds: Vec<_> = h
        .svc
        .pull_events(1, None, None)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.kind, e.subject.map(|s| s.to_string())))
        .collect();
    assert_eq!(
        kinds,
        [
            (PullEventKind::ReviewRequested, Some("bob".into())),
            (PullEventKind::ReviewRequested, Some("carol".into())),
            (PullEventKind::ReviewRequestRemoved, Some("carol".into())),
            (PullEventKind::Reviewed, None),
        ]
    );

    h.svc.close_pull(&writer("alice"), 1).await.unwrap();
    let err = h
        .svc
        .request_reviews(&writer("alice"), 1, &[writer("carol")])
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PullRequestNotOpen { .. }), "{err}");
    let err = h
        .svc
        .submit_review(&writer("carol"), 1, review(ReviewState::Approve, ""))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PullRequestNotOpen { .. }), "{err}");
}

pub async fn deleting_a_repository_removes_its_reviews(store: Store) {
    let h = proposed(store.clone()).await;
    store
        .create_repo(super::repo_record("game", "alice", "game"))
        .await
        .unwrap();
    h.svc
        .set_review_rule(
            &admin("ada"),
            ReviewRule {
                required_approvals: 2,
                ..ReviewRule::default()
            },
        )
        .await
        .unwrap();
    h.svc
        .request_reviews(&writer("alice"), 1, &[writer("carol")])
        .await
        .unwrap();
    h.svc
        .submit_review(
            &writer("bob"),
            1,
            SubmitReview {
                comments: vec![on_line("Source/b.txt", Side::Right, 1, "x?")],
                ..review(ReviewState::Approve, "")
            },
        )
        .await
        .unwrap();
    store
        .delete_repo(&crate::RepoId::new("game"))
        .await
        .unwrap();
    let repo = crate::RepoId::new("game");
    let pulls = store.pulls();
    assert!(pulls.reviews(&repo, 1).await.unwrap().is_empty());
    assert!(pulls.threads(&repo, 1).await.unwrap().is_empty());
    assert!(pulls.review_requests(&repo, 1).await.unwrap().is_empty());
    assert_eq!(
        pulls.review_rule(&repo).await.unwrap(),
        ReviewRule::default()
    );
}

pub async fn a_rename_carries_authors_and_reviewers_to_the_new_name(store: Store) {
    let h = proposed(store.clone()).await;
    h.svc
        .request_reviews(&writer("alice"), 1, &[writer("bob"), writer("carol")])
        .await
        .unwrap();
    h.svc
        .submit_review(
            &writer("bob"),
            1,
            SubmitReview {
                comments: vec![on_line("Source/a.txt", Side::Right, 2, "why")],
                ..review(ReviewState::Comment, "hm")
            },
        )
        .await
        .unwrap();
    for (old, new) in [("alice", "alicia"), ("bob", "rob"), ("carol", "caz")] {
        store
            .rename_owner(&user(old), &user(new), super::at(5))
            .await
            .unwrap();
    }

    let pull = h.svc.get_pull(1).await.unwrap();
    assert_eq!(pull.author, user("alicia"));
    let err = h
        .svc
        .submit_review(&writer("alicia"), 1, review(ReviewState::Approve, ""))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let pulls = store.pulls();
    let reviews = pulls.reviews(h.svc.repo(), 1).await.unwrap();
    assert!(reviews.iter().all(|r| r.reviewer == user("rob")));
    let threads = pulls.threads(h.svc.repo(), 1).await.unwrap();
    assert_eq!(threads[0].author, user("rob"));
    assert_eq!(threads[0].comments[0].author, user("rob"));
    let requests = pulls.review_requests(h.svc.repo(), 1).await.unwrap();
    assert_eq!(
        (&requests[0].reviewer, &requests[0].requested_by),
        (&user("caz"), &user("alicia"))
    );
    let events = pulls.pull_events(h.svc.repo(), 1, None, 100).await.unwrap();
    for e in events {
        for name in std::iter::once(&e.actor).chain(e.subject.as_ref()) {
            assert!(["alicia", "rob", "caz"].contains(&name.as_str()), "{name}");
        }
    }
}

pub async fn reviewers_are_looked_up_by_the_author_or_a_writer_while_the_pull_is_open(
    store: Store,
) {
    let h = proposed(store).await;
    for who in [writer("bob"), writer("alice"), reader("alice")] {
        assert_eq!(h.svc.reviewer_pull(&who, 1).await.unwrap().number, 1);
    }
    let public_reader = |name: &str| Principal {
        outsider: true,
        ..reader(name)
    };
    for who in [reader("rita"), public_reader("sam"), public_reader("alice")] {
        let err = h.svc.reviewer_pull(&who, 1).await.unwrap_err();
        assert!(
            matches!(err, PynError::Forbidden(Permission::Checkin)),
            "{err}"
        );
    }
    let err = h.svc.reviewer_pull(&writer("bob"), 7).await.unwrap_err();
    assert!(matches!(err, PynError::PullRequestNotFound(7)), "{err}");
    h.svc.close_pull(&writer("alice"), 1).await.unwrap();
    let err = h.svc.reviewer_pull(&writer("bob"), 1).await.unwrap_err();
    assert_eq!(err.code(), "pull_request_not_open");
}
