//! The tags of a repository that `pyn convert` moves: what the other home can hold of each, and which stay behind.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, anyhow, bail};
use pyn_gitwork::Repo;
use pyn_object::{Kind, ObjectId, Tag};
use pyn_proto as api;

use super::refwrite::TAGS;
use super::tags::check_name;
use super::to_pyn::{converted, status_of, unnameable};
use super::verify_sig::split_tag;
use crate::client::Api;
use crate::commit_format::IdFormat;
use crate::local_commit::signature_of;
use crate::local_store::parse_id;
use crate::transport::Method;

/// A tag as a server holds it.
struct Moving {
    name: String,
    commit: ObjectId,
    /// The message of an annotated tag.
    message: Option<String>,
}

/// The tags that stay behind, each with the reason.
#[derive(Default)]
pub(super) struct Left(Vec<(String, String)>);

impl Left {
    pub fn add(&mut self, name: &str, why: String) {
        self.0.push((name.to_string(), why));
    }

    /// `heading` and a line for each tag; nothing when there is none.
    pub fn list(&self, heading: &str) -> Option<String> {
        let lines: String = self
            .0
            .iter()
            .map(|(name, why)| format!("\n  {name}: {why}"))
            .collect();
        (!lines.is_empty()).then(|| format!("{heading}{lines}"))
    }
}

/// The tags of a git repository that moves to a server.
#[derive(Default)]
pub(super) struct Tags {
    moving: Vec<Moving>,
    signed: usize,
    pub left: Left,
}

/// The annotated tag of a server tag with a message, the same object wherever it is built. The server keeps no
/// tagger: who made the tag and when stand for it, in UTC.
pub(crate) fn tag_object(tag: &api::Tag, commit: ObjectId, message: &str) -> Tag {
    let mut tagger = signature_of(&tag.created_by, None, tag.created_at.timestamp());
    tagger.offset_minutes = 0;
    Tag {
        object: commit,
        kind: Kind::Commit,
        name: tag.name.clone().into_bytes(),
        tagger: Some(tagger),
        message: format!("{}\n", message.trim_end_matches('\n')).into_bytes(),
    }
}

/// The commit a tag leads to, the message of an annotated one without its signature, and whether it has a signature.
pub(crate) fn read(repo: &Repo, id: ObjectId) -> Result<(ObjectId, Option<String>, bool)> {
    let (mut at, mut message, mut signed) = (id, None, false);
    loop {
        let object = repo.objects().read(&at)?;
        match object.kind {
            Kind::Commit => return Ok((at, message, signed)),
            Kind::Tag => {}
            other => bail!("it is on a {}, not on a commit", other.name()),
        }
        let split = split_tag(&object.data);
        let body = split.as_ref().map_or(&object.data, |s| &s.payload);
        let tag = Tag::parse_lenient(repo.algorithm(), body)?.object;
        // of a tag on a tag, the one that has the name counts
        if message.is_none() {
            signed = split.is_some();
            let text = String::from_utf8(tag.message)
                .ok()
                .filter(|t| !t.contains('\0'))
                .context("its message is not UTF-8 text")?;
            message = Some(text.strip_suffix('\n').unwrap_or(&text).to_string());
        }
        at = tag.object;
    }
}

impl Tags {
    /// Reads every tag of `repo`; `moves` says whether a commit is part of the history that moves.
    pub fn read(repo: &Repo, moves: impl Fn(&ObjectId) -> bool) -> Result<Self> {
        let (refs, ids) = (repo.refs(), IdFormat::Git(repo.abbreviations(None)?));
        let mut tags = Self::default();
        let short = |full: &str| full.strip_prefix(TAGS).unwrap_or(full).to_string();
        let refused = || anyhow!("the server takes no tag of this name");
        for full in refs.unlisted(TAGS)? {
            tags.left.add(&short(&full), refused().to_string());
        }
        for (full, id) in refs.list(TAGS)? {
            let name = short(&full);
            let found = if unnameable(&name) {
                Err(refused())
            } else {
                read(repo, id)
            };
            match found {
                Ok((commit, message, signed)) if moves(&commit) => {
                    tags.signed += usize::from(signed);
                    tags.moving.push(Moving {
                        name,
                        commit,
                        message,
                    });
                }
                Ok((commit, ..)) => tags.left.add(
                    &name,
                    format!(
                        "it is on commit {}, which is on no branch that moves",
                        ids.short(&commit)
                    ),
                ),
                Err(e) => tags.left.add(&name, format!("{e:#}")),
            }
        }
        Ok(tags)
    }

    pub fn len(&self) -> usize {
        self.moving.len()
    }

    /// What the server cannot keep, for the confirmation.
    pub fn describe(&self) -> String {
        let mut text = String::new();
        let annotated = self.moving.iter().filter(|t| t.message.is_some()).count();
        if annotated > 0 {
            text.push_str(&format!(
                "\nAnnotated tags ({annotated} here) keep their message. Who made them and when stays in `.git` only"
            ));
            if self.signed > 0 {
                text.push_str(&format!(", and so do the signatures ({})", self.signed));
            }
            text.push_str("; the server names you and the time of the move.");
        }
        if let Some(left) = self.left.list("\nThese tags stay in `.git` only:") {
            text.push_str(&left);
        }
        text
    }

    /// Makes the tags on the server, each at the new id of its commit. One that the server refuses stays behind, since the
    /// history is there by now.
    pub fn send(
        &mut self,
        api: &Api,
        commits: &HashMap<ObjectId, ObjectId>,
        mut done: impl FnMut(),
    ) -> Result<()> {
        for tag in std::mem::take(&mut self.moving) {
            let body = api::CreateTagRequest {
                name: tag.name.clone(),
                target: Some(converted(commits, &tag.commit)?.to_hex()),
                message: tag.message.clone(),
                force: false,
            };
            let call = api.request(Method::POST, &api.repo_route("/tags")?);
            match api.send(call.json(&body)) {
                Ok(_) => self.moving.push(tag),
                // any answer is about this tag; with none, no later one would arrive
                Err(e) if status_of(&e).is_some() => self
                    .left
                    .add(&tag.name, format!("the server refused it ({e:#})")),
                Err(e) => return Err(e.context(format!("making the tag '{}' failed", tag.name))),
            }
            done();
        }
        Ok(())
    }
}

/// The server's tags as refs of `target`, whose branches hold the commits `held`, and those left out. A name that the
/// workspace's `own` tags have stays theirs.
pub(super) fn from_server(
    api: &Api,
    target: &Repo,
    held: &HashSet<ObjectId>,
    own: &[(String, ObjectId)],
) -> Result<(Vec<(String, ObjectId)>, Left)> {
    let tags: Vec<api::Tag> = match api.send(api.get(&api.repo_route("/tags")?)) {
        Ok(reply) => reply.json()?,
        // a server from before it had tags
        Err(e) if status_of(&e) == Some(404) => Vec::new(),
        Err(e) => return Err(e.context("the server's tags could not be read")),
    };
    let (mut refs, mut left) = (Vec::new(), Left::default());
    for tag in tags {
        let (full, commit) = (check_name(&tag.name)?, parse_id(&tag.commit)?);
        let inside = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|r| r.starts_with('/'));
        let taken = own
            .iter()
            .find(|(name, _)| *name == full || inside(name, &full) || inside(&full, name));
        if let Some((name, id)) = taken {
            if *name != full || read(target, *id)?.0 != commit {
                let name = name.strip_prefix(TAGS).unwrap_or(name);
                left.add(
                    &tag.name,
                    format!("this workspace has its own tag '{name}'"),
                );
            }
            continue;
        }
        if !held.contains(&commit) {
            let at = IdFormat::Server.short(&commit);
            left.add(
                &tag.name,
                format!("it is on commit {at}, which is on no branch"),
            );
            continue;
        }
        let id = match &tag.message {
            None => commit,
            Some(text) => {
                let body = tag_object(&tag, commit, text).encode(target.algorithm())?;
                target.objects().write(Kind::Tag, &body)?
            }
        };
        refs.push((full, id));
    }
    Ok((refs, left))
}
