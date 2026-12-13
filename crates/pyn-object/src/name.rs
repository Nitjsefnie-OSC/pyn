//! Folding of a path component the way case-insensitive, HFS+, NTFS and casefolding ext4 file systems equate names.

/// Code points a file system ignores when comparing names: HFS+ some of them, ext4 and f2fs with casefolding all
/// (Unicode `Default_Ignorable_Code_Point`).
fn ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// A name as those file systems would equate it: ignorables, a stream suffix and trailing dots and spaces dropped.
pub fn fold_name(part: &[u8]) -> String {
    let text = String::from_utf8_lossy(part);
    let mut name: String = text.chars().filter(|c| !ignorable(*c)).collect();
    if let Some(at) = name.find(':') {
        name.truncate(at);
    }
    name.trim_end_matches(['.', ' ']).to_ascii_lowercase()
}

/// Whether the folded name is `.base` or one of its NTFS short names (`base~N`, or `ba1a2b~N` once four are taken).
pub fn names_dir(folded: &str, base: &str) -> bool {
    folded.strip_prefix('.') == Some(base) || is_short_name(folded, base, "")
}

/// Whether a path component is git's metadata directory `.git` or its short name `git~N`, however folded.
pub fn is_git_dir_name(part: &[u8]) -> bool {
    names_dir(&fold_name(part), "git")
}

/// Whether the folded name is an NTFS short name (`local_~1`, or `lo1a2b~1` once four are taken) of a longer name
/// whose own short stem starts with `stem` and ends in `ext`.
fn is_short_name(folded: &str, stem: &str, ext: &str) -> bool {
    let Some((head, digits)) = folded
        .strip_suffix(ext)
        .and_then(|base| base.rsplit_once('~'))
    else {
        return false;
    };
    let full = head == stem || head.len() + 1 + digits.len() == 8;
    let hashed = stem
        .get(..2)
        .and_then(|two| head.strip_prefix(two))
        .is_some_and(|hash| !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()));
    full && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !head.is_empty()
        && (stem.starts_with(head) || hashed)
}

/// Whether a name directly in `.pyn/` is the folder of machine-local state, `local_only`, however spelled.
pub(crate) fn names_local_only(part: &[u8]) -> bool {
    let folded = fold_name(part);
    folded == "local_only" || is_short_name(&folded, "local_", "")
}

/// The file pyn itself reads directly in `.pyn/` that this name would be on some disk, however spelled.
pub(crate) fn names_pyn_file(part: &[u8]) -> Option<&'static str> {
    let folded = fold_name(part);
    if folded == "pyn.toml" || is_short_name(&folded, "pyn", ".tom") {
        Some("pyn.toml")
    } else {
        (folded == "ignore").then_some("ignore")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_names_fold_and_short_names_match() {
        for bad in [
            ".git",
            ".GIT",
            ".git.",
            "GIT~1",
            "git~12",
            ".g\u{200c}it",
            ".git:s",
            ".gi\u{ad}t",
            ".git\u{fe0f}",
        ] {
            assert!(is_git_dir_name(bad.as_bytes()), "{bad}");
        }
        for ok in [".gitignore", "git~", "git~x", "git", "a.git", "digit~1"] {
            assert!(!is_git_dir_name(ok.as_bytes()), "{ok}");
        }
    }

    #[test]
    fn the_local_folder_is_known_in_every_spelling() {
        for bad in [
            "local_only",
            "LOCAL_ONLY",
            "Local_Only",
            "local_only.",
            "local_only ",
            "local_only. .",
            "local_only:s",
            "local_only::$INDEX_ALLOCATION",
            "local\u{200c}_only",
            "local_\u{ad}only",
            "\u{feff}local_only",
            "LOCAL_~1",
            "local_~4",
            "LOCAL~10",
            "LO1A2B~1",
            "lo12ab~3.",
        ] {
            assert!(names_local_only(bad.as_bytes()), "{bad}");
        }
        for ok in [
            "local_only_notes",
            "local_only.md",
            "local-only",
            "local",
            "local_~x",
            "local_~",
            "lo~1",
            "loader~1",
            "local.el~",
            "xlocal_only",
            "pipelines",
        ] {
            assert!(!names_local_only(ok.as_bytes()), "{ok}");
        }
    }

    #[test]
    fn the_files_pyn_reads_are_known_in_every_spelling() {
        for (name, want) in [
            ("pyn.toml", Some("pyn.toml")),
            ("PYN.toml", Some("pyn.toml")),
            ("pyn.toml.", Some("pyn.toml")),
            ("PYN~1.TOM", Some("pyn.toml")),
            ("PY1A2B~1.TOM", Some("pyn.toml")),
            ("Ignore", Some("ignore")),
            ("ignore ", Some("ignore")),
            ("pyn.toml.mine", None),
            ("ignore.bak", None),
            ("CODEOWNERS", None),
        ] {
            assert_eq!(names_pyn_file(name.as_bytes()), want, "{name}");
        }
    }
}
