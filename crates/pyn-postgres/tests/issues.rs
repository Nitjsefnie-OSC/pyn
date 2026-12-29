//! Issues on a database holding what this release does not know, or also written by the previous one (#2896).

use std::sync::Arc;

use chrono::Utc;
use pyn_core::issue::{
    IssueFilter, IssueType, IssueViewer, IssueVisibility, NewIssue, NewLabel, NewMilestone,
};
use pyn_core::{Actor, MetadataStore, RepoId, UserId};
use pyn_postgres::{PgMetadataStore, REPO_KEYED};

async fn store() -> PgMetadataStore {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    PgMetadataStore::connect_in_scratch_schema(&url)
        .await
        .unwrap()
}

async fn run(store: &PgMetadataStore, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(store.pool())
        .await
        .unwrap();
}

/// An issue of `alice` with a label and herself assigned.
async fn issue(store: &PgMetadataStore) {
    let (repo, alice) = (RepoId::new("game"), UserId::new("alice"));
    let issues = store.issues();
    let new = NewIssue {
        title: "t".into(),
        body: String::new(),
        issue_type: IssueType::Task,
        visibility: IssueVisibility::Public,
        author: alice.clone(),
        acting_admin: None,
        now: Utc::now(),
    };
    issues.create_issue(&repo, new).await.unwrap();
    let label = NewLabel {
        name: "bug".into(),
        color: "ff0000".into(),
        description: String::new(),
    };
    let label = issues.create_label(&repo, label).await.unwrap();
    let actor = Actor::from(&alice);
    issues
        .set_issue_label(
            &repo,
            1,
            label.id,
            true,
            actor,
            Utc::now(),
            IssueViewer::Team,
        )
        .await
        .unwrap();
    issues
        .set_issue_assignee(&repo, 1, &alice, true, actor, Utc::now(), IssueViewer::Team)
        .await
        .unwrap();
    let milestone = NewMilestone {
        title: "v1".into(),
        description: String::new(),
        due_on: None,
        now: Utc::now(),
    };
    let number = issues
        .create_milestone(&repo, milestone)
        .await
        .unwrap()
        .number;
    issues
        .set_issue_milestone(&repo, 1, Some(number), actor, Utc::now(), IssueViewer::Team)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn values_of_a_newer_release_do_not_fail_a_read() {
    let store = store().await;
    issue(&store).await;
    run(
        &store,
        "UPDATE issues SET type = 'risk', state = 'closed', state_reason = 'moved'",
    )
    .await;
    run(
        &store,
        "UPDATE issue_events SET kind = 'linked' WHERE kind = 'labeled'",
    )
    .await;
    let (issues, repo) = (store.issues(), RepoId::new("game"));
    let got = issues
        .get_issue(&repo, 1, IssueViewer::Outsider)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (got.issue_type, got.state_reason),
        (IssueType::Other("risk".into()), None)
    );
    let events = issues
        .issue_events(&repo, 1, IssueViewer::Team, None, 1)
        .await
        .unwrap();
    assert_eq!(events.len(), 1, "a skipped event takes no place in a page");

    run(&store, "UPDATE issues SET visibility = 'partners'").await;
    let outsider = issues
        .get_issue(&repo, 1, IssueViewer::Outsider)
        .await
        .unwrap();
    assert!(outsider.is_none());
    let team = issues.get_issue(&repo, 1, IssueViewer::Team).await.unwrap();
    assert_eq!(team.unwrap().visibility, IssueVisibility::Internal);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_previous_release_deleting_a_repository_leaves_no_issue_rows() {
    let store = store().await;
    for table in REPO_KEYED {
        run(
            &store,
            &format!(
                "ALTER TABLE {table} ADD CONSTRAINT {table}_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID"
            ),
        )
        .await;
    }
    run(
        &store,
        "INSERT INTO repositories (id, owner, name, visibility, lease_hours, created_at) VALUES ('game', 'alice', 'game', 'private', 8, now())",
    )
    .await;
    issue(&store).await;
    run(&store, "DELETE FROM repositories WHERE id = 'game'").await;
    for table in [
        "repo_sequences",
        "issues",
        "issue_events",
        "labels",
        "item_labels",
        "item_assignees",
        "milestones",
        "item_milestones",
    ] {
        let left: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(left, 0, "{table}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_previous_release_renaming_and_deleting_an_account_keeps_its_last_name() {
    let store = Arc::new(store().await);
    run(
        &store,
        "INSERT INTO users (id, created_at) VALUES ('alice', now())",
    )
    .await;
    issue(&store).await;
    let names = || async {
        let got = store
            .issues()
            .get_issue(&RepoId::new("game"), 1, IssueViewer::Team)
            .await
            .unwrap()
            .unwrap();
        (got.author.to_string(), got.assignees[0].to_string())
    };
    let al = ("al".to_string(), "al".to_string());
    run(&store, "UPDATE users SET id = 'al' WHERE id = 'alice'").await;
    assert_eq!(names().await, al);
    run(&store, "DELETE FROM users WHERE id = 'al'").await;
    assert_eq!(names().await, al);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_name_the_previous_release_gave_out_again_takes_nothing_over() {
    let store = store().await;
    let create = "INSERT INTO users (id, created_at) VALUES ('alice', now())";
    run(&store, create).await;
    issue(&store).await;
    run(&store, "DELETE FROM users WHERE id = 'alice'").await;
    run(&store, create).await;

    let (issues, repo, alice) = (store.issues(), RepoId::new("game"), UserId::new("alice"));
    let by_author = IssueFilter {
        author: Some(alice.clone()),
        ..Default::default()
    };
    let by_assignee = IssueFilter {
        assignee: Some(alice.clone()),
        ..Default::default()
    };
    for filter in [&by_author, &by_assignee] {
        let found = issues.count_issues(&repo, filter, IssueViewer::Team).await;
        assert_eq!(found.unwrap(), 0, "{filter:?}");
    }
    let assigned = issues
        .set_issue_assignee(
            &repo,
            1,
            &alice,
            true,
            Actor::from(&alice),
            Utc::now(),
            IssueViewer::Team,
        )
        .await
        .unwrap();
    assert_eq!(assigned.assignees, std::slice::from_ref(&alice));
    let found = issues
        .count_issues(&repo, &by_assignee, IssueViewer::Team)
        .await;
    assert_eq!(found.unwrap(), 1);
}
