//! The text `git blame` prints: the aligned default and annotate layouts and the porcelain formats.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow};
use pyn_object::{ObjectId, Signature};

use super::GitHome;
use super::blame_color::Coloring;
use super::blame_walk::Origin;
use super::plumbing::quote;
use crate::date_mode::DateMode;

/// What is shown of a commit.
pub(super) struct Info {
    pub author: Signature,
    pub committer: Signature,
    pub summary: Vec<u8>,
    pub boundary: bool,
}

/// A run of final lines blamed on consecutive lines of one origin.
pub(super) struct Entry {
    pub origin: usize,
    pub s_lno: usize,
    pub lno: usize,
    pub count: usize,
    pub ignored: bool,
    pub unblamable: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Flags {
    pub porcelain: bool,
    pub line_porcelain: bool,
    pub annotate: bool,
    pub long_names: bool,
    pub raw_time: bool,
    pub show_name: bool,
    pub show_number: bool,
    pub no_author: bool,
    pub show_email: bool,
    pub blank_boundary: bool,
    pub mark_ignored: bool,
    pub mark_unblamable: bool,
    pub score_debug: bool,
}

pub(super) struct Layout<'a> {
    pub git: &'a GitHome,
    pub flags: Flags,
    /// `Some(n)` when the abbreviation length was given (already raised by one for the boundary mark).
    pub abbrev: Option<usize>,
    pub date: DateMode,
    pub now: i64,
    pub path: &'a [u8],
    pub origins: &'a [Origin],
    pub infos: &'a HashMap<ObjectId, Info>,
    pub lines: &'a [&'a [u8]],
    pub color: Coloring,
    /// Per origin, git's reference count, for `--score-debug`.
    pub refs: &'a [usize],
    /// The revision of the blamed path at each commit, shown after the id of the default layout when not empty.
    pub revisions: &'a HashMap<ObjectId, u64>,
}

fn tz_string(offset_minutes: i32) -> String {
    let abs = offset_minutes.unsigned_abs();
    format!(
        "{}{:02}{:02}",
        if offset_minutes < 0 { '-' } else { '+' },
        abs / 60,
        abs % 60
    )
}

fn decimal_width(n: usize) -> usize {
    n.to_string().len()
}

/// Display columns of `text` as git counts them; bytes when it is not valid UTF-8.
fn str_width(text: &[u8]) -> usize {
    let Ok(s) = std::str::from_utf8(text) else {
        return text.len();
    };
    s.chars().map(char_width).sum()
}

fn char_width(c: char) -> usize {
    let u = c as u32;
    match u {
        0..=0x1f | 0x7f..=0x9f => 0,
        0x300..=0x36f | 0x200b..=0x200f | 0x20d0..=0x20ff | 0xfe00..=0xfe0f | 0xfe20..=0xfe2f => 0,
        0x1100..=0x115f
        | 0x2e80..=0x303e
        | 0x3041..=0x33ff
        | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff
        | 0xa000..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe6f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1f64f
        | 0x1f900..=0x1f9ff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

fn pad(out: &mut Vec<u8>, count: usize) {
    out.extend(std::iter::repeat_n(b' ', count));
}

impl Layout<'_> {
    fn origin(&self, e: &Entry) -> Result<&Origin> {
        self.origins
            .get(e.origin)
            .ok_or_else(|| anyhow!("blame origin {} out of range", e.origin))
    }

    fn info(&self, e: &Entry) -> Result<&Info> {
        let commit = self.origin(e)?.commit;
        self.infos
            .get(&commit)
            .ok_or_else(|| anyhow!("no details for commit {}", commit.to_hex()))
    }

    fn line(&self, lno: usize) -> Result<&[u8]> {
        self.lines
            .get(lno)
            .copied()
            .ok_or_else(|| anyhow!("blame line {lno} out of range"))
    }

    /// Letters and digits in the entry's lines, plus one.
    fn score(&self, e: &Entry) -> Result<usize> {
        let lines = e
            .lno
            .checked_add(e.count)
            .and_then(|end| self.lines.get(e.lno..end))
            .ok_or_else(|| anyhow!("blame lines {} to {} out of range", e.lno, e.count))?;
        Ok(1 + lines
            .iter()
            .map(|l| l.iter().filter(|b| b.is_ascii_alphanumeric()).count())
            .sum::<usize>())
    }

    fn time(&self, who: &Signature) -> String {
        let width = self.date.width();
        if self.flags.raw_time {
            return format!("{} {}", who.time, tz_string(who.offset_minutes));
        }
        let mut text = self.date.format(who, self.now);
        let used = str_width(text.as_bytes());
        if used < width {
            text.push_str(&" ".repeat(width - used));
        }
        text
    }

    fn name_of(&self, who: &Signature) -> Vec<u8> {
        if self.flags.show_email {
            let mut v = b"<".to_vec();
            v.extend_from_slice(&who.email);
            v.push(b'>');
            v
        } else {
            who.name.clone()
        }
    }

    /// `--incremental`: each entry as the walk settles it, a commit's details only the first time.
    pub fn incremental(&self, entries: &[Entry]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut shown = HashSet::new();
        let all: HashSet<ObjectId> = self.origins.iter().map(|o| o.commit).collect();
        for e in entries {
            let hex = self.origin(e)?.commit.to_hex();
            out.extend_from_slice(
                format!("{hex} {} {} {}\n", e.s_lno + 1, e.lno + 1, e.count).as_bytes(),
            );
            self.details(e, &mut shown, &all, false, &mut out)?;
        }
        Ok(out)
    }

    pub fn render(&self, entries: &[Entry]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        if self.flags.porcelain {
            self.porcelain(entries, &mut out)?;
        } else {
            self.columns(entries, &mut out)?;
        }
        Ok(out)
    }

    fn line_text(&self, out: &mut Vec<u8>, lno: usize) -> Result<()> {
        let line = self.line(lno)?;
        out.extend_from_slice(line);
        if !line.ends_with(b"\n") {
            out.push(b'\n');
        }
        Ok(())
    }

    /// A repeated line of an entry takes the repeated-line color, else the age color; annotate output has none.
    fn line_color(&self, info: &Info, i: usize) -> Option<&str> {
        if self.flags.annotate {
            return None;
        }
        match &self.color.repeated {
            Some(c) if i > 0 => Some(c),
            _ => self.color.heat(info.author.time),
        }
    }

    fn columns(&self, entries: &[Entry], out: &mut Vec<u8>) -> Result<()> {
        let (mut longest_file, mut longest_author) = (0, 0);
        let (mut longest_src, mut longest_dst) = (0, 0);
        let mut show_name = self.flags.show_name;
        let mut seen: HashSet<ObjectId> = HashSet::new();
        let abbreviations = self.git.repo.abbreviations(None)?;
        let mut auto = self.git.repo.abbreviation_len(None)?;
        for e in entries {
            let o = self.origin(e)?;
            auto = auto.max(abbreviations.short(&o.commit).len());
            if o.path != self.path {
                show_name = true;
            }
            longest_file = longest_file.max(o.path.len());
            if seen.insert(o.commit) {
                let who = &self.info(e)?.author;
                longest_author = longest_author.max(str_width(&self.name_of(who)));
            }
            longest_src = longest_src.max(e.s_lno + e.count);
            longest_dst = longest_dst.max(e.lno + e.count);
        }
        let hex_len = self.git.algorithm().digest_len() * 2;
        let abbrev_len = self.abbrev.unwrap_or(auto + 1);
        let mut score_digits = 1;
        if self.flags.score_debug {
            for e in entries {
                score_digits = score_digits.max(decimal_width(self.score(e)?));
            }
        }
        let (orig_digits, digits) = (decimal_width(longest_src), decimal_width(longest_dst));
        let revision_of = |e: &Entry| -> Result<Option<String>> {
            let o = self.origin(e)?;
            Ok((o.path == self.path)
                .then(|| self.revisions.get(&o.commit))
                .flatten()
                .map(|n| format!("r{n}")))
        };
        let mut rev_width = 0;
        if !self.flags.annotate {
            for e in entries {
                rev_width = rev_width.max(revision_of(e)?.map_or(0, |r| r.len()));
            }
        }
        for e in entries {
            let o = self.origin(e)?;
            let info = self.info(e)?;
            let hex = o.commit.to_hex();
            for i in 0..e.count {
                let color = self.line_color(info, i);
                if let Some(c) = color {
                    out.extend_from_slice(c.as_bytes());
                }
                let mut length = if self.flags.long_names {
                    hex_len
                } else {
                    abbrev_len
                };
                let mut shown = hex.clone();
                if info.boundary {
                    if self.flags.blank_boundary {
                        shown = " ".repeat(hex.len());
                    } else if !self.flags.annotate {
                        length = length.saturating_sub(1);
                        out.push(b'^');
                    }
                }
                if self.flags.mark_unblamable && e.unblamable {
                    length = length.saturating_sub(1);
                    out.push(b'*');
                }
                if self.flags.mark_ignored && e.ignored {
                    length = length.saturating_sub(1);
                    out.push(b'?');
                }
                let shown = shown.as_bytes();
                out.extend_from_slice(shown.get(..length).unwrap_or(shown));
                if rev_width > 0 {
                    let text = revision_of(e)?.unwrap_or_default();
                    out.push(b' ');
                    out.extend_from_slice(text.as_bytes());
                    pad(out, rev_width - text.len());
                }
                let lno = e.lno + i;
                let name = self.name_of(&info.author);
                if self.flags.score_debug && !self.flags.annotate {
                    out.extend_from_slice(
                        format!(
                            " {:>score_digits$} {:02}",
                            self.score(e)?,
                            self.refs.get(e.origin).copied().unwrap_or(0)
                        )
                        .as_bytes(),
                    );
                }
                if self.flags.annotate {
                    out.extend_from_slice(b"\t(");
                    pad(out, 10usize.saturating_sub(name.len()));
                    out.extend_from_slice(&name);
                    out.push(b'\t');
                    out.extend_from_slice(
                        format!("{:>10}\t{})", self.time(&info.author), lno + 1).as_bytes(),
                    );
                } else {
                    if show_name {
                        out.push(b' ');
                        let mut p = o.path.clone();
                        p.truncate(longest_file);
                        out.extend_from_slice(&p);
                        pad(out, longest_file.saturating_sub(p.len()));
                    }
                    if self.flags.show_number {
                        out.extend_from_slice(
                            format!(" {:>w$}", e.s_lno + 1 + i, w = orig_digits).as_bytes(),
                        );
                    }
                    if !self.flags.no_author {
                        out.extend_from_slice(b" (");
                        out.extend_from_slice(&name);
                        pad(out, longest_author.saturating_sub(str_width(&name)));
                        out.extend_from_slice(
                            format!(" {:>10}", self.time(&info.author)).as_bytes(),
                        );
                    }
                    out.extend_from_slice(format!(" {:>w$}) ", lno + 1, w = digits).as_bytes());
                }
                if color.is_some() {
                    out.extend_from_slice(crate::diff_color::RESET.as_bytes());
                }
                self.line_text(out, lno)?;
            }
        }
        Ok(())
    }

    fn details(
        &self,
        e: &Entry,
        shown: &mut HashSet<ObjectId>,
        more: &HashSet<ObjectId>,
        repeat: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let o = self.origin(e)?;
        let info = self.info(e)?;
        let first = repeat || shown.insert(o.commit);
        if first {
            let push = |out: &mut Vec<u8>, key: &str, value: &[u8]| {
                out.extend_from_slice(key.as_bytes());
                out.push(b' ');
                out.extend_from_slice(value);
                out.push(b'\n');
            };
            push(out, "author", &info.author.name);
            let mut mail = b"<".to_vec();
            mail.extend_from_slice(&info.author.email);
            mail.push(b'>');
            push(out, "author-mail", &mail);
            push(out, "author-time", info.author.time.to_string().as_bytes());
            push(
                out,
                "author-tz",
                tz_string(info.author.offset_minutes).as_bytes(),
            );
            push(out, "committer", &info.committer.name);
            let mut mail = b"<".to_vec();
            mail.extend_from_slice(&info.committer.email);
            mail.push(b'>');
            push(out, "committer-mail", &mail);
            push(
                out,
                "committer-time",
                info.committer.time.to_string().as_bytes(),
            );
            push(
                out,
                "committer-tz",
                tz_string(info.committer.offset_minutes).as_bytes(),
            );
            push(out, "summary", &info.summary);
            if info.boundary {
                out.extend_from_slice(b"boundary\n");
            }
        }
        if first || more.contains(&o.commit) {
            if let Some(prev) = o.previous.and_then(|p| self.origins.get(p)) {
                out.extend_from_slice(
                    format!(
                        "previous {} {}\n",
                        prev.commit.to_hex(),
                        quote(self.git, &prev.path)
                    )
                    .as_bytes(),
                );
            }
            out.extend_from_slice(format!("filename {}\n", quote(self.git, &o.path)).as_bytes());
        }
        Ok(())
    }

    fn per_line(&self, e: &Entry, out: &mut Vec<u8>) {
        if self.flags.mark_unblamable && e.unblamable {
            out.extend_from_slice(b"unblamable\n");
        }
        if self.flags.mark_ignored && e.ignored {
            out.extend_from_slice(b"ignored\n");
        }
    }

    fn porcelain(&self, entries: &[Entry], out: &mut Vec<u8>) -> Result<()> {
        let mut guilty: HashMap<ObjectId, usize> = HashMap::new();
        for o in self.origins.iter().filter(|o| o.guilty) {
            *guilty.entry(o.commit).or_insert(0) += 1;
        }
        let more: HashSet<ObjectId> = guilty
            .into_iter()
            .filter(|(_, n)| *n > 1)
            .map(|(c, _)| c)
            .collect();
        let mut shown = HashSet::new();
        for e in entries {
            let hex = self.origin(e)?.commit.to_hex();
            for i in 0..e.count {
                if i == 0 {
                    out.extend_from_slice(
                        format!("{hex} {} {} {}\n", e.s_lno + 1, e.lno + 1, e.count).as_bytes(),
                    );
                    self.details(e, &mut shown, &more, self.flags.line_porcelain, out)?;
                    self.per_line(e, out);
                } else {
                    out.extend_from_slice(
                        format!("{hex} {} {}\n", e.s_lno + 1 + i, e.lno + 1 + i).as_bytes(),
                    );
                    if self.flags.line_porcelain {
                        self.details(e, &mut shown, &more, true, out)?;
                    }
                    self.per_line(e, out);
                }
                out.push(b'\t');
                self.line_text(out, e.lno + i)?;
            }
        }
        Ok(())
    }
}
