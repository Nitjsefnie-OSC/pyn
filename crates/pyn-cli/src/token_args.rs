//! Parsing and friendly validation of `pyn token create` input; the server stays the authority.

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use pyn_proto as api;

const REPOSITORY: &[&str] = &[
    "metadata",
    "contents",
    "locks",
    "policy",
    "members",
    "administration",
    "audit",
    "issues",
];
const ORGANIZATION: &[&str] = &[
    "org_members",
    "org_teams",
    "org_administration",
    "org_audit",
];
const ACCOUNT: &[&str] = &["account_profile", "account_ssh_keys", "account_locks"];

/// Parses `resource:level` and checks the pair against the levels the resource takes.
pub fn permission(text: &str) -> Result<api::TokenPermission> {
    let (resource, level) = text.split_once(':').with_context(|| {
        format!("permission {text:?} must be resource:level, like contents:write")
    })?;
    ensure!(
        REPOSITORY.contains(&resource)
            || ORGANIZATION.contains(&resource)
            || ACCOUNT.contains(&resource),
        "unknown resource {resource:?}; the resources are {}",
        [REPOSITORY, ORGANIZATION, ACCOUNT].concat().join(", ")
    );
    ensure!(
        matches!(level, "read" | "write" | "admin"),
        "unknown level {level:?} for {resource}; use read, write or admin"
    );
    match (resource, level) {
        ("locks", _) => {}
        (_, "admin") => bail!("{resource} has no admin level; only locks does"),
        ("policy" | "account_profile", "read") => bail!("{resource} takes write only"),
        ("metadata", "write") => bail!("metadata takes read only"),
        ("audit" | "org_audit" | "account_locks", "write") => bail!("{resource} takes read only"),
        _ => {}
    }
    Ok(api::TokenPermission {
        resource: resource.into(),
        level: level.into(),
    })
}

pub fn permissions(texts: &[String]) -> Result<Vec<api::TokenPermission>> {
    texts.iter().map(|t| permission(t)).collect()
}

fn is_repository(resource: &str) -> bool {
    REPOSITORY.contains(&resource)
}

/// Fails unless `repo` is `owner/name`.
pub fn check_repo_form(repo: &str) -> Result<()> {
    ensure!(
        repo.split_once('/')
            .is_some_and(|(o, n)| !o.is_empty() && !n.is_empty()),
        "repository {repo:?} must be owner/name"
    );
    Ok(())
}

/// The owner of every named repository, which must be one account or organization.
pub fn owner_of(repos: &[String]) -> Result<String> {
    let mut owners = repos.iter().map(|r| {
        r.split_once('/')
            .filter(|(o, n)| !o.is_empty() && !n.is_empty())
            .map(|(o, _)| o)
            .with_context(|| format!("repository {r:?} must be owner/name"))
    });
    let first = owners.next().context("no repositories named")??;
    for owner in owners {
        ensure!(
            owner? == first,
            "a token covers the repositories of one owner; make one token per owner"
        );
    }
    Ok(first.to_string())
}

/// Whether a new token would be for the current repository: none is named and the access is for selected ones.
pub fn takes_current_repo(mode: Option<&str>, repos: &[String], perms: &[String]) -> bool {
    repos.is_empty()
        && match mode {
            Some(m) => m == "selected",
            None => perms
                .iter()
                .any(|p| p.split_once(':').is_some_and(|(r, _)| is_repository(r))),
        }
}

/// Repository access and the resource owner (`None`: the server defaults to the caller).
pub fn access(
    mode: Option<&str>,
    repos: Vec<String>,
    owner: Option<String>,
    perms: &[api::TokenPermission],
    current_repo: Result<&str, &str>,
) -> Result<(api::RepositoryAccess, Option<String>)> {
    let owner = owner.as_deref().map(crate::address::stored_name);
    let repos: Vec<String> = repos
        .iter()
        .map(|r| crate::address::stored_repo(r))
        .collect();
    let has_repository = perms.iter().any(|p| is_repository(&p.resource));
    let mode = match mode {
        Some(m) => m,
        None if !repos.is_empty() => "selected",
        None if !has_repository => "public",
        None => "selected",
    };
    ensure!(
        matches!(mode, "public" | "all" | "selected"),
        "unknown access {mode:?}; use public, all or selected"
    );
    if mode != "selected" {
        ensure!(repos.is_empty(), "--repos goes with --access selected only");
    }
    if mode == "public" {
        ensure!(
            !has_repository,
            "a public token takes no repository permissions; use --access all or selected"
        );
    } else {
        ensure!(
            has_repository,
            "{mode} repository access needs at least one repository permission, like contents:read"
        );
    }
    let mut repos = repos;
    if mode == "selected" {
        if repos.is_empty() {
            repos.push(
                current_repo
                    .map_err(|m| anyhow::anyhow!(m.to_string()))?
                    .to_string(),
            );
        }
        let from_repos = owner_of(&repos)?;
        if let Some(o) = &owner {
            ensure!(
                *o == from_repos,
                "the selected repositories belong to {from_repos}, not {o}"
            );
        }
        return Ok((
            api::RepositoryAccess {
                mode: mode.into(),
                repos,
            },
            Some(from_repos),
        ));
    }
    Ok((
        api::RepositoryAccess {
            mode: mode.into(),
            repos,
        },
        owner,
    ))
}

/// What `pyn token create --agent` was given.
pub struct AgentChoice {
    pub name: String,
    pub repos: Vec<String>,
    pub all_repos: bool,
    pub permissions: Vec<String>,
    pub read_write: bool,
    pub full_access: bool,
    pub yes: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub never: bool,
}

/// The request for an agent token: read only unless told otherwise, repositories of any owner, no resource owner.
pub fn agent_request(
    c: &AgentChoice,
    current_repo: Result<&str, &str>,
) -> Result<api::CreateTokenRequest> {
    let write = |resource: &str| api::TokenPermission {
        resource: resource.into(),
        level: "write".into(),
    };
    let permissions = match (c.full_access, c.read_write, c.permissions.is_empty()) {
        (true, _, _) => Vec::new(),
        (_, true, _) => vec![write("contents"), write("locks")],
        (_, _, false) => {
            let grants = permissions(&c.permissions)?;
            if let Some(other) = grants.iter().find(|p| !is_repository(&p.resource)) {
                bail!(
                    "an agent takes repository permissions only ({}); {} is not one",
                    REPOSITORY.join(", "),
                    other.resource
                );
            }
            grants
        }
        _ => ["contents", "locks"]
            .map(|resource| api::TokenPermission {
                resource: resource.into(),
                level: "read".into(),
            })
            .to_vec(),
    };
    let repository_access = if c.all_repos {
        api::RepositoryAccess {
            mode: "all".into(),
            repos: Vec::new(),
        }
    } else {
        let mut repos: Vec<String> = c
            .repos
            .iter()
            .map(|r| crate::address::stored_repo(r))
            .collect();
        if repos.is_empty() {
            repos.push(
                current_repo
                    .map_err(|m| anyhow::anyhow!(m.to_string()))?
                    .to_string(),
            );
        }
        repos.iter().try_for_each(|r| check_repo_form(r))?;
        api::RepositoryAccess {
            mode: "selected".into(),
            repos,
        }
    };
    Ok(api::CreateTokenRequest {
        name: c.name.clone(),
        description: None,
        owner: None,
        expires_at: c.expires_at,
        never: c.never,
        repository_access,
        permissions,
        agent: true,
        full_access: c.full_access,
    })
}

/// Checks that organization and account resources fit the owner, when it is known to be the caller's account or not.
pub fn check_owner_kind(owner: Option<&str>, perms: &[api::TokenPermission]) -> Result<()> {
    let org = perms
        .iter()
        .any(|p| ORGANIZATION.contains(&p.resource.as_str()));
    let account = perms.iter().any(|p| ACCOUNT.contains(&p.resource.as_str()));
    ensure!(
        !(org && account),
        "organization and account permissions need different owners; make one token for each"
    );
    if org {
        ensure!(
            owner.is_some(),
            "organization permissions need --owner <organization>"
        );
    }
    Ok(())
}

/// The `expires_at` and `never` fields from the flags; neither set leaves the server's 30 days.
pub fn expiry(
    days: Option<i64>,
    date: Option<&str>,
    never: bool,
    now: DateTime<Utc>,
) -> Result<(Option<DateTime<Utc>>, bool)> {
    if let Some(d) = days {
        ensure!(d > 0, "--expires-days must be positive");
        let at = Duration::try_days(d)
            .and_then(|d| now.checked_add_signed(d))
            .context("--expires-days is too far ahead")?;
        return Ok((Some(at), false));
    }
    if let Some(text) = date {
        let day = NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .with_context(|| format!("--expires {text:?} must be a date like 2027-01-31"))?;
        let at = day
            .and_hms_opt(23, 59, 59)
            .context("the end of the day is a valid time")?
            .and_utc();
        ensure!(at > now, "--expires {text} is in the past");
        return Ok((Some(at), false));
    }
    Ok((None, never))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice() -> AgentChoice {
        AgentChoice {
            name: "agent-1".into(),
            repos: Vec::new(),
            all_repos: false,
            permissions: Vec::new(),
            read_write: false,
            full_access: false,
            yes: false,
            expires_at: None,
            never: false,
        }
    }

    #[test]
    fn an_agent_is_read_only_on_the_current_repository_unless_told() {
        let req = agent_request(&choice(), Ok("alice/game")).unwrap();
        assert_eq!(req.repository_access.repos, ["alice/game"]);
        assert!(req.permissions.iter().all(|p| p.level == "read"));
        assert!(req.agent && !req.full_access && req.owner.is_none());
    }

    #[test]
    fn an_agent_may_span_owners_but_names_repositories_as_owner_name() {
        let mut c = choice();
        c.repos = vec!["alice/game".into(), "studio/tools".into()];
        assert_eq!(
            agent_request(&c, Err("none"))
                .unwrap()
                .repository_access
                .repos
                .len(),
            2
        );
        c.repos = vec!["game".into()];
        assert!(agent_request(&c, Err("none")).is_err());
    }

    #[test]
    fn an_agent_takes_the_access_it_was_given() {
        let mut c = choice();
        c.read_write = true;
        c.all_repos = true;
        let req = agent_request(&c, Err("none")).unwrap();
        assert_eq!(req.repository_access.mode, "all");
        assert!(req.permissions.iter().all(|p| p.level == "write"));
        let mut c = choice();
        c.full_access = true;
        c.repos = vec!["a/x".into(), "a/y".into()];
        let req = agent_request(&c, Err("none")).unwrap();
        assert!(req.full_access && req.permissions.is_empty());
        let mut c = choice();
        c.permissions = vec!["org_members:read".into()];
        assert!(agent_request(&c, Ok("a/x")).is_err());
        assert!(agent_request(&choice(), Err("none")).is_err());
    }

    #[test]
    fn typed_repositories_and_owners_are_sent_in_their_stored_form() {
        let mut c = choice();
        c.repos = vec!["Alice/My%20Game".into(), " Studio /Tools".into()];
        let req = agent_request(&c, Err("none")).unwrap();
        assert_eq!(
            req.repository_access.repos,
            ["alice/my-game", "studio/tools"]
        );
        let repo = [p("contents:read").unwrap()];
        let (a, owner) = access(
            Some("selected"),
            vec!["alice/game".into()],
            Some("Alice".into()),
            &repo,
            Err("x"),
        )
        .unwrap();
        assert_eq!(
            (a.repos, owner.as_deref()),
            (vec!["alice/game".into()], Some("alice"))
        );
        let (_, owner) = access(
            Some("all"),
            vec![],
            Some("Test%20Studio".into()),
            &repo,
            Err("x"),
        )
        .unwrap();
        assert_eq!(owner.as_deref(), Some("test-studio"));
    }

    fn p(t: &str) -> Result<api::TokenPermission> {
        permission(t)
    }

    #[test]
    fn permissions_are_checked_per_resource() {
        assert!(p("contents:write").is_ok());
        assert!(p("locks:admin").is_ok());
        assert!(p("org_members:read").is_ok());
        assert!(p("account_ssh_keys:write").is_ok());
        assert!(p("account_profile:write").is_ok());
        for bad in [
            "contents",
            "files:read",
            "contents:own",
            "policy:read",
            "contents:admin",
            "account_locks:write",
            "org_audit:write",
            "audit:write",
            "account_profile:read",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn access_defaults_follow_the_permissions() {
        let repo = [p("contents:read").unwrap()];
        let acct = [p("account_ssh_keys:read").unwrap()];
        let (a, o) = access(None, vec![], None, &repo, Ok("alice/game")).unwrap();
        assert_eq!(
            (a.mode.as_str(), a.repos, o.as_deref()),
            ("selected", vec!["alice/game".to_string()], Some("alice"))
        );
        let (a, o) = access(None, vec![], None, &acct, Err("x")).unwrap();
        assert_eq!((a.mode.as_str(), o), ("public", None));
        assert!(access(None, vec![], None, &repo, Err("x")).is_err());
        assert!(access(Some("public"), vec![], None, &repo, Err("x")).is_err());
        assert!(access(Some("all"), vec![], None, &acct, Err("x")).is_err());
        assert!(access(Some("all"), vec!["a/b".into()], None, &repo, Err("x")).is_err());
        assert!(
            access(
                None,
                vec!["a/x".into(), "b/y".into()],
                None,
                &repo,
                Err("x")
            )
            .is_err()
        );
        assert!(access(None, vec!["a/x".into()], Some("b".into()), &repo, Err("x")).is_err());
    }

    #[test]
    fn expiry_forms() {
        let now = "2026-11-18T00:00:00Z".parse().unwrap();
        assert_eq!(expiry(None, None, false, now).unwrap(), (None, false));
        assert_eq!(expiry(None, None, true, now).unwrap(), (None, true));
        let (at, never) = expiry(Some(7), None, false, now).unwrap();
        assert_eq!(
            (at.unwrap().to_rfc3339(), never),
            ("2026-11-25T00:00:00+00:00".into(), false)
        );
        assert!(
            expiry(None, Some("2027-01-31"), false, now)
                .unwrap()
                .0
                .is_some()
        );
        assert!(expiry(None, Some("2026-01-31"), false, now).is_err());
        assert!(expiry(None, Some("soon"), false, now).is_err());
        assert!(expiry(Some(0), None, false, now).is_err());
        assert!(expiry(Some(i64::MAX), None, false, now).is_err());
        assert!(expiry(Some(1 << 40), None, false, now).is_err());
    }

    #[test]
    fn owner_kind_is_checked() {
        let org = [p("org_teams:write").unwrap()];
        let both = [
            p("org_teams:write").unwrap(),
            p("account_locks:read").unwrap(),
        ];
        assert!(check_owner_kind(None, &org).is_err());
        assert!(check_owner_kind(Some("acme"), &org).is_ok());
        assert!(check_owner_kind(Some("acme"), &both).is_err());
    }
}
