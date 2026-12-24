//! The collaboration policy (`.pyn/pyn.toml`) as a client reads it from a commit in the local store, to give unpublished
//! content the mode the server will give it. The server stays the authority; this mirrors its matching rules.

use std::collections::HashMap;

use globset::{GlobBuilder, GlobMatcher};
use pyn_object::path_key;
use pyn_proto as api;
use serde::Deserialize;

pub const POLICY_PATH: &str = ".pyn/pyn.toml";

#[derive(Debug, Default, Deserialize)]
struct File {
    #[serde(default)]
    meta: Meta,
    #[serde(default)]
    exclusive: Section,
    #[serde(default)]
    shared: Section,
}

#[derive(Debug, Default, Deserialize)]
struct Meta {
    default: Option<api::Mode>,
    exclusive_read_only: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct Section {
    #[serde(default)]
    paths: Vec<String>,
}

/// Most specific first: exact file, glob (`exclusive` wins), deepest folder, then `meta.default`.
#[derive(Clone)]
pub struct Policy {
    default: api::Mode,
    exclusive_read_only: Option<bool>,
    exact: HashMap<String, api::Mode>,
    /// Exact entries by `path_key`, `exclusive` winning.
    exact_keys: HashMap<String, api::Mode>,
    dirs: Vec<(String, api::Mode)>,
    /// Each glob as written and with its extension folded, for a path and its `path_key`.
    globs: Vec<(GlobMatcher, GlobMatcher, api::Mode)>,
    /// The `[shared]` entries as written.
    shared_entries: Vec<String>,
}

impl Policy {
    /// The policy of a repository that has no policy file: everything exclusive.
    pub fn none() -> Self {
        Self {
            default: api::Mode::Exclusive,
            exclusive_read_only: None,
            exact: HashMap::new(),
            exact_keys: HashMap::new(),
            dirs: Vec::new(),
            globs: Vec::new(),
            shared_entries: Vec::new(),
        }
    }

    /// Everything shared but the policy file.
    pub fn shared() -> Self {
        Self {
            default: api::Mode::Shared,
            ..Self::none()
        }
    }

    /// Whether some path other than the policy file may be exclusive.
    pub fn locks_something(&self) -> bool {
        let modes = self.exact.iter().filter(|(path, _)| *path != POLICY_PATH);
        self.default == api::Mode::Exclusive
            || modes
                .map(|(_, mode)| mode)
                .any(|m| *m == api::Mode::Exclusive)
            || self.dirs.iter().any(|(_, m)| *m == api::Mode::Exclusive)
            || self.globs.iter().any(|(.., m)| *m == api::Mode::Exclusive)
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::check(text).ok()
    }

    /// The policy the server says is in force; `None` when an entry of it does not compile.
    pub fn of_active(active: &api::ActivePolicy) -> Option<Self> {
        let mode = |m| match m {
            api::PolicyMode::Shared => api::Mode::Shared,
            api::PolicyMode::Exclusive => api::Mode::Exclusive,
        };
        let section = |wanted| Section {
            paths: active
                .rules
                .iter()
                .filter(|r| r.mode == wanted)
                .map(|r| r.pattern.clone())
                .collect(),
        };
        Self::build(File {
            meta: Meta {
                default: Some(mode(active.default_mode)),
                exclusive_read_only: None,
            },
            exclusive: section(api::PolicyMode::Exclusive),
            shared: section(api::PolicyMode::Shared),
        })
        .ok()
    }

    /// Like `parse`, with why the file is not a policy. The server checks more (unknown keys, path forms).
    pub fn check(text: &str) -> Result<Self, String> {
        let file = toml::from_str(text).map_err(|e| e.to_string())?;
        Self::build(file)
    }

    /// The policy in a file the server takes, or why it refuses it: `pyn-core`'s `Rules::from_toml`.
    pub fn accepted(bytes: &[u8]) -> Result<Self, String> {
        const KEYS: [(&str, &[&str]); 3] = [
            (
                "meta",
                &[
                    "default",
                    "max_locks_per_user",
                    "max_lease_hours",
                    "exclusive_read_only",
                ],
            ),
            ("exclusive", &["paths"]),
            ("shared", &["paths"]),
        ];
        if bytes.len() > 1 << 20 {
            return Err("it is larger than 1 MiB".to_string());
        }
        let text = std::str::from_utf8(bytes).map_err(|_| "it is not UTF-8 text".to_string())?;
        let file: File = toml::from_str(text).map_err(|e| e.to_string())?;
        let table: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
        for (name, section) in &table {
            let known = KEYS.iter().find(|(n, _)| n == name).map(|(_, keys)| *keys);
            let keys = known.ok_or_else(|| format!("unknown field `{name}`"))?;
            for key in section.as_table().into_iter().flat_map(toml::Table::keys) {
                if !keys.contains(&key.as_str()) {
                    return Err(format!("unknown field `{key}`"));
                }
            }
        }
        for (key, most) in [
            ("max_locks_per_user", 10_000),
            ("max_lease_hours", 24 * 365),
        ] {
            let value = table.get("meta").and_then(|m| m.get(key));
            if value.is_some_and(|v| !v.as_integer().is_some_and(|n| (1..=most).contains(&n))) {
                return Err(format!("{key} is 1 to {most}"));
            }
        }
        let mut seen: HashMap<String, api::Mode> = HashMap::new();
        for (mode, section) in [
            (api::Mode::Exclusive, &file.exclusive),
            (api::Mode::Shared, &file.shared),
        ] {
            for raw in &section.paths {
                let glob = raw.contains(['*', '?', '[', '{']);
                let folder = raw.ends_with('/');
                let bad = raw.is_empty()
                    || raw.starts_with('/')
                    || raw.contains(['\\', '\0'])
                    || raw.split('/').any(|seg| seg == ".." || seg == ".")
                    || (folder && glob);
                if bad {
                    return Err(format!("{raw:?} is not a path entry"));
                }
                let key = if folder { path_key(raw) } else { raw.clone() };
                if !glob && seen.insert(key, mode).is_some_and(|other| other != mode) {
                    return Err(format!("{raw:?} is listed as both exclusive and shared"));
                }
            }
        }
        Self::build(file)
    }

    fn build(file: File) -> Result<Self, String> {
        let mut policy = Self {
            default: file.meta.default.unwrap_or(api::Mode::Exclusive),
            exclusive_read_only: file.meta.exclusive_read_only,
            exact: HashMap::new(),
            exact_keys: HashMap::new(),
            dirs: Vec::new(),
            globs: Vec::new(),
            shared_entries: file.shared.paths.clone(),
        };
        for (mode, section) in [
            (api::Mode::Exclusive, &file.exclusive),
            (api::Mode::Shared, &file.shared),
        ] {
            for raw in &section.paths {
                if raw.contains('*') || raw.contains('?') || raw.contains('[') || raw.contains('{')
                {
                    let compile = |g: &str| {
                        GlobBuilder::new(g)
                            .literal_separator(true)
                            .build()
                            .map(|glob| glob.compile_matcher())
                            .map_err(|e| format!("{raw:?}: {e}"))
                    };
                    let by_key = compile(&path_key(raw))?;
                    policy.globs.push((compile(raw)?, by_key, mode));
                } else if raw.ends_with('/') {
                    policy.dirs.push((path_key(raw), mode));
                } else {
                    let by_key = policy.exact_keys.entry(path_key(raw)).or_insert(mode);
                    if mode == api::Mode::Exclusive {
                        *by_key = mode;
                    }
                    policy.exact.insert(raw.clone(), mode);
                }
            }
        }
        policy.dirs.sort_by_key(|(d, _)| std::cmp::Reverse(d.len()));
        Ok(policy)
    }

    /// `meta.exclusive_read_only`, when the file sets it.
    pub fn exclusive_read_only(&self) -> Option<bool> {
        self.exclusive_read_only
    }

    /// The policy file is always exclusive (decision #2702).
    pub fn mode_for(&self, path: &str) -> api::Mode {
        if path == POLICY_PATH {
            return api::Mode::Exclusive;
        }
        self.listed(path).unwrap_or(self.default)
    }

    /// Why the server refuses this as a new policy when an entry shares the policy file, in the server's words.
    pub fn sharing_refusal(&self) -> Option<String> {
        if self.listed(POLICY_PATH) != Some(api::Mode::Shared) {
            return None;
        }
        // the entry that decides: an exact one, else the first glob, else the deepest folder
        let covering = self.shared_entries.iter().filter_map(|raw| {
            let one = Self::build(File {
                shared: Section {
                    paths: vec![raw.clone()],
                },
                ..File::default()
            })
            .ok()?;
            one.listed(POLICY_PATH)?;
            let tier = match (one.exact.is_empty(), one.globs.is_empty()) {
                (false, _) => 0,
                (_, false) => 1,
                _ => 2,
            };
            let depth = one.dirs.first().map_or(0, |(d, _)| d.len());
            Some(((tier, std::cmp::Reverse(depth)), raw))
        });
        let (_, entry) = covering.min_by_key(|(rank, _)| *rank)?;
        Some(format!(
            "{POLICY_PATH} cannot be shared for now, and {entry:?} under [shared] covers it: remove that entry, or \
             list {POLICY_PATH} under [exclusive]"
        ))
    }

    fn listed(&self, path: &str) -> Option<api::Mode> {
        let key = path_key(path);
        if let Some(mode) = self.exact.get(path).or_else(|| self.exact_keys.get(&key)) {
            return Some(*mode);
        }
        let mut hit = None;
        for (matcher, by_key, mode) in &self.globs {
            if matcher.is_match(path) || by_key.is_match(&key) {
                if *mode == api::Mode::Exclusive {
                    return Some(*mode);
                }
                hit = Some(*mode);
            }
        }
        let dir = || self.dirs.iter().find(|(d, _)| key.starts_with(d.as_str()));
        hit.or_else(|| dir().map(|(_, mode)| *mode))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::Mode::{Exclusive, Shared};

    #[test]
    fn a_policy_that_shares_itself_names_the_entry_that_covers_it() {
        for (paths, entry) in [
            ("\"a.txt\", \"**/*.toml\"", "**/*.toml"),
            ("\"**/*.toml\", \".pyn/\"", "**/*.toml"),
            ("\".pyn/\"", ".pyn/"),
            ("\"**/*.toml\", \".pyn/pyn.toml\"", ".pyn/pyn.toml"),
        ] {
            let policy = Policy::check(&format!("[shared]\npaths = [{paths}]\n")).unwrap();
            let why = policy.sharing_refusal().unwrap();
            assert!(why.contains(&format!("{entry:?} under [shared]")), "{why}");
        }
    }

    #[test]
    fn extensions_match_whatever_their_case_as_on_the_server() {
        let policy = Policy::check(
            "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"**/*.png\", \"Art/Key.PSD\"]\n",
        )
        .unwrap();
        for exclusive in ["Hero.PNG", "Art/Key.psd"] {
            assert_eq!(
                policy.mode_for(exclusive),
                api::Mode::Exclusive,
                "{exclusive}"
            );
        }
        assert_eq!(policy.mode_for("art/key.psd"), api::Mode::Shared);
    }

    #[test]
    fn a_missing_policy_makes_everything_exclusive() {
        assert_eq!(Policy::none().mode_for("a/b.txt"), Exclusive);
    }

    #[test]
    fn the_default_and_the_listed_paths_decide() {
        let p = Policy::parse(
            "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"x.bin\", \"**/*.uasset\"]\n[shared]\npaths = [\"Content/notes/\"]\n",
        )
        .unwrap();
        assert_eq!(p.mode_for("Source/a.cpp"), Shared);
        assert_eq!(p.mode_for("Content/m.umap"), Exclusive);
        assert_eq!(p.mode_for("Content/notes/a.txt"), Shared);
        assert_eq!(p.mode_for("x.bin"), Exclusive);
        assert_eq!(p.mode_for("deep/er/a.uasset"), Exclusive);
        assert_eq!(p.mode_for(".pyn/pyn.toml"), Exclusive);
    }

    #[test]
    fn what_the_server_takes_as_a_policy_is_accepted_and_nothing_else() {
        for text in [
            "",
            "[meta]\ndefault = \"shared\"\nmax_locks_per_user = 3\nmax_lease_hours = 8\n",
            "[meta]\nmax_locks_per_user = 0\n",
            "[meta]\nmax_lease_hours = 99999\n",
            "[meta]\nmax_lease_hours = \"8\"\n",
            "[meta]\nexclusive_read_only = true\nmore = 1\n",
            "meta = 3\n",
            "[other]\n",
            "[exclusive]\npaths = [\"art/\", \"art/\"]\n",
            "[exclusive]\npaths = [\"art/\"]\n[shared]\npaths = [\"art/\"]\n",
            "[exclusive]\npaths = [\"*.x\"]\n[shared]\npaths = [\"*.x\"]\n",
            "[exclusive]\npaths = [\"a.x\"]\n[shared]\npaths = [\"a.x\"]\n",
            "[exclusive]\npaths = [\"a.X\"]\n[shared]\npaths = [\"a.x\"]\n",
            "[exclusive]\npaths = [\"/a\"]\n",
            "[exclusive]\npaths = [\"./a\"]\n",
            "[exclusive]\npaths = [\"a/../b\"]\n",
            "[exclusive]\npaths = [\"a*/\"]\n",
            "[exclusive]\npaths = [\"a/[b\"]\n",
            "[exclusive]\npaths = [\"\"]\n",
            "[exclusive]\npath = [\"a\"]\n",
            "[exclusive]\npaths = [\"a\\\\b\"]\n",
        ] {
            assert_eq!(
                Policy::accepted(text.as_bytes()).is_ok(),
                pyn_core::Rules::from_toml(text).is_ok(),
                "{text}"
            );
        }
    }

    #[test]
    fn a_broken_file_is_not_a_policy() {
        assert!(Policy::parse("[meta\n").is_none());
        assert!(Policy::check("[meta\n").is_err());
        assert!(Policy::check("[exclusive]\npaths = [\"a/[b\"]\n").is_err());
        assert!(Policy::check("[meta]\ndefault = \"sometimes\"\n").is_err());
        assert!(Policy::check("[meta]\nmax_locks_per_user = 3\n").is_ok());
    }
}
