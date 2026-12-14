//! git's colors for `status`: the `color.status.<slot>` settings, the short format's letters and branch line, and the
//! columns of the table.

use crate::colour::{self, Stream, paint, slot};

/// The escape sequences each `color.status.<slot>` settles for; empty is the terminal's own.
#[derive(Debug, Clone)]
pub struct Palette {
    header: Option<String>,
    added: String,
    changed: String,
    untracked: String,
    branch: String,
    nobranch: String,
    unmerged: String,
    local: String,
    remote: String,
}

impl Palette {
    pub fn load(setting: &dyn Fn(&str) -> Option<String>) -> Self {
        let get =
            |name: &str, default: &str| slot(setting, &format!("color.status.{name}"), default);
        let added = if setting("color.status.added").is_none()
            && setting("color.status.updated").is_some()
        {
            get("updated", "green")
        } else {
            get("added", "green")
        };
        Self {
            header: setting("color.status.header").and_then(|v| colour::parse_color(&v)),
            added,
            changed: get("changed", "red"),
            untracked: get("untracked", "red"),
            branch: get("branch", ""),
            nobranch: get("nobranch", "red"),
            unmerged: get("unmerged", "red"),
            local: get("localBranch", "green"),
            remote: get("remoteBranch", "red"),
        }
    }

    /// The palette when the status on standard output is painted.
    pub fn resolve() -> Option<Self> {
        colour::on(Stream::Out, &["color.status", "color.ui"]).then(|| Self::load(&colour::setting))
    }

    /// The two letters of a short-format line.
    pub fn letters(&self, x: char, y: char) -> String {
        if matches!(
            (x, y),
            ('D', 'D')
                | ('A', 'U')
                | ('U', 'D')
                | ('U', 'A')
                | ('D', 'U')
                | ('A', 'A')
                | ('U', 'U')
        ) {
            return paint(&self.unmerged, &format!("{x}{y}"));
        }
        if (x, y) == ('?', '?') {
            return paint(&self.untracked, "??");
        }
        let one = |c: char, color: &str| {
            if c == ' ' {
                " ".to_string()
            } else {
                paint(color, &c.to_string())
            }
        };
        format!("{}{}", one(x, &self.added), one(y, &self.changed))
    }

    /// The short format's `## <branch>...<upstream> [ahead N, behind M]` text without its `## `.
    pub fn branch_line(&self, line: &str) -> String {
        if line == "HEAD (no branch)" {
            return paint(&self.nobranch, line);
        }
        let (lead, rest) = match line.strip_prefix("No commits yet on ") {
            Some(rest) => ("No commits yet on ", rest),
            None => ("", line),
        };
        let (names, track) = match rest.find(" [") {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let mut out = lead.to_string();
        match names.split_once("...") {
            Some((local, upstream)) => {
                out.push_str(&paint(&self.local, local));
                out.push_str("...");
                out.push_str(&paint(&self.remote, upstream));
            }
            None => out.push_str(&paint(&self.local, names)),
        }
        let Some(inner) = track.strip_prefix(" [").and_then(|t| t.strip_suffix(']')) else {
            return out;
        };
        let parts: Vec<String> = inner
            .split(", ")
            .map(|part| match part.split_once(' ') {
                Some((word @ "ahead", n)) => format!("{word} {}", paint(&self.local, n)),
                Some((word @ "behind", n)) => format!("{word} {}", paint(&self.remote, n)),
                _ => part.to_string(),
            })
            .collect();
        out.push_str(&format!(" [{}]", parts.join(", ")));
        out
    }

    /// `On branch <name>`, the branch painted.
    pub fn on_branch(&self, name: &str) -> String {
        format!("On branch {}", paint(&self.branch, name))
    }

    /// `HEAD detached at <id>`, the words painted.
    pub fn detached(&self, id: &str) -> String {
        format!("{}{id}", paint(&self.nobranch, "HEAD detached at "))
    }

    /// The color of the table's heading row.
    pub fn heading(&self) -> String {
        self.header.clone().unwrap_or_else(colour::heading)
    }

    /// A cell of the git-home table (`STAGED`, `UNSTAGED`, `PATH`).
    pub fn git_cell(&self, header: &str, text: &str) -> Option<String> {
        let color = match (header, text) {
            ("STAGED", "-") | ("UNSTAGED", "-") => return None,
            ("STAGED", _) => &self.added,
            ("UNSTAGED", "untracked") => &self.untracked,
            ("UNSTAGED", "unmerged") => &self.unmerged,
            ("UNSTAGED", _) => &self.changed,
            _ => return None,
        };
        Some(paint(color, text))
    }

    /// A cell of the pyn server's table (`MODE`, `REV`, `STAGED`, `STATE`, `LOCK`, `PATH`).
    pub fn pyn_cell(&self, header: &str, text: &str) -> Option<String> {
        match header {
            "MODE" => colour::state_cell(header, text),
            "STAGED" => {
                matches!(text, "added" | "modified" | "deleted").then(|| paint(&self.added, text))
            }
            "STATE" => Some(
                text.split(", ")
                    .map(|note| self.note(note))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            "LOCK" => lock_cell(text),
            _ => None,
        }
    }

    fn note(&self, note: &str) -> String {
        let color = if note.starts_with("unmerged") {
            &self.unmerged
        } else if note.starts_with("untracked") {
            &self.untracked
        } else if note.starts_with("modified") || note.starts_with("deleted locally") {
            &self.changed
        } else if note.starts_with("needs lock")
            || note.starts_with("push blocked")
            || note.starts_with("needs resolve")
        {
            &colour::slot(&colour::setting, "color.lock.blocked", "red")
        } else {
            return note.to_string();
        };
        paint(color, note)
    }
}

/// The pyn server's status table, painted when standard output is.
pub fn pyn_table(header: &[&str], rows: &[Vec<String>]) -> String {
    match Palette::resolve() {
        Some(p) => crate::table::render_with(
            header,
            rows,
            &crate::table::Look {
                heading: p.heading(),
                cell: &|_, col, text| {
                    p.pyn_cell(header.get(col).copied().unwrap_or_default(), text)
                },
            },
        ),
        None => crate::table::render(header, rows),
    }
}

/// `you · 7h 59m` or `alice · 5m`: yours or theirs, and red when it ends within the hour.
pub fn lock_cell(text: &str) -> Option<String> {
    let (who, left) = text.split_once(" \u{b7} ")?;
    let soon = left == "expired"
        || left == "<1m"
        || (left.ends_with('m') && !left.contains('h') && !left.contains('d'));
    Some(paint(&colour::lock(who == "you", soon), text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Palette {
        Palette::load(&|_: &str| None)
    }

    #[test]
    fn letters_follow_git_slots() {
        let p = defaults();
        assert_eq!(p.letters(' ', 'M'), " \x1b[31mM\x1b[m");
        assert_eq!(p.letters('A', 'M'), "\x1b[32mA\x1b[m\x1b[31mM\x1b[m");
        assert_eq!(p.letters('R', ' '), "\x1b[32mR\x1b[m ");
        assert_eq!(p.letters('?', '?'), "\x1b[31m??\x1b[m");
        assert_eq!(p.letters('U', 'U'), "\x1b[31mUU\x1b[m");
        assert_eq!(p.letters('A', 'A'), "\x1b[31mAA\x1b[m");
    }

    #[test]
    fn the_branch_line_is_painted_as_git_does() {
        let p = defaults();
        assert_eq!(p.branch_line("main"), "\x1b[32mmain\x1b[m");
        assert_eq!(
            p.branch_line("main...origin/main [ahead 2]"),
            "\x1b[32mmain\x1b[m...\x1b[31morigin/main\x1b[m [ahead \x1b[32m2\x1b[m]"
        );
        assert_eq!(
            p.branch_line("main...origin/main [ahead 1, behind 1]"),
            "\x1b[32mmain\x1b[m...\x1b[31morigin/main\x1b[m [ahead \x1b[32m1\x1b[m, behind \x1b[31m1\x1b[m]"
        );
        assert_eq!(
            p.branch_line("main...origin/gone [gone]"),
            "\x1b[32mmain\x1b[m...\x1b[31morigin/gone\x1b[m [gone]"
        );
        assert_eq!(
            p.branch_line("No commits yet on main"),
            "No commits yet on \x1b[32mmain\x1b[m"
        );
        assert_eq!(
            p.branch_line("HEAD (no branch)"),
            "\x1b[31mHEAD (no branch)\x1b[m"
        );
    }

    #[test]
    fn slots_change_the_colors() {
        let set = |k: &str| match k {
            "color.status.changed" => Some("blue".to_string()),
            "color.status.updated" => Some("magenta".to_string()),
            "color.status.localBranch" => Some("cyan".to_string()),
            _ => None,
        };
        let p = Palette::load(&set);
        assert_eq!(p.letters(' ', 'M'), " \x1b[34mM\x1b[m");
        assert_eq!(p.letters('A', ' '), "\x1b[35mA\x1b[m ");
        assert_eq!(p.branch_line("x"), "\x1b[36mx\x1b[m");
    }

    #[test]
    fn locks_are_yours_theirs_or_ending() {
        assert_eq!(lock_cell("-"), None);
        assert_eq!(
            lock_cell("you \u{b7} 7h 59m"),
            Some("\x1b[36myou \u{b7} 7h 59m\x1b[m".into())
        );
        assert_eq!(
            lock_cell("alice \u{b7} 2d 3h"),
            Some("\x1b[35malice \u{b7} 2d 3h\x1b[m".into())
        );
        assert_eq!(
            lock_cell("alice \u{b7} 5m"),
            Some("\x1b[31malice \u{b7} 5m\x1b[m".into())
        );
        assert_eq!(
            lock_cell("you \u{b7} expired"),
            Some("\x1b[31myou \u{b7} expired\x1b[m".into())
        );
    }
}
