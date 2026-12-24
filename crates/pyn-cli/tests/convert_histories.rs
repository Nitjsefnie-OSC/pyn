//! Random histories through `pyn convert --home pyn` against an in-process server: each is either on the server as it
//! was, commit by commit and tree by tree, or refused with nothing sent. `PYN_CONVERT_HISTORIES` sets how many,
//! `PYN_CONVERT_SEED` the first one and `PYN_CONVERT_THREADS` the threads, for a run longer than the suite's.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pyn_object::{Algorithm, Commit, FileMode, Kind, hash_object, parse_tree, restored_header};
use pyn_proto as api;

use crate::common::{self, Env};
use crate::convert_to_pyn::{
    ART_LOCKED, MAIN, NEW, POLICY, commit, commit_raw, convert, empty_locking_repository,
    fast_import, feed, git, locked_art, merge_and_drop, plain, server_heads, short, side_branch,
};
const FILES: [&str; 12] = [
    "art/x", "art/y", "Art/x", "b/z", "b/art/x", "hero.png", "Hero.png", "hero.PNG", "d/h.png",
    "s.txt", "d/t.txt", "s",
];

const POLICIES: [&str; 6] = [
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"art/\", \"Art/\"]\n",
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"art/\", \"b/\", \"**/*.png\"]\n[shared]\npaths = [\".pyn/pyn.toml\"]\n",
    "[meta]\ndefault = \"shared\"\n",
    "[meta]\ndefault = \"exclusive\"\n[shared]\npaths = [\"s.txt\", \"d/\"]\n",
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"**/*.png\"]\n",
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"s.txt\"]\n[shared]\npaths = [\".pyn/pyn.toml\"]\n",
];

struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % bound as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a, T>(&mut self, of: &'a [T]) -> &'a T {
        &of[self.below(of.len())]
    }
}

/// Each path's mode and content.
type Tree = BTreeMap<String, (&'static str, String)>;

#[derive(Clone, Default)]
struct Made {
    parents: Vec<usize>,
    tree: Tree,
    /// The versions the commit says it restores, by path.
    restores: Vec<(String, u64)>,
}

#[derive(Default)]
struct Story {
    commits: Vec<Made>,
    branches: BTreeMap<String, usize>,
    tags: Vec<usize>,
    log: Vec<String>,
}

impl Story {
    fn ancestors(&self, of: usize) -> BTreeSet<usize> {
        let (mut seen, mut stack) = (BTreeSet::new(), vec![of]);
        while let Some(c) = stack.pop() {
            if seen.insert(c) {
                stack.extend(&self.commits[c].parents);
            }
        }
        seen
    }

    fn add(&mut self, branch: &str, parents: Vec<usize>, tree: Tree, what: &str) {
        self.log
            .push(format!("c{} {branch}: {what}", self.commits.len()));
        self.branches.insert(branch.to_string(), self.commits.len());
        self.commits.push(Made {
            parents,
            tree,
            restores: Vec::new(),
        });
    }

    /// Puts `entry` at `path`, taking away what cannot be beside it and, mostly, its other spellings.
    fn put(r: &mut Rng, tree: &mut Tree, path: &str, entry: (&'static str, String)) {
        let both = r.one_in(25);
        let key = path.to_lowercase();
        tree.retain(|p, _| {
            let twin = p != path && p.to_lowercase() == key && !both;
            let inside = p.starts_with(&format!("{path}/")) || path.starts_with(&format!("{p}/"));
            !twin && !inside
        });
        tree.insert(path.to_string(), entry);
    }

    fn edit(r: &mut Rng, tree: &mut Tree, next: usize, own_policy: bool) -> String {
        let path = *r.pick(&FILES);
        let held: Vec<String> = tree.keys().filter(|p| *p != POLICY).cloned().collect();
        match r.below(12) {
            0 | 1 if held.len() > 1 => {
                let gone = r.pick(&held);
                tree.remove(gone);
                format!("delete {gone}")
            }
            2 | 3 if !held.is_empty() => {
                let from = r.pick(&held);
                let moved = tree.remove(from).unwrap();
                Self::put(r, tree, path, moved);
                format!("rename {from} to {path}")
            }
            4 if !held.is_empty() => {
                let at = r.pick(&held);
                let entry = tree.get_mut(at).unwrap();
                entry.0 = if entry.0 == "100644" {
                    "100755"
                } else {
                    "100644"
                };
                format!("mode of {at}")
            }
            5 if own_policy && r.one_in(2) => {
                if r.one_in(12) {
                    tree.remove(POLICY);
                    return "remove policy".to_string();
                }
                let (number, text) = match r.one_in(30) {
                    true => (99, "not [a policy"),
                    false => {
                        let number = r.below(POLICIES.len());
                        (number, POLICIES[number])
                    }
                };
                tree.insert(POLICY.to_string(), ("100644", text.to_string()));
                format!("policy {number}")
            }
            _ => {
                // a small set of contents, so that two sides come to the same one
                let body = match r.one_in(3) {
                    true => format!("{}", r.below(4)),
                    false => format!("v{next}"),
                };
                Self::put(r, tree, path, ("100644", body.clone()));
                format!("write {path} {body}")
            }
        }
    }

    /// Every version of `path`, in the order the commits made them, with the commit; a deleted one has no entry.
    fn versions(&self, path: &str) -> Vec<(usize, Option<(&'static str, String)>)> {
        let at = |c: usize| self.commits[c].tree.get(path);
        let made = |c: &usize| at(*c) != self.commits[*c].parents.first().and_then(|p| at(*p));
        let all = (0..self.commits.len()).filter(made);
        all.map(|c| (c, at(c).cloned())).collect()
    }

    /// A commit that brings back an older version of a file and says so, mostly by the number the server gave it.
    fn restore(&mut self, r: &mut Rng, branch: &str, tip: usize) {
        let known = self.ancestors(tip);
        let path = *r.pick(&FILES);
        let held = self.commits[tip].tree.get(path);
        let mut older = Vec::new();
        for (number, (c, entry)) in (1..).zip(self.versions(path)) {
            let Some(entry) = entry.filter(|e| known.contains(&c) && Some(e) != held) else {
                continue;
            };
            older.push((number, entry));
        }
        if older.is_empty() {
            return;
        }
        let (mut number, entry) = r.pick(&older).clone();
        if r.one_in(10) {
            number += 1;
        }
        let mut tree = self.commits[tip].tree.clone();
        Self::put(r, &mut tree, path, entry);
        let what = format!("restore {path} r{number}");
        self.add(branch, vec![tip], tree, &what);
        let made = self.commits.last_mut().unwrap();
        made.restores.push((path.to_string(), number));
    }

    /// A three-way merge by file; a conflict goes either way, to both or to neither.
    fn merged(&self, r: &mut Rng, ours: usize, theirs: usize) -> Tree {
        let common = self.ancestors(ours);
        let base = self.ancestors(theirs).intersection(&common).max().copied();
        let (a, b) = (&self.commits[ours].tree, &self.commits[theirs].tree);
        let base = &self.commits[base.unwrap_or(0)].tree;
        let mut out = Tree::new();
        let paths: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
        for path in paths {
            let (o, t, was) = (a.get(path), b.get(path), base.get(path));
            let taken = match (o == t || t == was, o == was) {
                (true, _) => o.cloned(),
                (_, true) => t.cloned(),
                _ => match r.below(6) {
                    0 | 1 => o.cloned(),
                    2 | 3 => t.cloned(),
                    4 if path != POLICY => Some(("100644", format!("m{}", self.commits.len()))),
                    _ => o.or(t).cloned(),
                },
            };
            if let Some(entry) = taken {
                Self::put(r, &mut out, path, entry);
            }
        }
        out
    }

    fn random(r: &mut Rng, own_policy: bool) -> Self {
        let mut s = Self::default();
        let mut tree = Tree::from([("a.txt".to_string(), ("100644", "a".to_string()))]);
        if r.one_in(3) {
            Self::edit(r, &mut tree, 0, own_policy);
        }
        s.add("main", Vec::new(), tree, "root");
        for _ in 0..4 + r.below(18) {
            let names: Vec<String> = s.branches.keys().cloned().collect();
            let branch = r.pick(&names).clone();
            let tip = s.branches[&branch];
            let next = s.commits.len();
            match r.below(10) {
                0 | 1 if names.len() < 5 => {
                    let from = if r.one_in(3) { r.below(next) } else { tip };
                    let name = format!("b{}", next * 10 + names.len());
                    s.log.push(format!("{name} from c{from}"));
                    s.branches.insert(name, from);
                }
                2..=4 => {
                    // any commit may be merged, so merges cross
                    let other = match r.one_in(3) {
                        true => r.below(next),
                        false => s.branches[r.pick(&names)],
                    };
                    if other == tip || (s.ancestors(tip).contains(&other) && !r.one_in(3)) {
                        continue;
                    }
                    let mut tree = s.merged(r, tip, other);
                    let mut what = format!("merge c{other}");
                    if r.one_in(8) {
                        what += &format!(", {}", Self::edit(r, &mut tree, next, own_policy));
                    }
                    if !tree.is_empty() {
                        s.add(&branch, vec![tip, other], tree, &what);
                    }
                }
                5 if r.one_in(3) => s.tags.push(r.below(next)),
                6 => s.restore(r, &branch, tip),
                _ => {
                    let mut tree = s.commits[tip].tree.clone();
                    let mut what = Self::edit(r, &mut tree, next, own_policy);
                    while r.one_in(4) {
                        what += &format!(", {}", Self::edit(r, &mut tree, next, own_policy));
                    }
                    if tree != s.commits[tip].tree && !tree.is_empty() {
                        s.add(&branch, vec![tip], tree, &what);
                    }
                }
            }
        }
        for name in s.branches.keys().cloned().collect::<Vec<_>>() {
            if name != "main" && r.one_in(2) {
                s.branches.remove(&name);
                s.log.push(format!("drop {name}"));
            }
        }
        s
    }

    fn write(&self, dir: &Path, format: &str) {
        git(
            dir,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ],
        );
        let mut stream = String::new();
        for (at, c) in self.commits.iter().enumerate() {
            let message = format!("c{at}\n");
            stream.push_str(&format!(
                "commit refs/import/all\nmark :{}\ncommitter C <c@x> {} +0000\ndata {}\n{message}",
                at + 1,
                1_700_000_000 + at,
                message.len()
            ));
            match c.parents.as_slice() {
                [] => {}
                [first, rest @ ..] => {
                    stream.push_str(&format!("from :{}\n", first + 1));
                    for other in rest {
                        stream.push_str(&format!("merge :{}\n", other + 1));
                    }
                }
            }
            stream.push_str("deleteall\n");
            for (path, (mode, body)) in &c.tree {
                stream.push_str(&format!(
                    "M {mode} inline {path}\ndata {}\n{body}\n",
                    body.len()
                ));
            }
            stream.push('\n');
        }
        for (name, at) in &self.branches {
            stream.push_str(&format!("reset refs/heads/{name}\nfrom :{}\n\n", at + 1));
        }
        for (n, at) in self.tags.iter().enumerate() {
            stream.push_str(&format!("reset refs/tags/t{n}\nfrom :{}\n\n", at + 1));
        }
        fast_import(dir, &stream);
        git(dir, &["update-ref", "-d", "refs/import/all"]);
        if self.commits.iter().any(|c| !c.restores.is_empty()) {
            self.write_restores(dir, format);
        }
    }

    /// Writes the commits again with the headers that fast-import cannot give them, and moves the branches there.
    fn write_restores(&self, dir: &Path, format: &str) {
        let algorithm = match format {
            "sha1" => Algorithm::Sha1,
            _ => Algorithm::Sha256,
        };
        let listed = git(dir, &["log", "--branches", "--format=%s %T"]);
        let trees: HashMap<&str, &str> = listed.lines().filter_map(|l| l.split_once(' ')).collect();
        let scratch = dir.join(".git/rewrite");
        std::fs::create_dir(&scratch).unwrap();
        let mut ids: HashMap<usize, String> = HashMap::new();
        let mut paths = String::new();
        for (at, c) in self.commits.iter().enumerate() {
            let Some(tree) = trees.get(format!("c{at}").as_str()) else {
                continue;
            };
            let who = format!("C <c@x> {} +0000", 1_700_000_000 + at);
            let mut body = format!("tree {tree}\n").into_bytes();
            for parent in &c.parents {
                body.extend(format!("parent {}\n", ids[parent]).bytes());
            }
            body.extend(format!("author {who}\ncommitter {who}\n").bytes());
            for (path, number) in &c.restores {
                let (name, value) = restored_header(path, *number);
                body.extend(name);
                body.push(b' ');
                body.extend(value);
                body.push(b'\n');
            }
            body.extend(format!("\nc{at}\n").bytes());
            let id = hash_object(algorithm, Kind::Commit, &body).unwrap();
            ids.insert(at, id.to_hex());
            let file = scratch.join(at.to_string());
            std::fs::write(&file, body).unwrap();
            paths.push_str(&format!("{}\n", file.display()));
        }
        feed(
            dir,
            &["hash-object", "-t", "commit", "-w", "--stdin-paths"],
            &paths,
        );
        let moves = self.branches.iter();
        let moves = moves.map(|(name, at)| format!("update refs/heads/{name} {}\n", ids[at]));
        feed(dir, &["update-ref", "--stdin"], &moves.collect::<String>());
        std::fs::remove_dir_all(&scratch).unwrap();
    }
}

fn get(env: &Env, route: &str) -> reqwest::blocking::Response {
    reqwest::blocking::Client::new()
        .get(format!("{}{route}", env.url))
        .header("x-pyn-user", "alice")
        .send()
        .unwrap()
}

/// Each file's path, mode and blob id.
type Files = Vec<(String, FileMode, String)>;

/// What the server holds of a repository: its branches, and each commit with the files in its tree.
struct Held {
    heads: BTreeMap<String, String>,
    commits: HashMap<String, (Commit, Files)>,
}

fn held(env: &Env, repo: &str) -> Held {
    let client = reqwest::blocking::Client::new();
    let (mut raw, mut trees, mut heads) = (HashMap::new(), HashMap::new(), BTreeMap::new());
    let mut cursor = None;
    loop {
        let page: api::FetchResponse = client
            .post(format!("{}/v1/repos/{repo}/fetch", env.url))
            .header("x-pyn-user", "alice")
            .json(&api::FetchRequest {
                cursor: cursor.take(),
                ..Default::default()
            })
            .send()
            .unwrap()
            .json()
            .unwrap();
        heads.extend(
            page.refs
                .into_iter()
                .filter_map(|r| Some((r.branch, r.head?))),
        );
        for c in page.commits {
            raw.insert(c.id, STANDARD.decode(c.data).unwrap());
            trees.extend(
                c.trees
                    .into_iter()
                    .map(|t| (t.id, STANDARD.decode(t.data).unwrap())),
            );
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let commits = raw.into_iter().map(|(id, body)| {
        let commit = Commit::parse(Algorithm::Sha256, &body).unwrap();
        let (mut files, mut stack) = (Vec::new(), vec![(String::new(), commit.tree)]);
        while let Some((dir, tree)) = stack.pop() {
            for e in parse_tree(Algorithm::Sha256, &trees[&tree.to_hex()]).unwrap() {
                let path = format!("{dir}{}", String::from_utf8(e.name).unwrap());
                match e.mode {
                    FileMode::Tree => stack.push((format!("{path}/"), e.id)),
                    mode => files.push((path, mode, e.id.to_hex())),
                }
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        (id, (commit, files))
    });
    Held {
        heads,
        commits: commits.collect(),
    }
}

/// Why the server's copy is not the story's, if it is not.
fn differs(story: &Story, branches: &BTreeMap<String, usize>, held: &Held) -> Option<String> {
    let names: BTreeSet<&String> = held.heads.keys().collect();
    if names != branches.keys().collect() {
        return Some(format!("the branches are {names:?}"));
    }
    let message = |id: &String| String::from_utf8(held.commits[id].0.message.clone()).unwrap();
    let mut stack = Vec::new();
    for (name, want) in branches {
        let mut at = held.heads[name].clone();
        // the default branch may go on with the server's mode change and the starter policy
        let mut steps = 0;
        while message(&at) != format!("c{want}\n") {
            let parent = held.commits[&at].0.parents.first();
            let (Some(parent), true, true) = (parent, name == "main", steps < 4) else {
                return Some(format!("{name} does not end at c{want}"));
            };
            at = parent.to_hex();
            steps += 1;
        }
        stack.push((*want, at));
    }
    let mut seen = HashSet::new();
    while let Some((want, id)) = stack.pop() {
        if !seen.insert(want) {
            continue;
        }
        let (commit, files) = &held.commits[&id];
        let made = &story.commits[want];
        let expected: Files = made
            .tree
            .iter()
            .map(|(path, (mode, body))| {
                let id = hash_object(Algorithm::Sha256, Kind::Blob, body.as_bytes()).unwrap();
                let mode = match *mode {
                    "100755" => FileMode::Executable,
                    _ => FileMode::Regular,
                };
                (path.clone(), mode, id.to_hex())
            })
            .collect();
        if message(&id) != format!("c{want}\n") || *files != expected {
            return Some(format!("c{want} holds {files:?}"));
        }
        if commit.parents.len() != made.parents.len() {
            return Some(format!("c{want} has other parents"));
        }
        let parents = commit.parents.iter().map(|p| p.to_hex());
        stack.extend(made.parents.iter().copied().zip(parents));
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Completed,
    Refused,
    /// The server took the pushes the move was refused for.
    WronglyRefused,
    /// The server stopped the refused pushes elsewhere than foreseen.
    Misjudged,
    /// The move is refused again after what the refusal says to do.
    Misadvised,
    StoppedPartWay,
    Differs,
}

/// Converts `story` into `repo`, and when that is refused makes the pushes anyway to see what the server says.
fn outcome(
    env: &Env,
    dir: &Path,
    (repo, existing): (&str, bool),
    story: &Story,
    setting: &str,
) -> (Outcome, String) {
    let run = |repo: &str, setting: &str| {
        let args = [
            "--repo",
            repo,
            "convert",
            "--home",
            "pyn",
            "--yes",
            "--default-branch",
            "main",
        ];
        let vars = [("PYN_TEST_CONVERT", setting)];
        let out = env.run_with_vars(dir, "alice", &args, "UTC", &vars);
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (moved, said) = run(repo, setting);
    if moved {
        return match differs(story, &story.branches, &held(env, repo)) {
            Some(why) => (Outcome::Differs, why),
            None => (Outcome::Completed, String::new()),
        };
    }
    let branches = get(env, &format!("/v1/repos/{repo}/branches"));
    let sent = branches.status().as_u16() != 404
        && branches
            .json::<api::BranchPage>()
            .unwrap()
            .branches
            .iter()
            .any(|b| b.commit.is_some());
    if sent || !said.contains("nothing was changed") || dir.join(".pyn").exists() {
        return (Outcome::StoppedPartWay, said);
    }
    // the tip's own policy is refused before any push is planned, so there is nothing to force
    if said.contains("cannot be shared for now") && said.contains("Change it and run again") {
        return (Outcome::Refused, said);
    }
    let (moved, forced) = run(repo, &format!("{setting} force"));
    if moved {
        return (Outcome::WronglyRefused, said);
    }
    let foreseen = forced.lines().find_map(|l| {
        let (at, planned) = l
            .strip_prefix("forced: stopped at step ")?
            .split_once(", planned ")?;
        let at: usize = at.parse().ok()?;
        let (planned, sure) = match planned.strip_suffix(" or before") {
            Some(planned) => (planned, false),
            None => (planned, true),
        };
        let step: usize = planned
            .strip_prefix("Some(")?
            .strip_suffix(')')?
            .parse()
            .ok()?;
        Some(at == step || (!sure && at < step))
    });
    if foreseen != Some(true) {
        return (Outcome::Misjudged, format!("{said}\n{forced}"));
    }
    if said.contains("Leaving a branch out does not help") {
        return (Outcome::Refused, said);
    }
    let mut left = story.branches.clone();
    if said.contains("Leave each listed branch out") {
        for name in said.lines().filter_map(|l| l.strip_prefix("  branch '")) {
            let name = name.split('\'').next().unwrap();
            if left.remove(name).is_some() {
                git(dir, &["branch", "-q", "-D", name]);
            }
        }
    }
    let again = format!("{repo}-again");
    let existing = !said.contains("a repository that does not exist yet") && existing;
    if existing {
        create(env, &again);
    }
    let (moved, then) = run(&again, setting);
    match moved && differs(story, &left, &held(env, &again)).is_none() {
        true => (Outcome::Refused, said),
        false => (Outcome::Misadvised, format!("{said}\n{then}")),
    }
}

fn create(env: &Env, repo: &str) {
    let home = env.dir("home");
    env.ok(&home, "alice", &["repo", "create", repo, "--no-policy"]);
}

/// One history, to a new repository or to one with the server's policy.
fn one(seed: u64, env: &Env, exclusive: bool) -> (Outcome, String) {
    let mut r = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D));
    let (existing, own_policy) = match r.below(5) {
        0 | 1 => (true, false),
        2 => (true, true),
        _ => (false, true),
    };
    let story = Story::random(&mut r, own_policy);
    let dir = env.dir(&format!("h{seed}"));
    let format = if r.one_in(2) { "sha1" } else { "sha256" };
    story.write(&dir, format);
    let repo = format!("alice/h{seed}");
    if existing {
        create(env, &repo);
    }
    let setting = match r.below(3) {
        0 => format!("commits={}", 1 + r.below(5)),
        _ => String::new(),
    };
    let (outcome, said) = outcome(env, &dir, (&repo, existing), &story, &setting);
    let case = format!(
        "{outcome:?} seed {seed} existing={existing} exclusive={exclusive} {setting}\n  {}\n{said}",
        story.log.join("; ")
    );
    std::fs::remove_dir_all(&dir).unwrap();
    (outcome, case)
}

fn setting(name: &str, usual: u64) -> u64 {
    let set = std::env::var(name).ok();
    set.and_then(|v| v.parse().ok()).unwrap_or(usual)
}

#[test]
fn random_histories_complete_or_are_refused_with_nothing_sent() {
    let from = setting("PYN_CONVERT_SEED", 1);
    let count = setting("PYN_CONVERT_HISTORIES", 48);
    let threads = setting("PYN_CONVERT_THREADS", 4);
    const PER_SERVER: u64 = 12;
    let next = AtomicU64::new(0);
    let tally: Mutex<BTreeMap<Outcome, usize>> = Mutex::default();
    let wrong: Mutex<Vec<String>> = Mutex::default();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(PER_SERVER, Ordering::SeqCst);
                    if at >= count {
                        return;
                    }
                    // a server's memory store copies itself on every push, so each takes a few repositories only
                    let exclusive = (at / PER_SERVER) % 3 == 2;
                    let env = match exclusive {
                        true => common::start_exclusive_server(),
                        false => common::start_default_server(),
                    };
                    for seed in at..(at + PER_SERVER).min(count) {
                        let (outcome, case) = one(from + seed, &env, exclusive);
                        *tally.lock().unwrap().entry(outcome).or_default() += 1;
                        if !matches!(outcome, Outcome::Completed | Outcome::Refused) {
                            wrong.lock().unwrap().push(case);
                        } else if std::env::var_os("PYN_CONVERT_SHOW").is_some() {
                            eprintln!("{case}");
                        }
                    }
                }
            });
        }
    });
    let (tally, wrong) = (tally.into_inner().unwrap(), wrong.into_inner().unwrap());
    eprintln!("{count} histories from seed {from}: {tally:?}");
    let shown: Vec<&String> = wrong.iter().take(20).collect();
    for case in &shown {
        eprintln!("{case}\n");
    }
    assert!(wrong.is_empty(), "{} of {count} went wrong", wrong.len());
}

const BOTH_LOCKED: &[u8] =
    b"[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"art/\", \"Art/\"]\n";

fn empty(env: &Env, name: &str) -> PathBuf {
    let dir = env.dir(name);
    git(&dir, &["init", "-q", "-b", "main"]);
    dir
}

fn on(dir: &Path, branch: &str) {
    git(dir, &["checkout", "-q", "-f", branch]);
}

fn delete(dir: &Path, path: &str) {
    git(dir, &["rm", "-q", path]);
    git(dir, &["commit", "-q", "-m", "delete"]);
}

/// Deletes `from` and adds `to` with other content, as one commit.
fn respell(dir: &Path, from: &str, to: &str, bytes: &[u8]) {
    git(dir, &["rm", "-q", from]);
    commit(dir, to, bytes, "respell");
}

/// The move completes, with the branch tips of `dir` on the server.
fn moved(env: &Env, dir: &Path) {
    let out = convert(env, dir, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let tips = git(
        dir,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
    );
    let names: Vec<String> = server_heads(env, NEW).into_keys().collect();
    assert_eq!(names, tips.lines().collect::<Vec<_>>());
}

/// The move is refused with nothing on the server, and says each of `needles`.
fn refused(env: &Env, dir: &Path, needles: &[&str]) {
    let out = convert(env, dir, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    for needle in needles.iter().chain(&["nothing was changed"]) {
        assert!(err.contains(needle), "{needle}: {err}");
    }
    let route = format!("/v1/repos/{NEW}/branches");
    let gone = get(env, &route).status().as_u16() == 404;
    assert!(gone || server_heads(env, NEW).is_empty(), "{err}");
}

#[test]
fn a_file_changed_before_a_fork_and_a_merge_is_moved_into_a_locking_repository() {
    let env = empty_locking_repository();
    let dir = empty(&env, "edit-fork-merge");
    commit(&dir, "hero.png", b"1", "art");
    commit(&dir, "hero.png", b"2", "art again");
    side_branch(&dir, "side", "f.txt", b"f");
    commit(&dir, "g.txt", b"g", "main moves");
    merge_and_drop(&dir, "side");
    moved(&env, &dir);
}

#[test]
fn a_file_changed_after_a_fork_is_moved_into_a_locking_repository() {
    let env = empty_locking_repository();
    let dir = empty(&env, "fork-edit-merge");
    commit(&dir, "hero.png", b"1", "art");
    side_branch(&dir, "side", "f.txt", b"f");
    commit(&dir, "hero.png", b"2", "art again");
    merge_and_drop(&dir, "side");
    moved(&env, &dir);
}

#[test]
fn a_locked_file_added_and_changed_before_a_merge_is_moved() {
    let env = common::start_empty();
    let dir = locked_art(&env, "own-policy", |_| {});
    commit(&dir, "art/y", b"1", "new art");
    commit(&dir, "art/y", b"2", "new art again");
    side_branch(&dir, "side", "f2.txt", b"f");
    commit(&dir, "g.txt", b"g", "main moves");
    merge_and_drop(&dir, "side");
    moved(&env, &dir);
}

#[test]
fn a_file_deleted_before_its_path_is_locked_and_added_again_is_moved() {
    let env = common::start_empty();
    let dir = plain(&env, "again");
    commit(&dir, "art/x", b"1", "art");
    side_branch(&dir, "side", "f.txt", b"f");
    commit(&dir, "g.txt", b"g", "main moves");
    merge_and_drop(&dir, "side");
    delete(&dir, "art/x");
    commit(&dir, POLICY, ART_LOCKED, "lock art");
    commit(&dir, "art/x", b"2", "art again");
    moved(&env, &dir);
}

#[test]
fn more_merges_than_a_push_holds_are_moved() {
    let env = common::start_empty();
    let dir = plain(&env, "merges");
    for n in 0..400 {
        side_branch(&dir, "side", &format!("s{n}.txt"), b"f");
        merge_and_drop(&dir, "side");
    }
    moved(&env, &dir);
}

#[test]
fn several_hundred_merges_of_main_into_a_side_branch_are_moved() {
    let env = common::start_empty();
    let dir = plain(&env, "ladder");
    git(&dir, &["checkout", "-q", "-b", "side"]);
    for n in 0..300 {
        on(&dir, "main");
        commit(&dir, &format!("m{n}.txt"), b"m", "main work");
        on(&dir, "side");
        commit(&dir, &format!("s{n}.txt"), b"s", "side work");
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "merge main", "main"],
        );
    }
    on(&dir, "main");
    git(
        &dir,
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );
    moved(&env, &dir);
}

#[test]
fn several_hundred_merges_crossing_between_two_branches_are_moved() {
    let env = common::start_empty();
    let dir = plain(&env, "cross");
    git(&dir, &["checkout", "-q", "-b", "side"]);
    for n in 0..150 {
        on(&dir, "main");
        commit(&dir, &format!("m{n}.txt"), b"m", "main work");
        on(&dir, "side");
        commit(&dir, &format!("s{n}.txt"), b"s", "side work");
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "side takes main", "main"],
        );
        on(&dir, "main");
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "main takes side", "side"],
        );
    }
    moved(&env, &dir);
}

/// The paths of the git commit `rev`, as spelled.
fn git_paths(dir: &Path, rev: &str) -> BTreeSet<String> {
    git(dir, &["ls-tree", "-r", "--name-only", rev])
        .lines()
        .map(str::to_string)
        .filter(|p| p != POLICY)
        .collect()
}

/// Whether `head` or one of the few server commits of its own below it holds exactly `paths`.
fn ends_with_paths(held: &Held, head: &str, paths: &BTreeSet<String>) -> bool {
    let mut at = head.to_string();
    for _ in 0..4 {
        let (commit, files) = &held.commits[&at];
        let here: BTreeSet<String> = files
            .iter()
            .map(|(p, ..)| p.clone())
            .filter(|p| p != POLICY)
            .collect();
        if here == *paths {
            return true;
        }
        match commit.parents.first() {
            Some(parent) => at = parent.to_hex(),
            None => return false,
        }
    }
    false
}

#[test]
fn a_case_rename_on_a_branch_that_merges_main_is_refused_when_locked_and_moved_with_its_spelling_when_not()
 {
    // (name, fork one commit before the lock, file renamed in its case, refused)
    let cases = [
        ("after", false, "art/x", "art/X", true),
        ("before", true, "art/x", "art/X", true),
        ("shared", false, "a.txt", "A.txt", false),
    ];
    for (name, before_lock, from, to, refused) in cases {
        let env = common::start_empty();
        let dir = locked_art(&env, name, |_| {});
        let base = if before_lock { "HEAD~1" } else { "HEAD" };
        git(&dir, &["checkout", "-q", "-b", "side", base]);
        git(&dir, &["mv", from, to]);
        git(&dir, &["commit", "-q", "-m", "case rename"]);
        on(&dir, "main");
        commit(&dir, "other.txt", b"o", "main work");
        on(&dir, "side");
        git(
            &dir,
            &["merge", "-q", "--no-ff", "-m", "merge main", "main"],
        );
        on(&dir, "main");
        let out = convert(&env, &dir, &MAIN);
        let err = String::from_utf8_lossy(&out.stderr);
        if refused {
            assert_eq!(out.status.code(), Some(128), "{name}: {err}");
            for needle in ["branch 'side'", from, "nothing was changed"] {
                assert!(err.contains(needle), "{name}: {needle}: {err}");
            }
            let route = format!("/v1/repos/{NEW}/branches");
            assert_eq!(get(&env, &route).status().as_u16(), 404, "{err}");
            continue;
        }
        assert!(out.status.success(), "{name}: {err}");
        let held = held(&env, NEW);
        for branch in ["main", "side"] {
            let paths = git_paths(&dir, branch);
            assert!(
                ends_with_paths(&held, &held.heads[branch], &paths),
                "{name}: {branch} is not as in git: {paths:?}"
            );
        }
        assert!(git_paths(&dir, "side").contains(to), "{name}");
    }
}

#[test]
fn nine_policy_commits_that_each_lock_existing_files_are_moved_without_commits_of_the_servers_own()
{
    let env = common::start_empty();
    let dir = plain(&env, "nine");
    for n in 1..=9 {
        commit(&dir, &format!("d{n}/x"), b"1", "folder");
    }
    for n in 1..=9 {
        let folders: Vec<String> = (1..=n).map(|d| format!("\"d{d}/\"")).collect();
        let policy = format!(
            "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [{}]\n",
            folders.join(", ")
        );
        commit(&dir, POLICY, policy.as_bytes(), "lock one more");
    }
    commit(&dir, "last.txt", b"l", "after");
    moved(&env, &dir);
    let held = held(&env, NEW);
    let mut at = held.heads["main"].clone();
    let mut own = 0;
    while !String::from_utf8_lossy(&held.commits[&at].0.message).starts_with("after") {
        own += 1;
        at = held.commits[&at].0.parents[0].to_hex();
    }
    assert_eq!(own, 0, "a first push adds no commit of the server's own");
}

#[test]
fn a_move_that_stops_part_way_deletes_its_temporary_branches_and_says_what_is_left() {
    let env = common::start_empty();
    let dir = plain(&env, "left");
    commit(&dir, "art/x", b"1", "art");
    git(&dir, &["checkout", "-q", "-b", "side"]);
    for n in 0..3 {
        commit(&dir, &format!("s{n}.txt"), b"s", "side work");
    }
    on(&dir, "main");
    commit(&dir, "m.txt", b"m", "main work");
    merge_and_drop(&dir, "side");
    commit(&dir, POLICY, ART_LOCKED, "lock art");
    commit(&dir, "art/x", b"2", "change a locked file");
    let args = ["--repo", NEW, "convert", "--home", "pyn", "--yes"];
    let args = [&args[..], &MAIN].concat();
    let vars = [("PYN_TEST_CONVERT", "commits=2 force")];
    let out = env.run_with_vars(&dir, "alice", &args, "UTC", &vars);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("Deleted the temporary branches pyn-convert-1"),
        "{err}"
    );
    let names: Vec<String> = server_heads(&env, NEW).into_keys().collect();
    assert_eq!(names, ["main"], "{err}");
    for needle in ["To start again", "repo delete"] {
        assert!(err.contains(needle), "{needle}: {err}");
    }
}

/// A branch shares the policy file and is merged, work follows, then the branch unshares it and is merged again.
fn shared_for_a_while(env: &Env, name: &str, between: usize) -> PathBuf {
    let dir = plain(env, name);
    commit(&dir, "a.txt", b"a", "first");
    git(&dir, &["checkout", "-q", "-b", "tune"]);
    let shares = b"[meta]\ndefault = \"shared\"\n[shared]\npaths = [\".pyn/pyn.toml\"]\n";
    commit(&dir, POLICY, shares, "share the policy");
    on(&dir, "main");
    git(&dir, &["merge", "-q", "--no-ff", "-m", "merge", "tune"]);
    for n in 0..between {
        side_branch(&dir, "work", &format!("w{n}.txt"), b"w");
        merge_and_drop(&dir, "work");
    }
    git(&dir, &["checkout", "-q", "tune"]);
    let shared = b"[meta]\ndefault = \"shared\"\n";
    commit(&dir, POLICY, shared, "unshare the policy");
    on(&dir, "main");
    merge_and_drop(&dir, "tune");
    dir
}

#[test]
fn a_push_that_would_end_on_a_shared_policy_file_is_never_sent() {
    let env = common::start_empty();
    for (name, between, setting) in [("long", 60, ""), ("short", 3, "commits=2")] {
        let dir = shared_for_a_while(&env, name, between);
        let vars = [("PYN_TEST_CONVERT", setting)];
        let run = |repo: &str| {
            let args = ["--repo", repo, "convert", "--home", "pyn", "--yes"];
            let args = [&args[..], &MAIN].concat();
            env.run_with_vars(&dir, "alice", &args, "UTC", &vars)
        };
        // a repository that exists takes no push holding both merges
        let existing = format!("alice/{name}-there");
        create(&env, &existing);
        let out = run(&existing);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{name}: {err}");
        assert!(err.contains("nothing was changed"), "{name}: {err}");
        assert!(server_heads(&env, &existing).is_empty(), "{name}: {err}");
        assert!(!dir.join(".pyn/local_only").exists(), "{name}: {err}");
        // a new one takes the history as one import, which ends unshared
        let new = format!("alice/{name}");
        let out = run(&new);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}: {err}");
        assert!(server_heads(&env, &new).contains_key("main"), "{name}");
    }
}

#[test]
fn a_file_added_and_changed_on_an_unmerged_branch_is_moved_into_a_locking_repository() {
    let env = empty_locking_repository();
    let dir = empty(&env, "unmerged");
    commit(&dir, "f.txt", b"f", "first");
    git(&dir, &["checkout", "-q", "-b", "side"]);
    commit(&dir, "y.png", b"1", "art");
    commit(&dir, "y.png", b"2", "art again");
    on(&dir, "main");
    commit(&dir, "g.txt", b"g", "main");
    moved(&env, &dir);
}

#[test]
fn a_new_spelling_in_the_push_that_adds_the_file_is_moved_into_a_locking_repository() {
    let env = empty_locking_repository();
    let dir = empty(&env, "renamed");
    commit(&dir, "y.png", b"1", "art");
    git(&dir, &["mv", "y.png", "Y.png"]);
    git(&dir, &["commit", "-q", "-m", "case rename"]);
    commit(&dir, "g.txt", b"g", "main");
    moved(&env, &dir);
}

/// Seed 218 of the first random run, which stopped part way.
#[test]
fn a_merge_of_the_policy_into_a_branch_with_another_spelling_is_refused_before_anything_is_sent() {
    let env = common::start_empty();
    let dir = plain(&env, "seed-218");
    commit(&dir, "Art/x", b"0", "main writes Art/x");
    git(&dir, &["checkout", "-q", "-b", "b1"]);
    respell(&dir, "Art/x", "art/x", b"2");
    on(&dir, "main");
    commit(&dir, POLICY, BOTH_LOCKED, "policy");
    on(&dir, "b1");
    git(&dir, &["merge", "-q", "--no-ff", "-m", "merge", "main"]);
    commit(&dir, "art/y", b"5", "art");
    commit(&dir, "art/y", b"6", "art again");
    on(&dir, "main");
    commit(&dir, "s.txt", b"7", "shared");
    let line = format!(
        "branch 'b1': commit {} merges a change to Art/x",
        short(&dir, "b1~2")
    );
    refused(&env, &dir, &[&line, "pyn branch -D"]);
    git(&dir, &["branch", "-q", "-D", "b1"]);
    moved(&env, &dir);
}

/// Seed 1622 of the first random run, which stopped part way.
#[test]
fn a_merge_of_another_version_into_a_branch_that_respells_it_is_refused_before_anything_is_sent() {
    let env = common::start_empty();
    let dir = plain(&env, "seed-1622");
    git(&dir, &["branch", "b1"]);
    commit(&dir, "art/x", b"1", "main writes art/x");
    on(&dir, "b1");
    commit(&dir, "art/y", b"2", "b1 writes art/y");
    commit(&dir, "art/x", b"3", "b1 writes art/x");
    respell(&dir, "art/x", "Art/x", b"4");
    commit(&dir, "Art/x", b"5", "b1 writes Art/x");
    on(&dir, "main");
    commit(&dir, POLICY, BOTH_LOCKED, "policy");
    on(&dir, "b1");
    commit(&dir, "s.txt", b"7", "shared");
    git(
        &dir,
        &[
            "merge", "-q", "--no-ff", "-X", "ours", "-m", "merge", "main",
        ],
    );
    on(&dir, "main");
    commit(&dir, "b/z", b"9", "main writes b/z");
    let line = format!(
        "branch 'b1': commit {} merges a change to art/x",
        short(&dir, "b1")
    );
    refused(&env, &dir, &[&line, "pyn branch -D"]);
    git(&dir, &["branch", "-q", "-D", "b1"]);
    moved(&env, &dir);
}

/// Commits what is staged with the header that says `path` is its version `number` again.
fn commit_restoring(dir: &Path, path: &str, number: u64, bytes: &[u8]) {
    commit(dir, path, bytes, "restore");
    let body = git(dir, &["cat-file", "commit", "HEAD"]);
    let (headers, message) = body.split_once("\n\n").unwrap();
    let (name, value) = restored_header(path, number);
    let (name, value) = (String::from_utf8(name), String::from_utf8(value));
    let body = format!(
        "{headers}\n{} {}\n\n{message}",
        name.unwrap(),
        value.unwrap()
    );
    commit_raw(dir, &body);
}

#[test]
fn a_restored_version_is_sent_in_a_push_before_the_restore() {
    let env = empty_locking_repository();
    let dir = empty(&env, "restored");
    commit(&dir, "hero.png", b"1", "art");
    delete(&dir, "hero.png");
    commit_restoring(&dir, "hero.png", 1, b"1");
    commit(&dir, "src.txt", b"s", "shared");
    moved(&env, &dir);
}

#[test]
fn a_restore_the_server_cannot_check_is_refused_before_anything_is_sent() {
    let env = empty_locking_repository();
    let dir = empty(&env, "unknown");
    commit(&dir, "hero.png", b"1", "art");
    delete(&dir, "hero.png");
    commit_restoring(&dir, "hero.png", 7, b"1");
    let line = format!(
        "commit {} says it restores an older hero.png",
        short(&dir, "main")
    );
    refused(&env, &dir, &[&line]);
}

#[test]
fn a_merge_of_an_ancestor_after_a_policy_is_moved() {
    let env = common::start_empty();
    let dir = empty(&env, "ancestor");
    commit(
        &dir,
        POLICY,
        b"[exclusive]\npaths = [\"**/*.png\"]\n",
        "policy",
    );
    commit(&dir, "hero.png", b"1", "art");
    let merge = git(
        &dir,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-p",
            "HEAD~1",
            "-m",
            "merge",
        ],
    );
    git(&dir, &["reset", "-q", "--hard", merge.trim()]);
    moved(&env, &dir);
}

#[test]
fn a_file_locked_from_its_start_is_moved_with_more_history_than_a_push_holds() {
    let env = common::start_empty();
    let dir = empty(&env, "locked-first");
    commit(&dir, POLICY, ART_LOCKED, "policy");
    commit(&dir, "art/x", b"1", "art");
    let tip = git(&dir, &["rev-parse", "main"]);
    let mut stream = String::new();
    for n in 0..2100 {
        let from = match n {
            0 => format!("from {tip}"),
            _ => String::new(),
        };
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter C <c@x> {n} +0000\ndata 2\nc\n{from}M 100644 inline f.txt\ndata <<E\n{n}\nE\n\n"
        ));
    }
    fast_import(&dir, &stream);
    moved(&env, &dir);
}

#[test]
fn a_search_that_is_given_up_says_so() {
    let env = empty_locking_repository();
    let dir = empty(&env, "given-up");
    commit(&dir, "hero.png", b"1", "art");
    side_branch(&dir, "side", "hero.png", b"2");
    commit(&dir, "hero.png", b"3", "art on main");
    let args = [
        "--repo",
        NEW,
        "convert",
        "--home",
        "pyn",
        "--yes",
        "--default-branch",
        "main",
    ];
    let vars = [("PYN_TEST_CONVERT", "seconds=0")];
    let out = env.run_with_vars(&dir, "alice", &args, "UTC", &vars);
    let err = String::from_utf8_lossy(&out.stderr);
    for needle in ["was given up, so there may be one", "nothing was changed"] {
        assert!(err.contains(needle), "{needle}: {err}");
    }
    assert!(server_heads(&env, NEW).is_empty(), "{err}");
}

#[test]
fn a_refusal_lists_ten_branches_and_how_many_more() {
    let env = empty_locking_repository();
    let dir = empty(&env, "branches");
    commit(&dir, "hero.png", b"1", "art");
    for n in 10..23 {
        side_branch(
            &dir,
            &format!("b{n}"),
            "hero.png",
            format!("{n}").as_bytes(),
        );
    }
    let out = convert(&env, &dir, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(err.matches("\n  branch '").count(), 10, "{err}");
    // the first branch goes with the commit that adds the file
    assert!(err.contains("\n  and 2 more branches"), "{err}");
    assert!(server_heads(&env, NEW).is_empty(), "{err}");
}

#[test]
fn branch_names_that_clash_on_the_server_are_refused_before_anything_is_sent() {
    let env = common::start_empty();
    let dir = plain(&env, "folder");
    git(&dir, &["branch", "release/1.0"]);
    let as_release = ["--default-branch", "release", "--default-from", "main"];
    let at = plain(&env, "at");
    git(&at, &["update-ref", "refs/heads/@", "HEAD"]);
    for (dir, flags, needle) in [
        (
            &dir,
            &as_release[..],
            "no branch 'release/1.0' beside one named 'release'",
        ),
        (&at, &MAIN[..], "no branch named '@'"),
    ] {
        let out = convert(&env, dir, flags);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(128), "{err}");
        assert!(
            err.contains(needle) && err.contains("Nothing was changed"),
            "{err}"
        );
        let route = format!("/v1/repos/{NEW}/branches");
        assert_eq!(get(&env, &route).status().as_u16(), 404);
    }
}

#[test]
fn a_server_with_older_rules_for_a_push_is_refused_before_anything_is_sent() {
    let env = common::start_without_packed();
    let dir = plain(&env, "old-server");
    let out = convert(&env, &dir, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    for needle in [
        "0.4.6 or newer",
        "is 0.3.0; upgrade it",
        "Nothing was changed",
    ] {
        assert!(err.contains(needle), "{needle}: {err}");
    }
    let route = format!("/v1/repos/{NEW}/branches");
    assert_eq!(get(&env, &route).status().as_u16(), 404);
}

#[test]
fn one_path_in_two_spellings_is_refused_naming_both() {
    let env = common::start_empty();
    let dir = plain(&env, "spellings");
    commit(&dir, "hero.PNG", b"1", "art");
    respell(&dir, "hero.PNG", "hero.png", b"2");
    let line = format!(
        "default branch 'main': commit {} adds hero.png where hero.PNG is, or was with other content",
        short(&dir, "main")
    );
    refused(&env, &dir, &[&line, "a path has one spelling"]);
}

#[test]
fn names_the_server_does_not_take_are_refused_before_anything_is_sent() {
    let env = common::start_empty();
    let device = plain(&env, "device");
    commit(&device, "docs/aux.txt", b"1", "a Windows device");
    let line = format!("commit {}", git(&device, &["rev-parse", "main"]).trim());
    refused(&env, &device, &[&line, "docs/aux.txt"]);

    let local = plain(&env, "local");
    commit(&local, ".pyn/local_only/x", b"1", "local state");
    git(&local, &["rm", "-q", "--cached", ".pyn/local_only/x"]);
    git(&local, &["commit", "-q", "-m", "untrack"]);
    refused(&env, &local, &[".pyn/local_only/x"]);

    let long = plain(&env, "long");
    let branch = format!("{}/{}", "a".repeat(120), "b".repeat(120));
    git(&long, &["branch", &branch]);
    let out = convert(&env, &long, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no branch named") && err.contains("Nothing was changed"),
        "{err}"
    );
}

#[test]
#[ignore = "timing run: cargo test -- --ignored a_large_tree_with_many_merges"]
fn a_large_tree_with_many_merges() {
    let files = setting("PYN_CONVERT_FILES", 5000);
    let merges = setting("PYN_CONVERT_MERGES", 500);
    let env = empty_locking_repository();
    let dir = empty(&env, "large");
    let mut s = String::from("blob\nmark :1\ndata 1\nx\n");
    s.push_str("commit refs/heads/main\nmark :2\ncommitter C <c@x> 1 +0000\ndata 2\nr\n");
    for n in 0..files {
        s.push_str(&format!(
            "M 100644 :1 d{}/e{}/file{n}.txt\n",
            n % 50,
            n % 400
        ));
    }
    s.push_str("M 100644 :1 hero.png\n\n");
    let mut tip = 2;
    for m in 0..merges {
        let side = tip + 1;
        let body = format!("M 100644 inline s.txt\ndata <<E\n{m}\nE\n\n");
        s.push_str(&format!("commit refs/heads/side\nmark :{side}\ncommitter C <c@x> {} +0000\ndata 2\ns\nfrom :{tip}\n{body}", m + 2));
        tip = side + 1;
        s.push_str(&format!("commit refs/heads/main\nmark :{tip}\ncommitter C <c@x> {} +0000\ndata 2\nm\nfrom :{}\nmerge :{side}\n{body}", m + 2, side - 1));
    }
    s.push_str(&format!("commit refs/heads/main\ncommitter C <c@x> 99999 +0000\ndata 2\nh\nfrom :{tip}\nM 100644 inline hero.png\ndata 2\nhh\n\n"));
    fast_import(&dir, &s);
    git(&dir, &["branch", "-q", "-D", "side"]);
    let at = std::time::Instant::now();
    refused(&env, &dir, &["changes hero.png"]);
    eprintln!(
        "{files} files, {merges} merges: refused in {:?}",
        at.elapsed()
    );
}
