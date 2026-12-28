//! What `pyn log` lists. With a local store, HEAD's history decides the commits and their order, as in git; the server
//! adds what only it knows: commits of the upstream HEAD lacks, revision numbers, current names and signature checks.

use std::cmp::Reverse;
use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

use anyhow::Result;
use chrono::DateTime;
use pyn_gitwork::{Log, LogEntry, Pathspec};
use pyn_object::{Commit, ObjectId};
use pyn_proto as api;

use crate::backend::Backend;
use crate::commit_format::{shown_name, signed_mark, subject_and_body};
use crate::local_branches::DETACHED;
use crate::local_store::{LocalStore, parse_id};
use crate::local_tags;
use crate::local_view::{api_commit, changed_paths};
use crate::log_filter::{CommitFilter, reads_store};
use crate::log_offline;
use crate::paging::Pager;
use crate::policy::POLICY_PATH;
use crate::pyn_server;
use crate::snapshot::short;
use crate::time;

/// Most commits asked of the server at once.
const PAGE: usize = 200;
/// Fewest commits asked of the server after the first page.
const SMALL_PAGE: usize = 50;

/// Which changed paths the revisions view lists.
pub enum LogScope<'a> {
    Path(&'a str),
    Repo(Option<&'a str>),
}

/// A listed commit. `stored` marks one read from the store alone, without what the server knows of it.
pub struct Listed {
    pub commit: api::Commit,
    pub published: bool,
    pub stored: bool,
    /// False for an upstream commit that HEAD's history lacks.
    pub in_head: bool,
}

/// One changed path of a commit read from the store.
pub struct LocalRevision {
    pub commit: api::Commit,
    pub path: String,
    pub deleted: bool,
    pub published: bool,
}

/// A row of the revisions view. A server revision carries its commit's whole message and time.
pub enum Row {
    Local(Box<LocalRevision>),
    /// With whether HEAD's history has its commit.
    Server(Box<api::Revision>, bool),
}

pub(crate) fn is_under(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder.trim_end_matches('/'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether the commit passes the filters on its author, dates and message.
fn keeps(narrow: &CommitFilter, commit: &Commit) -> Result<bool> {
    let has = |text: &[u8], part: &Option<String>| {
        part.as_ref().is_none_or(|p| {
            let text = String::from_utf8_lossy(text).to_lowercase();
            text.contains(&p.to_lowercase())
        })
    };
    let date = |text: &Option<String>| -> Result<Option<i64>> {
        let at = text.as_deref().map(DateTime::parse_from_rfc3339);
        Ok(at.transpose()?.map(|t| t.timestamp()))
    };
    let who = &commit.author;
    Ok(
        (has(&who.name, &narrow.author) || has(&who.email, &narrow.author))
            && has(&commit.message, &narrow.grep)
            && date(&narrow.since)?.is_none_or(|t| who.time >= t)
            && date(&narrow.until)?.is_none_or(|t| who.time <= t),
    )
}

/// The paths of `commit` that differ from its `parent`th parent, or all of them for a root.
fn changes(
    store: &LocalStore,
    commit: &Commit,
    parent: usize,
    spec: &Pathspec,
) -> Result<Vec<pyn_gitwork::Change>> {
    let old = store.tree_of(commit.parents.get(parent).copied())?;
    Ok(store
        .repo()
        .diff_trees(old.as_ref(), Some(&commit.tree), spec)?)
}

/// Whether a published commit may hold a revision of a path whose content it does not change: the server records one
/// for a path that became exclusive, in the policy's commit or in one of its own with an unchanged tree.
fn may_convert(store: &LocalStore, commit: &Commit) -> Result<bool> {
    let before = store.tree_of(commit.parents.first().copied())?;
    Ok(before == Some(commit.tree)
        || !changes(store, commit, 0, &Pathspec::new([POLICY_PATH]))?.is_empty())
}

/// The changed paths that make a commit listed.
enum Scope<'a> {
    Any,
    Path(Pathspec),
    Glob(&'a str, globset::GlobMatcher),
}

impl Scope<'_> {
    /// Whether `commit` changed a path of the scope against its `parent`th parent.
    fn changed(&self, store: &LocalStore, commit: &Commit, parent: usize) -> Result<bool> {
        Ok(match self {
            Self::Any => true,
            Self::Path(spec) => !changes(store, commit, parent, spec)?.is_empty(),
            Self::Glob(_, glob) => changes(store, commit, parent, &Pathspec::default())?
                .iter()
                .any(|d| glob.is_match(&*String::from_utf8_lossy(&d.path))),
        })
    }

    /// Whether a commit only the store describes changed the scope: a merge, against every parent.
    fn touched(&self, store: &LocalStore, commit: &Commit) -> Result<bool> {
        for parent in 0..commit.parents.len().max(1) {
            if !self.changed(store, commit, parent)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The published commits of a walk. The remote-tracking branches' whole history is read only for a commit that none of
/// those already seen leads to.
struct Published {
    tips: HashSet<ObjectId>,
    below: HashSet<ObjectId>,
    all: Option<HashSet<ObjectId>>,
}

impl Published {
    fn new(tips: impl IntoIterator<Item = ObjectId>) -> Self {
        Self {
            tips: tips.into_iter().collect(),
            below: HashSet::new(),
            all: None,
        }
    }

    /// Whether the server has `entry`, the next commit of the walk.
    fn holds(&mut self, store: &LocalStore, entry: &LogEntry) -> Result<bool> {
        let known = self.below.remove(&entry.id) || self.tips.contains(&entry.id);
        let held = known
            || !self.tips.is_empty() && {
                let all = match self.all.take() {
                    Some(all) => all,
                    None => store.on_server()?,
                };
                self.all.insert(all).contains(&entry.id)
            };
        if held {
            self.below.extend(&entry.commit.parents);
        }
        Ok(held)
    }
}

/// What a page of the server's listing from `from` says of the commits it does not name: those it lists after `last`
/// are still unknown, the ones before it have nothing to list.
struct Answer {
    from: ObjectId,
    last: ObjectId,
    /// The walk has only ancestors of `from` left.
    covers_rest: bool,
    /// Where the listing goes on.
    cursor: String,
    before: Option<HashSet<ObjectId>>,
}

/// A listing of the server to go on with: the commit it is from, then the last one read and its cursor.
struct Listing {
    from: ObjectId,
    after: Option<(ObjectId, String)>,
    /// It covers all that is left to walk.
    covers_rest: bool,
}

/// HEAD's history read from the store, with the server asked about the commits it holds.
struct Walk<'a> {
    backend: &'a dyn Backend,
    store: &'a LocalStore,
    narrow: &'a CommitFilter,
    scope: &'a Scope<'a>,
    log: Log<'a>,
    /// The commits `log` gave.
    given: HashSet<ObjectId>,
    head: Option<ObjectId>,
    /// No server is asked: the repository has none, it cannot be reached, or HEAD is detached.
    alone: bool,
    published: Published,
    /// The upstream's own commits are still to be read, when the walk meets the first commit the server holds.
    ahead_due: bool,
    /// Commits of the upstream HEAD lacks.
    ahead: VecDeque<api::Commit>,
    /// The listing that gives more of them.
    ahead_rest: Option<(CommitFilter, Pager)>,
    /// HEAD's whole history, once it was needed.
    ours: Option<HashSet<ObjectId>>,
    /// A commit the walk gave, to be listed after `ahead`.
    held: Option<(LogEntry, bool)>,
    described: HashMap<ObjectId, api::Commit>,
    answers: Vec<Answer>,
    /// Each commit's corrected time and parents, read once an answer's order is needed.
    times: Times,
    /// Commits to come that a complete answer covers.
    settled: HashSet<ObjectId>,
    /// Commits of the server that the walk has been at, or never gives.
    walked: HashSet<ObjectId>,
    /// The listing to ask first for a commit not described yet.
    rest: Option<Listing>,
    asked: bool,
    /// The server's listing from a commit that gives all that is left, so that the walk need not go on.
    tail: Option<(ObjectId, Pager)>,
    /// What was read of `tail`.
    coming: VecDeque<api::Commit>,
    /// `tail` was read to its end.
    over: bool,
}

impl<'a> Walk<'a> {
    fn new(
        backend: &'a dyn Backend,
        store: &'a LocalStore,
        branch: &str,
        (narrow, scope): (&'a CommitFilter, &'a Scope<'a>),
        alone: bool,
    ) -> Result<Self> {
        let resolve = |text: &Option<String>| -> Result<Option<ObjectId>> {
            Ok(match text {
                Some(text) => Some(store.repo().resolve(text)?),
                None => None,
            })
        };
        let head = match resolve(&narrow.from)? {
            None => store.tip(branch)?,
            from => from,
        };
        let excluded = resolve(&narrow.to)?;
        let hidden = store.ancestors(excluded)?;
        let spec = match &narrow.path {
            Some(path) if alone => Pathspec::new([path.as_str()]),
            _ => Pathspec::default(),
        };
        let mut log = store.repo().log_hiding(head.as_slice(), hidden, spec)?;
        log.excluding(excluded);
        let tips = match store.standalone() {
            true => Vec::new(),
            false => store.remote_heads()?.into_iter().map(|h| h.1).collect(),
        };
        Ok(Self {
            backend,
            store,
            narrow,
            scope,
            log,
            given: HashSet::new(),
            head,
            alone,
            published: Published::new(tips),
            // A named start lists its own history only.
            ahead_due: !alone && narrow.from.is_none() && store.upstream(branch)?.is_some(),
            ahead: VecDeque::new(),
            ahead_rest: None,
            ours: None,
            held: None,
            described: HashMap::new(),
            answers: Vec::new(),
            times: Times::new(),
            settled: HashSet::new(),
            walked: HashSet::new(),
            rest: None,
            asked: false,
            tail: None,
            coming: VecDeque::new(),
            over: false,
        })
    }

    /// The next commit to list, when `need` more are wanted.
    fn next(&mut self, need: usize) -> Result<Option<Listed>> {
        loop {
            if let Some(commit) = self.ahead.pop_front() {
                return Ok(Some(Listed {
                    commit,
                    published: true,
                    stored: false,
                    in_head: false,
                }));
            }
            if let Some((filter, pager)) = self.ahead_rest.take() {
                self.read_more_ahead(filter, pager, need)?;
                continue;
            }
            if let Some(commit) = self.coming.pop_front() {
                let id = parse_id(&commit.id)?;
                if self.given.contains(&id) {
                    continue;
                }
                if !matches!(self.scope, Scope::Any) {
                    let stored = self.store.repo().commit(&id)?;
                    if !self.may_list(&stored)? {
                        continue;
                    }
                }
                return Ok(Some(Listed {
                    commit,
                    published: true,
                    stored: false,
                    in_head: true,
                }));
            }
            if let Some((from, mut pager)) = self.tail.take() {
                let page = self.page_from(from, pager.cursor(), need)?;
                match pager.advance(page.commits.len(), page.next_before)? {
                    true => self.tail = Some((from, pager)),
                    false => self.over = true,
                }
                self.coming.extend(page.commits);
                continue;
            }
            let (entry, published) = match self.held.take() {
                Some(held) => held,
                None => {
                    let found = match self.over || self.finished() {
                        true => None,
                        false => self.log.next_entry()?,
                    };
                    let Some(entry) = found else {
                        if std::mem::take(&mut self.ahead_due) {
                            self.read_ahead(None, need)?;
                            continue;
                        }
                        return Ok(None);
                    };
                    let published = self.published.holds(self.store, &entry)?;
                    self.given.insert(entry.id);
                    (entry, published)
                }
            };
            if published && std::mem::take(&mut self.ahead_due) {
                self.read_ahead(Some(entry.id), need)?;
                self.held = Some((entry, published));
                continue;
            }
            let stored = self.alone || !published;
            if !stored && self.starts_tail(&entry) {
                self.given.remove(&entry.id);
                self.tail = Some((entry.id, Pager::new("commit")));
                continue;
            }
            let commit = if !stored {
                self.server_commit(&entry, need)?
            } else if keeps(self.narrow, &entry.commit)?
                && self.scope.touched(self.store, &entry.commit)?
            {
                Some(api_commit(self.store, &entry.id)?)
            } else {
                None
            };
            if let Some(commit) = commit {
                return Ok(Some(Listed {
                    commit,
                    published,
                    stored,
                    in_head: true,
                }));
            }
        }
    }

    /// Whether the server's listing from `entry` is all that is left, in the same order, next to commits already given
    /// when their times are out of order; revisions have another order.
    fn starts_tail(&self, entry: &LogEntry) -> bool {
        !matches!(self.scope, Scope::Glob(..))
            && !self.described.contains_key(&entry.id)
            && !self.settled.contains(&entry.id)
            && self.leads_to_the_rest(entry)
    }

    /// A page of the filtered commits reachable from `from`, after the cursor `before`.
    fn page_from(
        &mut self,
        from: ObjectId,
        before: Option<&str>,
        need: usize,
    ) -> Result<api::CommitPage> {
        let filter = CommitFilter {
            from: Some(from.to_hex()),
            ..self.narrow.clone()
        };
        let most = self.page_size(need).min(PAGE);
        self.backend.commit_page_filtered(before, most, &filter)
    }

    /// How many to ask for: what is wanted at first, then not too few, as the server may list some that are left out.
    fn page_size(&mut self, need: usize) -> usize {
        match std::mem::replace(&mut self.asked, true) {
            true => need.max(SMALL_PAGE),
            false => need,
        }
    }

    /// Whether complete answers cover every commit left and all that they name was listed.
    fn finished(&self) -> bool {
        !self.settled.is_empty()
            && self.described.is_empty()
            && self.log.pending().all(|id| self.settled.contains(id))
    }

    /// What the server lists of a commit it holds, `None` if the filters leave it out.
    fn server_commit(&mut self, entry: &LogEntry, need: usize) -> Result<Option<api::Commit>> {
        let id = entry.id;
        if self.walked.is_empty() {
            let alone = self.leads_to_the_rest(entry);
            let from_here = || Listing {
                from: id,
                after: None,
                covers_rest: true,
            };
            let known = self.rest.take().filter(|r| alone || !r.covers_rest);
            self.rest = known.or_else(|| alone.then(from_here));
        }
        self.walked.insert(id);
        let settled = self.settled.remove(&id);
        if settled {
            self.settled.extend(&entry.commit.parents);
        }
        let narrowed = !matches!(self.scope, Scope::Any);
        if !self.described.contains_key(&id) {
            if !keeps(self.narrow, &entry.commit)?
                || (narrowed
                    && (settled
                        || self.passed_on_the_way(entry)
                        || !self.may_list(&entry.commit)?
                        || self.passed(&id)?))
            {
                return Ok(None);
            }
            if let Some(rest) = self.rest.take() {
                let covers = rest.covers_rest;
                let whole = self.ask(rest, need, entry)?;
                let passed =
                    (covers && whole) || self.passed_on_the_way(entry) || self.passed(&id)?;
                if !self.described.contains_key(&id) && narrowed && passed {
                    return Ok(None);
                }
            }
            if !self.described.contains_key(&id) {
                let from_here = Listing {
                    from: id,
                    after: None,
                    covers_rest: self.leads_to_the_rest(entry),
                };
                self.ask(from_here, need, entry)?;
            }
        }
        let last = self.answers.iter().position(|a| a.last == id);
        if matches!(self.scope, Scope::Glob(..))
            && self.described.contains_key(&id)
            && let Some(n) = last
        {
            // The page may have ended within this commit's revisions.
            let answer = self.answers.remove(n);
            let rest = Listing {
                from: answer.from,
                after: Some((id, answer.cursor)),
                covers_rest: answer.covers_rest,
            };
            self.ask(rest, need, entry)?;
        }
        Ok(match self.described.remove(&id) {
            None if !narrowed => Some(self.backend.commit(&id.to_hex())?),
            // A merge may hold a revision of a path that it leaves as its first parent has it, which git does not list.
            Some(_) if narrowed && !self.may_list(&entry.commit)? => None,
            found => found,
        })
    }

    /// Whether a published commit may be listed for the scope: it changed it, or can hold a conversion in it.
    fn may_list(&self, commit: &Commit) -> Result<bool> {
        Ok(self.scope.changed(self.store, commit, 0)? || may_convert(self.store, commit)?)
    }

    /// Whether nothing but ancestors of `entry` is left to walk.
    fn leads_to_the_rest(&self, entry: &LogEntry) -> bool {
        let parents = &entry.commit.parents;
        self.log.pending().all(|id| parents.contains(id))
    }

    /// Whether an answer is known to list `entry` before its last commit, from where the walk is.
    fn passed_on_the_way(&self, entry: &LogEntry) -> bool {
        let to_come = |a: &Answer| a.covers_rest && !self.walked.contains(&a.last);
        self.leads_to_the_rest(entry) && self.answers.iter().any(to_come)
    }

    /// Whether an answer lists `id` before its last commit, found by walking from its first one.
    fn passed(&mut self, id: &ObjectId) -> Result<bool> {
        let by_ancestry = matches!(self.scope, Scope::Glob(..));
        for a in &mut self.answers {
            let before = match a.before.take() {
                Some(known) => known,
                None if by_ancestry => walked_before(self.store, a.from, a.last)?,
                None => listed_before(self.store, &mut self.times, a.from, a.last)?,
            };
            if a.before.insert(before).contains(id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Asks for the next page of `listing`; `entry` is where the walk is. Gives whether the listing ends there.
    fn ask(&mut self, listing: Listing, need: usize, entry: &LogEntry) -> Result<bool> {
        self.answers.retain(|a| a.from != listing.from);
        let (last, cursor) = if let Scope::Glob(filter, _) = self.scope {
            let most = self.page_size(need).saturating_add(1).min(PAGE);
            self.ask_revisions(filter, &listing, most, entry)?
        } else {
            let before = listing.after.as_ref().map(|a| a.1.as_str());
            let page = self.page_from(listing.from, before, need)?;
            let mut last = None;
            for c in page.commits {
                let id = parse_id(&c.id)?;
                last = Some(id);
                if id == entry.id || !self.walked.contains(&id) {
                    self.described.insert(id, c);
                }
            }
            (last, page.next_before)
        };
        let Listing {
            from, covers_rest, ..
        } = listing;
        let Some((last, cursor)) = last.zip(cursor) else {
            if covers_rest {
                self.settled.extend(self.log.pending());
            } else if from == entry.id {
                self.settled.extend(&entry.commit.parents);
            }
            return Ok(true);
        };
        if covers_rest || !self.rest.as_ref().is_some_and(|r| r.covers_rest) {
            self.rest = Some(Listing {
                from,
                after: Some((last, cursor.clone())),
                covers_rest,
            });
        }
        self.answers.push(Answer {
            from,
            last,
            covers_rest,
            cursor,
            before: None,
        });
        Ok(false)
    }

    /// Reads revisions until a page names a commit, other than the one it goes on after. Gives the last one named, and
    /// the cursor after it if there is more.
    fn ask_revisions(
        &mut self,
        filter: &str,
        listing: &Listing,
        most: usize,
        entry: &LogEntry,
    ) -> Result<(Option<ObjectId>, Option<String>)> {
        let api = self.backend.pyn_server("log")?;
        let from = listing.from.to_hex();
        let after = listing.after.as_ref();
        let (within, cursor) = after.map(|a| (a.0, a.1.as_str())).unzip();
        let mut pager = Pager::scan("history");
        let mut last = None;
        loop {
            let before = pager.cursor().or(cursor);
            let page = pyn_server::repo_history_page(api, Some(filter), most, before, Some(&from))?;
            let more = pager.advance(page.revisions.len(), page.next_cursor)?;
            for r in page.revisions {
                let id = parse_id(&r.commit)?;
                last = Some(id);
                if id != entry.id && self.walked.contains(&id) {
                    continue;
                }
                let commit = match self.described.entry(id) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(new) => new.insert(api_commit(self.store, &id)?),
                };
                let mut known = commit.revisions.iter();
                if !known.any(|k| k.path == r.path && k.id == r.id) {
                    commit.revisions.push(r);
                }
            }
            if !more || (last.is_some() && last != within) {
                return Ok((last, pager.cursor().map(str::to_string)));
            }
        }
    }

    /// Whether HEAD's history has the commit.
    fn is_ours(&mut self, id: &ObjectId) -> Result<bool> {
        let known = match self.ours.take() {
            Some(known) => known,
            None => self.store.ancestors(self.head)?,
        };
        Ok(self.ours.insert(known).contains(id))
    }

    /// Finds the commits the upstream has and HEAD lacks. `newest` is the first commit of HEAD's history that the server
    /// holds, where the walk is.
    fn read_ahead(&mut self, newest: Option<ObjectId>, need: usize) -> Result<()> {
        let mut filter = self.narrow.clone();
        if matches!(self.scope, Scope::Any) && filter == CommitFilter::default() {
            let most = self.page_size(need).min(PAGE);
            let page = self.backend.commit_page_filtered(None, most, &filter)?;
            let ids = page.commits.iter().map(|c| parse_id(&c.id));
            let ids = ids.collect::<Result<Vec<_>>>()?;
            let (Some(tip), Some(last)) = (ids.first(), ids.last()) else {
                return Ok(());
            };
            self.rest = page.next_before.map(|cursor| Listing {
                from: *tip,
                after: Some((*last, cursor)),
                covers_rest: false,
            });
            // From `below` on, the page has only `newest` and its ancestors.
            let below = commits_above(&page.commits, newest);
            let complete = below.is_some() || self.is_ours(tip)?;
            for (n, (id, c)) in ids.into_iter().zip(page.commits).enumerate() {
                if below.is_some_and(|below| n >= below) || self.is_ours(&id)? {
                    self.described.insert(id, c);
                } else if complete {
                    self.ahead.push_back(c);
                }
            }
            if complete {
                return Ok(());
            }
        }
        filter.to = newest.map(|id| id.to_hex());
        self.ahead_rest = Some((filter, Pager::new("commit")));
        Ok(())
    }

    /// Reads the next page of the upstream's commits that HEAD lacks.
    fn read_more_ahead(
        &mut self,
        filter: CommitFilter,
        mut pager: Pager,
        need: usize,
    ) -> Result<()> {
        let is_glob = matches!(self.scope, Scope::Glob(..));
        let first = pager.cursor().is_none();
        let most = match (is_glob, first) {
            (true, _) => PAGE,
            (_, true) => need.min(PAGE),
            _ => need.clamp(SMALL_PAGE, PAGE),
        };
        let page = self
            .backend
            .commit_page_filtered(pager.cursor(), most, &filter)?;
        let more = pager.advance(page.commits.len(), page.next_before)?;
        if is_glob
            && first
            && more
            && let Some(tip) = page.commits.first()
            && let tip = parse_id(&tip.id)?
            && self.store.has(&tip)?
        {
            return self.read_fetched_ahead(tip, need);
        }
        for c in page.commits {
            if !self.is_ours(&parse_id(&c.id)?)? {
                self.ahead.push_back(c);
            }
        }
        if more {
            self.ahead_rest = Some((filter, pager));
        }
        Ok(())
    }

    /// [`Self::read_ahead`] for a glob, when the store has all the upstream's commits, down from `tip`.
    fn read_fetched_ahead(&mut self, tip: ObjectId, need: usize) -> Result<()> {
        let ours = self.store.ancestors(self.head)?;
        let mut walk = Walk {
            log: self
                .store
                .repo()
                .log_hiding(&[tip], ours.clone(), Pathspec::default())?,
            given: HashSet::new(),
            published: Published::new([tip]),
            ahead_due: false,
            ahead: VecDeque::new(),
            ahead_rest: None,
            ours: None,
            held: None,
            described: HashMap::new(),
            answers: Vec::new(),
            times: Times::new(),
            settled: HashSet::new(),
            walked: ours,
            rest: Some(Listing {
                from: tip,
                after: None,
                covers_rest: true,
            }),
            asked: false,
            tail: None,
            coming: VecDeque::new(),
            over: false,
            ..*self
        };
        let mut found = 0;
        while found < need
            && let Some(listed) = walk.next(need - found)?
        {
            found += listed.commit.revisions.len();
            self.ahead.push_back(listed.commit);
        }
        Ok(())
    }
}

/// How many commits of `page`, the start of a whole listing, come before only `base` and its ancestors are left. Some of
/// them may be ancestors of `base` too, as the order follows the commits' times.
fn commits_above(page: &[api::Commit], base: Option<ObjectId>) -> Option<usize> {
    let base = base?.to_hex();
    let mut open: HashSet<&str> = page.first().map(|c| c.id.as_str()).into_iter().collect();
    let mut seen = open.clone();
    for (n, c) in page.iter().enumerate() {
        if open.len() == 1 && open.contains(base.as_str()) {
            return Some(n);
        }
        open.remove(c.id.as_str());
        let parents = c.parents.iter().map(String::as_str);
        open.extend(parents.filter(|p| seen.insert(p)));
    }
    (open.len() == 1 && open.contains(base.as_str())).then_some(page.len())
}

/// The commits leading to `last` that git's order from `from` gives before it, as a revision listing goes by ancestry.
fn walked_before(store: &LocalStore, from: ObjectId, last: ObjectId) -> Result<HashSet<ObjectId>> {
    let mut log = store.repo().log(&[from], Pathspec::default())?;
    let mut walked = Vec::new();
    while let Some(entry) = log.next_entry()? {
        if entry.id == last {
            break;
        }
        walked.push((entry.id, entry.commit.parents));
    }
    let mut leading = HashSet::from([last]);
    for (id, parents) in walked.iter().rev() {
        if parents.iter().any(|p| leading.contains(p)) {
            leading.insert(*id);
        }
    }
    Ok(leading)
}

type Times = HashMap<ObjectId, (i64, Vec<ObjectId>)>;

/// The commits the server's commit listing from `from` gives before `last`: newest corrected commit time first.
fn listed_before(
    store: &LocalStore,
    times: &mut Times,
    from: ObjectId,
    last: ObjectId,
) -> Result<HashSet<ObjectId>> {
    correct_times(store, times, from)?;
    let mut waiting = BinaryHeap::new();
    let mut queued = Vec::new();
    let mut seen = HashSet::new();
    let mut before = HashSet::new();
    let mut next = vec![from];
    loop {
        for id in next.drain(..) {
            if let Some((time, _)) = times.get(&id)
                && seen.insert(id)
            {
                waiting.push((*time, Reverse(queued.len())));
                queued.push(id);
            }
        }
        let Some(id) = waiting
            .pop()
            .and_then(|(_, Reverse(i))| queued.get(i).copied())
        else {
            break;
        };
        if id == last {
            break;
        }
        before.insert(id);
        next.extend(times.get(&id).into_iter().flat_map(|n| n.1.iter().copied()));
    }
    Ok(before)
}

/// Adds `from` and its ancestors to `times`: the committer time, raised to one above each parent's.
fn correct_times(store: &LocalStore, times: &mut Times, from: ObjectId) -> Result<()> {
    let mut read: HashMap<ObjectId, (i64, Vec<ObjectId>)> = HashMap::new();
    let mut stack = vec![from];
    while let Some(&id) = stack.last() {
        if times.contains_key(&id) || !store.has(&id)? {
            stack.pop();
            continue;
        }
        let (time, parents) = match read.entry(id) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let commit = store.repo().commit(&id)?;
                new.insert((commit.committer.time, commit.parents))
            }
        };
        let mut waits = false;
        let mut at = *time;
        for parent in parents.iter() {
            match times.get(parent) {
                Some((above, _)) => at = at.max(above.saturating_add(1)),
                None if store.has(parent)? => {
                    stack.push(*parent);
                    waits = true;
                }
                None => {}
            }
        }
        if !waits {
            times.insert(id, (at, parents.clone()));
            stack.pop();
        }
    }
    Ok(())
}

/// Up to `limit` commits that `narrow` keeps, newest first.
pub fn commits(
    backend: &dyn Backend,
    store: Option<&LocalStore>,
    branch: &str,
    narrow: &CommitFilter,
    limit: usize,
) -> Result<Vec<Listed>> {
    let read = |store: &LocalStore, alone: bool| {
        let scope = match &narrow.path {
            Some(path) if !alone => Scope::Path(Pathspec::new([path.as_str()])),
            _ => Scope::Any,
        };
        let mut walk = Walk::new(backend, store, branch, (narrow, &scope), alone)?;
        let mut out = Vec::new();
        while out.len() < limit
            && let Some(listed) = walk.next(limit - out.len())?
        {
            out.push(listed);
        }
        Ok(out)
    };
    let online = || match store {
        // The server cannot be asked to exclude a commit it does not have.
        Some(store) if reads_store(backend, store, branch, narrow)? => read(
            store,
            store.standalone() || branch == DETACHED || narrow.local_to,
        ),
        _ => commits_from_server(backend, narrow, limit),
    };
    log_offline::or_stored(store, online, |store| read(store, true))
}

fn commits_from_server(
    backend: &dyn Backend,
    narrow: &CommitFilter,
    limit: usize,
) -> Result<Vec<Listed>> {
    let mut out: Vec<Listed> = Vec::new();
    let mut pager = Pager::new("commit");
    while out.len() < limit {
        let most = (limit - out.len()).min(PAGE);
        let page = backend.commit_page_filtered(pager.cursor(), most, narrow)?;
        let more = pager.advance(page.commits.len(), page.next_before)?;
        out.extend(page.commits.into_iter().map(|commit| Listed {
            commit,
            published: true,
            stored: false,
            in_head: true,
        }));
        if !more {
            break;
        }
    }
    Ok(out)
}

/// The rows of `log --commits`, newest first.
pub fn table_rows(store: Option<&LocalStore>, commits: &[Listed]) -> Result<Vec<Vec<String>>> {
    let row = |l: &Listed| {
        let c = &l.commit;
        let (mark, files) = match store.filter(|_| l.stored) {
            Some(store) => (
                match l.published || store.standalone() {
                    true => "",
                    false => " (local)",
                },
                changed_paths(store, c)?.len(),
            ),
            None => (signed_mark(c.verification.as_ref()), c.revisions.len()),
        };
        Ok(vec![
            format!("{}{mark}", short(&c.id)),
            shown_name(&c.author.name, c.author_current.as_deref()),
            time::local(c.created_at),
            files.to_string(),
            subject_and_body(&c.message).0,
        ])
    };
    commits.iter().map(row).collect()
}

/// The glob `log --filter` takes: without a slash it matches at any depth, a trailing slash a folder.
fn filter_matcher(pattern: &str) -> Result<globset::GlobMatcher> {
    let anchored = if pattern.ends_with('/') {
        format!("{pattern}**")
    } else if pattern.contains('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    };
    Ok(globset::GlobBuilder::new(&anchored)
        .literal_separator(true)
        .build()?
        .compile_matcher())
}

/// The paths a commit read from the store changed that `wanted` picks; a merge lists only what differs from each of
/// its parents.
fn local_revisions(
    store: &LocalStore,
    listed: &Listed,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<Row>> {
    let commit = store.repo().commit(&parse_id(&listed.commit.id)?)?;
    let others = commit
        .parents
        .iter()
        .skip(1)
        .map(|p| Ok(store.repo().commit(p)?.tree))
        .collect::<Result<Vec<_>>>()?;
    let same = |tree: &ObjectId, d: &pyn_gitwork::Change| -> Result<bool> {
        let there = store.repo().entry_at(tree, &d.path)?;
        let there = there.filter(|e| !e.mode.is_tree()).map(|e| (e.mode, e.id));
        Ok(there == d.new.map(|e| (e.mode, e.id)))
    };
    let mut out = Vec::new();
    for d in changes(store, &commit, 0, &Pathspec::default())? {
        let path = String::from_utf8_lossy(&d.path).into_owned();
        let mut differs = wanted(&path);
        for tree in &others {
            differs = differs && !same(tree, &d)?;
        }
        if differs {
            out.push(Row::Local(Box::new(LocalRevision {
                commit: listed.commit.clone(),
                path,
                deleted: d.new.is_none(),
                published: listed.published,
            })));
        }
    }
    Ok(out)
}

fn server_revisions(
    mut commit: api::Commit,
    in_head: bool,
    wanted: &dyn Fn(&str) -> bool,
) -> Vec<Row> {
    commit.revisions.sort_by(|a, b| a.path.cmp(&b.path));
    std::mem::take(&mut commit.revisions)
        .into_iter()
        .filter(|r| wanted(&r.path))
        .map(|mut r| {
            r.message.get_or_insert_with(|| commit.message.clone());
            r.created_at.get_or_insert(commit.created_at);
            Row::Server(Box::new(r), in_head)
        })
        .collect()
}

/// Up to `limit` changed paths that `scope` selects, newest commit first. `at` is a branch, tag or commit to read
/// instead of HEAD. The server reads it, unless there is none or only the store knows the name.
pub fn revisions(
    backend: &dyn Backend,
    store: Option<&LocalStore>,
    branch: &str,
    scope: &LogScope,
    (at, limit): (Option<&str>, usize),
) -> Result<Vec<Row>> {
    let matcher = match scope {
        LogScope::Repo(Some(f)) => Some(filter_matcher(f)?),
        _ => None,
    };
    let read = |store: &LocalStore, at: Option<String>, alone: bool| {
        let wanted = |path: &str| match scope {
            LogScope::Path(p) => path == *p || (store.standalone() && is_under(path, p)),
            LogScope::Repo(_) => matcher.as_ref().is_none_or(|m| m.is_match(path)),
        };
        let narrow = CommitFilter {
            from: at,
            path: match scope {
                LogScope::Path(p) if !alone => Some(p.to_string()),
                _ => None,
            },
            ..CommitFilter::default()
        };
        let picks = match (scope, &matcher) {
            (LogScope::Path(p), _) => Scope::Path(Pathspec::new([*p])),
            (LogScope::Repo(Some(f)), Some(m)) => Scope::Glob(f, m.clone()),
            _ => Scope::Any,
        };
        let mut walk = Walk::new(backend, store, branch, (&narrow, &picks), alone)?;
        let mut out = Vec::new();
        while out.len() < limit
            && let Some(listed) = walk.next(limit - out.len())?
        {
            out.extend(match listed.stored {
                true => local_revisions(store, &listed, &wanted)?,
                false => server_revisions(listed.commit, listed.in_head, &wanted),
            });
        }
        out.truncate(limit);
        Ok(out)
    };
    let own = |store: &LocalStore, at: Option<String>| {
        read(store, at, store.standalone() || branch == DETACHED)
    };
    let online = || match (store, at) {
        (Some(s), at) if at.is_none() || s.standalone() => own(s, at.map(str::to_string)),
        (_, None) => from_server(backend, scope, None, limit),
        (_, Some(at)) => log_offline::or_unknown(
            store,
            at,
            || from_server(backend, scope, Some(at), limit),
            |store, id| match local_tags::listed(backend, store, &id)? {
                true => from_server(backend, scope, Some(&id.to_hex()), limit),
                false => own(store, Some(id.to_hex())),
            },
        ),
    };
    log_offline::or_stored(store, online, |store| {
        let at = at.map(|at| log_offline::commit(store, at)).transpose()?;
        read(store, at.map(|id| id.to_hex()), true)
    })
}

/// The revisions the server lists for the workspace's branch, or for `at`.
fn from_server(
    backend: &dyn Backend,
    scope: &LogScope,
    at: Option<&str>,
    limit: usize,
) -> Result<Vec<Row>> {
    let mut revs = match (scope, at) {
        (LogScope::Path(path), None) => backend.path_history(path)?,
        (LogScope::Path(path), at) => {
            pyn_server::path_history_at(backend.pyn_server("log --ref")?, path, at)?
        }
        (LogScope::Repo(filter), None) => backend.repo_history(*filter, limit)?,
        (LogScope::Repo(filter), at) => {
            pyn_server::repo_history_at(backend.pyn_server("log --ref")?, *filter, limit, at)?
        }
    };
    if matches!(scope, LogScope::Path(_)) {
        revs.reverse();
    }
    revs.truncate(limit);
    if !revs.is_empty() {
        pyn_server::whole_messages(backend.pyn_server("log")?, &mut revs)?;
    }
    Ok(revs
        .into_iter()
        .map(|r| Row::Server(Box::new(r), true))
        .collect())
}
