//! Passing blame from a commit to its parents, line by line, as git's `blame.c` does: a parent that has the same
//! file takes all of it, else the lines it still shares with the file take it, in parent order.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::rc::Rc;

use anyhow::{Result, anyhow};
use pyn_gitwork::{Entry, Pathspec};
use pyn_object::{Commit, FileMode, ObjectId};

use super::GitHome;
use super::blame::Over;
use super::blame_fetch::read_blob;
use super::blame_fuzzy::{Fingerprint, fingerprints, guess_line_blames};
use super::blame_rename::find_source;
use crate::xdiff::hunks_ws;

#[path = "blame_move.rs"]
mod moves;

pub(super) struct Origin {
    pub commit: ObjectId,
    pub path: Vec<u8>,
    blob: ObjectId,
    mode: FileMode,
    /// `(line in this file, line in the final file)`, by line in this file.
    suspects: Vec<(usize, usize)>,
    pub previous: Option<usize>,
    pub guilty: bool,
    /// Whether git would hold this origin's file in memory, for the `--show-stats` read count.
    loaded: bool,
}

/// What `--show-stats` prints.
#[derive(Clone, Copy, Default)]
pub(super) struct Stats {
    pub reads: u32,
    pub patches: u32,
    pub commits: u32,
}

/// The work tree file standing in as a commit on top of `parents`.
pub(super) struct Fake {
    pub parents: Vec<ObjectId>,
    pub time: i64,
    pub content: Rc<Vec<u8>>,
    /// What the index holds, with the blamed path replaced by the file's content.
    pub tree: BTreeMap<Vec<u8>, Entry>,
}

#[derive(Clone, Copy)]
pub(super) struct Settings {
    pub ignore_whitespace: bool,
    pub indent_heuristic: bool,
    pub first_parent: bool,
    pub minimal: bool,
    pub reverse: bool,
    pub moves: bool,
    pub move_score: usize,
    /// 0 none, 1 changed files (`-C`), 2 any file for a new path (`-C -C`), 3 any file (`-C -C -C`).
    pub copy_level: u8,
    pub copy_score: usize,
}

struct Queued {
    time: i64,
    seq: Reverse<u64>,
    commit: ObjectId,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        (self.time, &self.seq) == (other.time, &other.seq)
    }
}

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.time, &self.seq).cmp(&(other.time, &other.seq))
    }
}

/// Versions fetched in one batch along with a missing one.
const FETCH_AHEAD: usize = 8;

pub(super) struct Board<'a> {
    git: &'a GitHome,
    hidden: &'a HashSet<ObjectId>,
    settings: Settings,
    fake: Option<(ObjectId, Fake)>,
    pub origins: Vec<Origin>,
    index: HashMap<(ObjectId, Vec<u8>), usize>,
    by_commit: HashMap<ObjectId, Vec<usize>>,
    queue: BinaryHeap<Queued>,
    seq: u64,
    blobs: HashMap<(ObjectId, Vec<u8>), Rc<Vec<u8>>>,
    textconv: bool,
    over: Option<&'a dyn Over>,
    commits: HashMap<ObjectId, Rc<Commit>>,
    /// Per line of the final file, the origin and its line number that the line is blamed on.
    pub lines: Vec<Option<(usize, usize)>>,
    /// Per line of the final file: blamed past an ignored commit, or kept on one that no parent line matched.
    pub ignored: Vec<bool>,
    pub unblamable: Vec<bool>,
    ignore: HashSet<ObjectId>,
    /// With `--reverse`, a commit's children in the range, which take the place of its parents.
    children: HashMap<ObjectId, Vec<ObjectId>>,
    /// `-S`: commits whose parents are replaced.
    grafts: HashMap<ObjectId, Vec<ObjectId>>,
    prints: HashMap<usize, Vec<Fingerprint>>,
    /// The origins that ended up with lines, in the order the walk settled them, with those lines.
    pub settled: Vec<(usize, Vec<(usize, usize)>)>,
    /// Per final line, the piece it travels in: lines passed on in one step from one piece stay one piece.
    pub piece: Vec<u64>,
    /// The blamed file's text and the offset of each of its lines, for scoring moved and copied lines.
    final_text: Rc<Vec<u8>>,
    final_off: Vec<usize>,
    pub stats: Stats,
}

/// A stable merge by source line: on a tie the lines already there come first, as git's list merge does.
fn merge_by_source(a: Vec<(usize, usize)>, b: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
    while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
        let take_a = x.0 <= y.0;
        out.extend(if take_a { a.next() } else { b.next() });
    }
    out.extend(a.chain(b));
    out
}

fn item<T>(v: &[T], i: usize) -> Result<&T> {
    v.get(i)
        .ok_or_else(|| anyhow!("blame index {i} out of range"))
}

fn item_mut<T>(v: &mut [T], i: usize) -> Result<&mut T> {
    v.get_mut(i)
        .ok_or_else(|| anyhow!("blame index {i} out of range"))
}

fn is_link(mode: FileMode) -> bool {
    mode == FileMode::Symlink
}

impl<'a> Board<'a> {
    pub fn new(
        git: &'a GitHome,
        hidden: &'a HashSet<ObjectId>,
        settings: Settings,
        fake: Option<(ObjectId, Fake)>,
        line_count: usize,
    ) -> Self {
        Self {
            git,
            hidden,
            settings,
            fake,
            origins: Vec::new(),
            index: HashMap::new(),
            by_commit: HashMap::new(),
            queue: BinaryHeap::new(),
            seq: 0,
            blobs: HashMap::new(),
            textconv: false,
            over: None,
            commits: HashMap::new(),
            lines: vec![None; line_count],
            ignored: vec![false; line_count],
            unblamable: vec![false; line_count],
            ignore: HashSet::new(),
            children: HashMap::new(),
            grafts: HashMap::new(),
            prints: HashMap::new(),
            settled: Vec::new(),
            piece: vec![0; line_count],
            final_text: Rc::new(Vec::new()),
            final_off: Vec::new(),
            stats: Stats::default(),
        }
    }

    pub fn with_textconv(&mut self, on: bool) {
        self.textconv = on;
    }

    /// Lets blame fetch a blob the store lacks when it reads one.
    pub fn fetching(&mut self, over: Option<&'a dyn Over>) {
        self.over = over;
    }

    /// The next versions of the origin's path along the first parents, as far as blame may read, that are not stored.
    fn blobs_ahead(&mut self, o: usize) -> Result<Vec<ObjectId>> {
        let origin = item(&self.origins, o)?;
        let (mut at, path) = (origin.commit, origin.path.clone());
        let mut ids = Vec::new();
        while ids.len() < FETCH_AHEAD {
            let Some(parent) = self.parents_of(&at)?.first().copied() else {
                break;
            };
            if self.hidden.contains(&parent) {
                break;
            }
            let tree = self.commit(&parent)?.tree;
            match self.git.repo.entry_at(&tree, &path)? {
                Some(e) if !e.mode.is_tree() => {
                    if !self.git.repo.objects().contains(&e.id)? && !ids.contains(&e.id) {
                        ids.push(e.id);
                    }
                }
                _ => break,
            }
            at = parent;
        }
        Ok(ids)
    }

    pub fn with_final_text(&mut self, text: Rc<Vec<u8>>) {
        let mut at = 0;
        self.final_off = pyn_diff::split_lines(&text)
            .iter()
            .map(|l| {
                at += l.len();
                at - l.len()
            })
            .chain([text.len()])
            .collect();
        self.final_text = text;
    }

    pub fn ignoring(&mut self, commits: HashSet<ObjectId>) {
        self.ignore = commits;
    }

    pub fn with_grafts(&mut self, grafts: HashMap<ObjectId, Vec<ObjectId>>) {
        self.grafts = grafts;
    }

    pub fn with_children(&mut self, children: HashMap<ObjectId, Vec<ObjectId>>) {
        self.children = children;
    }

    fn commit(&mut self, id: &ObjectId) -> Result<Rc<Commit>> {
        if let Some(c) = self.commits.get(id) {
            return Ok(c.clone());
        }
        let mut commit = self.git.repo.commit(id)?;
        if let Some(parents) = self.grafts.get(id) {
            commit.parents = parents.clone();
        }
        let c = Rc::new(commit);
        self.commits.insert(*id, c.clone());
        Ok(c)
    }

    fn parents_of(&mut self, id: &ObjectId) -> Result<Vec<ObjectId>> {
        if self.settings.reverse {
            return Ok(self.children.get(id).cloned().unwrap_or_default());
        }
        if let Some((f, fake)) = &self.fake
            && f == id
        {
            return Ok(self.limit(fake.parents.clone()));
        }
        let parents = self.commit(id)?.parents.clone();
        Ok(self.limit(parents))
    }

    fn limit(&self, mut parents: Vec<ObjectId>) -> Vec<ObjectId> {
        if self.settings.first_parent {
            parents.truncate(1);
        }
        parents
    }

    fn time_of(&mut self, id: &ObjectId) -> Result<i64> {
        if let Some((f, fake)) = &self.fake
            && f == id
        {
            return Ok(fake.time);
        }
        Ok(self.commit(id)?.committer.time)
    }

    fn origin(&mut self, commit: ObjectId, path: &[u8], blob: ObjectId, mode: FileMode) -> usize {
        if let Some(i) = self.index.get(&(commit, path.to_vec())) {
            return *i;
        }
        let i = self.origins.len();
        self.origins.push(Origin {
            commit,
            path: path.to_vec(),
            blob,
            mode,
            suspects: Vec::new(),
            previous: None,
            guilty: false,
            loaded: false,
        });
        self.index.insert((commit, path.to_vec()), i);
        self.by_commit.entry(commit).or_default().push(i);
        i
    }

    /// Starts the blame: the final file's origin with `lines` as its suspects.
    pub fn start(
        &mut self,
        commit: ObjectId,
        path: &[u8],
        blob: ObjectId,
        mode: FileMode,
        lines: impl Iterator<Item = usize>,
    ) -> Result<usize> {
        let o = self.origin(commit, path, blob, mode);
        let origin = item_mut(&mut self.origins, o)?;
        origin.suspects = lines.map(|l| (l, l)).collect();
        origin.loaded = self.fake.is_some();
        self.stats.reads += 1;
        let time = self.time_of(&commit)?;
        self.push(commit, time);
        Ok(o)
    }

    fn push(&mut self, commit: ObjectId, time: i64) {
        self.seq += 1;
        self.queue.push(Queued {
            time: if self.settings.reverse { -time } else { time },
            seq: Reverse(self.seq),
            commit,
        });
    }

    fn data(&mut self, o: usize) -> Result<Rc<Vec<u8>>> {
        let origin = item(&self.origins, o)?;
        let (commit, blob, mode) = (origin.commit, origin.blob, origin.mode);
        if let Some((f, fake)) = &self.fake
            && *f == commit
        {
            return Ok(fake.content.clone());
        }
        let key = (blob, origin.path.clone());
        if let Some(d) = self.blobs.get(&key) {
            return Ok(d.clone());
        }
        let mut data = read_blob(self.git, self.over, &blob, || self.blobs_ahead(o))?;
        if self.textconv && matches!(mode, FileMode::Regular | FileMode::Executable) {
            data = self.git.converted(&key.1, data)?;
        }
        let d = Rc::new(data);
        self.blobs.insert(key, d.clone());
        Ok(d)
    }

    /// The origin's file, counted as a read the first time git would load it.
    pub(super) fn fill(&mut self, o: usize) -> Result<Rc<Vec<u8>>> {
        let origin = item_mut(&mut self.origins, o)?;
        if !origin.loaded {
            origin.loaded = true;
            self.stats.reads += 1;
        }
        self.data(o)
    }

    pub fn run(&mut self) -> Result<()> {
        while let Some(q) = self.queue.pop() {
            while let Some(o) = self.by_commit.get(&q.commit).and_then(|v| {
                v.iter()
                    .rev()
                    .copied()
                    .find(|i| self.origins.get(*i).is_some_and(|x| !x.suspects.is_empty()))
            }) {
                if self.settings.reverse || !self.hidden.contains(&q.commit) {
                    self.pass_blame(o)?;
                    item_mut(&mut self.origins, o)?.loaded = false;
                }
                let origin = item_mut(&mut self.origins, o)?;
                let rest = std::mem::take(&mut origin.suspects);
                if !rest.is_empty() {
                    origin.guilty = true;
                    for &(s, l) in &rest {
                        *item_mut(&mut self.lines, l)? = Some((o, s));
                    }
                    self.settled.push((o, rest));
                }
            }
        }
        Ok(())
    }

    fn queue_blames(&mut self, po: usize, mut add: Vec<(usize, usize)>) -> Result<()> {
        let commit = item(&self.origins, po)?.commit;
        let sibling_busy = self.by_commit.get(&commit).is_some_and(|v| {
            v.iter()
                .any(|i| self.origins.get(*i).is_some_and(|x| !x.suspects.is_empty()))
        });
        add.sort_by_key(|(s, _)| *s);
        let origin = item_mut(&mut self.origins, po)?;
        let was_empty = origin.suspects.is_empty();
        if was_empty {
            origin.suspects = add;
        } else {
            let have = std::mem::take(&mut origin.suspects);
            origin.suspects = merge_by_source(have, add);
        }
        if was_empty && !sibling_busy {
            let time = self.time_of(&commit)?;
            self.push(commit, time);
        }
        Ok(())
    }

    /// The parent's origin of the same path, if the parent has it as a file of the same kind.
    fn find_origin(&mut self, parent: &ObjectId, o: usize) -> Result<Option<usize>> {
        let origin = item(&self.origins, o)?;
        let (path, mode) = (origin.path.clone(), origin.mode);
        if let Some(i) = self.index.get(&(*parent, path.clone())) {
            return Ok(Some(*i));
        }
        let tree = self.commit(parent)?.tree;
        let Some(e) = self.git.repo.entry_at(&tree, &path)? else {
            return Ok(None);
        };
        if e.mode.is_tree() || e.mode == FileMode::Gitlink || is_link(e.mode) != is_link(mode) {
            return Ok(None);
        }
        Ok(Some(self.origin(*parent, &path, e.id, e.mode)))
    }

    /// The parent's origin of the file `o`'s path was renamed from.
    fn find_rename(&mut self, parent: &ObjectId, o: usize) -> Result<Option<usize>> {
        let (path, commit, blob, mode) = {
            let x = item(&self.origins, o)?;
            (x.path.clone(), x.commit, x.blob, x.mode)
        };
        let ptree = self.commit(parent)?.tree;
        if let Some(e) = self.git.repo.entry_at(&ptree, &path)?
            && !e.mode.is_tree()
        {
            return Ok(None);
        }
        let sources: Vec<(Vec<u8>, Entry)> = if let Some((f, fake)) = &self.fake
            && *f == commit
        {
            let old = self.git.repo.flatten(Some(&ptree), &Pathspec::default())?;
            old.into_iter()
                .filter(|(p, _)| !fake.tree.contains_key(p))
                .collect()
        } else {
            let tree = self.commit(&commit)?.tree;
            self.git
                .repo
                .diff_trees(Some(&ptree), Some(&tree), &Pathspec::default())?
                .into_iter()
                .filter_map(|c| match (c.old, c.new) {
                    (Some(old), None) => Some((c.path, old)),
                    _ => None,
                })
                .collect()
        };
        if sources.is_empty() {
            return Ok(None);
        }
        let data = self.data(o)?;
        let dst = Entry { mode, id: blob };
        let Some(at) = find_source(
            &|id| read_blob(self.git, self.over, id, || Ok(Vec::new())),
            &sources,
            &path,
            dst,
            &data,
        )?
        else {
            return Ok(None);
        };
        let Some((src_path, src)) = sources.get(at) else {
            return Ok(None);
        };
        Ok(Some(self.origin(*parent, src_path, src.id, src.mode)))
    }

    fn pass_whole(&mut self, o: usize, po: usize) -> Result<()> {
        let suspects = std::mem::take(&mut item_mut(&mut self.origins, o)?.suspects);
        if item(&self.origins, o)?.loaded && !item(&self.origins, po)?.loaded {
            item_mut(&mut self.origins, o)?.loaded = false;
            item_mut(&mut self.origins, po)?.loaded = true;
        }
        self.queue_blames(po, suspects)
    }

    /// Passes blame on; as git does, a parent left with no lines gives up its file.
    fn pass_blame(&mut self, o: usize) -> Result<()> {
        let mut parents = Vec::new();
        let done = self.pass_blame_to(o, &mut parents);
        for po in parents {
            if let Some(x) = self.origins.get_mut(po)
                && x.suspects.is_empty()
            {
                x.loaded = false;
            }
        }
        done
    }

    fn pass_blame_to(&mut self, o: usize, taken: &mut Vec<usize>) -> Result<()> {
        let commit = item(&self.origins, o)?.commit;
        let parents = self.parents_of(&commit)?;
        let mut found: Vec<Option<usize>> = vec![None; parents.len()];
        for pass in 0..2 {
            for (i, p) in parents.iter().enumerate() {
                if found.get(i).is_some_and(Option::is_some) {
                    continue;
                }
                let po = if pass == 0 {
                    self.find_origin(p, o)?
                } else {
                    self.find_rename(p, o)?
                };
                let Some(po) = po else { continue };
                let blob = item(&self.origins, po)?.blob;
                if blob == item(&self.origins, o)?.blob {
                    return self.pass_whole(o, po);
                }
                let same = found
                    .iter()
                    .take(i)
                    .flatten()
                    .any(|j| self.origins.get(*j).is_some_and(|x| x.blob == blob));
                if !same && let Some(slot) = found.get_mut(i) {
                    *slot = Some(po);
                }
            }
        }
        taken.extend(found.iter().flatten());
        if !parents.is_empty() {
            self.stats.commits += 1;
        }
        for po in found.iter().flatten().copied() {
            let origin = item_mut(&mut self.origins, o)?;
            if origin.previous.is_none() {
                origin.previous = Some(po);
            }
            self.pass_to_parent(o, po, false)?;
            if item(&self.origins, o)?.suspects.is_empty() {
                return Ok(());
            }
        }
        if self.ignore.contains(&commit) {
            for po in found.iter().flatten().copied() {
                self.pass_to_parent(o, po, true)?;
                item_mut(&mut self.origins, po)?.loaded = false;
                self.prints.remove(&po);
                if item(&self.origins, o)?.suspects.is_empty() {
                    break;
                }
            }
            self.prints.remove(&o);
        }
        if self.settings.moves && !parents.is_empty() {
            self.find_moves_copies(o, &parents, &found)?;
        } else {
            let suspects = std::mem::take(&mut item_mut(&mut self.origins, o)?.suspects);
            item_mut(&mut self.origins, o)?.suspects = self.in_entry_order(&suspects);
        }
        Ok(())
    }

    /// With `ignore`, the lines of a changed hunk go to the parent line they most resemble, else stay as unblamable.
    fn pass_to_parent(&mut self, o: usize, po: usize, ignore: bool) -> Result<()> {
        if item(&self.origins, o)?.suspects.is_empty() {
            return Ok(());
        }
        let (a, b) = (self.fill(po)?, self.fill(o)?);
        self.stats.patches += 1;
        let mut ws = if self.settings.ignore_whitespace {
            pyn_diff::Ws::all()
        } else {
            pyn_diff::Ws::default()
        };
        ws.minimal = self.settings.minimal;
        let diff = hunks_ws(&a, &b, &ws, self.settings.indent_heuristic);
        let mut guesses: Vec<Vec<Option<usize>>> = Vec::new();
        if ignore {
            let mut parent = match self.prints.remove(&po) {
                Some(p) => p,
                None => fingerprints(&pyn_diff::split_lines(&a)),
            };
            let target = match self.prints.remove(&o) {
                Some(t) => t,
                None => fingerprints(&pyn_diff::split_lines(&b)),
            };
            for h in &diff {
                guesses.push(if h.b_count > 0 {
                    guess_line_blames(
                        &mut parent,
                        &target,
                        h.b_start,
                        h.a_start,
                        h.b_start + h.b_count,
                        h.a_count,
                    )
                } else {
                    Vec::new()
                });
            }
            self.prints.insert(po, parent);
            self.prints.insert(o, target);
        }
        let suspects = std::mem::take(&mut item_mut(&mut self.origins, o)?.suspects);
        let (mut keep, mut moved) = (Vec::new(), Vec::new());
        let mut after_hunks: HashMap<usize, usize> = HashMap::new();
        let (mut next, mut offset) = (0, 0i64);
        for (s, l) in suspects {
            while let Some(h) = diff.get(next)
                && s >= h.b_start + h.b_count
            {
                offset =
                    i64::try_from(h.a_start + h.a_count)? - i64::try_from(h.b_start + h.b_count)?;
                next += 1;
            }
            if let Some(h) = diff.get(next)
                && s >= h.b_start
            {
                match guesses.get(next).filter(|_| ignore) {
                    Some(g) => match g.get(s - h.b_start).copied().flatten() {
                        Some(ps) => {
                            *item_mut(&mut self.ignored, l)? = true;
                            after_hunks.insert(l, next);
                            moved.push((ps, l));
                        }
                        None => {
                            *item_mut(&mut self.unblamable, l)? = true;
                            keep.push((s, l));
                        }
                    },
                    None => keep.push((s, l)),
                }
            } else {
                after_hunks.insert(l, next);
                let to = i64::try_from(s)?
                    .checked_add(offset)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| anyhow!("blame line {s} has no line in the parent"))?;
                moved.push((to, l));
            }
        }
        if ignore {
            moved.sort_unstable();
        }
        // a piece is cut where a hunk lies between its lines
        let mut renamed: HashMap<(u64, usize), u64> = HashMap::new();
        let top = self.piece.iter().copied().max().unwrap_or(0);
        for &(_, l) in &moved {
            let next = top + 1 + renamed.len() as u64;
            let hunk = *after_hunks
                .get(&l)
                .ok_or_else(|| anyhow!("blame line {l} has no hunk"))?;
            let piece = item_mut(&mut self.piece, l)?;
            *piece = *renamed.entry((*piece, hunk)).or_insert(next);
        }
        item_mut(&mut self.origins, o)?.suspects = keep;
        self.queue_blames(po, moved)
    }
}
