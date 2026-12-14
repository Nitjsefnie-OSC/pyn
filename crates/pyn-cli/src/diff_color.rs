//! Colored diff output as git paints it: the palette (`color.diff.<slot>`), `--color`, and the colored patch lines.

pub use crate::colour::{Choice, RESET, parse_color};
use pyn_diff::whitespace::{self, Paint, Rule};
use pyn_diff::{Hunk, Op};

const BOLD: &str = "\x1b[1m";
const CYAN: &str = "\x1b[36m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED_BACKGROUND: &str = "\x1b[41m";

/// The escape sequences `color.diff.<slot>` settle for each kind of line.
#[derive(Debug, Clone)]
pub struct Palette {
    pub meta: String,
    pub frag: String,
    pub func: String,
    pub old: String,
    pub new: String,
    pub context: String,
    pub whitespace: String,
    pub commit: String,
}

impl Palette {
    pub fn load(setting: &dyn Fn(&str) -> Option<String>) -> Self {
        let slot = |name: &str, default: &str| {
            setting(&format!("color.diff.{name}"))
                .and_then(|v| parse_color(&v))
                .unwrap_or_else(|| default.to_string())
        };
        Self {
            meta: slot("meta", BOLD),
            frag: slot("frag", CYAN),
            func: slot("func", ""),
            old: slot("old", RED),
            new: slot("new", GREEN),
            context: slot("context", ""),
            whitespace: slot("whitespace", RED_BACKGROUND),
            commit: slot("commit", YELLOW),
        }
    }
}

/// Whether output is colored: the flag, else `color.diff`, else `color.ui`, with `auto` meaning a terminal.
pub fn enabled(choice: Choice, setting: &dyn Fn(&str) -> Option<String>) -> bool {
    crate::colour::on_with(
        crate::colour::Stream::Out,
        choice,
        &["color.diff", "color.ui"],
        &|k| setting(k).or_else(|| crate::colour::setting(k)),
    )
}

/// The whitespace rule `core.whitespace` sets, else git's default.
pub fn whitespace_rule(setting: &dyn Fn(&str) -> Option<String>) -> Rule {
    setting("core.whitespace")
        .and_then(|v| Rule::parse(&v))
        .unwrap_or_default()
}

/// The rule for one path: its `whitespace` attribute (set, unset or a rule list that starts from git's default), else `base`.
pub fn path_rule(attr: &pyn_gitwork::AttrValue, base: Rule) -> Rule {
    use pyn_gitwork::AttrValue;
    match attr {
        AttrValue::Unspecified => base,
        AttrValue::Set => Rule {
            bits: Rule::default().bits | whitespace::INDENT_WITH_NON_TAB,
            ..Rule::default()
        },
        AttrValue::Unset => Rule {
            bits: 0,
            ..Rule::default()
        },
        // An unknown token is skipped, as git does.
        AttrValue::Value(v) => {
            let spec = String::from_utf8_lossy(v);
            let known: Vec<&str> = spec
                .split(',')
                .filter(|t| Rule::parse(t).is_some())
                .collect();
            Rule::parse(&known.join(",")).unwrap_or(base)
        }
    }
}

/// `style` with the whitespace rule of `path`'s `whitespace` attribute, where it has one.
pub fn path_style<'a>(
    backend: &dyn crate::backend::Backend,
    path: &str,
    style: Option<&'a Style>,
) -> Option<std::borrow::Cow<'a, Style>> {
    use std::borrow::Cow;
    let style = style?;
    let attr = backend.attribute(path, "whitespace");
    if attr.is_unspecified() {
        return Some(Cow::Borrowed(style));
    }
    Some(Cow::Owned(Style {
        rule: path_rule(&attr, style.rule),
        ..style.clone()
    }))
}

/// Where whitespace errors are painted: `diff.wsErrorHighlight`, as bits.
pub const WSEH_NEW: u32 = 1;
pub const WSEH_OLD: u32 = 2;
pub const WSEH_CONTEXT: u32 = 4;

/// The kinds of line `--ws-error-highlight` and `diff.wsErrorHighlight` name; `None` when one is unknown.
pub fn parse_highlight(spec: &str) -> Option<u32> {
    let mut bits = 0;
    for part in spec.split(',') {
        bits |= match part.trim() {
            "none" => 0,
            "default" => WSEH_NEW,
            "all" => WSEH_NEW | WSEH_OLD | WSEH_CONTEXT,
            "new" => WSEH_NEW,
            "old" => WSEH_OLD,
            "context" => WSEH_CONTEXT,
            _ => return None,
        };
    }
    Some(bits)
}

impl Style {
    /// The style `opts` and the repository's settings call for; `None` when output is not colored.
    pub fn resolve(
        opts: &crate::diff_opts::Opts,
        setting: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        if !enabled(opts.color, setting) {
            return None;
        }
        Some(Self {
            palette: Palette::load(setting),
            rule: whitespace_rule(setting),
            highlight: opts
                .ws_highlight
                .or_else(|| setting("diff.wserrorhighlight").and_then(|v| parse_highlight(&v)))
                .unwrap_or(WSEH_NEW),
        })
    }
}

/// Everything a colored patch needs.
#[derive(Debug, Clone)]
pub struct Style {
    pub palette: Palette,
    pub rule: Rule,
    pub highlight: u32,
}

impl Style {
    /// A metadata line (`diff --git`, `index`, `---`, `+++`, mode and rename lines) in the meta color.
    pub fn meta(&self, line: &str) -> String {
        format!("{}{}{}\n", self.palette.meta, line, RESET)
    }

    /// The text of a hunk header, painted.
    pub fn hunk_header(&self, h: &Hunk) -> String {
        let p = &self.palette;
        let full = h.header();
        let line = full.trim_end_matches('\n');
        let at = line.rfind("@@").map_or(line.len(), |i| i + 2);
        let (range, rest) = line.split_at(at);
        let mut out = format!("{}{}{}", p.frag, range, RESET);
        let body = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let gap = rest.strip_suffix(body).unwrap_or_default();
        if !gap.is_empty() {
            out.push_str(&format!("{}{}{}", p.context, gap, RESET));
        }
        if !body.is_empty() {
            out.push_str(&format!("{}{}{}", p.func, body, RESET));
        }
        out.push('\n');
        out
    }

    /// `sign` and `line` in `set`, closing with a reset before any carriage return and newline.
    fn plain_line(&self, set: &str, sign: Option<char>, line: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let (body, newline) = match line.strip_suffix(b"\n") {
            Some(b) => (b, true),
            None => (line, false),
        };
        let (body, cr) = match body.strip_suffix(b"\r") {
            Some(b) => (b, true),
            None => (body, false),
        };
        if !body.is_empty() || sign.is_some() {
            out.extend_from_slice(set.as_bytes());
            if let Some(c) = sign {
                out.push(c as u8);
            }
            out.extend_from_slice(body);
            out.extend_from_slice(RESET.as_bytes());
        }
        if cr {
            out.push(b'\r');
        }
        if newline {
            out.push(b'\n');
        }
        out
    }

    /// One patch line: `sign` then the text, with whitespace errors painted where `highlight` says.
    fn line(&self, op: Op, line: &[u8], blank_eof: bool) -> Vec<u8> {
        let p = &self.palette;
        let (set, sign, kind) = match op {
            Op::Equal => (&p.context, ' ', WSEH_CONTEXT),
            Op::Delete => (&p.old, '-', WSEH_OLD),
            Op::Insert => (&p.new, '+', WSEH_NEW),
        };
        let ws = (self.highlight & kind != 0 && !p.whitespace.is_empty()).then_some(&p.whitespace);
        let Some(ws) = ws else {
            return self.plain_line(set, Some(sign), line);
        };
        if blank_eof && op == Op::Insert {
            return self.plain_line(ws, Some(sign), line);
        }
        let mut out = self.plain_line(set, Some(sign), b"");
        let paint = Paint {
            set,
            reset: RESET,
            ws,
        };
        out.extend(whitespace::emit(line, &self.rule, &paint));
        out
    }

    /// The hunks of a file, colored; `eof` is `blank_at_eof`'s answer for the file.
    pub fn hunks(&self, hunks: &[Hunk], eof: Option<(usize, usize)>) -> Vec<u8> {
        let mut out = Vec::new();
        for h in hunks {
            out.extend(self.hunk_header(h).into_bytes());
            // git counts from the numbers its header prints, which sit one line early for an empty side.
            let mut pre = h.old_start - usize::from(h.old_count == 0);
            let mut post = h.new_start - usize::from(h.new_count == 0);
            for (op, text) in &h.lines {
                if *op != Op::Insert {
                    pre += 1;
                }
                if *op != Op::Delete {
                    post += 1;
                }
                let blank = *op == Op::Insert
                    && whitespace::is_blank(text)
                    && eof.is_some_and(|(a, b)| a <= pre && b <= post);
                out.extend(self.line(*op, text, blank));
                if !text.ends_with(b"\n") {
                    out.extend(self.no_newline());
                }
            }
        }
        out
    }

    /// A context line of word diff output: the text in the context color.
    pub fn words_context(&self, line: &[u8]) -> Vec<u8> {
        self.plain_line(&self.palette.context, None, line)
    }

    fn no_newline(&self) -> Vec<u8> {
        let mut out = vec![b'\n'];
        out.extend(self.plain_line(
            &self.palette.context,
            Some('\\'),
            b" No newline at end of file\n",
        ));
        out
    }
}

/// `whitespace::blank_at_eof` when the rule cares.
pub fn blank_at_eof(old: &[u8], new: &[u8], rule: &Rule) -> Option<(usize, usize)> {
    if rule.bits & whitespace::BLANK_AT_EOF == 0 {
        return None;
    }
    whitespace::blank_at_eof(old, new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_palette_reads_color_diff_slots() {
        let setting = |k: &str| (k == "color.diff.old").then(|| "blue bold".to_string());
        let p = Palette::load(&setting);
        assert_eq!(p.old, "\x1b[1;34m");
        assert_eq!(p.new, "\x1b[32m");
        assert_eq!(p.frag, "\x1b[36m");
    }

    #[test]
    fn colored_lines_close_each_run_and_mark_whitespace_errors() {
        let style = Style {
            palette: Palette::load(&|_: &str| None),
            rule: Rule::default(),
            highlight: WSEH_NEW,
        };
        let hunk = Hunk {
            old_start: 1,
            old_count: 1,
            new_start: 1,
            new_count: 1,
            heading: " fn a".into(),
            lines: vec![
                (Op::Equal, b"c\n".to_vec()),
                (Op::Delete, b"x\n".to_vec()),
                (Op::Insert, b"y \n".to_vec()),
            ],
        };
        let out = String::from_utf8(style.hunks(&[hunk], None)).unwrap();
        assert_eq!(
            out,
            "\x1b[36m@@ -1 +1 @@\x1b[m \x1b[mfn a\x1b[m\n c\x1b[m\n\
             \x1b[31m-x\x1b[m\n\x1b[32m+\x1b[m\x1b[32my\x1b[m\x1b[41m \x1b[m\n"
        );
    }
}
