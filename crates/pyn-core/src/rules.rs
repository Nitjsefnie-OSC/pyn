use std::collections::HashMap;

use globset::{GlobBuilder, GlobMatcher};
use pyn_object::path_key;
use serde::{Deserialize, Serialize};

use crate::error::{PynError, Result};
use crate::repo;
use crate::types::RepoPath;

/// Collaboration policy for a path, not a file-type classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Shared,
    Exclusive,
}

/// Where a repository keeps its policy file.
pub const POLICY_PATH: &str = ".pyn/pyn.toml";

/// The starter policy with `[meta] default` set to `default`; the first `default = ` line is the one in `[meta]`.
pub fn starter_policy(default: Mode) -> String {
    let word = match default {
        Mode::Shared => "shared",
        Mode::Exclusive => "exclusive",
    };
    DEFAULT_INITIAL_POLICY.replacen("default = \"shared\"", &format!("default = \"{word}\""), 1)
}

/// The policy a new repository starts with when the operator configures none: shared, with the unmergeable kinds locked.
pub const DEFAULT_INITIAL_POLICY: &str = r#"# Collaboration policy: which paths are shared (merged, edited concurrently) and which are exclusive
# (one editor at a time, through a lock). A path no entry covers uses `default`.
# Most specific wins: an exact file, then a glob, then a folder (the deepest folder wins).
# Between two globs, exclusive wins. See docs/concepts/pyn-toml.md.
[meta]
default = "shared"

# File kinds that cannot be merged are exclusive. Add or remove entries as your project needs.
[exclusive]
paths = [
  # Policy for this file itself: an exact entry beats the `**/*.toml` glob below.
  ".pyn/pyn.toml",

  # 3D models and art
  "**/*.obj",
  "**/*.fbx",
  "**/*.blend",
  "**/*.glb",
  "**/*.psd",
  "**/*.kra",
  "**/*.ai",

  # Images
  "**/*.png",
  "**/*.jpg",
  "**/*.jpeg",
  "**/*.tga",
  "**/*.exr",
  "**/*.tif",
  "**/*.tiff",

  # Audio and video
  "**/*.wav",
  "**/*.mp3",
  "**/*.ogg",
  "**/*.flac",
  "**/*.mp4",
  "**/*.mov",

  # Engine assets
  "**/*.uasset",
  "**/*.umap",

  # Archives and documents
  "**/*.zip",
  "**/*.7z",
  "**/*.rar",
  "**/*.docx",
  "**/*.xlsx",
  "**/*.pptx",
  "**/*.pdf",

  # Compiled
  "**/*.dll",
  "**/*.exe",
  "**/*.so",
  "**/*.dylib",
  "**/*.a",
  "**/*.lib",
]

# An example of a shared kind; `.pyn/pyn.toml` above is the exception to this glob.
[shared]
paths = [
  "**/*.toml",
]
"#;

/// The largest policy file the server reads or parses.
pub const MAX_POLICY_BYTES: u64 = 1 << 20;

pub fn policy_too_large() -> PynError {
    PynError::InvalidRules(format!(
        "{POLICY_PATH} is larger than {MAX_POLICY_BYTES} bytes"
    ))
}

/// Parsed `pyn.toml`; see docs/concepts/pyn-toml.md.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    meta: Meta,
    #[serde(default)]
    exclusive: Section,
    #[serde(default)]
    shared: Section,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Meta {
    #[serde(default = "default_mode")]
    default: Mode,
    max_locks_per_user: Option<u32>,
    max_lease_hours: Option<u32>,
    exclusive_read_only: Option<bool>,
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            default: default_mode(),
            max_locks_per_user: None,
            max_lease_hours: None,
            exclusive_read_only: None,
        }
    }
}

fn default_mode() -> Mode {
    Mode::Exclusive
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    #[serde(default)]
    paths: Vec<String>,
}

/// Precedence, most specific first: exact file, glob (`exclusive` wins a conflict), deepest folder,
/// `meta.default`. The same entry in both lists is a load error.
#[derive(Debug, Clone)]
pub struct Rules {
    default: Mode,
    max_locks: Option<u32>,
    max_lease_hours: Option<u32>,
    exclusive_read_only: Option<bool>,
    exact: HashMap<String, (Mode, usize)>,
    /// Exact entries by `path_key`, `exclusive` winning.
    exact_keys: HashMap<String, (Mode, usize)>,
    /// Folder entries stored NFC with a trailing `/`.
    dirs: Vec<(String, Mode, usize)>,
    globs: Vec<(GlobMatcher, Mode, usize)>,
    /// The globs again with their extension folded, matched against a path's `path_key`.
    key_globs: Vec<GlobMatcher>,
    /// Every entry as written, exclusive list first; the `usize` in the maps above indexes it.
    entries: Vec<RuleEntry>,
}

/// One `pyn.toml` path entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleEntry {
    pub pattern: String,
    pub mode: Mode,
}

/// The mode a path gets and the entry that decided it; `rule` is `None` when the default or the policy file's own rule did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathMatch {
    pub mode: Mode,
    pub rule: Option<usize>,
}

enum Entry<'a> {
    Exact(&'a str),
    Dir(&'a str),
    Glob(&'a str),
}

fn classify(raw: &str) -> Result<Entry<'_>> {
    let bad = |why: &str| PynError::InvalidRules(format!("{raw:?}: {why}"));
    if raw.is_empty() {
        return Err(bad("empty entry"));
    }
    if raw.starts_with('/') || raw.starts_with("./") || raw.contains('\\') || raw.contains('\0') {
        return Err(bad(
            "paths are repo-relative with '/' separators and no leading '/' or './'",
        ));
    }
    if raw.split('/').any(|seg| seg == ".." || seg == ".") {
        return Err(bad("'.' and '..' segments are not allowed"));
    }
    let is_glob = raw.contains(['*', '?', '[', '{']);
    if raw.ends_with('/') {
        if is_glob || raw == "/" {
            return Err(bad("a folder entry cannot contain glob characters"));
        }
        return Ok(Entry::Dir(raw));
    }
    Ok(if is_glob {
        Entry::Glob(raw)
    } else {
        Entry::Exact(raw)
    })
}

impl Rules {
    pub fn with_default(default: Mode) -> Self {
        Self {
            default,
            max_locks: None,
            max_lease_hours: None,
            exclusive_read_only: None,
            exact: HashMap::new(),
            exact_keys: HashMap::new(),
            dirs: Vec::new(),
            globs: Vec::new(),
            key_globs: Vec::new(),
            entries: Vec::new(),
        }
    }

    pub fn empty() -> Self {
        Self::with_default(default_mode())
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        if text.len() as u64 > MAX_POLICY_BYTES {
            return Err(policy_too_large());
        }
        let file: ConfigFile =
            toml::from_str(text).map_err(|e| PynError::InvalidRules(e.to_string()))?;
        let mut rules = Self::with_default(file.meta.default);
        rules.exclusive_read_only = file.meta.exclusive_read_only;
        rules.max_locks = file
            .meta
            .max_locks_per_user
            .map(|n| repo::validate_max_locks(n).map_err(|e| PynError::InvalidRules(e.to_string())))
            .transpose()?;
        rules.max_lease_hours = match file.meta.max_lease_hours {
            Some(h) if !(1..=repo::MAX_HOLD_HOURS).contains(&h) => {
                return Err(PynError::InvalidRules(format!(
                    "max_lease_hours is 1 to {}",
                    repo::MAX_HOLD_HOURS
                )));
            }
            h => h,
        };
        for (mode, section) in [
            (Mode::Exclusive, &file.exclusive),
            (Mode::Shared, &file.shared),
        ] {
            for raw in &section.paths {
                rules.add(raw, mode)?;
            }
        }
        rules.dirs.sort_by_key(|(d, ..)| std::cmp::Reverse(d.len()));
        Ok(rules)
    }

    fn add(&mut self, raw: &str, mode: Mode) -> Result<()> {
        let dup = |other: Mode| {
            (other != mode).then(|| {
                PynError::InvalidRules(format!("{raw:?} is listed as both exclusive and shared"))
            })
        };
        let index = self.entries.len();
        match classify(raw)? {
            Entry::Exact(p) => {
                if let Some((prev, _)) = self.exact.get(p) {
                    dup(*prev).map_or(Ok(()), Err)?;
                    return Ok(());
                }
                self.exact.insert(p.to_string(), (mode, index));
                let by_key = self.exact_keys.entry(path_key(p)).or_insert((mode, index));
                if mode == Mode::Exclusive {
                    *by_key = (mode, index);
                }
            }
            Entry::Dir(d) => {
                let d = path_key(d);
                if let Some((_, prev, _)) = self.dirs.iter().find(|(x, ..)| *x == d) {
                    dup(*prev).map_or(Ok(()), Err)?;
                    return Ok(());
                }
                self.dirs.push((d, mode, index));
            }
            Entry::Glob(g) => {
                let compile = |g: &str| {
                    GlobBuilder::new(g)
                        .literal_separator(true)
                        .build()
                        .map(|glob| glob.compile_matcher())
                        .map_err(|e| PynError::InvalidRules(format!("{raw:?}: {e}")))
                };
                self.globs.push((compile(g)?, mode, index));
                self.key_globs.push(compile(&path_key(g))?);
            }
        }
        self.entries.push(RuleEntry {
            pattern: raw.to_string(),
            mode,
        });
        Ok(())
    }

    pub fn default_mode(&self) -> Mode {
        self.default
    }

    /// `meta.max_locks_per_user`, when the file sets it.
    pub fn max_locks_per_user(&self) -> Option<u32> {
        self.max_locks
    }

    /// `meta.max_lease_hours`: how long one lock may be held in all, renewals included, when the file sets it.
    pub fn max_lease_hours(&self) -> Option<u32> {
        self.max_lease_hours
    }

    pub fn max_lease(&self) -> Option<chrono::Duration> {
        self.max_lease_hours
            .map(|h| chrono::Duration::hours(i64::from(h)))
    }

    /// `meta.exclusive_read_only`, when the file sets it.
    pub fn exclusive_read_only(&self) -> Option<bool> {
        self.exclusive_read_only
    }

    /// The entries as written: the `exclusive` list, then the `shared` list.
    pub fn entries(&self) -> &[RuleEntry] {
        &self.entries
    }

    /// The policy file is always exclusive, whatever the entries say (decision #2702).
    pub fn mode_for(&self, path: &RepoPath) -> Mode {
        self.matching(path).mode
    }

    /// The mode of `path` and the entry that decided it.
    pub fn matching(&self, path: &RepoPath) -> PathMatch {
        let policy = path.as_str() == POLICY_PATH;
        let found = self
            .listed(path)
            .filter(|m| !policy || m.mode == Mode::Exclusive);
        found.unwrap_or(PathMatch {
            mode: if policy {
                Mode::Exclusive
            } else {
                self.default
            },
            rule: None,
        })
    }

    /// Refuses a new policy that shares the policy file; a stored one still loads.
    pub fn check_new(&self) -> Result<()> {
        let path = RepoPath::from_stored(POLICY_PATH)?;
        let shared = self.listed(&path).filter(|m| m.mode == Mode::Shared);
        match shared
            .and_then(|m| m.rule)
            .and_then(|i| self.entries.get(i))
        {
            None => Ok(()),
            Some(entry) => Err(PynError::InvalidRules(format!(
                "{POLICY_PATH} cannot be shared for now, and {:?} under [shared] covers it: remove that entry, or \
                 list {POLICY_PATH} under [exclusive]",
                entry.pattern
            ))),
        }
    }

    fn listed(&self, path: &RepoPath) -> Option<PathMatch> {
        let p = path.as_str();
        let hit = |mode, index| {
            Some(PathMatch {
                mode,
                rule: Some(index),
            })
        };
        let key = path_key(p);
        if let Some((mode, index)) = self.exact.get(p).or_else(|| self.exact_keys.get(&key)) {
            return hit(*mode, *index);
        }
        let mut glob_hit = None;
        for ((matcher, mode, index), by_key) in self.globs.iter().zip(&self.key_globs) {
            if matcher.is_match(p) || by_key.is_match(&key) {
                if *mode == Mode::Exclusive {
                    return hit(*mode, *index);
                }
                glob_hit.get_or_insert((*mode, *index));
            }
        }
        if let Some((mode, index)) = glob_hit {
            return hit(mode, index);
        }
        // `dirs` is sorted deepest-first.
        self.dirs
            .iter()
            .find(|(d, ..)| key.starts_with(d.as_str()))
            .and_then(|(_, mode, index)| hit(*mode, *index))
    }
}

/// A glob over repo paths with the `pyn.toml` glob semantics (`*` stays within a segment, `**` crosses them).
/// A pattern without `/` matches at any depth; a trailing `/` means everything under that folder.
#[derive(Debug, Clone)]
pub struct PathFilter(GlobMatcher, Option<String>);

impl PathFilter {
    pub fn new(pattern: &str) -> Result<Self> {
        let bad = |why: &str| PynError::InvalidRequest(format!("filter {pattern:?}: {why}"));
        if pattern.is_empty() {
            return Err(bad("empty pattern"));
        }
        if pattern.starts_with('/')
            || pattern.starts_with("./")
            || pattern.contains(['\\', '\0'])
            || pattern.split('/').any(|seg| seg == ".." || seg == ".")
        {
            return Err(bad("patterns are repo-relative with '/' separators"));
        }
        let anchored = if pattern.ends_with('/') {
            format!("{pattern}**")
        } else if pattern.contains('/') {
            pattern.to_string()
        } else {
            format!("**/{pattern}")
        };
        let glob = GlobBuilder::new(&anchored)
            .literal_separator(true)
            .build()
            .map_err(|e| bad(&e.to_string()))?;
        let folder = pattern.ends_with('/') && !pattern.contains(['*', '?', '[', ']', '{', '}']);
        Ok(Self(
            glob.compile_matcher(),
            folder.then(|| pattern.to_string()),
        ))
    }

    /// The literal folder prefix every match starts with, when the pattern is a plain folder.
    pub fn prefix(&self) -> Option<&str> {
        self.1.as_deref()
    }

    pub fn is_match(&self, path: &RepoPath) -> bool {
        self.0.is_match(path.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME: &str = r#"
[meta]
default = "exclusive"

[exclusive]
paths = [
  "Content/",
  "Config/ProductionConfig.cpp",
]

[shared]
paths = [
  "Source/",
  "docs/",
  "README.md",
]
"#;

    fn p(s: &str) -> RepoPath {
        RepoPath::new(s).unwrap()
    }

    fn rules(text: &str) -> Rules {
        Rules::from_toml(text).unwrap()
    }

    #[test]
    fn files_and_folders_classify_as_listed() {
        let r = rules(GAME);
        assert_eq!(r.mode_for(&p("Source/Player.cpp")), Mode::Shared);
        assert_eq!(r.mode_for(&p("Source/deep/er/Enemy.cpp")), Mode::Shared);
        assert_eq!(r.mode_for(&p("README.md")), Mode::Shared);
        assert_eq!(r.mode_for(&p("Content/World/Main.umap")), Mode::Exclusive);
        assert_eq!(
            r.mode_for(&p("Config/ProductionConfig.cpp")),
            Mode::Exclusive
        );
    }

    #[test]
    fn unlisted_paths_use_the_default_which_is_exclusive_unless_flipped() {
        assert_eq!(
            rules(GAME).mode_for(&p("Config/Development.cpp")),
            Mode::Exclusive
        );
        assert_eq!(Rules::empty().mode_for(&p("anything.txt")), Mode::Exclusive);
        assert_eq!(rules("").mode_for(&p("anything.txt")), Mode::Exclusive);

        let flipped = rules("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n");
        assert_eq!(flipped.mode_for(&p("Source/a.cpp")), Mode::Shared);
        assert_eq!(flipped.mode_for(&p("Content/a.umap")), Mode::Exclusive);
    }

    #[test]
    fn the_policy_file_is_always_exclusive() {
        let policy = p(POLICY_PATH);
        assert_eq!(Rules::empty().mode_for(&policy), Mode::Exclusive);
        let shared_default = rules("[meta]\ndefault = \"shared\"\n");
        assert_eq!(shared_default.mode_for(&policy), Mode::Exclusive);
        assert_eq!(shared_default.mode_for(&p("a.txt")), Mode::Shared);
        for listing in [".pyn/pyn.toml", ".pyn/", "**/pyn.toml"] {
            let r = rules(&format!("[shared]\npaths = [\"{listing}\"]\n"));
            assert_eq!(r.mode_for(&policy), Mode::Exclusive, "{listing}");
            assert!(r.check_new().is_err(), "{listing}");
        }
        let listed_exclusive =
            rules("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\".pyn/\"]\n");
        assert_eq!(listed_exclusive.mode_for(&policy), Mode::Exclusive);
        assert!(listed_exclusive.check_new().is_ok());
        assert!(rules(DEFAULT_INITIAL_POLICY).check_new().is_ok());
    }

    #[test]
    fn folder_entries_match_whole_segments_only() {
        let r = rules("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n");
        assert_eq!(r.mode_for(&p("Content/a.bin")), Mode::Exclusive);
        assert_eq!(r.mode_for(&p("ContentExtra/a.bin")), Mode::Shared);
        assert_eq!(
            r.mode_for(&p("Content")),
            Mode::Shared,
            "a file named like the folder is not inside it"
        );
    }

    #[test]
    fn exact_beats_glob_beats_folder_and_deeper_folder_wins() {
        let r = rules(
            r#"
[exclusive]
paths = ["Content/", "**/*.psd", "docs/keep.md"]
[shared]
paths = ["Content/docs/", "**/*.md", "docs/"]
"#,
        );
        assert_eq!(
            r.mode_for(&p("Content/docs/a.bin")),
            Mode::Shared,
            "deeper folder beats shallower"
        );
        assert_eq!(
            r.mode_for(&p("Content/a.md")),
            Mode::Shared,
            "glob beats folder"
        );
        assert_eq!(
            r.mode_for(&p("docs/keep.md")),
            Mode::Exclusive,
            "exact beats glob"
        );
        assert_eq!(
            r.mode_for(&p("docs/art/x.psd")),
            Mode::Exclusive,
            "glob beats folder"
        );
    }

    #[test]
    fn conflicting_globs_resolve_to_exclusive() {
        let r = rules("[exclusive]\npaths = [\"**/*.dat\"]\n[shared]\npaths = [\"data/**\"]\n");
        assert_eq!(r.mode_for(&p("data/a.dat")), Mode::Exclusive);
        assert_eq!(r.mode_for(&p("data/a.txt")), Mode::Shared);
    }

    #[test]
    fn single_star_does_not_cross_directories() {
        let r = rules("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"*.bin\"]\n");
        assert_eq!(r.mode_for(&p("a.bin")), Mode::Exclusive);
        assert_eq!(r.mode_for(&p("dir/a.bin")), Mode::Shared);
    }

    #[test]
    fn mistakes_are_rejected_rather_than_ignored() {
        for (why, text) in [
            ("typo'd table", "[exlusive]\npaths = [\"a\"]\n"),
            ("typo'd key", "[exclusive]\npath = [\"a\"]\n"),
            ("bad default", "[meta]\ndefault = \"sideways\"\n"),
            (
                "same file in both lists",
                "[exclusive]\npaths = [\"a.txt\"]\n[shared]\npaths = [\"a.txt\"]\n",
            ),
            (
                "same folder in both lists",
                "[exclusive]\npaths = [\"d/\"]\n[shared]\npaths = [\"d/\"]\n",
            ),
            ("bad glob", "[exclusive]\npaths = [\"[\"]\n"),
            ("absolute path", "[exclusive]\npaths = [\"/etc/passwd\"]\n"),
            ("dotdot", "[exclusive]\npaths = [\"a/../b\"]\n"),
            ("empty entry", "[exclusive]\npaths = [\"\"]\n"),
            ("glob folder", "[exclusive]\npaths = [\"a*/\"]\n"),
            ("not toml", "rules: []"),
        ] {
            assert!(Rules::from_toml(text).is_err(), "{why} should be rejected");
        }
    }

    #[test]
    fn repeating_an_entry_in_the_same_list_is_harmless() {
        let r = rules("[exclusive]\npaths = [\"a.txt\", \"a.txt\", \"d/\", \"d/\"]\n");
        assert_eq!(r.mode_for(&p("a.txt")), Mode::Exclusive);
    }

    #[test]
    fn filters_without_a_slash_match_at_any_depth() {
        let f = PathFilter::new("*.ts").unwrap();
        assert!(f.is_match(&p("a.ts")));
        assert!(f.is_match(&p("src/deep/a.ts")));
        assert!(!f.is_match(&p("a.tsx")));
    }

    #[test]
    fn filters_with_a_slash_are_anchored_and_stars_stay_in_a_segment() {
        let f = PathFilter::new("Content/*.uasset").unwrap();
        assert!(f.is_match(&p("Content/a.uasset")));
        assert!(!f.is_match(&p("Content/sub/a.uasset")));
        assert!(!f.is_match(&p("Other/Content/a.uasset")));
        let all = PathFilter::new("Source/**").unwrap();
        assert!(all.is_match(&p("Source/a/b.cpp")));
        assert!(!all.is_match(&p("Sources/a.cpp")));
        let dir = PathFilter::new("Source/").unwrap();
        assert!(dir.is_match(&p("Source/a/b.cpp")));
    }

    #[test]
    fn bad_filters_are_invalid_requests() {
        for bad in ["", "/a", "a/../b", "a\\b", "["] {
            let err = PathFilter::new(bad).unwrap_err();
            assert!(matches!(err, PynError::InvalidRequest(_)), "{bad:?}: {err}");
        }
    }

    #[test]
    fn the_read_only_default_is_optional_and_must_be_a_boolean() {
        assert_eq!(Rules::from_toml("").unwrap().exclusive_read_only(), None);
        for (text, want) in [("false", false), ("true", true)] {
            let rules =
                Rules::from_toml(&format!("[meta]\nexclusive_read_only = {text}\n")).unwrap();
            assert_eq!(rules.exclusive_read_only(), Some(want));
        }
        for bad in [
            "[meta]\nexclusive_read_only = \"no\"\n",
            "[meta]\nexclusive_read_only = 1\n",
            "exclusive_read_only = false\n",
        ] {
            let err = Rules::from_toml(bad).unwrap_err();
            assert!(matches!(err, PynError::InvalidRules(_)), "{bad}: {err}");
        }
    }

    #[test]
    fn the_lease_cap_is_optional_and_validated() {
        assert_eq!(Rules::from_toml("").unwrap().max_lease(), None);
        let set = Rules::from_toml("[meta]\nmax_lease_hours = 24\n").unwrap();
        assert_eq!(set.max_lease(), Some(chrono::Duration::hours(24)));
        for bad in [
            "[meta]\nmax_lease_hours = 0\n",
            "[meta]\nmax_lease_hours = 8761\n",
            "[meta]\nmax_lease_hours = \"1d\"\n",
        ] {
            let err = Rules::from_toml(bad).unwrap_err();
            assert!(matches!(err, PynError::InvalidRules(_)), "{bad}: {err}");
        }
    }

    #[test]
    fn the_lock_limit_is_optional_and_validated() {
        assert_eq!(Rules::from_toml("").unwrap().max_locks_per_user(), None);
        let set = Rules::from_toml("[meta]\nmax_locks_per_user = 3\n").unwrap();
        assert_eq!(set.max_locks_per_user(), Some(3));
        for bad in [
            "[meta]\nmax_locks_per_user = 0\n",
            "[meta]\nmax_locks_per_user = 10001\n",
            "max_locks_per_user = 3\n",
        ] {
            let err = Rules::from_toml(bad).unwrap_err();
            assert!(matches!(err, PynError::InvalidRules(_)), "{bad}: {err}");
        }
    }

    #[test]
    fn the_starter_takes_either_default_and_stays_valid_policy() {
        for (mode, word) in [(Mode::Shared, "shared"), (Mode::Exclusive, "exclusive")] {
            let text = starter_policy(mode);
            let rules = Rules::from_toml(&text).unwrap();
            assert!(text.contains(&format!("default = \"{word}\"")));
            assert_eq!(text.matches("default = ").count(), 1);
            assert_eq!(rules.mode_for(&p("x.png")), Mode::Exclusive);
            assert_eq!(rules.mode_for(&p("zz/none.unknown")), mode);
        }
        assert_eq!(starter_policy(Mode::Shared), DEFAULT_INITIAL_POLICY);
    }

    #[test]
    fn the_starter_locks_unmergeable_kinds_and_shares_the_rest() {
        let rules = Rules::from_toml(DEFAULT_INITIAL_POLICY).unwrap();
        let mode = |path: &str| rules.mode_for(&p(path));
        for exclusive in [".pyn/pyn.toml", "x.png", "a/b.psd", "m.uasset", "bin/a.dll"] {
            assert_eq!(mode(exclusive), Mode::Exclusive, "{exclusive}");
        }
        for shared in ["notes.txt", "src/a.rs", "a/b.toml", "Cargo.toml"] {
            assert_eq!(mode(shared), Mode::Shared, "{shared}");
        }
    }

    #[test]
    fn no_policy_file_or_no_default_key_stays_exclusive() {
        for text in ["", "[shared]\npaths = [\"docs/\"]\n"] {
            let rules = Rules::from_toml(text).unwrap();
            assert_eq!(rules.mode_for(&p("notes.txt")), Mode::Exclusive);
        }
    }

    #[test]
    fn the_deciding_entry_is_reported_with_its_position() {
        let r = rules(GAME);
        let patterns: Vec<_> = r.entries().iter().map(|e| e.pattern.as_str()).collect();
        assert_eq!(
            patterns,
            [
                "Content/",
                "Config/ProductionConfig.cpp",
                "Source/",
                "docs/",
                "README.md"
            ]
        );
        let hit = r.matching(&p("Content/a.umap"));
        assert_eq!((hit.mode, hit.rule), (Mode::Exclusive, Some(0)));
        let hit = r.matching(&p("README.md"));
        assert_eq!((hit.mode, hit.rule), (Mode::Shared, Some(4)));
        let hit = r.matching(&p("other.txt"));
        assert_eq!((hit.mode, hit.rule), (Mode::Exclusive, None));
        let globs = rules("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"*.psd\"]\n");
        assert_eq!(globs.matching(&p("a.psd")).rule, Some(0));
    }
}
