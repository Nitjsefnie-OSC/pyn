//! Looks up the file a lock names, so a pattern or a mistyped path does not pass for protection.

use anyhow::{Result, bail};
use pyn_object::fold_key;

use crate::sanitize;
use crate::workspace::Workspace;

pub(crate) enum Named {
    File,
    /// Only a file whose name differs in case is there.
    OtherCase(String),
    Nowhere,
    /// Not on disk, and the branch's files could not be read.
    Unknown,
}

/// Finds `path` on disk, among `tracked` paths, then in the branch's files, which `listed` reads only if needed.
pub(crate) fn find<'a, 'l>(
    ws: Option<&Workspace>,
    path: &str,
    tracked: impl Iterator<Item = &'a str> + Clone,
    listed: impl FnOnce() -> Result<Option<&'l [String]>>,
) -> Result<Named> {
    let on_disk = ws.and_then(|w| {
        let name = crate::spelling::spelled(w, path)?;
        (w.has(&name) && !w.abs(&name).is_dir()).then_some(name)
    });
    if on_disk.as_deref() == Some(path) || tracked.clone().any(|t| t == path) {
        return Ok(Named::File);
    }
    let listed = listed()?;
    let branch = || listed.into_iter().flatten().map(String::as_str);
    if branch().any(|p| p == path) {
        return Ok(Named::File);
    }
    let key = fold_key(path);
    let same = |p: &str| fold_key(p) == key;
    let near = on_disk
        .or_else(|| tracked.into_iter().find(|p| same(p)).map(str::to_string))
        .or_else(|| branch().find(|p| same(p)).map(str::to_string));
    Ok(match near {
        Some(other) => Named::OtherCase(other),
        None if listed.is_some() => Named::Nowhere,
        None => Named::Unknown,
    })
}

impl Named {
    /// Refuses `arg` when `path` has pattern characters and no file has that very name.
    pub(crate) fn refuse_pattern(&self, path: &str, arg: &str) -> Result<()> {
        if !matches!(self, Self::File) && path.contains(['*', '?', '[']) {
            bail!("`pyn lock` takes file names, not patterns, and no file is named {arg}");
        }
        Ok(())
    }

    /// Says on standard error that the lock on `path` may not protect the file that was meant.
    pub(crate) fn warn(&self, path: &str) {
        let said = match self {
            Self::File | Self::Unknown => return,
            Self::OtherCase(other) => format!(
                "warning: {path} differs only in case from {other}; this locked {path}, not the file named {other}"
            ),
            Self::Nowhere => format!(
                "warning: no file {path} is on the branch or in the workspace; it is locked, so check the name"
            ),
        };
        eprintln!("{}", sanitize::text(&said));
    }
}
