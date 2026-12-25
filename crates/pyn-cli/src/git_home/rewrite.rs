//! What a rebase records about the commits it rewrote: `rewritten-pending` and `rewritten-list` in `rebase-merge/`,
//! and the notes copied from the old commits to the new ones when it ends (`notes.rewriteRef`).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use pyn_git::Expect;
use pyn_gitwork::wildmatch;
use pyn_object::{FileMode, Kind, ObjectId, TreeEntry, encode_tree};

use super::GitHome;
use super::pick::read_text;
use super::stage::identity;

const PENDING: &str = "rewritten-pending";
const LIST: &str = "rewritten-list";
const FLAT_LIMIT: usize = 256;

fn append(path: &Path, text: &str) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

/// Notes that `old` became the commit `HEAD` is on once the commands that melt into it are done.
pub(super) fn record(dir: &Path, old: &ObjectId, head: &ObjectId, more_melds: bool) -> Result<()> {
    append(&dir.join(PENDING), &format!("{old}\n"))?;
    if !more_melds {
        flush(dir, head)?;
    }
    Ok(())
}

pub(super) fn flush(dir: &Path, head: &ObjectId) -> Result<()> {
    let Some(pending) = read_text(&dir.join(PENDING)) else {
        return Ok(());
    };
    let lines: String = pending
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| format!("{l} {head}\n"))
        .collect();
    append(&dir.join(LIST), &lines)?;
    std::fs::remove_file(dir.join(PENDING))?;
    Ok(())
}

pub(super) fn pairs(git: &GitHome, dir: &Path) -> Vec<(ObjectId, ObjectId)> {
    let Some(text) = read_text(&dir.join(LIST)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let (old, new) = l.split_once(' ')?;
            let parse = |h: &str| ObjectId::from_hex(git.algorithm(), h.trim()).ok();
            Some((parse(old)?, parse(new)?))
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Concatenate,
    Overwrite,
    Ignore,
    CatSortUniq,
}

fn env_value(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// The mode that `source` names with `value`. As in git, a bad one is printed and means `ignore`.
fn parse_mode(source: &str, value: &str) -> Mode {
    match value.to_ascii_lowercase().as_str() {
        "concatenate" => Mode::Concatenate,
        "overwrite" => Mode::Overwrite,
        "ignore" => Mode::Ignore,
        "cat_sort_uniq" => Mode::CatSortUniq,
        _ => {
            eprintln!("error: Bad {source} value: '{value}'");
            Mode::Ignore
        }
    }
}

/// `GIT_NOTES_REWRITE_MODE`, else the last `notes.rewriteMode`.
fn mode_of(git: &GitHome) -> Mode {
    const VARIABLE: &str = "GIT_NOTES_REWRITE_MODE";
    if let Some(value) = env_value(VARIABLE) {
        return parse_mode(VARIABLE, &value);
    }
    git.repo
        .config()
        .get_all("notes.rewritemode")
        .into_iter()
        .fold(Mode::Concatenate, |_, value| {
            parse_mode("notes.rewriteMode", value)
        })
}

/// The commit a notes ref is at. As in git, one that cannot be read has none, and is warned about at each reading.
fn tip_of(git: &GitHome, name: &str) -> Option<ObjectId> {
    match git.repo.refs().resolve(name) {
        Ok(tip) => tip,
        // The name is no ref name, so there is no broken ref.
        Err(pyn_git::Error::Invalid { .. }) => None,
        Err(_) => {
            eprintln!("warning: ignoring broken ref {name}");
            None
        }
    }
}

/// The notes refs to rewrite: `GIT_NOTES_REWRITE_REF`, or else `notes.rewriteRef`, which is limited to `refs/notes/`
/// (globs allowed in both). A name that is no ref is warned about and kept, as in git: it has no notes to copy.
fn notes_refs(git: &GitHome) -> Result<Vec<String>> {
    let variable = env_value("GIT_NOTES_REWRITE_REF");
    let given: Vec<&str> = match &variable {
        Some(v) => v.split(':').filter(|part| !part.is_empty()).collect(),
        None => git.repo.config().get_all("notes.rewriteref"),
    };
    let existing = git.repo.refs().names("refs/")?;
    let mut out: Vec<String> = Vec::new();
    for pattern in given {
        if variable.is_none() && !pattern.starts_with("refs/notes/") {
            eprintln!("warning: Refusing to rewrite notes in {pattern} (outside of refs/notes/)");
            continue;
        }
        // As in git, a backslash alone does not make a name a glob.
        if pattern.contains(['*', '?', '[']) {
            let prefix = if pattern.starts_with("refs/") {
                ""
            } else {
                "refs/"
            };
            let pattern = format!("{prefix}{pattern}");
            for name in &existing {
                if wildmatch(pattern.as_bytes(), name.as_bytes(), false) && !out.contains(name) {
                    out.push(name.clone());
                }
            }
        } else {
            if tip_of(git, pattern).is_none() {
                eprintln!("warning: notes ref {pattern} is invalid");
            }
            if !out.iter().any(|name| name == pattern) {
                out.push(pattern.to_string());
            }
        }
    }
    Ok(out)
}

type Notes = BTreeMap<String, ObjectId>;

fn read_notes(git: &GitHome, tree: &ObjectId, prefix: &str, out: &mut Notes) -> Result<()> {
    for entry in git.repo.tree(tree)? {
        let name = String::from_utf8_lossy(&entry.name).into_owned();
        if entry.mode.is_tree() {
            read_notes(git, &entry.id, &format!("{prefix}{name}"), out)?;
        } else {
            out.insert(format!("{prefix}{name}"), entry.id);
        }
    }
    Ok(())
}

type Fanned<'a> = (
    Vec<(&'a str, &'a ObjectId)>,
    BTreeMap<&'a str, Vec<(&'a String, &'a ObjectId)>>,
);

/// Splits notes at `depth` into files here and two-character folders; a name too short to split stays a file.
fn fan_out<'a>(notes: &[(&'a String, &'a ObjectId)], depth: usize, split: bool) -> Fanned<'a> {
    let (mut leaves, mut groups) = (Vec::new(), BTreeMap::<_, Vec<_>>::new());
    for &(hex, blob) in notes {
        match hex.get(depth * 2..depth * 2 + 2).filter(|_| split) {
            Some(dir) => groups.entry(dir).or_default().push((hex, blob)),
            None => leaves.push((hex.get(depth * 2..).unwrap_or(hex), blob)),
        }
    }
    (leaves, groups)
}

fn write_level(
    git: &GitHome,
    notes: &[(&String, &ObjectId)],
    depth: usize,
    fanout: usize,
) -> Result<ObjectId> {
    let (leaves, groups) = fan_out(notes, depth, depth < fanout);
    let mut entries: Vec<TreeEntry> = leaves
        .into_iter()
        .map(|(name, blob)| TreeEntry {
            mode: FileMode::Regular,
            name: name.as_bytes().to_vec(),
            id: *blob,
        })
        .collect();
    for (dir, group) in groups {
        entries.push(TreeEntry {
            mode: FileMode::Tree,
            name: dir.as_bytes().to_vec(),
            id: write_level(git, &group, depth + 1, fanout)?,
        });
    }
    let body = encode_tree(git.algorithm(), &entries)?;
    Ok(git.repo.objects().write(Kind::Tree, &body)?)
}

fn combine(git: &GitHome, mode: Mode, current: &ObjectId, incoming: &ObjectId) -> Result<ObjectId> {
    let (cur, new) = (git.repo.blob(current)?, git.repo.blob(incoming)?);
    let merged = match mode {
        Mode::Overwrite => return Ok(*incoming),
        Mode::Ignore => return Ok(*current),
        Mode::Concatenate => {
            let mut text = cur.strip_suffix(b"\n").unwrap_or(&cur).to_vec();
            text.extend_from_slice(b"\n\n");
            text.extend_from_slice(&new);
            text
        }
        Mode::CatSortUniq => {
            let mut lines: Vec<&[u8]> = cur
                .split(|b| *b == b'\n')
                .chain(new.split(|b| *b == b'\n'))
                .filter(|l| !l.is_empty())
                .collect();
            lines.sort();
            lines.dedup();
            let mut text = lines.join(&b'\n');
            text.push(b'\n');
            text
        }
    };
    Ok(git.repo.objects().write(Kind::Blob, &merged)?)
}

fn copy_into(git: &GitHome, name: &str, list: &[(ObjectId, ObjectId)], mode: Mode) -> Result<()> {
    let tip = tip_of(git, name);
    let mut notes = Notes::new();
    if let Some(tip) = &tip {
        let reading = || format!("Failed to read notes tree referenced by {name} ({tip})");
        let tree = git.repo.commit(tip).with_context(reading)?.tree;
        read_notes(git, &tree, "", &mut notes).with_context(reading)?;
    }
    let mut changed = false;
    for (old, new) in list {
        let (old_hex, new_hex) = (old.to_hex(), new.to_hex());
        let Some(from) = notes.get(&old_hex).copied() else {
            continue;
        };
        if old == new {
            continue;
        }
        let merged = match notes.get(&new_hex) {
            Some(current) => combine(git, mode, current, &from)?,
            None => from,
        };
        changed |= notes.insert(new_hex, merged) != Some(merged);
    }
    if !changed {
        return Ok(());
    }
    let fanout = match notes.len() {
        0..=FLAT_LIMIT => 0,
        n if n <= FLAT_LIMIT * 256 => 1,
        _ => 2,
    };
    let sorted: Vec<(&String, &ObjectId)> = notes.iter().collect();
    let tree = write_level(git, &sorted, 0, fanout)?;
    let record = pyn_object::Commit {
        tree,
        parents: tip.into_iter().collect(),
        author: identity(git, "author")?,
        committer: identity(git, "committer")?,
        extra_headers: Vec::new(),
        message: b"Notes added by 'git notes copy'\n".to_vec(),
    };
    let id = git
        .repo
        .objects()
        .write(Kind::Commit, &record.encode(git.algorithm())?)?;
    git.repo
        .refs()
        .update_checked(name, tip.map_or(Expect::Absent, Expect::Id), &id)?;
    git.log_ref(
        name,
        tip.as_ref(),
        &id,
        "notes: Notes added by 'git notes copy'",
        false,
    )
}

/// Copies the notes of every rewritten commit to its replacement, as `notes.rewrite.rebase` allows.
pub(super) fn copy_notes(git: &GitHome, dir: &Path) -> Result<()> {
    if !git.repo.bool_setting("notes.rewrite.rebase", true) {
        return Ok(());
    }
    let list = pairs(git, dir);
    if list.is_empty() {
        return Ok(());
    }
    let mode = mode_of(git);
    for name in notes_refs(git)? {
        copy_into(git, &name, &list, mode)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyn_object::Algorithm;

    #[test]
    fn note_names_too_short_or_not_ascii_stay_files() {
        let id = ObjectId::zero(Algorithm::Sha1);
        let names = [
            "abcd".to_string(),
            "x".to_string(),
            "\u{20ac}ab".to_string(),
        ];
        let notes: Vec<(&String, &ObjectId)> = names.iter().map(|n| (n, &id)).collect();
        let (leaves, groups) = fan_out(&notes, 0, true);
        assert_eq!(groups.keys().copied().collect::<Vec<_>>(), ["ab"]);
        assert_eq!(
            leaves.iter().map(|l| l.0).collect::<Vec<_>>(),
            ["x", "\u{20ac}ab"]
        );
        let (leaves, _) = fan_out(&notes, 1, false);
        assert_eq!(
            leaves.iter().map(|l| l.0).collect::<Vec<_>>(),
            ["cd", "x", "\u{20ac}ab"]
        );
    }
}
