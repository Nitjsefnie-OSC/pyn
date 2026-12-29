//! Issues every `MetadataStore` must satisfy.

use super::{Access, Store, at, harness, new_account, path, put_on, user, who};
use crate::audit::Actor;
use crate::issue::{
    CloseReason, ISSUE_ASSIGNEES_MAX, ISSUE_LABELS_MAX, IssueComment, IssueEdit, IssueEventKind,
    IssueFilter, IssueOpeners, IssueState, IssueStateChange, IssueStore, IssueType, IssueViewer,
    IssueVisibility, LabelEdit, MilestoneEdit, MilestoneFilter, NewIssue, NewIssueComment,
    NewLabel, NewMilestone, SearchQuery,
};
use crate::service::OpenPull;
use crate::{AccountDeletion, PynError, RenameOutcome, RepoId, UserId};

use IssueViewer::{Outsider, Team};
use IssueVisibility::{Internal, Public};

fn repo() -> RepoId {
    RepoId::new("game")
}

fn by(user: &UserId) -> Actor<'_> {
    user.into()
}

fn new_issue(title: &str, visibility: IssueVisibility) -> NewIssue {
    NewIssue {
        title: title.into(),
        body: "body".into(),
        issue_type: IssueType::default(),
        visibility,
        author: user("alice"),
        acting_admin: None,
        now: at(0),
    }
}

fn label(name: &str) -> NewLabel {
    NewLabel {
        name: name.into(),
        color: "ff0000".into(),
        description: String::new(),
    }
}

async fn comment(
    issues: &dyn IssueStore,
    number: u64,
    body: &str,
    visibility: IssueVisibility,
    minute: i64,
) -> IssueComment {
    let new = NewIssueComment {
        author: user("alice"),
        acting_admin: None,
        body: body.into(),
        visibility,
        now: at(minute),
    };
    issues
        .add_issue_comment(&repo(), number, new, Team)
        .await
        .unwrap()
}

async fn numbers(issues: &dyn IssueStore, filter: IssueFilter, viewer: IssueViewer) -> Vec<u64> {
    let listed = issues
        .list_issues(&repo(), &filter, viewer, None, 100)
        .await
        .unwrap();
    let count = issues.count_issues(&repo(), &filter, viewer).await.unwrap();
    assert_eq!(count, listed.len() as u64);
    listed.iter().map(|i| i.number).collect()
}

pub async fn issues_and_pull_requests_number_apart(store: Store) {
    let h = harness(store);
    put_on(&h, "main", "alice", &path("Source/a.txt"), "a\n", None).await;
    h.svc
        .create_branch(&who("alice"), "f", Some("main"))
        .await
        .unwrap();
    put_on(&h, "f", "alice", &path("Source/b.txt"), "b\n", None).await;
    let issues = h.store.issues();
    let first = issues
        .create_issue(&repo(), new_issue("one", Public))
        .await
        .unwrap();
    assert_eq!(
        (first.number, first.state, &first.issue_type, first.comments),
        (1, IssueState::Open, &IssueType::Issue, 0)
    );
    let open = OpenPull {
        title: "t".into(),
        body: String::new(),
        draft: false,
        base: None,
        head: "f".into(),
    };
    assert_eq!(
        h.svc.open_pull(&who("alice"), open).await.unwrap().number,
        1
    );
    let epic = NewIssue {
        issue_type: IssueType::Epic,
        ..new_issue("two", Public)
    };
    let second = issues.create_issue(&repo(), epic).await.unwrap();
    assert_eq!((second.number, second.issue_type), (2, IssueType::Epic));
    assert!(issues.get_issue(&repo(), 3, Team).await.unwrap().is_none());
    let elsewhere = issues
        .create_issue(&RepoId::new("other"), new_issue("one", Public))
        .await
        .unwrap();
    assert_eq!(elsewhere.number, 1);
}

pub async fn an_outsider_sees_nothing_that_is_internal(store: Store) {
    let issues = store.issues();
    let repo = repo();
    for (title, visibility) in [("open", Public), ("secret", Internal)] {
        issues
            .create_issue(&repo, new_issue(title, visibility))
            .await
            .unwrap();
    }
    assert_eq!(numbers(issues, IssueFilter::default(), Team).await, [2, 1]);
    assert_eq!(numbers(issues, IssueFilter::default(), Outsider).await, [1]);
    assert!(
        issues
            .get_issue(&repo, 2, Outsider)
            .await
            .unwrap()
            .is_none()
    );

    let shown = comment(issues, 1, "for all", Public, 1).await;
    let hidden = comment(issues, 1, "for the team", Internal, 2).await;
    let under_secret = comment(issues, 2, "on a secret", Public, 3).await;
    let seen = issues.get_issue(&repo, 1, Outsider).await.unwrap().unwrap();
    assert_eq!((seen.comments, seen.updated_at), (1, at(1)));
    let team = issues.get_issue(&repo, 1, Team).await.unwrap().unwrap();
    assert_eq!(team.comments, 2);
    let listed = issues
        .list_issue_comments(&repo, 1, Outsider, None, 100)
        .await
        .unwrap();
    assert_eq!(listed, std::slice::from_ref(&shown));
    for (number, id) in [(1, hidden.id), (2, under_secret.id)] {
        let got = issues.get_issue_comment(&repo, number, id, Outsider).await;
        assert_eq!(got.unwrap(), None);
    }

    let refused = [
        issues
            .list_issue_comments(&repo, 2, Outsider, None, 100)
            .await
            .map(drop),
        issues
            .issue_events(&repo, 2, Outsider, None, 100)
            .await
            .map(drop),
        issues
            .add_issue_comment(
                &repo,
                2,
                NewIssueComment {
                    author: user("eve"),
                    acting_admin: None,
                    body: "hi".into(),
                    visibility: Public,
                    now: at(4),
                },
                Outsider,
            )
            .await
            .map(drop),
    ];
    for r in refused {
        assert!(matches!(r, Err(PynError::IssueNotFound(2))), "{r:?}");
    }
    let forced = NewIssueComment {
        author: user("eve"),
        acting_admin: None,
        body: "hi".into(),
        visibility: Internal,
        now: at(5),
    };
    let forced = issues
        .add_issue_comment(&repo, 1, forced, Outsider)
        .await
        .unwrap();
    assert_eq!(forced.visibility, Public);

    let alice = user("alice");
    issues
        .delete_issue_comment(&repo, 1, hidden.id, by(&alice), at(6), Team)
        .await
        .unwrap();
    let hide = IssueEdit {
        visibility: Some(Internal),
        ..Default::default()
    };
    let show = IssueEdit {
        visibility: Some(Public),
        ..Default::default()
    };
    for edit in [hide, show] {
        issues
            .edit_issue(&repo, 1, edit, by(&alice), at(7), Team)
            .await
            .unwrap();
    }
    let events = |viewer| issues.issue_events(&repo, 1, viewer, None, 100);
    assert_eq!(events(Team).await.unwrap().len(), 3);
    assert_eq!(events(Outsider).await.unwrap(), []);
}

pub async fn what_happens_to_an_internal_issue_stays_internal_once_published(store: Store) {
    let issues = store.issues();
    let repo = repo();
    let alice = user("alice");
    let actor = by(&alice);
    issues
        .create_issue(&repo, new_issue("secret", Internal))
        .await
        .unwrap();
    let bug = issues.create_label(&repo, label("bug")).await.unwrap();
    let said = comment(issues, 1, "for all", Public, 1).await;
    let edit = |title: &str, visibility| IssueEdit {
        title: Some(title.into()),
        issue_type: Some(IssueType::Bug),
        visibility,
        ..Default::default()
    };
    issues
        .edit_issue(&repo, 1, edit("still secret", None), actor, at(2), Team)
        .await
        .unwrap();
    issues
        .set_issue_label(&repo, 1, bug.id, true, actor, at(3), Team)
        .await
        .unwrap();
    issues
        .set_issue_assignee(&repo, 1, &alice, true, actor, at(4), Team)
        .await
        .unwrap();
    let close = IssueStateChange::Close(CloseReason::Completed);
    issues
        .set_issue_state(&repo, 1, close, actor, at(5), Team)
        .await
        .unwrap();
    issues
        .delete_issue_comment(&repo, 1, said.id, actor, at(6), Team)
        .await
        .unwrap();
    issues
        .edit_issue(&repo, 1, edit("public", Some(Public)), actor, at(7), Team)
        .await
        .unwrap();
    let events = |viewer| issues.issue_events(&repo, 1, viewer, None, 100);
    assert_eq!(events(Outsider).await.unwrap(), []);
    assert_eq!(events(Team).await.unwrap().len(), 8);

    issues
        .edit_issue(
            &repo,
            1,
            edit("hidden again", Some(Internal)),
            actor,
            at(8),
            Team,
        )
        .await
        .unwrap();
    issues
        .edit_issue(&repo, 1, edit("back", Some(Public)), actor, at(9), Team)
        .await
        .unwrap();
    assert_eq!(events(Outsider).await.unwrap(), []);

    // A comment on an internal issue stays internal once it is published, whatever it asked for.
    let secret = issues
        .create_issue(&repo, new_issue("later", Internal))
        .await
        .unwrap();
    let said = comment(issues, secret.number, "not for all", Public, 10).await;
    assert_eq!(said.visibility, Internal);
    let publish = IssueEdit {
        visibility: Some(Public),
        ..Default::default()
    };
    issues
        .edit_issue(&repo, secret.number, publish, actor, at(11), Team)
        .await
        .unwrap();
    let seen = issues
        .list_issue_comments(&repo, secret.number, Outsider, None, 100)
        .await
        .unwrap();
    assert_eq!(seen, []);

    let body = |text: &str| IssueEdit {
        body: Some(text.into()),
        ..Default::default()
    };
    let bob = user("bob");
    for (text, who) in [("own words", &alice), ("other words", &bob)] {
        issues
            .edit_issue(&repo, secret.number, body(text), by(who), at(12), Team)
            .await
            .unwrap();
    }
    let edits: Vec<_> = issues
        .issue_events(&repo, secret.number, Team, None, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == IssueEventKind::BodyEdited)
        .map(|e| (e.actor, e.from, e.to))
        .collect();
    assert_eq!(edits, [(bob, None, None)]);

    let root = user("root");
    let session = Actor {
        acting_admin: Some(&root),
        ..by(&alice)
    };
    issues
        .edit_issue(&repo, secret.number, body("by root"), session, at(13), Team)
        .await
        .unwrap();
    let events = issues
        .issue_events(&repo, secret.number, Team, None, 100)
        .await
        .unwrap();
    let last = events.last().unwrap();
    assert_eq!(
        (last.kind, &last.actor, last.acting_admin.as_ref()),
        (IssueEventKind::BodyEdited, &alice, Some(&root))
    );
}

pub async fn an_outsider_writes_nothing_internal_and_reads_back_only_their_own_view(store: Store) {
    let issues = store.issues();
    let repo = repo();
    let eve = user("eve");
    let actor = by(&eve);
    for (title, visibility) in [("open", Public), ("secret", Internal)] {
        issues
            .create_issue(&repo, new_issue(title, visibility))
            .await
            .unwrap();
    }
    let bug = issues.create_label(&repo, label("bug")).await.unwrap();
    let under_secret = comment(issues, 2, "on a secret", Internal, 1).await;
    let hidden = comment(issues, 1, "for the team", Internal, 2).await;
    let close = IssueStateChange::Close(CloseReason::Completed);
    let retitle = IssueEdit {
        title: Some("mine".into()),
        ..Default::default()
    };
    let refused = [
        issues
            .edit_issue(&repo, 2, retitle.clone(), actor, at(3), Outsider)
            .await
            .map(drop),
        issues
            .set_issue_state(&repo, 2, close, actor, at(3), Outsider)
            .await
            .map(drop),
        issues
            .set_issue_label(&repo, 2, bug.id, true, actor, at(3), Outsider)
            .await
            .map(drop),
        issues
            .set_issue_assignee(&repo, 2, &eve, true, actor, at(3), Outsider)
            .await
            .map(drop),
        issues
            .edit_issue_comment(&repo, 2, under_secret.id, "x", at(3), Outsider)
            .await
            .map(drop),
        issues
            .delete_issue_comment(&repo, 2, under_secret.id, actor, at(3), Outsider)
            .await,
    ];
    for r in refused {
        assert!(matches!(r, Err(PynError::IssueNotFound(2))), "{r:?}");
    }
    let unseen = [
        issues
            .edit_issue_comment(&repo, 1, hidden.id, "x", at(3), Outsider)
            .await
            .map(drop),
        issues
            .delete_issue_comment(&repo, 1, hidden.id, actor, at(3), Outsider)
            .await,
    ];
    for r in unseen {
        assert!(matches!(r, Err(PynError::IssueCommentNotFound(_))), "{r:?}");
    }
    let untouched = issues.get_issue(&repo, 2, Team).await.unwrap().unwrap();
    assert_eq!(
        (
            untouched.title.as_str(),
            untouched.state,
            untouched.updated_at
        ),
        ("secret", IssueState::Open, at(0))
    );

    let hide = IssueEdit {
        visibility: Some(Internal),
        ..retitle
    };
    let seen = [
        issues
            .edit_issue(&repo, 1, hide, actor, at(4), Outsider)
            .await,
        issues
            .set_issue_state(&repo, 1, close, actor, at(5), Outsider)
            .await,
        issues
            .set_issue_label(&repo, 1, bug.id, true, actor, at(6), Outsider)
            .await,
        issues
            .set_issue_assignee(&repo, 1, &eve, true, actor, at(7), Outsider)
            .await,
    ];
    for issue in seen {
        let issue = issue.unwrap();
        assert_eq!((issue.visibility, issue.comments), (Public, 0));
    }
}

pub async fn issue_changes_are_recorded_in_the_timeline(store: Store) {
    let issues = store.issues();
    let repo = repo();
    let (alice, bob, root) = (user("alice"), user("bob"), user("root"));
    issues
        .create_issue(&repo, new_issue("old", Public))
        .await
        .unwrap();
    let bug = issues.create_label(&repo, label("bug")).await.unwrap();
    let edit = IssueEdit {
        title: Some("new".into()),
        body: Some("more".into()),
        issue_type: Some(IssueType::Bug),
        visibility: None,
    };
    let admin = Actor {
        user: &alice,
        acting_admin: Some(&root),
        agent: None,
    };
    let edited = issues
        .edit_issue(&repo, 1, edit.clone(), admin, at(1), Team)
        .await
        .unwrap();
    assert_eq!(
        (
            edited.title.as_str(),
            edited.body.as_str(),
            edited.updated_at
        ),
        ("new", "more", at(1))
    );
    let again = issues
        .edit_issue(&repo, 1, edit, by(&alice), at(2), Team)
        .await
        .unwrap();
    assert_eq!(again.updated_at, at(1));

    let close = IssueStateChange::Close(CloseReason::NotPlanned);
    let closed = issues
        .set_issue_state(&repo, 1, close, by(&bob), at(3), Team)
        .await
        .unwrap();
    assert_eq!(
        (
            closed.state,
            closed.state_reason,
            closed.closed_by,
            closed.closed_at
        ),
        (
            IssueState::Closed,
            Some(CloseReason::NotPlanned),
            Some(bob.clone()),
            Some(at(3))
        )
    );
    issues
        .set_issue_state(&repo, 1, close, by(&alice), at(4), Team)
        .await
        .unwrap();
    let open = issues
        .set_issue_state(&repo, 1, IssueStateChange::Reopen, by(&alice), at(5), Team)
        .await
        .unwrap();
    assert_eq!(
        (
            open.state,
            open.state_reason,
            open.closed_by,
            open.closed_at
        ),
        (IssueState::Open, None, None, None)
    );

    for on in [true, true] {
        let i = issues
            .set_issue_label(&repo, 1, bug.id, on, by(&alice), at(6), Team)
            .await
            .unwrap();
        assert_eq!(i.labels, std::slice::from_ref(&bug));
        let i = issues
            .set_issue_assignee(&repo, 1, &bob, on, by(&alice), at(7), Team)
            .await
            .unwrap();
        assert_eq!(i.assignees, std::slice::from_ref(&bob));
    }
    for on in [false, false] {
        issues
            .set_issue_label(&repo, 1, bug.id, on, by(&alice), at(8), Team)
            .await
            .unwrap();
        let i = issues
            .set_issue_assignee(&repo, 1, &bob, on, by(&alice), at(9), Team)
            .await
            .unwrap();
        assert!(i.assignees.is_empty() && i.labels.is_empty());
    }

    let c = comment(issues, 1, "typo", Public, 10).await;
    let fixed = issues
        .edit_issue_comment(&repo, 1, c.id, "fixed", at(11), Team)
        .await
        .unwrap();
    assert_eq!(
        (fixed.body.as_str(), fixed.edited_at),
        ("fixed", Some(at(11)))
    );
    issues
        .delete_issue_comment(&repo, 1, c.id, by(&alice), at(12), Team)
        .await
        .unwrap();
    let gone = issues
        .edit_issue_comment(&repo, 1, c.id, "x", at(13), Team)
        .await;
    assert!(matches!(gone, Err(PynError::IssueCommentNotFound(_))));
    assert_eq!(
        issues
            .get_issue_comment(&repo, 1, c.id, Team)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        issues
            .get_issue(&repo, 1, Team)
            .await
            .unwrap()
            .unwrap()
            .comments,
        0
    );

    let events = issues
        .issue_events(&repo, 1, Team, None, 100)
        .await
        .unwrap();
    use IssueEventKind::*;
    assert_eq!(
        events.iter().map(|e| e.kind).collect::<Vec<_>>(),
        [
            Retitled,
            BodyEdited,
            Retyped,
            Closed,
            Reopened,
            Labeled,
            Assigned,
            Unlabeled,
            Unassigned,
            CommentDeleted
        ]
    );
    let detail = |n: usize| {
        let e = &events[n];
        (e.from.as_deref(), e.to.as_deref())
    };
    assert_eq!(detail(0), (Some("old"), Some("new")));
    assert_eq!(events[0].acting_admin, Some(root));
    assert_eq!(detail(3), (None, Some("not_planned")));
    assert_eq!(detail(7), (Some("bug"), None));
    assert_eq!(events[6].subject, Some(bob));
    let rest = issues
        .issue_events(&repo, 1, Team, Some(events[8].id), 100)
        .await
        .unwrap();
    assert_eq!(rest, events[9..]);
}

pub async fn issues_are_filtered_and_labels_are_unique(store: Store) {
    let issues = store.issues();
    let repo = repo();
    let (alice, bob) = (user("alice"), user("bob"));
    for n in 0..3 {
        let new = NewIssue {
            author: if n == 1 { bob.clone() } else { alice.clone() },
            issue_type: if n == 2 {
                IssueType::Task
            } else {
                IssueType::Issue
            },
            ..new_issue("t", Public)
        };
        issues.create_issue(&repo, new).await.unwrap();
    }
    let ui = issues.create_label(&repo, label("UI")).await.unwrap();
    let art = issues.create_label(&repo, label("art")).await.unwrap();
    let taken = issues.create_label(&repo, label("ui")).await;
    assert!(matches!(taken, Err(PynError::LabelExists(_))), "{taken:?}");
    let rename = LabelEdit {
        name: Some("Art".into()),
        ..Default::default()
    };
    let renamed = issues.edit_label(&repo, ui.id, rename.clone()).await;
    assert!(matches!(renamed, Err(PynError::LabelExists(_))));
    assert_eq!(
        issues.edit_label(&repo, art.id, rename).await.unwrap().name,
        "Art"
    );
    let names = |l: Vec<crate::issue::Label>| l.into_iter().map(|l| l.name).collect::<Vec<_>>();
    assert_eq!(
        names(issues.list_labels(&repo).await.unwrap()),
        ["Art", "UI"]
    );
    let foreign = issues
        .create_label(&RepoId::new("other"), label("x"))
        .await
        .unwrap();
    let wrong = issues
        .set_issue_label(&repo, 1, foreign.id, true, by(&alice), at(1), Team)
        .await;
    assert!(matches!(wrong, Err(PynError::LabelNotFound(_))));

    issues
        .set_issue_label(&repo, 2, ui.id, true, by(&alice), at(1), Team)
        .await
        .unwrap();
    issues
        .set_issue_assignee(&repo, 3, &bob, true, by(&alice), at(1), Team)
        .await
        .unwrap();
    issues
        .set_issue_state(
            &repo,
            1,
            IssueStateChange::Close(CloseReason::Completed),
            by(&alice),
            at(2),
            Team,
        )
        .await
        .unwrap();
    let cases: [(IssueFilter, &[u64]); 5] = [
        (
            IssueFilter {
                state: Some(IssueState::Open),
                ..Default::default()
            },
            &[3, 2],
        ),
        (
            IssueFilter {
                issue_type: Some(IssueType::Task),
                ..Default::default()
            },
            &[3],
        ),
        (
            IssueFilter {
                author: Some(alice.clone()),
                ..Default::default()
            },
            &[3, 1],
        ),
        (
            IssueFilter {
                assignee: Some(bob.clone()),
                ..Default::default()
            },
            &[3],
        ),
        (
            IssueFilter {
                label: Some(ui.id),
                ..Default::default()
            },
            &[2],
        ),
    ];
    for (filter, expected) in cases {
        assert_eq!(
            numbers(issues, filter.clone(), Team).await,
            expected,
            "{filter:?}"
        );
    }
    let page = issues
        .list_issues(&repo, &IssueFilter::default(), Team, Some(3), 1)
        .await
        .unwrap();
    assert_eq!(page.iter().map(|i| i.number).collect::<Vec<_>>(), [2]);

    issues.delete_label(&repo, ui.id).await.unwrap();
    let two = issues.get_issue(&repo, 2, Team).await.unwrap().unwrap();
    assert!(two.labels.is_empty());
    assert!(matches!(
        issues.delete_label(&repo, ui.id).await,
        Err(PynError::LabelNotFound(_))
    ));
}

pub async fn issue_people_follow_a_rename_and_outlive_their_account(meta: Store, access: Access) {
    let (alice, al) = (user("alice"), user("al"));
    let account = new_account("alice", "alice@example.org", 0);
    assert!(access.create_account(account).await.unwrap());
    let issues = meta.issues();
    let repo = repo();
    issues
        .create_issue(&repo, new_issue("t", Public))
        .await
        .unwrap();
    issues
        .set_issue_assignee(&repo, 1, &alice, true, by(&alice), at(1), Team)
        .await
        .unwrap();
    comment(issues, 1, "mine", Public, 2).await;
    let close = IssueStateChange::Close(CloseReason::Completed);
    issues
        .set_issue_state(&repo, 1, close, by(&alice), at(3), Team)
        .await
        .unwrap();

    let renamed = access
        .rename_account(&alice, &al, at(4), &[])
        .await
        .unwrap();
    let RenameOutcome::Renamed {
        owner_rows_moved, ..
    } = renamed
    else {
        panic!("{renamed:?}");
    };
    if !owner_rows_moved {
        meta.rename_owner(&alice, &al, at(4)).await.unwrap();
    }
    let everyone = |name: UserId| async move {
        let issue = issues
            .get_issue(&self::repo(), 1, Team)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(issue.author, name);
        assert_eq!(issue.closed_by.as_ref(), Some(&name));
        assert_eq!(issue.assignees, std::slice::from_ref(&name));
        let comments = issues
            .list_issue_comments(&self::repo(), 1, Team, None, 10)
            .await
            .unwrap();
        assert_eq!(comments[0].author, name);
        let events = issues
            .issue_events(&self::repo(), 1, Team, None, 10)
            .await
            .unwrap();
        assert_eq!(events[0].actor, name);
        assert_eq!(events[0].subject.as_ref(), Some(&name));
        let filter = IssueFilter {
            author: Some(name.clone()),
            assignee: Some(name),
            ..Default::default()
        };
        assert_eq!(numbers(issues, filter, Team).await, [1]);
    };
    everyone(al.clone()).await;

    let deletion = AccountDeletion {
        user: al.clone(),
        requested_by: al.clone(),
        by_owner: true,
        reason: None,
        scheduled_at: at(5),
        purge_at: at(6),
    };
    access
        .schedule_account_deletion_with_events(deletion, true, &[], None)
        .await
        .unwrap();
    access
        .purge_account_with_events(&al, at(7), at(100), &[], None)
        .await
        .unwrap();
    everyone(al.clone()).await;
    assert!(meta.author_appears(&al).await.unwrap());
    assert!(!meta.author_appears(&user("bob")).await.unwrap());
}

pub async fn issue_openers_and_the_caps_hold(store: Store) {
    let h = harness(store);
    let (issues, repo) = (h.store.issues(), repo());
    let alice = user("alice");
    assert_eq!(
        issues.issue_openers(&repo).await.unwrap(),
        IssueOpeners::Everyone
    );
    for openers in [IssueOpeners::Nobody, IssueOpeners::Members] {
        issues.set_issue_openers(&repo, openers).await.unwrap();
        assert_eq!(issues.issue_openers(&repo).await.unwrap(), openers);
    }
    issues
        .create_issue(&repo, new_issue("capped", Public))
        .await
        .unwrap();
    let mut ids = Vec::new();
    for n in 0..=ISSUE_LABELS_MAX {
        let made = issues.create_label(&repo, label(&format!("l{n}"))).await;
        ids.push(made.unwrap().id);
    }
    for (n, id) in ids.iter().enumerate() {
        let put = issues
            .set_issue_label(&repo, 1, *id, true, by(&alice), at(1), Team)
            .await;
        assert_eq!(put.is_ok(), n < ISSUE_LABELS_MAX, "label {n}");
    }
    for n in 0..=ISSUE_ASSIGNEES_MAX {
        let who = user(&format!("u{n}"));
        let put = issues
            .set_issue_assignee(&repo, 1, &who, true, by(&alice), at(1), Team)
            .await;
        assert_eq!(put.is_ok(), n < ISSUE_ASSIGNEES_MAX, "assignee {n}");
    }
}

/// Authorship and the author's own close follow the account, not the name.
pub async fn issue_authorship_follows_the_account(meta: Store, access: Access) {
    let (alice, bob) = (user("alice"), user("bob"));
    for name in ["alice", "bob"] {
        let account = new_account(name, &format!("{name}@example.org"), 0);
        assert!(access.create_account(account).await.unwrap());
    }
    let repo = repo();
    let issues = meta.issues();
    issues
        .create_issue(&repo, new_issue("mine", Public))
        .await
        .unwrap();
    let written = comment(issues, 1, "hello", Public, 1).await.id;
    for (who, id, want) in [
        (&alice, None, true),
        (&bob, None, false),
        (&alice, Some(written), true),
        (&bob, Some(written), false),
    ] {
        let found = issues.is_issue_author(&repo, 1, id, who).await.unwrap();
        assert_eq!(found, want, "{who} {id:?}");
    }
    let own = IssueStateChange::CloseOwn(CloseReason::Completed);
    let set = |change, who| issues.set_issue_state(&repo, 1, change, who, at(2), Team);
    set(own, by(&alice)).await.unwrap();
    set(IssueStateChange::ReopenOwn, by(&alice)).await.unwrap();
    let close = IssueStateChange::Close(CloseReason::Completed);
    set(close, by(&bob)).await.unwrap();
    for change in [IssueStateChange::ReopenOwn, own] {
        let refused = set(change, by(&alice)).await;
        assert!(matches!(refused, Err(PynError::Forbidden(_))), "{change:?}");
    }
}

fn milestone(title: &str, due: Option<u32>) -> NewMilestone {
    NewMilestone {
        title: title.into(),
        description: String::new(),
        due_on: due.and_then(|day| chrono::NaiveDate::from_ymd_opt(2027, 1, day)),
        now: at(0),
    }
}

pub async fn milestones_number_apart_and_keep_titles_unique(store: Store) {
    let issues = store.issues();
    let repo = repo();
    issues
        .create_issue(&repo, new_issue("t", Public))
        .await
        .unwrap();
    let mut made = Vec::new();
    for (title, due) in [("undated", None), ("later", Some(20)), ("Soon", Some(3))] {
        made.push(
            issues
                .create_milestone(&repo, milestone(title, due))
                .await
                .unwrap(),
        );
    }
    assert_eq!(made.iter().map(|m| m.number).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!((made[0].state, made[0].open_issues), (IssueState::Open, 0));
    let taken = issues
        .create_milestone(&repo, milestone("soon", None))
        .await;
    assert!(
        matches!(taken, Err(PynError::MilestoneExists(_))),
        "{taken:?}"
    );
    let rename = |title: &str| MilestoneEdit {
        title: Some(title.into()),
        ..Default::default()
    };
    let taken = issues
        .edit_milestone(&repo, 1, rename("LATER"), at(1), Team)
        .await;
    assert!(matches!(taken, Err(PynError::MilestoneExists(_))));

    let same = issues
        .edit_milestone(&repo, 3, rename("Soon"), at(1), Team)
        .await
        .unwrap()
        .1;
    assert_eq!(same.updated_at, at(0));
    let close = MilestoneEdit {
        state: Some(IssueState::Closed),
        due_on: Some(None),
        description: Some("done".into()),
        ..Default::default()
    };
    let (before, closed) = issues
        .edit_milestone(&repo, 3, close, at(2), Team)
        .await
        .unwrap();
    assert_eq!(before.state, IssueState::Open);
    assert_eq!(
        (closed.state, closed.closed_at, closed.updated_at),
        (IssueState::Closed, Some(at(2)), at(2))
    );
    assert_eq!((closed.due_on, closed.description.as_str()), (None, "done"));
    let listed = |state| async move {
        let found = issues
            .list_milestones(&self::repo(), state, Team, None, 100)
            .await;
        let found = found.unwrap();
        found.iter().map(|m| m.number).collect::<Vec<_>>()
    };
    assert_eq!(listed(None).await, [2, 1, 3]);
    assert_eq!(listed(Some(IssueState::Open)).await, [2, 1]);
    assert_eq!(listed(Some(IssueState::Closed)).await, [3]);
    // Past a dated cursor come the later dates and the undated; past an undated one only higher numbers.
    let all = issues.list_milestones(&repo, None, Team, None, 100).await;
    let all = all.unwrap();
    for (at_row, rest) in [(0, vec![1, 3]), (1, vec![3]), (2, vec![])] {
        let after = Some(all[at_row].cursor());
        let found = issues.list_milestones(&repo, None, Team, after, 100).await;
        let found: Vec<_> = found.unwrap().iter().map(|m| m.number).collect();
        assert_eq!(found, rest, "after row {at_row}");
    }
    let first = issues.list_milestones(&repo, None, Team, None, 2).await;
    assert_eq!(first.unwrap(), all[..2]);
    let open = Some(IssueState::Open);
    assert_eq!(issues.count_milestones(&repo, None).await.unwrap(), 3);
    assert_eq!(issues.count_milestones(&repo, open).await.unwrap(), 2);
    let reopen = MilestoneEdit {
        state: Some(IssueState::Open),
        ..Default::default()
    };
    let open = issues
        .edit_milestone(&repo, 3, reopen, at(3), Team)
        .await
        .unwrap()
        .1;
    assert_eq!((open.state, open.closed_at), (IssueState::Open, None));

    issues.delete_milestone(&repo, 3).await.unwrap();
    let gone = issues.get_milestone(&repo, 3, Team).await;
    assert!(matches!(gone, Err(PynError::MilestoneNotFound(3))));
    assert!(matches!(
        issues.delete_milestone(&repo, 3).await,
        Err(PynError::MilestoneNotFound(3))
    ));
    let next = issues
        .create_milestone(&repo, milestone("Soon", None))
        .await;
    assert_eq!(next.unwrap().number, 4);
    let elsewhere = issues
        .create_milestone(&RepoId::new("other"), milestone("undated", None))
        .await
        .unwrap();
    assert_eq!(elsewhere.number, 1);
}

pub async fn milestone_counts_and_filters_hide_internal_issues(store: Store) {
    let issues = store.issues();
    let repo = repo();
    let alice = user("alice");
    let m = issues
        .create_milestone(&repo, milestone("v1", None))
        .await
        .unwrap()
        .number;
    for (title, visibility) in [
        ("open", Public),
        ("shut", Public),
        ("secret", Internal),
        ("secret shut", Internal),
        ("loose", Public),
    ] {
        issues
            .create_issue(&repo, new_issue(title, visibility))
            .await
            .unwrap();
    }
    for number in 1..=4 {
        issues
            .set_issue_milestone(&repo, number, Some(m), by(&alice), at(1), Team)
            .await
            .unwrap();
    }
    let close = IssueStateChange::Close(CloseReason::Completed);
    for number in [2, 4] {
        issues
            .set_issue_state(&repo, number, close, by(&alice), at(2), Team)
            .await
            .unwrap();
    }
    for (viewer, counts) in [(Team, (2, 2)), (Outsider, (1, 1))] {
        let one = issues.get_milestone(&repo, m, viewer).await.unwrap();
        assert_eq!((one.open_issues, one.closed_issues), counts, "{viewer:?}");
        assert_eq!(one.updated_at, at(0));
        let listed = issues
            .list_milestones(&repo, None, viewer, None, 100)
            .await
            .unwrap();
        assert_eq!(listed, std::slice::from_ref(&one));
    }
    let filtered = |milestone, viewer| {
        let filter = IssueFilter {
            milestone: Some(milestone),
            ..Default::default()
        };
        numbers(issues, filter, viewer)
    };
    use MilestoneFilter::{Any, None as No, Number};
    assert_eq!(filtered(Number(m), Team).await, [4, 3, 2, 1]);
    assert_eq!(filtered(Number(m), Outsider).await, [2, 1]);
    assert_eq!(filtered(Any, Outsider).await, [2, 1]);
    assert_eq!(filtered(No, Team).await, [5]);
    assert!(filtered(Number(99), Team).await.is_empty());
    assert!(filtered(Number(0), Team).await.is_empty());

    let hidden = issues
        .set_issue_milestone(&repo, 3, Some(m), by(&alice), at(3), Outsider)
        .await;
    assert!(matches!(hidden, Err(PynError::IssueNotFound(3))));
}

pub async fn an_issue_is_in_one_milestone_and_deleting_it_keeps_the_issue(store: Store) {
    let issues = store.issues();
    let repo = repo();
    let alice = user("alice");
    issues
        .create_issue(&repo, new_issue("t", Public))
        .await
        .unwrap();
    for title in ["v1", "v2"] {
        issues
            .create_milestone(&repo, milestone(title, None))
            .await
            .unwrap();
    }
    let put = |milestone, minute| {
        issues.set_issue_milestone(&repo, 1, milestone, by(&alice), at(minute), Team)
    };
    let held = put(Some(1), 1).await.unwrap();
    assert_eq!(
        held.milestone.map(|m| (m.number, m.title)),
        Some((1, "v1".into()))
    );
    assert_eq!(put(Some(1), 2).await.unwrap().updated_at, at(1));
    assert_eq!(
        put(Some(2), 3).await.unwrap().milestone.map(|m| m.number),
        Some(2)
    );
    let out = put(Option::None, 4).await.unwrap();
    assert_eq!((out.milestone, out.updated_at), (Option::None, at(4)));
    let missing = put(Some(9), 5).await;
    assert!(matches!(missing, Err(PynError::MilestoneNotFound(9))));

    let events = issues
        .issue_events(&repo, 1, Team, Option::None, 100)
        .await
        .unwrap();
    use IssueEventKind::{Demilestoned, Milestoned};
    let seen: Vec<_> = events
        .iter()
        .map(|e| (e.kind, e.from.as_deref(), e.to.as_deref()))
        .collect();
    assert_eq!(
        seen,
        [
            (Milestoned, Option::None, Some("v1")),
            (Demilestoned, Some("v1"), Option::None),
            (Milestoned, Option::None, Some("v2")),
            (Demilestoned, Some("v2"), Option::None),
        ]
    );

    put(Some(2), 6).await.unwrap();
    issues.delete_milestone(&repo, 2).await.unwrap();
    let kept = issues.get_issue(&repo, 1, Team).await.unwrap().unwrap();
    assert_eq!(kept.milestone, Option::None);
}

fn search(q: &str) -> IssueFilter {
    IssueFilter {
        search: SearchQuery::parse(q).unwrap(),
        ..Default::default()
    }
}

async fn text_issue(
    issues: &dyn IssueStore,
    title: &str,
    body: &str,
    visibility: IssueVisibility,
) -> u64 {
    let mut new = new_issue(title, visibility);
    new.body = body.into();
    issues.create_issue(&repo(), new).await.unwrap().number
}

pub async fn an_issue_search_reads_titles_bodies_and_comments_best_first(store: Store) {
    let h = harness(store);
    let issues = h.store.issues();
    text_issue(issues, "Crash on start", "seen in src/main.rs", Public).await;
    text_issue(issues, "Slow sync", "it can crash on large files", Public).await;
    text_issue(issues, "Docs", "nothing here", Public).await;
    comment(issues, 3, "a Crash, on-start too", Public, 1).await;
    text_issue(issues, "Crashes", "snake_case Überraschung", Public).await;

    for (q, expected) in [
        // Title before body before comment, then newest.
        ("crash", &[1, 2, 3][..]),
        ("CRASH start", &[1, 3]),
        ("\"on start\"", &[1, 3]),
        ("\"start on\"", &[]),
        ("main.rs", &[1]),
        ("case überraschung", &[4]),
        ("crash -start", &[2]),
        ("sync or docs", &[3, 2]),
        ("docs crash", &[3]),
        ("-crash", &[4]),
        ("??", &[]),
    ] {
        assert_eq!(numbers(issues, search(q), Team).await, expected, "{q}");
    }

    let mut filter = search("crash");
    let mut pages = Vec::new();
    let mut before = None;
    loop {
        let page = issues
            .list_issues(&repo(), &filter, Team, before, 1)
            .await
            .unwrap();
        let Some(last) = page.last() else { break };
        before = Some(last.number);
        pages.push(last.number);
    }
    assert_eq!(pages, [1, 2, 3]);

    filter.state = Some(IssueState::Closed);
    assert!(numbers(issues, filter.clone(), Team).await.is_empty());
    issues
        .set_issue_state(
            &repo(),
            2,
            IssueStateChange::Close(CloseReason::Completed),
            by(&user("alice")),
            at(2),
            Team,
        )
        .await
        .unwrap();
    assert_eq!(numbers(issues, filter, Team).await, [2]);
}

pub async fn an_issue_search_finds_nothing_the_viewer_cannot_read(store: Store) {
    let h = harness(store);
    let issues = h.store.issues();
    text_issue(issues, "secret plan", "walrus", Internal).await;
    text_issue(issues, "Public", "text", Public).await;
    let hidden = comment(issues, 2, "walrus inside", Internal, 1).await;

    for q in ["walrus", "secret", "inside or plan"] {
        assert!(numbers(issues, search(q), Outsider).await.is_empty(), "{q}");
    }
    assert_eq!(numbers(issues, search("walrus"), Team).await, [1, 2]);
    // An exclusion reads only what the viewer can.
    assert_eq!(numbers(issues, search("-walrus"), Outsider).await, [2]);
    let past_hidden = issues
        .list_issues(&repo(), &search("text"), Outsider, Some(1), 10)
        .await
        .unwrap();
    assert!(past_hidden.is_empty());

    issues
        .delete_issue_comment(&repo(), 2, hidden.id, by(&user("alice")), at(2), Team)
        .await
        .unwrap();
    assert_eq!(numbers(issues, search("walrus"), Team).await, [1]);
}
