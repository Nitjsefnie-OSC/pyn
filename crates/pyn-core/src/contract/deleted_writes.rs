//! A repository deleted while its access, tag and pull writes were in flight keeps none of them (#2497).

use crate::issue::{IssueVisibility, NewIssue, NewLabel};
use std::collections::BTreeSet;

use super::{Access, Store, at, repo_record, user};
use crate::WatchLevel;
use crate::access::{InviteId, InviteRecord, Permission, Role};
use crate::review::ReviewRule;
use crate::{PynError, RepoId};

pub async fn a_deleted_repository_takes_no_access_tag_or_pull_write(meta: Store, access: Access) {
    let repo = RepoId::new("game");
    let (alice, org) = (user("alice"), user("acme"));
    access.create_user(&alice, at(0)).await.unwrap();
    meta.create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    assert!(super::delete_repo(&meta, &repo).await);
    access.delete_repo_access(&repo).await.unwrap();

    let invite = InviteRecord {
        id: InviteId("i1".into()),
        secret_hash: "h".into(),
        repo: repo.clone(),
        role: Role::Writer,
        created_by: alice.clone(),
        created_at: at(1),
        expires_at: at(60),
        used_at: None,
        used_by: None,
        revoked_at: None,
    };
    let issue = NewIssue {
        title: "t".into(),
        body: String::new(),
        issue_type: Default::default(),
        visibility: IssueVisibility::Public,
        author: alice.clone(),
        acting_admin: None,
        now: at(1),
    };
    let label = NewLabel {
        name: "bug".into(),
        color: "ff0000".into(),
        description: String::new(),
    };
    let errors = [
        access
            .set_role_with_events(&repo, &alice, Role::Writer, None)
            .await
            .unwrap_err(),
        access
            .replace_role_with_events(&repo, &alice, None, None, Role::Writer, None)
            .await
            .unwrap_err(),
        access
            .remove_role_with_events(&repo, &alice, Role::Writer.into(), None)
            .await
            .unwrap_err(),
        access
            .set_team_role_with_events(&repo, &org, "ops", Role::Writer, None)
            .await
            .unwrap_err(),
        access
            .remove_team_role_with_events(&repo, &org, "ops", None)
            .await
            .unwrap_err(),
        access
            .set_base_role_with_events(&repo, &org, Some(Role::Reader), None)
            .await
            .unwrap_err(),
        access
            .set_role_permissions_with_events(
                &repo,
                Role::Writer,
                &BTreeSet::new(),
                BTreeSet::from([Permission::Read]),
                None,
            )
            .await
            .unwrap_err(),
        access.create_invite(invite, None).await.unwrap_err(),
        access.add_star(&repo, &alice, at(1)).await.unwrap_err(),
        access.remove_star(&repo, &alice).await.unwrap_err(),
        access
            .set_watch(&repo, &alice, WatchLevel::All, at(1))
            .await
            .unwrap_err(),
        access.clear_watch(&repo, &alice).await.unwrap_err(),
        meta.delete_tag(&repo, "v1").await.unwrap_err(),
        meta.issues().create_issue(&repo, issue).await.unwrap_err(),
        meta.issues().create_label(&repo, label).await.unwrap_err(),
        meta.issues()
            .create_milestone(
                &repo,
                crate::issue::NewMilestone {
                    title: "v1".into(),
                    description: String::new(),
                    due_on: None,
                    now: at(0),
                },
            )
            .await
            .map(drop)
            .unwrap_err(),
        meta.issues()
            .set_issue_openers(&repo, crate::issue::IssueOpeners::Nobody)
            .await
            .unwrap_err(),
        meta.pulls()
            .set_review_rule(&repo, ReviewRule::default())
            .await
            .unwrap_err(),
        meta.pulls()
            .resolve_thread(&repo, 1, 1, Some(&alice), at(1))
            .await
            .unwrap_err(),
        meta.pulls()
            .rename_pull_branch(&repo, "a", "b")
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(matches!(err, PynError::RepoNotFound(_)), "{err}");
    }
    assert!(access.members(&repo).await.unwrap().is_empty());
    assert_eq!(access.star_count(&repo).await.unwrap(), 0);
    assert_eq!(access.watcher_count(&repo).await.unwrap(), 0);
    assert!(access.list_invites(&repo).await.unwrap().is_empty());
    assert_eq!(
        meta.pulls().review_rule(&repo).await.unwrap(),
        ReviewRule::default()
    );
}
