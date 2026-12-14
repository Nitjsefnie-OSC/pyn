//! Starts the user's editor on a file, as git does for a commit message and for a rebase todo list.

use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};

use super::GitHome;
use super::stage::clean_bytes;
use crate::workspace::{Settings, Workspace};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Which {
    Message,
    Sequence,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

/// The default editor needs a terminal on both ends of the session; a Windows console sets no `TERM`.
fn no_terminal() -> bool {
    use std::io::IsTerminal;
    std::env::var("TERM").map_or(!cfg!(windows), |t| t == "dumb") || !std::io::stdin().is_terminal()
}

/// The pyn `editor` setting: the workspace's once approved, else the user's. A workspace editor that is not approved
/// is refused, unless an editor variable names one, which the folder's would not have overridden anyway.
pub(crate) fn pyn_setting(ws: &Workspace) -> Result<Option<String>> {
    let named = ["GIT_EDITOR", "PYN_EDITOR", "VISUAL", "EDITOR"]
        .iter()
        .any(|name| non_empty(std::env::var(name).ok()).is_some());
    let mine = match ws.held().editor() {
        Ok(editor) => editor,
        Err(_) if named => None,
        Err(not) => return Err(not.into()),
    };
    let user = crate::userconfig::path()
        .ok()
        .map(|p| Settings::load(&p).unwrap_or_default());
    Ok(non_empty(mine.or_else(|| user.and_then(|u| u.editor))))
}

/// The editor command, see [`command_from`]; `core.editor` comes from the git configuration.
fn command_for(git: &GitHome, which: Which) -> Result<String> {
    command_from(which, pyn_setting(&git.ws)?, &|key| {
        git.repo.config().get(key).map(str::to_string)
    })
}

/// The editor command: `GIT_EDITOR`, `PYN_EDITOR`, the pyn `editor` setting, `core.editor`, `VISUAL`, `EDITOR`, then
/// the platform default, refused without a terminal. A todo list first asks `GIT_SEQUENCE_EDITOR` and `sequence.editor`.
/// `config` answers git configuration keys; a pyn server workspace has none.
pub(crate) fn command_from(
    which: Which,
    pyn_editor: Option<String>,
    config: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    let env = |name: &str| non_empty(std::env::var(name).ok());
    let config = |key: &str| non_empty(config(key));
    if which == Which::Sequence
        && let Some(editor) = env("GIT_SEQUENCE_EDITOR").or_else(|| config("sequence.editor"))
    {
        return Ok(editor);
    }
    if let Some(editor) = env("GIT_EDITOR")
        .or_else(|| env("PYN_EDITOR"))
        .or(pyn_editor)
        .or_else(|| config("core.editor"))
        .or_else(|| env("VISUAL"))
        .or_else(|| env("EDITOR"))
    {
        return Ok(editor);
    }
    if no_terminal() {
        bail!(
            "No terminal (TERM is dumb or unset, or stdin is not a terminal) and no editor is configured; pass -m or -F, or set an editor with `pyn config set editor <command>` or PYN_EDITOR"
        );
    }
    Ok(if cfg!(windows) { "notepad" } else { "vi" }.into())
}

/// Runs the editor on `path` through the shell and waits; `:` means "keep the file as it is".
pub(crate) fn run(git: &GitHome, which: Which, path: &Path) -> Result<()> {
    let editor = command_for(git, which)?;
    run_command(&editor, &git.ws.root, path)
}

pub(crate) fn run_command(editor: &str, dir: &Path, path: &Path) -> Result<()> {
    if editor == ":" {
        return Ok(());
    }
    let status = editor_command(editor, path).current_dir(dir).status();
    match status {
        Ok(s) if s.success() => Ok(()),
        _ => bail!("There was a problem with the editor '{editor}'."),
    }
}

#[cfg(not(windows))]
fn editor_command(editor: &str, path: &Path) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("{editor} \"$@\""))
        .arg(editor)
        .arg(path);
    cmd
}

/// The editor setting is a command line, run by `cmd` as Windows programs expect; `/S` drops only the outer quotes.
#[cfg(windows)]
fn editor_command(editor: &str, path: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("cmd");
    cmd.args(["/D", "/S", "/C"])
        .raw_arg(format!("\"{editor} \"{}\"\"", path.display()));
    cmd
}

/// What the editor left in a message file: comment lines removed, whitespace cleaned. `None` when nothing is left.
pub(crate) fn edited_message(text: &[u8]) -> Option<Vec<u8>> {
    let kept: Vec<&[u8]> = text
        .split(|b| *b == b'\n')
        .filter(|l| !l.starts_with(b"#"))
        .collect();
    let clean = clean_bytes(&kept.join(&b'\n'));
    (clean != b"\n").then_some(clean)
}

/// Lets the user edit `message` in `COMMIT_EDITMSG` under `comment` (lines starting with `#`); `None` for an empty result.
pub(crate) fn edit_message(
    git: &GitHome,
    message: &[u8],
    comment: &str,
) -> Result<Option<Vec<u8>>> {
    edit_message_with(git, message, comment, |_| Ok(()))
}

/// [`edit_message`] with `before` run on the message file between writing it and opening the editor.
pub(crate) fn edit_message_with(
    git: &GitHome,
    message: &[u8],
    comment: &str,
    before: impl FnOnce(&Path) -> Result<()>,
) -> Result<Option<Vec<u8>>> {
    let mut text = message.to_vec();
    if !text.is_empty() && !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(
        b"\n# Please enter the commit message for your changes. Lines starting\n# with '#' will be ignored, and an empty message aborts the commit.\n",
    );
    text.extend_from_slice(comment.as_bytes());
    Ok(edited_message(&edit_text(git, &text, before)?))
}

/// Writes `text` to `COMMIT_EDITMSG`, runs `before` on it, then the editor; returns the file the editor left.
pub(crate) fn edit_text(
    git: &GitHome,
    text: &[u8],
    before: impl FnOnce(&Path) -> Result<()>,
) -> Result<Vec<u8>> {
    let path = git.repo.git().git_dir().join("COMMIT_EDITMSG");
    std::fs::write(&path, text)?;
    before(&path)?;
    run(git, Which::Message, &path)?;
    Ok(std::fs::read(&path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_blank_edges_are_dropped() {
        assert_eq!(
            edited_message(b"# note\n\nsubject  \n\n\nbody\n# more\n\n").unwrap(),
            b"subject\n\nbody\n"
        );
        assert!(edited_message(b"# only\n\n").is_none());
    }
}
