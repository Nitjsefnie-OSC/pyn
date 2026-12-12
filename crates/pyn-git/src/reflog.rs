use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use pyn_object::{Algorithm, ObjectId, Signature};

use crate::error::{Error, Result, corrupt, invalid, io_at};
use crate::refs::{Ref, RefStore, check_name, create_lock, lock_path, remove_empty_tree, walk};

/// Whether git gives `name` a reflog of its own accord: `HEAD`, branches, remote-tracking branches and notes.
pub fn logged_by_default(name: &str) -> bool {
    name == "HEAD"
        || ["refs/heads/", "refs/remotes/", "refs/notes/"]
            .iter()
            .any(|p| name.starts_with(p))
}

/// Lock files that go when this does.
struct Locks(Vec<PathBuf>);

impl Locks {
    fn take(&mut self, path: PathBuf) -> Result<()> {
        let parent = path.parent().ok_or_else(|| invalid("ref name", ""))?;
        fs::create_dir_all(parent).map_err(io_at(parent))?;
        create_lock(&path)?;
        self.0.push(path);
        Ok(())
    }
}

impl Drop for Locks {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// Whether the last write to `file` was cut off before its newline.
fn torn(file: &mut fs::File) -> std::io::Result<bool> {
    if file.seek(SeekFrom::End(0))? == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last != *b"\n")
}

/// Lines that were added to a reflog, so that they can be taken out again.
#[derive(Debug)]
pub struct Appended {
    name: String,
    before: Option<u64>,
    after: u64,
}

/// One line of a reflog: a ref moving from `old` to `new`, who did it and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflogEntry {
    pub old: ObjectId,
    pub new: ObjectId,
    pub who: Signature,
    pub message: String,
}

impl ReflogEntry {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let plain = |text: &[u8]| -> Vec<u8> {
            let kept = text.iter().filter(|b| !b"<>\n".contains(b));
            kept.copied().collect()
        };
        out.extend_from_slice(format!("{} {} ", self.old, self.new).as_bytes());
        out.extend(plain(&self.who.name));
        out.extend_from_slice(b" <");
        out.extend(plain(&self.who.email));
        let sign = if self.who.offset_minutes < 0 {
            '-'
        } else {
            '+'
        };
        let abs = self.who.offset_minutes.unsigned_abs();
        out.extend_from_slice(
            format!("> {} {sign}{:02}{:02}", self.who.time, abs / 60, abs % 60).as_bytes(),
        );
        let message = self.message.replace('\n', " ");
        if !message.is_empty() {
            out.push(b'\t');
            out.extend_from_slice(message.trim_end().as_bytes());
        }
        out.push(b'\n');
        out
    }

    fn parse(algorithm: Algorithm, line: &[u8]) -> Result<Self> {
        let bad = || corrupt("reflog", "malformed line");
        let hex_len = algorithm.digest_len() * 2;
        // The message starts after the identity, whose name may hold a tab.
        let end = line.iter().position(|b| *b == b'>').ok_or_else(bad)?;
        let tab = (line.iter().skip(end).position(|b| *b == b'\t')).map(|i| end + i);
        let (head, message) = match tab.and_then(|i| line.split_at_checked(i)) {
            Some((head, tab)) => (head, tab.get(1..).unwrap_or_default()),
            None => (line, &b""[..]),
        };
        fn text(b: &[u8]) -> Result<&str> {
            std::str::from_utf8(b).map_err(|_| corrupt("reflog", "malformed line"))
        }
        let field = |range: std::ops::Range<usize>| head.get(range).ok_or_else(bad);
        let old = ObjectId::from_hex(algorithm, text(field(0..hex_len)?)?).map_err(|_| bad())?;
        let new = ObjectId::from_hex(algorithm, text(field(hex_len + 1..2 * hex_len + 1)?)?)
            .map_err(|_| bad())?;
        let who = head.get(2 * hex_len + 2..).ok_or_else(bad)?;
        let (ident, tail) = who
            .iter()
            .rposition(|b| *b == b'>')
            .and_then(|gt| who.split_at_checked(gt))
            .ok_or_else(bad)?;
        let (name, email) = ident
            .iter()
            .position(|b| *b == b'<')
            .and_then(|lt| ident.split_at_checked(lt))
            .ok_or_else(bad)?;
        let email = email.get(1..).unwrap_or_default();
        let tail = text(tail.get(1..).unwrap_or_default())?.trim();
        let (time, zone) = tail.split_once(' ').ok_or_else(bad)?;
        let sign = match zone.as_bytes().first() {
            Some(b'+') => 1,
            Some(b'-') => -1,
            _ => return Err(bad()),
        };
        if zone.len() != 5 {
            return Err(bad());
        }
        let digits = |r: std::ops::Range<usize>| -> Result<i32> {
            zone.get(r).and_then(|d| d.parse().ok()).ok_or_else(bad)
        };
        let (hours, minutes) = (digits(1..3)?, digits(3..5)?);
        Ok(Self {
            old,
            new,
            who: Signature {
                name: name.strip_suffix(b" ").unwrap_or(name).to_vec(),
                email: email.to_vec(),
                time: time.parse().map_err(|_| bad())?,
                offset_minutes: sign * (hours * 60 + minutes),
            },
            message: String::from_utf8_lossy(message).into_owned(),
        })
    }
}

impl RefStore {
    fn reflog_path(&self, name: &str) -> PathBuf {
        self.dir_for(name).join("logs").join(name)
    }

    /// Whether `name` has a reflog file.
    pub fn has_reflog(&self, name: &str) -> bool {
        check_name(name).is_ok() && self.reflog_path(name).is_file()
    }

    /// Appends to the reflog of `name` when it exists or `create` is set; returns whether a line was written.
    pub fn append_reflog(&self, name: &str, entry: &ReflogEntry, create: bool) -> Result<bool> {
        let added = self.append_reflog_lines(name, std::slice::from_ref(entry), create)?;
        Ok(added.is_some())
    }

    /// [`RefStore::append_reflog`] for several lines, which are all written or none.
    pub fn append_reflog_lines(
        &self,
        name: &str,
        entries: &[ReflogEntry],
        create: bool,
    ) -> Result<Option<Appended>> {
        check_name(name)?;
        let path = self.reflog_path(name);
        let before = self.reflog_len(name);
        if before.is_none() && !create {
            return Ok(None);
        }
        let mut added = Appended {
            name: name.to_owned(),
            before,
            after: 0,
        };
        self.make_room(name)?;
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(io_at(&path))?;
        let mut lines: Vec<u8> = entries.iter().flat_map(ReflogEntry::encode).collect();
        if torn(&mut file).map_err(io_at(&path))? {
            lines.insert(0, b'\n');
        }
        let start = added.before.unwrap_or_default();
        added.after = start + lines.len() as u64;
        if let Err(e) = file.write_all(&lines) {
            added.after = file.metadata().map_or(start, |m| m.len());
            drop(file);
            self.take_back(&added);
            return Err(io_at(&path)(e));
        }
        Ok(Some(added))
    }

    /// Removes lines just added, unless others follow them; the lock they were written under is still held.
    pub fn take_back(&self, added: &Appended) {
        if self.reflog_len(&added.name) != Some(added.after) {
            return;
        }
        let _ = self.cut_reflog(&added.name, added.before);
    }

    /// How long the reflog of `name` is in bytes; `None` without one.
    pub fn reflog_len(&self, name: &str) -> Option<u64> {
        let found = fs::metadata(self.reflog_path(name)).ok()?;
        found.is_file().then_some(found.len())
    }

    /// Cuts the reflog of `name` back to the length it had, which takes no space on the disk; `None` removes it.
    pub fn cut_reflog(&self, name: &str, len: Option<u64>) -> Result<()> {
        check_name(name)?;
        let path = self.reflog_path(name);
        let Some(len) = len else {
            return self.write_reflog(name, &[]);
        };
        let file = OpenOptions::new().write(true).open(&path);
        file.and_then(|f| f.set_len(len)).map_err(io_at(&path))
    }

    /// Makes the folder of the reflog of `name`, clearing away what deleted refs left there: empty folders where the
    /// file goes, and the log of a ref that a folder is named like now.
    fn make_room(&self, name: &str) -> Result<()> {
        let path = self.reflog_path(name);
        for (i, _) in name.match_indices('/') {
            let above = name.get(..i).unwrap_or_default();
            let file = self.reflog_path(above);
            if file.is_file() && matches!(self.read(above), Ok(None)) {
                fs::remove_file(&file).map_err(io_at(&file))?;
            }
        }
        let parent = path.parent().ok_or_else(|| invalid("reflog", name))?;
        fs::create_dir_all(parent).map_err(io_at(parent))?;
        if path.is_dir() {
            remove_empty_tree(&path);
        }
        Ok(())
    }

    /// Runs `write` while nothing else can log to `name`: under the lock of the ref and, for `HEAD`, of its branch.
    pub fn with_log_locked<T, E: From<Error>>(
        &self,
        name: &str,
        write: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        check_name(name)?;
        let mut locks = Locks(Vec::new());
        let path = self.dir_for(name).join(name);
        locks.take(lock_path(&path))?;
        let mut held = path;
        if name == "HEAD"
            && let Some(Ref::Symbolic(target)) = self.read(name)?
        {
            held = self.dir_for(&target).join(&target);
            locks.take(lock_path(&held))?;
        }
        let done = write();
        drop(locks);
        // A branch with no commit yet had no folder for its lock.
        if let Some(parent) = held.parent() {
            self.prune_empty_dirs(&self.common_dir.join("refs"), parent);
        }
        done
    }

    /// The reflog of `name`, oldest line first, without the lines that do not parse; empty when there is none.
    pub fn read_reflog(&self, name: &str) -> Result<Vec<ReflogEntry>> {
        check_name(name)?;
        let path = self.reflog_path(name);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_at(&path)(e)),
        };
        Ok(bytes
            .split(|b| *b == b'\n')
            .filter_map(|l| ReflogEntry::parse(self.algorithm, l).ok())
            .collect())
    }

    /// Rewrites the reflog of `name` to what `edit` makes of it (`None` leaves it), keeping out every write that
    /// would log to it meanwhile.
    pub fn edit_reflog<E: From<Error>>(
        &self,
        name: &str,
        edit: impl FnOnce(Vec<ReflogEntry>) -> std::result::Result<Option<Vec<ReflogEntry>>, E>,
    ) -> std::result::Result<(), E> {
        self.with_log_locked(name, || {
            if let Some(entries) = edit(self.read_reflog(name)?)? {
                self.replace_reflog(name, &entries)?;
            }
            Ok(())
        })
    }

    /// Replaces the reflog of `name` with `entries`, or removes the file when there are none.
    pub fn write_reflog(&self, name: &str, entries: &[ReflogEntry]) -> Result<()> {
        check_name(name)?;
        let path = self.reflog_path(name);
        if entries.is_empty() {
            // A folder there holds the logs of other refs.
            if !path.is_file() {
                return Ok(());
            }
            return match fs::remove_file(&path) {
                Ok(()) => {
                    self.prune_log_dirs(name);
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(io_at(&path)(e)),
            };
        }
        self.replace_reflog(name, entries)
    }

    /// Replaces the reflog of `name` with `entries`, leaving an empty file when there are none (as `reflog expire`).
    pub fn replace_reflog(&self, name: &str, entries: &[ReflogEntry]) -> Result<()> {
        check_name(name)?;
        let path = self.reflog_path(name);
        self.make_room(name)?;
        let lock = lock_path(&path);
        let mut file = create_lock(&lock)?;
        let body: Vec<u8> = entries.iter().flat_map(ReflogEntry::encode).collect();
        let result = file
            .write_all(&body)
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&lock, &path));
        if let Err(e) = result {
            let _ = fs::remove_file(&lock);
            self.prune_log_dirs(name);
            return Err(io_at(&path)(e));
        }
        Ok(())
    }

    /// The refs under `prefix` that have a reflog, whether they exist or not.
    pub fn reflogs(&self, prefix: &str) -> Result<Vec<String>> {
        let mut found = Vec::new();
        let dir = self.dir_for(prefix).join("logs");
        walk(&dir.join(prefix), prefix.trim_end_matches('/'), &mut found)?;
        found.sort();
        Ok(found)
    }

    /// Moves the reflog of `old` to `new`, as a branch rename does.
    pub fn rename_reflog(&self, old: &str, new: &str) -> Result<()> {
        check_name(old)?;
        check_name(new)?;
        let (from, to) = (self.reflog_path(old), self.reflog_path(new));
        if !from.is_file() {
            return Ok(());
        }
        self.make_room(new)?;
        fs::rename(&from, &to).map_err(io_at(&from))?;
        self.prune_log_dirs(old);
        Ok(())
    }

    fn prune_log_dirs(&self, name: &str) {
        if let Some(parent) = self.reflog_path(name).parent() {
            self.prune_empty_dirs(&self.dir_for(name).join("logs/refs"), parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 \
                        A U Thor <a@example.com> 1700000000 +0130\tcommit: \u{e9}t\u{e9}";

    #[test]
    fn parses_a_line() {
        let e = ReflogEntry::parse(Algorithm::Sha1, LINE.as_bytes()).unwrap();
        assert_eq!(
            (e.who.name.as_slice(), e.who.email.as_slice()),
            (&b"A U Thor"[..], &b"a@example.com"[..])
        );
        assert_eq!((e.who.time, e.who.offset_minutes), (1_700_000_000, 90));
        assert_eq!(e.message, "commit: \u{e9}t\u{e9}");
    }

    #[test]
    fn a_zone_with_a_multibyte_character_is_an_error() {
        let line = LINE.replace("+0130", "+1\u{e9}2");
        assert!(ReflogEntry::parse(Algorithm::Sha1, line.as_bytes()).is_err());
    }

    #[test]
    fn every_prefix_parses_or_fails_without_panicking() {
        for n in 0..LINE.len() {
            let _ = ReflogEntry::parse(Algorithm::Sha1, &LINE.as_bytes()[..n]);
        }
    }

    fn store() -> (tempfile::TempDir, RefStore, ReflogEntry) {
        let dir = tempfile::tempdir().unwrap();
        crate::init(dir.path(), true, Algorithm::Sha1, "main").unwrap();
        let path = dir.path().to_path_buf();
        let entry = ReflogEntry::parse(Algorithm::Sha1, LINE.as_bytes()).unwrap();
        let refs = RefStore::new(path.clone(), path, Algorithm::Sha1);
        (dir, refs, entry)
    }

    #[test]
    fn a_torn_line_is_skipped_and_does_not_take_the_next_one_with_it() {
        let (dir, refs, entry) = store();
        refs.append_reflog("HEAD", &entry, true).unwrap();
        let path = dir.path().join("logs/HEAD");
        let mut body = fs::read(&path).unwrap();
        body.extend_from_slice(b"1111 torn");
        fs::write(&path, body).unwrap();
        refs.append_reflog("HEAD", &entry, false).unwrap();
        assert_eq!(refs.read_reflog("HEAD").unwrap(), [entry.clone(), entry]);
    }

    #[test]
    fn a_tab_in_a_name_does_not_end_the_line_before_its_message() {
        let (_dir, refs, mut entry) = store();
        entry.who.name = b"So\tl".to_vec();
        refs.append_reflog("HEAD", &entry, true).unwrap();
        assert_eq!(refs.read_reflog("HEAD").unwrap(), [entry]);
    }

    #[test]
    fn lines_taken_back_leave_the_log_as_it_was() {
        let (dir, refs, entry) = store();
        let name = "refs/heads/a/b";
        let added = refs.append_reflog_lines(name, &[entry.clone(), entry.clone()], true);
        refs.take_back(&added.unwrap().unwrap());
        assert!(!dir.path().join("logs/refs/heads/a").exists());
        refs.append_reflog(name, &entry, true).unwrap();
        let added = refs.append_reflog_lines(name, std::slice::from_ref(&entry), false);
        let added = added.unwrap().unwrap();
        refs.append_reflog(name, &entry, false).unwrap();
        refs.take_back(&added);
        assert_eq!(refs.read_reflog(name).unwrap().len(), 3);
    }

    #[test]
    fn the_log_of_a_deleted_ref_makes_way_for_a_folder_and_one_of_a_ref_does_not() {
        let (_dir, refs, entry) = store();
        refs.append_reflog("refs/heads/a", &entry, true).unwrap();
        refs.update("refs/heads/a", &entry.new).unwrap();
        assert!(refs.append_reflog("refs/heads/a/b", &entry, true).is_err());
        assert!(refs.has_reflog("refs/heads/a"));
        refs.delete("refs/heads/a", crate::refs::Expect::Any)
            .unwrap();
        refs.write_reflog("refs/heads/a/b", std::slice::from_ref(&entry))
            .unwrap();
        assert_eq!(refs.reflogs("refs/heads/").unwrap(), ["refs/heads/a/b"]);
    }

    #[test]
    fn empty_folders_make_way_for_a_log() {
        let (dir, refs, entry) = store();
        let folder = dir.path().join("logs/refs/heads/a/b");
        fs::create_dir_all(&folder).unwrap();
        refs.append_reflog("refs/heads/a", &entry, true).unwrap();
        assert_eq!(refs.read_reflog("refs/heads/a").unwrap().len(), 1);
    }

    #[test]
    fn an_edit_keeps_the_branch_head_is_on_from_moving() {
        let (dir, refs, entry) = store();
        refs.append_reflog("HEAD", &entry, true).unwrap();
        let other = RefStore::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            Algorithm::Sha1,
        );
        refs.edit_reflog("HEAD", |log| {
            assert_eq!(log.len(), 1);
            assert!(other.update("refs/heads/main", &entry.new).is_err());
            Ok::<_, Error>(Some(Vec::new()))
        })
        .unwrap();
        assert!(refs.read_reflog("HEAD").unwrap().is_empty());
        other.update("refs/heads/main", &entry.new).unwrap();
    }
}
