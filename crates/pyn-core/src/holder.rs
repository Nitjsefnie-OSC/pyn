//! Who holds a lock, and the one place that says what a caller may do with it and what they may know about it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::access::TokenId;
use crate::error::PynError;
use crate::types::{Lock, UserId};

/// An agent token as a lock holder. The name is private to the account it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub id: TokenId,
    pub name: String,
}

/// Who holds a lock: an account, or one agent token of it. The parts are private, so a lock is compared whole.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Holder {
    account: UserId,
    agent: Option<Agent>,
    /// When the agent token ends, as far as the store knows; no lease of it lasts longer.
    #[serde(skip)]
    until: Option<DateTime<Utc>>,
}

impl PartialEq for Holder {
    fn eq(&self, other: &Self) -> bool {
        self.account == other.account && self.agent_id() == other.agent_id()
    }
}

impl Eq for Holder {}

impl Holder {
    /// The account itself: a session, a sign-in token or an ordinary token.
    pub fn person(account: UserId) -> Self {
        Self {
            account,
            agent: None,
            until: None,
        }
    }

    pub fn agent(account: UserId, agent: Agent) -> Self {
        Self {
            account,
            agent: Some(agent),
            until: None,
        }
    }

    /// The same holder, its agent token ending at `until`.
    pub fn ending(mut self, until: Option<DateTime<Utc>>) -> Self {
        self.until = until;
        self
    }

    /// When the agent token holding ends; none for a person or a token that does not.
    pub fn until(&self) -> Option<DateTime<Utc>> {
        self.until
    }

    /// The account to name to anyone; whether it is the holder is `Claimant::holds`.
    pub fn account(&self) -> &UserId {
        &self.account
    }

    pub fn agent_id(&self) -> Option<&TokenId> {
        self.agent.as_ref().map(|a| &a.id)
    }

    pub fn agent_name(&self) -> Option<&str> {
        self.agent.as_ref().map(|a| a.name.as_str())
    }

    /// Whether `lock` belongs in this holder's own list: a person's has their agents' locks too, an agent's only its own.
    pub fn lists(&self, lock: &Lock) -> bool {
        self == &lock.holder || (self.agent.is_none() && self.account == lock.holder.account)
    }

    pub(crate) fn rename(&mut self, old: &UserId, new: &UserId) {
        if &self.account == old {
            self.account = new.clone();
        }
    }
}

/// The agent token behind a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCaller {
    pub agent: Agent,
    /// When the token expires; no lease it takes lasts longer.
    pub until: Option<DateTime<Utc>>,
    /// The organization that turned agent tokens off: the caller holds what anyone holds, and a refused permission
    /// answers `AgentTokensBlocked`.
    pub blocked_by: Option<UserId>,
}

impl AgentCaller {
    pub fn view(&self) -> AgentView<'_> {
        AgentView {
            id: &self.agent.id,
            name: &self.agent.name,
            until: self.until,
        }
    }
}

/// A borrowed `AgentCaller`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentView<'a> {
    pub id: &'a TokenId,
    pub name: &'a str,
    pub until: Option<DateTime<Utc>>,
}

impl AgentView<'_> {
    pub fn to_caller(self) -> AgentCaller {
        AgentCaller {
            agent: Agent {
                id: self.id.clone(),
                name: self.name.to_string(),
            },
            until: self.until,
            blocked_by: None,
        }
    }
}

/// The credential of a request as the lock rules see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claimant {
    holder: Holder,
    until: Option<DateTime<Utc>>,
    /// An administrator acting as the account, who is not told of its agents.
    veiled: bool,
}

impl From<&UserId> for Claimant {
    fn from(account: &UserId) -> Self {
        Self::new(account, None, false)
    }
}

impl Claimant {
    pub fn new(account: &UserId, agent: Option<AgentView<'_>>, veiled: bool) -> Self {
        Self {
            holder: Holder {
                account: account.clone(),
                agent: agent.map(|a| a.to_caller().agent),
                until: agent.and_then(|a| a.until),
            },
            until: agent.and_then(|a| a.until),
            veiled,
        }
    }

    pub fn holder(&self) -> &Holder {
        &self.holder
    }

    pub fn account(&self) -> &UserId {
        &self.holder.account
    }

    pub fn agent_id(&self) -> Option<&TokenId> {
        self.holder.agent_id()
    }

    /// The end of the credential, past which no lease of it may last; none for a person.
    pub fn until(&self) -> Option<DateTime<Utc>> {
        self.until
    }

    /// Whether this credential holds `lock`: the only answer to that question.
    pub fn holds(&self, lock: &Lock) -> bool {
        match self.veiled {
            true => self.holder.account == lock.holder.account,
            false => self.holder == lock.holder,
        }
    }

    /// Whether the caller is the account with every agent of it ignored.
    pub fn is_veiled(&self) -> bool {
        self.veiled
    }

    /// Whether `lock` is held by an agent of the person asking; an agent commands no other holder, and an account
    /// with its agents ignored commands none: it holds them as it does its own locks.
    pub fn commands(&self, lock: &Lock) -> bool {
        !self.veiled
            && self.holder.agent.is_none()
            && lock.holder.agent.is_some()
            && self.holder.account == lock.holder.account
    }

    /// Whether the credential may release `lock` without the `force_unlock` permission.
    pub fn may_release(&self, lock: &Lock) -> bool {
        self.holds(lock) || self.commands(lock)
    }

    /// The agent behind `lock`, for the account it belongs to; nobody else is told there is one.
    pub fn agent_of<'a>(&self, lock: &'a Lock) -> Option<&'a Agent> {
        lock.holder
            .agent
            .as_ref()
            .filter(|_| !self.veiled && self.holder.account == lock.holder.account)
    }

    /// `holds` as shown to the caller; none for an administrator acting as the account, whom the answer would tell
    /// which of its locks an agent holds.
    pub fn yours(&self, lock: &Lock) -> Option<bool> {
        (!self.veiled).then(|| self.holds(lock))
    }

    /// The refusal of an operation that `lock` stops.
    pub fn refusal(&self, lock: &Lock) -> PynError {
        PynError::LockHeld {
            path: lock.path.clone(),
            owner: lock.holder.account.clone(),
            agent: self.agent_of(lock).cloned(),
            expires_at: lock.expires_at,
        }
    }
}

/// The refusal of a write by an agent token that ended after its request was authenticated.
pub fn agent_ended() -> PynError {
    PynError::Unauthenticated("the agent token has ended".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RepoPath;

    fn agent(id: &str) -> AgentCaller {
        AgentCaller {
            agent: Agent {
                id: TokenId(id.into()),
                name: format!("agent-{id}"),
            },
            until: None,
            blocked_by: None,
        }
    }

    fn lock(who: &Claimant) -> Lock {
        Lock {
            path: RepoPath::new("a.bin").unwrap(),
            holder: who.holder().clone(),
            acquired_at: DateTime::UNIX_EPOCH,
            expires_at: DateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn who_holds_releases_and_sees_a_lock() {
        let (alice, bob) = (UserId::new("alice"), UserId::new("bob"));
        let person = Claimant::new(&alice, None, false);
        let one = Claimant::new(&alice, Some(agent("1").view()), false);
        let two = Claimant::new(&alice, Some(agent("2").view()), false);
        let other = Claimant::new(&bob, None, false);
        let veiled = Claimant::new(&alice, None, true);
        for (who, of, holds, releases, sees) in [
            (&person, &person, true, true, false),
            (&person, &one, false, true, true),
            (&one, &person, false, false, false),
            (&one, &one, true, true, true),
            (&one, &two, false, false, true),
            (&other, &person, false, false, false),
            (&other, &one, false, false, false),
            (&veiled, &one, true, true, false),
            (&veiled, &person, true, true, false),
        ] {
            let l = lock(of);
            assert_eq!(who.holds(&l), holds, "{who:?} {of:?}");
            assert_eq!(who.may_release(&l), releases, "{who:?} {of:?}");
            assert_eq!(who.agent_of(&l).is_some(), sees, "{who:?} {of:?}");
        }
        assert_eq!(veiled.yours(&lock(&person)), veiled.yours(&lock(&one)));
        assert_eq!(
            other.refusal(&lock(&one)).to_string(),
            other.refusal(&lock(&person)).to_string()
        );
        assert!(
            person
                .refusal(&lock(&one))
                .to_string()
                .contains("locked by your agent agent-1 until")
        );
    }

    #[test]
    fn a_renamed_agent_record_is_still_the_same_holder() {
        let alice = UserId::new("alice");
        let mut renamed = agent("1");
        renamed.agent.name = "other".into();
        assert_eq!(
            Claimant::new(&alice, Some(agent("1").view()), false).holder(),
            Claimant::new(&alice, Some(renamed.view()), false).holder()
        );
    }
}
