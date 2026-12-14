//! git's colors for `branch`: the `color.branch.<slot>` settings and the painted name of a listed branch.

use crate::colour::{self, RESET, Stream, paint, slot};

/// What a listed name is, which settles its slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Current,
    Local,
    Remote,
    Worktree,
}

#[derive(Debug, Clone)]
pub struct Palette {
    current: String,
    local: String,
    remote: String,
    upstream: String,
    worktree: String,
}

impl Palette {
    pub fn load(setting: &dyn Fn(&str) -> Option<String>) -> Self {
        let get =
            |name: &str, default: &str| slot(setting, &format!("color.branch.{name}"), default);
        Self {
            current: get("current", "green"),
            local: get("local", ""),
            remote: get("remote", "red"),
            upstream: get("upstream", "blue"),
            worktree: get("worktree", "cyan"),
        }
    }

    /// The palette when the listing on standard output is painted.
    pub fn resolve() -> Option<Self> {
        colour::on(Stream::Out, &["color.branch", "color.ui"]).then(|| Self::load(&colour::setting))
    }

    /// `text` padded to `width` in its slot's color; git closes the color after the padding, even a normal one.
    pub fn name(&self, kind: Kind, text: &str, width: usize) -> String {
        let color = match kind {
            Kind::Current => &self.current,
            Kind::Local => &self.local,
            Kind::Remote => &self.remote,
            Kind::Worktree => &self.worktree,
        };
        format!("{color}{text:<width$}{RESET}")
    }

    /// The upstream's name inside `[origin/main: ahead 1]`.
    pub fn upstream(&self, text: &str) -> String {
        paint(&self.upstream, text)
    }

    /// The work tree's path inside `(/path)`.
    pub fn worktree(&self, text: &str) -> String {
        paint(&self.worktree, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_padded_inside_the_color_as_git_does() {
        let p = Palette::load(&|_: &str| None);
        assert_eq!(p.name(Kind::Local, "dev", 4), "dev \x1b[m");
        assert_eq!(p.name(Kind::Current, "main", 4), "\x1b[32mmain\x1b[m");
        assert_eq!(
            p.name(Kind::Remote, "origin/x", 0),
            "\x1b[31morigin/x\x1b[m"
        );
        assert_eq!(p.name(Kind::Worktree, "w", 2), "\x1b[36mw \x1b[m");
        assert_eq!(p.upstream("origin/main"), "\x1b[34morigin/main\x1b[m");
    }

    #[test]
    fn slots_change_the_colors() {
        let set = |k: &str| (k == "color.branch.local").then(|| "yellow".to_string());
        let p = Palette::load(&set);
        assert_eq!(p.name(Kind::Local, "a", 1), "\x1b[33ma\x1b[m");
    }
}
