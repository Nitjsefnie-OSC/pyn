use std::collections::BTreeMap;
use std::ffi::OsStr;

/// The environment a connection reads and its child processes get, so tests need not touch the process's own.
#[derive(Debug, Clone, Default)]
pub struct Env {
    vars: BTreeMap<String, String>,
}

impl Env {
    pub fn process() -> Self {
        Self {
            vars: std::env::vars_os()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        }
    }

    pub fn with(mut self, key: &str, value: &str) -> Self {
        self.vars.insert(key.to_owned(), value.to_owned());
        self
    }

    pub fn without(mut self, key: &str) -> Self {
        self.vars.remove(key);
        self
    }

    /// The value of `key`; on Windows, where names ignore case, one that differs only in case serves too.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars
            .get(key)
            .or_else(|| {
                let same = |k: &str| cfg!(windows) && k.eq_ignore_ascii_case(key);
                self.vars.iter().find(|(k, _)| same(k)).map(|(_, v)| v)
            })
            .map(String::as_str)
    }

    /// The value when it is set and not empty.
    pub fn non_empty(&self, key: &str) -> Option<&str> {
        self.get(key).filter(|v| !v.is_empty())
    }

    /// `HOME`, else `USERPROFILE` on Windows, as git looks for it.
    pub fn home(&self) -> Option<&str> {
        self.non_empty("HOME").or_else(|| {
            if cfg!(windows) {
                self.non_empty("USERPROFILE")
            } else {
                None
            }
        })
    }

    /// The hosts to reach without a proxy. As in git, a set `no_proxy` wins over `NO_PROXY`, even when it is empty.
    pub fn no_proxy(&self) -> Option<&str> {
        self.get("no_proxy").or_else(|| self.get("NO_PROXY"))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.vars
            .iter()
            .map(|(k, v)| (OsStr::new(k), OsStr::new(v)))
    }

    /// A command that sees exactly this environment.
    pub fn command(&self, program: impl AsRef<OsStr>) -> std::process::Command {
        let mut c = std::process::Command::new(program);
        c.env_clear().envs(self.iter());
        c
    }

    /// The first directory on `PATH` that holds an executable file called `name` (`name.exe` on Windows).
    pub fn find_program(&self, name: &str) -> Option<std::path::PathBuf> {
        let name = if cfg!(windows) && std::path::Path::new(name).extension().is_none() {
            format!("{name}.exe")
        } else {
            name.to_owned()
        };
        std::env::split_paths(self.get("PATH")?)
            .filter(|d| !d.as_os_str().is_empty())
            .map(|d| d.join(&name))
            .find(|p| is_executable(p))
    }
}

#[cfg(unix)]
fn is_executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &std::path::Path) -> bool {
    p.is_file()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_name_matches_in_any_case_and_an_exact_match_wins() {
        let env = Env::default().with("Http_Proxy", "mixed");
        assert_eq!(env.get("http_proxy"), Some("mixed"));
        assert_eq!(env.non_empty("HTTP_PROXY"), Some("mixed"));
        let env = env.with("http_proxy", "exact");
        assert_eq!(env.get("http_proxy"), Some("exact"));
        assert_eq!(env.get("https_proxy"), None);
    }
}
