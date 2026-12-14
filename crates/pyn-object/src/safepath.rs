//! The one check every path from a repository or a server passes before it is written, removed or renamed in a work
//! tree, and that a pyn server applies to every path a write brings to a branch. It follows git's `verify_path` and is
//! stricter: the folding rules apply on every platform.

use std::fmt;

use std::collections::HashMap;

use unicode_normalization::UnicodeNormalization as _;

use crate::fold::fold_key;
use crate::name::{fold_name, is_git_dir_name, names_dir, names_local_only, names_pyn_file};

/// Most `/`-separated components a path may have.
pub const MAX_DEPTH: usize = 1024;
/// Most bytes a path may have.
pub const MAX_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Empty,
    EmptyComponent,
    CurrentDir,
    ParentDir,
    Absolute,
    DrivePrefix,
    Backslash,
    Control,
    Reserved,
    WindowsName,
    TooLong,
    TooDeep,
    LinkEmpty,
    LinkNul,
    LinkTooLong,
}

impl Reason {
    fn text(self) -> &'static str {
        match self {
            Self::Empty => "the path is empty",
            Self::EmptyComponent => "the path has an empty component",
            Self::CurrentDir => "the path has a `.` component",
            Self::ParentDir => "the path has a `..` component",
            Self::Absolute => "the path is absolute",
            Self::DrivePrefix => "the path starts with a drive or share prefix",
            Self::Backslash => "the path has a backslash",
            Self::Control => "the path has a control character",
            Self::Reserved => "the path has a reserved component",
            Self::WindowsName => "the path has a component this platform cannot store",
            Self::TooLong => "the path is too long",
            Self::TooDeep => "the path is nested too deeply",
            Self::LinkEmpty => "the symbolic link has no target",
            Self::LinkNul => "the symbolic link target has a NUL byte",
            Self::LinkTooLong => "the symbolic link target is too long",
        }
    }
}

/// A path that must not be materialized, with the reason; displays the path escaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsafePath {
    pub path: String,
    pub reason: Reason,
}

impl UnsafePath {
    fn new(path: &[u8], reason: Reason) -> Self {
        Self {
            path: String::from_utf8_lossy(path).into_owned(),
            reason,
        }
    }
}

impl fmt::Display for UnsafePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "refusing path {:?}: {}", self.path, self.reason.text())
    }
}

impl std::error::Error for UnsafePath {}

/// Two paths of one set that would be one file in the work tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collision {
    pub first: String,
    pub second: String,
}

impl fmt::Display for Collision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing paths {:?} and {:?}: they would be one file on this disk",
            self.first, self.second
        )
    }
}

impl std::error::Error for Collision {}

/// Names both paths of the first colliding pair: normalization variants always, case variants when the disk ignores case.
pub fn check_collisions<'a>(
    paths: impl IntoIterator<Item = &'a [u8]>,
    case_insensitive: bool,
) -> Result<(), Collision> {
    let mut seen: HashMap<String, &[u8]> = HashMap::new();
    for path in paths {
        let Ok(text) = std::str::from_utf8(path) else {
            continue;
        };
        let key = if case_insensitive {
            fold_key(text)
        } else {
            text.nfc().collect()
        };
        if let Some(other) = seen.insert(key, path)
            && other != path
        {
            return Err(Collision {
                first: String::from_utf8_lossy(other).into_owned(),
                second: text.to_string(),
            });
        }
    }
    Ok(())
}

/// Checks `path` (`/`-separated, from the work tree root) with this platform's rules.
pub fn check_path(path: &[u8]) -> Result<(), UnsafePath> {
    check_path_as(path, cfg!(windows))
}

/// Checks every path, naming the first that fails; nothing should be written until all pass.
pub fn check_paths<'a>(paths: impl IntoIterator<Item = &'a [u8]>) -> Result<(), UnsafePath> {
    paths.into_iter().try_for_each(check_path)
}

/// Like [`check_path`], with the Windows-only rules switched by `windows`.
pub fn check_path_as(path: &[u8], windows: bool) -> Result<(), UnsafePath> {
    let bad = |reason| Err(UnsafePath::new(path, reason));
    if path.is_empty() {
        return bad(Reason::Empty);
    }
    if path.len() > MAX_PATH_BYTES {
        return bad(Reason::TooLong);
    }
    if path.first() == Some(&b'/') {
        return bad(Reason::Absolute);
    }
    if path.contains(&b'\\') {
        return bad(Reason::Backslash);
    }
    if has_control(path) {
        return bad(Reason::Control);
    }
    let mut depth = 0;
    for (i, part) in path.split(|b| *b == b'/').enumerate() {
        depth += 1;
        if depth > MAX_DEPTH {
            return bad(Reason::TooDeep);
        }
        match part {
            b"" => return bad(Reason::EmptyComponent),
            b"." => return bad(Reason::CurrentDir),
            b".." => return bad(Reason::ParentDir),
            _ => {}
        }
        if i == 0 && has_drive(part) {
            return bad(Reason::DrivePrefix);
        }
        if is_git_dir_name(part) || (i == 0 && misuses_pyn_folder(path)) {
            return bad(Reason::Reserved);
        }
        if windows && windows_unstorable(part) {
            return bad(Reason::WindowsName);
        }
    }
    if is_local_state(path) {
        return bad(Reason::Reserved);
    }
    Ok(())
}

/// The first component when it is the root's `.pyn`, however spelled, with what follows it.
fn pyn_folder(path: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let mut halves = path.splitn(2, |b| *b == b'/');
    let first = halves.next()?;
    names_dir(&fold_name(first), "pyn").then(|| (first, halves.next()))
}

/// Whether `path` is a folder of machine-local state, `.pyn/local_only`, or in one, at any depth and in any spelling
/// that names it on some disk. Nothing there is ever part of a repository.
pub fn is_local_state(path: &[u8]) -> bool {
    let mut parts = path.split(|b| *b == b'/').peekable();
    while let Some(part) = parts.next() {
        if names_dir(&fold_name(part), "pyn") && parts.peek().is_some_and(|n| names_local_only(n)) {
            return true;
        }
    }
    false
}

/// Whether the last component of `path` is a `.pyn` folder in any spelling; as a symbolic link it could stand for a
/// tracked folder's `local_only`, so no repository may record one.
pub fn ends_in_pyn_folder(path: &[u8]) -> bool {
    let last = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
    names_dir(&fold_name(last), "pyn")
}

/// Whether `path` is not a file a repository may hold in `.pyn/`: the folder itself or another spelling of it, the local
/// state, and the two files pyn reads there under another spelling or as a folder.
fn misuses_pyn_folder(path: &[u8]) -> bool {
    let Some((first, rest)) = pyn_folder(path) else {
        return false;
    };
    let Some(rest) = rest.filter(|_| first == b".pyn") else {
        return true;
    };
    let name = rest.split(|b| *b == b'/').next().unwrap_or(rest);
    is_local_state(path) || names_pyn_file(name).is_some_and(|file| rest != file.as_bytes())
}

/// Checks that a symbolic link at `link` can hold `target`. Where it points is free, as in git: no path is written
/// through a link.
pub fn check_link_target(link: &[u8], target: &[u8]) -> Result<(), UnsafePath> {
    let reason = if target.is_empty() {
        Reason::LinkEmpty
    } else if target.contains(&0) {
        Reason::LinkNul
    } else if target.len() >= MAX_PATH_BYTES {
        Reason::LinkTooLong
    } else {
        return Ok(());
    };
    Err(UnsafePath::new(link, reason))
}

fn has_control(bytes: &[u8]) -> bool {
    bytes.iter().any(|b| *b < 0x20 || *b == 0x7f)
        || bytes.windows(2).any(|w| matches!(w, [0xC2, 0x80..=0x9f]))
}

fn has_drive(part: &[u8]) -> bool {
    matches!(part, [d, b':', ..] if d.is_ascii_alphabetic())
}

fn windows_unstorable(part: &[u8]) -> bool {
    if part.iter().any(|b| b":<>\"|?*".contains(b)) {
        return true;
    }
    if part.last().is_some_and(|b| *b == b'.' || *b == b' ') {
        return true;
    }
    let text = String::from_utf8_lossy(part);
    let stem = text.split('.').next().unwrap_or("").trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(path: &[u8], windows: bool) -> Option<Reason> {
        check_path_as(path, windows).err().map(|e| e.reason)
    }

    #[test]
    fn ordinary_paths_pass_everywhere() {
        for p in [
            "a",
            "a/b/c.txt",
            "Content/World/Main.umap",
            ".gitignore",
            ".github/workflows/ci.yml",
            ".gitattributes",
            "dir/.pynx",
            "a.b/c d/e~f",
            "git~x",
            "dir/pyn~1",
            "\u{e9}t\u{e9}/\u{65e5}\u{672c}",
            ".pyn/pyn.toml",
            ".pyn/ignore",
            ".pyn/.DS_Store",
            ".pyn/CODEOWNERS",
            ".pyn/templates/issue.md",
            ".pyn/pipelines/build.toml",
            ".pyn/hooks/pre-commit",
            ".pyn/other",
            ".pyn/ignore.bak",
            ".pyn/pyn.toml.mine",
            ".pyn/local_only_notes",
            ".pyn/a/local_only/x",
            ".pyn/.pyn/x",
        ] {
            for windows in [false, true] {
                assert_eq!(reason(p.as_bytes(), windows), None, "{p} {windows}");
            }
        }
    }

    #[test]
    fn structural_forms_are_refused() {
        let cases: [(&[u8], Reason); 17] = [
            (b"", Reason::Empty),
            (b"/", Reason::Absolute),
            (b"/etc/passwd", Reason::Absolute),
            (b"a//b", Reason::EmptyComponent),
            (b"a/", Reason::EmptyComponent),
            (b".", Reason::CurrentDir),
            (b"a/./b", Reason::CurrentDir),
            (b"..", Reason::ParentDir),
            (b"../x", Reason::ParentDir),
            (b"a/../b", Reason::ParentDir),
            (b"a/b/..", Reason::ParentDir),
            (b"C:/x", Reason::DrivePrefix),
            (b"c:x", Reason::DrivePrefix),
            (b"a\\b", Reason::Backslash),
            (b"\\\\server\\share", Reason::Backslash),
            (b"//server/share", Reason::Absolute),
            (b"a\\", Reason::Backslash),
        ];
        for (p, want) in cases {
            for windows in [false, true] {
                assert_eq!(reason(p, windows), Some(want), "{p:?}");
            }
        }
    }

    #[test]
    fn control_characters_are_refused() {
        for p in [
            &b"a\0b"[..],
            b"a\nb",
            b"a\tb",
            b"a\rb",
            b"a\x1bb",
            b"\x7f",
            "a\u{85}b".as_bytes(),
            "a\u{9f}".as_bytes(),
        ] {
            assert_eq!(reason(p, false), Some(Reason::Control), "{p:?}");
        }
        assert_eq!(reason("a\u{a0}b".as_bytes(), false), None);
    }

    #[test]
    fn reserved_names_are_refused_after_folding() {
        for p in [
            ".git",
            ".git/config",
            "a/.git",
            "a/b/.git/hooks/x",
            ".GIT",
            ".Git/x",
            "a/.gIt",
            ".git.",
            ".git ",
            ".git. .",
            "GIT~1",
            "git~1/x",
            "a/git~12",
            ".git::$INDEX_ALLOCATION",
            ".git:stream",
            ".g\u{200c}it",
            ".gi\u{200d}t/x",
            "\u{feff}.git",
            ".\u{202e}git",
            "a/.gi\u{206a}t",
            ".pyn",
            ".pyn/local_only/config.toml",
            ".PYN/pyn.toml",
            ".pyn/local_only",
            ".pyn/LOCAL_ONLY/state/files.toml",
            ".pyn/local_only./config.toml",
            ".pyn/local_only /config.toml",
            ".pyn/local_only::$INDEX_ALLOCATION/config.toml",
            ".pyn/local\u{200d}_only/config.toml",
            ".pyn/local\u{ad}_only/config.toml",
            ".pyn/LOCAL_~1/config.toml",
            ".pyn/LO1A2B~1/config.toml",
            ".PYN/CODEOWNERS",
            "pyn~1/CODEOWNERS",
            ".pyn/.git/config",
            ".pyn/pyn.toml/x",
            ".pyn/ignore/x",
            ".pyn/PYN.toml",
            ".pyn/pyn~1.tom",
            ".pyn/Ignore",
            ".Pyn",
            "PYN~1/x",
            "PY1A2B~1/x",
            ".p\u{200c}yn",
            ".pyn.",
        ] {
            for windows in [false, true] {
                assert_eq!(
                    reason(p.as_bytes(), windows),
                    Some(Reason::Reserved),
                    "{p} {windows}"
                );
            }
        }
    }

    #[test]
    fn local_state_is_recognized_whatever_else_the_path_breaks() {
        for p in [
            ".pyn/local_only",
            ".PYN/Local_Only/config.toml",
            "PYN~1/LOCAL_~1/x",
            ".pyn./local_only./x",
            "PY1A2B~1/local_only/x",
            "py1a2b~3/LOCAL_~1",
            "a/.pyn/local_only/x",
            "a/b/.PYN./Local_Only./x",
            "a/PYN~1/LOCAL_~1",
            "a/PY1A2B~1/local_only",
        ] {
            assert!(is_local_state(p.as_bytes()), "{p}");
        }
        for p in [
            ".pyn",
            ".pyn/pyn.toml",
            ".pyn/x/local_only",
            "local_only/x",
            "a/local_only/.pyn",
        ] {
            assert!(!is_local_state(p.as_bytes()), "{p}");
        }
    }

    #[test]
    fn a_pyn_name_below_the_root_is_ordinary_unless_it_holds_local_state() {
        for p in ["a/.pyn", "a/.PYN/x", "a/.pyn/ignore"] {
            assert_eq!(reason(p.as_bytes(), false), None, "{p}");
        }
        for p in [
            "a/.pyn/local_only",
            "a/.PYN/Local_Only./x",
            "a/b/PYN~1/local_~1/c",
        ] {
            assert_eq!(reason(p.as_bytes(), false), Some(Reason::Reserved), "{p}");
        }
    }

    #[test]
    fn a_pyn_folder_is_named_in_any_spelling() {
        for p in [".pyn", "a/.PYN", "a/b/PYN~1", "a/.pyn.", "a/PY1A2B~1"] {
            assert!(ends_in_pyn_folder(p.as_bytes()), "{p}");
        }
        for p in ["a", ".pyn/x", "a/.pynrc"] {
            assert!(!ends_in_pyn_folder(p.as_bytes()), "{p}");
        }
    }

    #[test]
    fn windows_rules_apply_only_on_windows() {
        for p in [
            "ab:c",
            "a/b:c",
            "a/CON",
            "con",
            "a/nul.txt",
            "PRN.tar.gz",
            "aux ",
            "COM1",
            "lpt9.log",
            "a/b.",
            "a/b ",
            "a/x?",
            "a/x*y",
            "a/<x>",
            "a/\"x",
            "a/x|y",
        ] {
            assert_eq!(reason(p.as_bytes(), false), None, "{p}");
            assert_eq!(reason(p.as_bytes(), true), Some(Reason::WindowsName), "{p}");
        }
        for p in ["console", "com", "COM10", "lpt", "a/auxiliary", "nulls"] {
            assert_eq!(reason(p.as_bytes(), true), None, "{p}");
        }
    }

    #[test]
    fn length_and_depth_are_capped() {
        let deep = vec!["a"; MAX_DEPTH].join("/");
        assert_eq!(reason(deep.as_bytes(), false), None);
        let deeper = vec!["a"; MAX_DEPTH + 1].join("/");
        assert_eq!(reason(deeper.as_bytes(), false), Some(Reason::TooDeep));
        assert_eq!(reason(&vec![b'a'; MAX_PATH_BYTES], false), None);
        assert_eq!(
            reason(&vec![b'a'; MAX_PATH_BYTES + 1], false),
            Some(Reason::TooLong)
        );
    }

    #[test]
    fn a_set_fails_on_the_first_bad_path_and_names_it() {
        let ok: [&[u8]; 2] = [b"a", b"b/c"];
        assert!(check_paths(ok).is_ok());
        let err = check_paths([&b"a"[..], b"x/.git/y", b"../z"]).unwrap_err();
        assert_eq!(err.path, "x/.git/y");
        assert!(err.to_string().contains("x/.git/y"));
    }

    #[test]
    fn colliding_pairs_are_named() {
        let case: [&[u8]; 3] = [b"a/Arena.png", b"b", b"a/arena.png"];
        assert!(check_collisions(case, false).is_ok());
        let err = check_collisions(case, true).unwrap_err();
        assert_eq!(
            (err.first.as_str(), err.second.as_str()),
            ("a/Arena.png", "a/arena.png")
        );
        let forms = ["\u{e8}".as_bytes(), "e\u{300}".as_bytes()];
        for insensitive in [false, true] {
            assert!(check_collisions(forms, insensitive).is_err());
            assert!(check_collisions([&b"x"[..], b"x"], insensitive).is_ok());
        }
    }

    #[test]
    fn display_escapes_control_characters() {
        let err = check_path(b"a\x1b[31mb").unwrap_err();
        assert!(!err.to_string().contains('\x1b'), "{err}");
    }

    #[test]
    fn a_link_may_point_anywhere_but_must_be_one_a_disk_can_hold() {
        for target in ["a", "../../x", "/usr/bin/python3", "C:/x", "a\\b", "a\nb"] {
            assert_eq!(
                check_link_target(b"d/l", target.as_bytes()),
                Ok(()),
                "{target}"
            );
        }
        let long = "a".repeat(MAX_PATH_BYTES);
        let bad = [
            ("", Reason::LinkEmpty),
            ("a\0b", Reason::LinkNul),
            (long.as_str(), Reason::LinkTooLong),
        ];
        for (target, want) in bad {
            let got = check_link_target(b"l", target.as_bytes());
            assert_eq!(got.map_err(|e| e.reason), Err(want));
        }
    }
}
