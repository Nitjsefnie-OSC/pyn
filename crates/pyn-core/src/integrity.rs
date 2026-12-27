//! Hashes of revisions and audit events and their verification; the encoding is in `pyn-hash`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use pyn_hash::{
    AuditFields, REVISION_V1, REVISION_V2, REVISION_V3, REVISION_V4, REVISION_V5, RevisionFields,
    RevisionV2Fields, RevisionV4Fields, audit_hash, audit_version, revision_hash, revision_hash_v2,
    revision_hash_v3, revision_hash_v4, revision_hash_v5,
};
use pyn_object::ObjectId;

use crate::audit::{AuditEvent, AuditScope, NewAuditEvent};
use crate::error::{PynError, Result};
use crate::rules::Mode;
use crate::types::{NewRevision, RepoPath, Revision, RevisionHash, RevisionId, UserId};

fn micros(at: DateTime<Utc>) -> i64 {
    at.timestamp_micros()
}

impl RevisionId {
    /// No number: a version of a shared path, or a pointer marking where a path's numbers end.
    pub const NONE: Self = Self(0);
}

impl NewRevision {
    /// Only a write to an exclusive path or to the policy file makes a revision (decision #2414).
    pub fn numbered(&self) -> bool {
        self.mode == Mode::Exclusive || self.path.as_str() == crate::rules::POLICY_PATH
    }

    /// The version a write to a shared path makes: it has no number or hash, its commit names it.
    pub fn unnumbered(self, commit: ObjectId) -> Revision {
        let mut rev = self.create(RevisionId::NONE, None, None, commit);
        rev.hash = RevisionHash::new("");
        rev
    }

    /// The revision this becomes as revision `id` of its path after `previous`, in `commit`; v4, or v5 for a deletion.
    pub fn create(
        self,
        id: RevisionId,
        previous: Option<RevisionHash>,
        base: Option<RevisionId>,
        commit: ObjectId,
    ) -> Revision {
        let mut rev = Revision {
            id,
            path: self.path,
            content: self.content,
            legacy_content: None,
            author: self.author,
            person: None,
            hash_version: if self.deleted {
                REVISION_V5
            } else {
                REVISION_V4
            },
            legacy_message: None,
            created_at: self.created_at,
            restored_from: self.restored_from,
            mode: Some(self.mode),
            file_mode: self.file_mode,
            deleted: self.deleted,
            changeset: self.changeset,
            commit,
            hash: RevisionHash::new(""),
            previous,
            base,
        };
        rev.hash = rev.expected_hash();
        rev
    }
}

impl Revision {
    pub fn numbered(&self) -> bool {
        self.id != RevisionId::NONE
    }

    /// `text` led by the number, if it has one; for audit entries.
    pub fn labelled(&self, text: impl std::fmt::Display) -> String {
        match self.numbered() {
            true => format!("r{}: {text}", self.id),
            false => text.to_string(),
        }
    }

    /// The time a version 1 to 3 hash covers; later versions take the commit's.
    pub fn own_time(&self) -> Option<DateTime<Utc>> {
        (self.hash_version < REVISION_V4).then_some(self.created_at)
    }

    /// The hash its own fields and `previous` give, by the encoding `hash_version` names; empty when the version
    /// disagrees with the stored fields, so it never equals a stored hash.
    pub fn expected_hash(&self) -> RevisionHash {
        self.checked_hash()
            .unwrap_or_else(|_| RevisionHash::new(""))
    }

    /// Why `hash_version` cannot be used with the stored fields, if so.
    pub fn version_problem(&self) -> Option<String> {
        let what = match (self.hash_version, &self.person, self.deleted) {
            (REVISION_V1 | REVISION_V4, None, false)
            | (REVISION_V2, Some(_), false)
            | (REVISION_V3, Some(_), true)
            | (REVISION_V5, None, true) => return None,
            (REVISION_V1 | REVISION_V4 | REVISION_V5, Some(_), _) => {
                format!("version {} but has a structured author", self.hash_version)
            }
            (REVISION_V2 | REVISION_V3, None, _) => {
                format!("version {} but has no structured author", self.hash_version)
            }
            (REVISION_V1 | REVISION_V2 | REVISION_V4, _, true) => {
                format!("version {} but deletes the path", self.hash_version)
            }
            (REVISION_V3 | REVISION_V5, _, false) => {
                format!("version {} but does not delete the path", self.hash_version)
            }
            (v, _, _) => format!("unknown version {v}"),
        };
        Some(format!("{}@r{} hash is {what}", self.path, self.id))
    }

    fn checked_hash(&self) -> Result<RevisionHash> {
        if let Some(problem) = self.version_problem() {
            return Err(PynError::HistoryCorrupt(problem));
        }
        let previous = self.previous.as_ref().map(RevisionHash::as_str);
        let hash = match &self.person {
            None if self.hash_version >= REVISION_V4 => {
                let fields = RevisionV4Fields {
                    path: self.path.as_str(),
                    file_mode: self.file_mode.as_str(),
                    blob_algorithm: self.content.algorithm().name(),
                    blob_id: &self.content.to_hex(),
                    previous,
                    user: self.author.as_str(),
                    restored_from: self.restored_from.map(|r| r.0),
                    commit_algorithm: self.commit.algorithm().name(),
                    commit_id: &self.commit.to_hex(),
                };
                if self.deleted {
                    revision_hash_v5(&fields)
                } else {
                    revision_hash_v4(&fields)
                }
            }
            Some(person) => {
                let message = self.legacy_message.as_deref().ok_or_else(|| {
                    PynError::HistoryCorrupt(format!(
                        "{}@r{} has no message to verify its hash",
                        self.path, self.id
                    ))
                })?;
                let fields = RevisionV2Fields {
                    path: self.path.as_str(),
                    file_mode: self.file_mode.as_str(),
                    blob_algorithm: self.content.algorithm().name(),
                    blob_id: &self.content.to_hex(),
                    previous,
                    user: self.author.as_str(),
                    author_name: &person.name,
                    author_email: &person.email,
                    created_micros: micros(self.created_at),
                    author_offset_minutes: person.offset_minutes,
                    message,
                    restored_from: self.restored_from.map(|r| r.0),
                    commit_algorithm: self.commit.algorithm().name(),
                    commit_id: &self.commit.to_hex(),
                };
                if self.deleted {
                    revision_hash_v3(&fields)
                } else {
                    revision_hash_v2(&fields)
                }
            }
            None => {
                let content = self
                    .legacy_content
                    .clone()
                    .unwrap_or_else(|| self.content.to_hex());
                revision_hash(&RevisionFields {
                    path: self.path.as_str(),
                    content: &content,
                    previous,
                    author: self.author.as_str(),
                    created_micros: micros(self.created_at),
                    message: self.legacy_message.as_deref().unwrap_or_default(),
                    restored_from: self.restored_from.map(|r| r.0),
                })
            }
        };
        Ok(RevisionHash::new(hash))
    }

    pub fn verify(&self) -> Result<()> {
        if !self.numbered() || self.checked_hash()? == self.hash {
            Ok(())
        } else {
            Err(PynError::HistoryCorrupt(format!(
                "{}@r{} does not match its hash",
                self.path, self.id
            )))
        }
    }
}

/// What is wrong with a stored revision or event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakKind {
    /// The record's fields do not give its hash.
    Hash,
    /// `previous` is not the hash of the record before it, or the first record has one.
    Link,
    /// A commit's tree is not the tree of the repository state it names.
    Tree,
    /// A revision's or audit event's `hash_version` disagrees with its stored fields, or names no known encoding.
    Version,
    /// A revision's base is not an older revision of the same path.
    Base,
    /// A commit's pointer cache differs from the revisions the commit made and the merge adopted.
    Pointer,
}

impl BreakKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hash => "hash_mismatch",
            Self::Link => "broken_link",
            Self::Tree => "tree_mismatch",
            Self::Version => "version_mismatch",
            Self::Base => "base_mismatch",
            Self::Pointer => "pointer_mismatch",
        }
    }
}

/// The hash, version and link breaks of `r`, given `pred`, the revision numbered one below it (none for r1).
pub fn revision_breaks(r: &Revision, pred: Option<&Revision>) -> Vec<BreakKind> {
    let mut breaks = Vec::new();
    if r.version_problem().is_some() {
        breaks.push(BreakKind::Version);
    } else if r.expected_hash() != r.hash {
        breaks.push(BreakKind::Hash);
    }
    let linked = match pred {
        None => r.previous.is_none() && r.id.0 == 1,
        Some(p) => r.previous.as_ref() == Some(&p.hash) && r.id.0 == p.id.0 + 1,
    };
    if !linked {
        breaks.push(BreakKind::Link);
    }
    breaks
}

/// Every break in one path's revisions, oldest first; a missing revision shows as a broken link.
pub fn verify_revisions(revisions: &[Revision]) -> Vec<(RevisionId, BreakKind)> {
    let mut breaks = Vec::new();
    let mut prior: Option<&Revision> = None;
    for r in revisions {
        breaks.extend(revision_breaks(r, prior).into_iter().map(|k| (r.id, k)));
        if let Some(base) = r.base
            && (base >= r.id || !revisions.iter().any(|o| o.id == base))
        {
            breaks.push((r.id, BreakKind::Base));
        }
        prior = Some(r);
    }
    breaks
}

/// Named times as the hash encodes them: microseconds, sorted by name.
fn time_fields(times: &BTreeMap<String, DateTime<Utc>>) -> Vec<(&str, i64)> {
    times
        .iter()
        .map(|(k, t)| (k.as_str(), micros(*t)))
        .collect()
}

impl NewAuditEvent {
    /// The encoding version a store records with this event.
    pub fn hash_version(&self) -> u32 {
        let times = time_fields(&self.times);
        // The scope and previous hash do not take part in choosing the encoding.
        audit_version(&self.fields("", None, &times))
    }

    pub fn hash(&self, scope: &AuditScope, previous: Option<&str>) -> String {
        let times = time_fields(&self.times);
        let key = scope.key();
        let fields = self.fields(&key, previous, &times);
        audit_hash(audit_version(&fields), &fields).unwrap_or_default()
    }

    fn fields<'a>(
        &'a self,
        scope: &'a str,
        previous: Option<&'a str>,
        times: &'a [(&'a str, i64)],
    ) -> AuditFields<'a> {
        AuditFields {
            scope,
            previous,
            created_micros: micros(self.at),
            actor: self.actor.as_str(),
            action: self.action.as_str(),
            path: self.path.as_ref().map(RepoPath::as_str),
            detail: &self.detail,
            acting_admin: self.acting_admin.as_ref().map(UserId::as_str),
            times,
        }
    }
}

impl AuditEvent {
    /// The hash by the stored version, or the one the fields call for when none is stored; empty when unusable.
    pub fn expected_hash(&self, scope: &AuditScope) -> String {
        self.checked_hash(scope).unwrap_or_default()
    }

    /// Why `hash_version` cannot be used with the stored fields, if so.
    pub fn version_problem(&self, scope: &AuditScope) -> Option<String> {
        if self.checked_hash(scope).is_some() {
            return None;
        }
        let version = self.hash_version?;
        Some(format!(
            "audit event {} has hash version {version}, which is unknown or disagrees with its fields",
            self.id
        ))
    }

    fn checked_hash(&self, scope: &AuditScope) -> Option<String> {
        let times = time_fields(&self.times);
        let key = scope.key();
        let fields = AuditFields {
            scope: &key,
            previous: self.previous.as_deref(),
            created_micros: micros(self.at),
            actor: self.actor.as_str(),
            action: self.action.as_str(),
            path: self.path.as_ref().map(RepoPath::as_str),
            detail: &self.detail,
            acting_admin: self.acting_admin.as_ref().map(UserId::as_str),
            times: &times,
        };
        let version = self.hash_version.unwrap_or_else(|| audit_version(&fields));
        audit_hash(version, &fields)
    }

    pub fn verify(&self, scope: &AuditScope) -> Result<()> {
        if let Some(problem) = self.version_problem(scope) {
            return Err(PynError::HistoryCorrupt(problem));
        }
        if self.expected_hash(scope) == self.hash {
            Ok(())
        } else {
            Err(PynError::HistoryCorrupt(format!(
                "audit event {} does not match its hash",
                self.id
            )))
        }
    }
}

/// Every break in one audit log, oldest first.
pub fn verify_audit(scope: &AuditScope, events: &[AuditEvent]) -> Vec<(i64, BreakKind)> {
    verify_audit_run(scope, events, None)
}

/// Every break in `run`, a stretch of one audit log oldest first, whose first event follows `before` (none when the
/// run starts the log).
pub fn verify_audit_run(
    scope: &AuditScope,
    run: &[AuditEvent],
    before: Option<&AuditEvent>,
) -> Vec<(i64, BreakKind)> {
    let mut breaks = Vec::new();
    let mut prior = before;
    for e in run {
        if e.version_problem(scope).is_some() {
            breaks.push((e.id, BreakKind::Version));
        } else if e.expected_hash(scope) != e.hash {
            breaks.push((e.id, BreakKind::Hash));
        }
        let linked = e.previous.as_deref() == prior.map(|p| p.hash.as_str());
        if !linked {
            breaks.push((e.id, BreakKind::Link));
        }
        prior = Some(e);
    }
    breaks
}

/// The events unchanged if each matches its own hash, else the first mismatch as an error.
pub fn check_events(scope: &AuditScope, events: Vec<AuditEvent>) -> Result<Vec<AuditEvent>> {
    events.iter().try_for_each(|e| e.verify(scope))?;
    Ok(events)
}

/// One break found by a verification run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub kind: BreakKind,
    pub path: Option<RepoPath>,
    pub revision: Option<RevisionId>,
    pub event: Option<i64>,
    pub commit: Option<ObjectId>,
}

/// The result of verifying a path, or a repository's revisions and audit log. `audit_events` is `None` when the log was not checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Where to continue when the work of one step ran out; `None` once everything is checked.
    pub next: Option<String>,
    pub paths: u64,
    pub revisions: u64,
    pub commits: u64,
    pub audit_events: Option<u64>,
    pub problems: Vec<Problem>,
}
