//! Git's glob matching (`wildmatch`): `*`, `?`, bracket classes and `**`, on bytes.

use std::collections::HashMap;

/// Matches `text` against `pattern`. With `pathname`, `*` and `?` stop at `/` and `**` spans folders.
pub fn matches(pattern: &[u8], text: &[u8], pathname: bool) -> bool {
    matches_fold(pattern, text, pathname, false)
}

/// Like [`matches`]; with `fold`, ASCII letters match regardless of case (git's `WM_CASEFOLD`).
pub fn matches_fold(pattern: &[u8], text: &[u8], pathname: bool, fold: bool) -> bool {
    Matcher::new(pattern, pathname, fold).walk(0, text) == Outcome::Match
}

/// Most `*` groups one pattern may nest; deeper patterns never match.
const MAX_STAR_DEPTH: usize = 1024;

/// Steps after which backtracking results are remembered; ordinary matches never allocate for it.
const MEMO_AFTER: u64 = 10_000;

/// Like git's `WM_*` results: the abort variants say no later backtracking point can succeed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Match,
    NoMatch,
    AbortAll,
    AbortToStarStar,
}

struct Matcher<'a> {
    p: &'a [u8],
    pathname: bool,
    fold: bool,
    depth: usize,
    steps: u64,
    // Keyed by pattern index and remaining text length, which fix the result.
    seen: HashMap<(usize, usize), Outcome>,
}

impl<'a> Matcher<'a> {
    fn new(p: &'a [u8], pathname: bool, fold: bool) -> Self {
        Self {
            p,
            pathname,
            fold,
            depth: 0,
            steps: 0,
            seen: HashMap::new(),
        }
    }

    fn walk(&mut self, mut pi: usize, mut t: &[u8]) -> Outcome {
        let p = self.p;
        while let Some(&pc) = p.get(pi) {
            self.steps += 1;
            if pc == b'*' {
                return self.star(pi, t);
            }
            let Some((&tc, rest)) = t.split_first() else {
                return Outcome::AbortAll;
            };
            match pc {
                b'?' => {
                    if self.pathname && tc == b'/' {
                        return Outcome::NoMatch;
                    }
                    pi += 1;
                }
                b'[' => {
                    let Some((end, class)) = parse_class(p, pi) else {
                        return Outcome::AbortAll;
                    };
                    if (self.pathname && tc == b'/') || !class.matches(tc, self.fold) {
                        return Outcome::NoMatch;
                    }
                    pi = end;
                }
                b'\\' => match p.get(pi + 1) {
                    Some(a) if *a == self.case(tc) => pi += 2,
                    _ => return Outcome::NoMatch,
                },
                c => {
                    if self.case(c) != self.case(tc) {
                        return Outcome::NoMatch;
                    }
                    pi += 1;
                }
            }
            t = rest;
        }
        if t.is_empty() {
            Outcome::Match
        } else {
            Outcome::NoMatch
        }
    }

    fn case(&self, c: u8) -> u8 {
        if self.fold { c.to_ascii_lowercase() } else { c }
    }

    fn star(&mut self, at: usize, t: &[u8]) -> Outcome {
        let p = self.p;
        let mut end = at;
        while p.get(end) == Some(&b'*') {
            end += 1;
        }
        let double = end - at >= 2;
        let after_slash = at
            .checked_sub(1)
            .and_then(|i| p.get(i))
            .is_none_or(|c| *c == b'/');
        let mut match_slash = !self.pathname;
        if double && self.pathname && after_slash && matches!(p.get(end), None | Some(b'/')) {
            if end == p.len() {
                return Outcome::Match;
            }
            if self.nested(end + 1, t) == Outcome::Match {
                return Outcome::Match;
            }
            match_slash = true;
        }
        if end == p.len() {
            return if !match_slash && t.contains(&b'/') {
                Outcome::NoMatch
            } else {
                Outcome::Match
            };
        }
        let mut t = t;
        if !match_slash && p.get(end) == Some(&b'/') {
            match t.iter().position(|c| *c == b'/').and_then(|i| t.get(i..)) {
                Some(rest) => t = rest,
                None => return Outcome::NoMatch,
            }
        }
        while let Some((&c, rest)) = t.split_first() {
            let r = self.nested(end, t);
            if r != Outcome::NoMatch {
                if !match_slash || r != Outcome::AbortToStarStar {
                    return r;
                }
            } else if !match_slash && c == b'/' {
                return Outcome::AbortToStarStar;
            }
            t = rest;
        }
        Outcome::AbortAll
    }

    fn nested(&mut self, pi: usize, t: &[u8]) -> Outcome {
        if self.depth >= MAX_STAR_DEPTH {
            return Outcome::AbortAll;
        }
        if let Some(&r) = self.seen.get(&(pi, t.len())) {
            return r;
        }
        self.depth += 1;
        let r = self.walk(pi, t);
        self.depth -= 1;
        if self.steps > MEMO_AFTER {
            self.seen.insert((pi, t.len()), r);
        }
        r
    }
}

struct Class {
    negated: bool,
    items: Vec<Item>,
}

enum Item {
    Char(u8),
    Range(u8, u8),
    Named(&'static str),
}

impl Class {
    // Under `fold` git lowercases the text byte only: bracket members stay as written, ranges also try the uppercase.
    fn matches(&self, c: u8, fold: bool) -> bool {
        let t = if fold { c.to_ascii_lowercase() } else { c };
        let hit = self.items.iter().any(|i| match i {
            Item::Char(a) => *a == t,
            Item::Range(a, b) => {
                (*a..=*b).contains(&t)
                    || (fold
                        && t.is_ascii_lowercase()
                        && (*a..=*b).contains(&t.to_ascii_uppercase()))
            }
            Item::Named("upper") if fold => t.is_ascii_alphabetic(),
            Item::Named(name) => named(name, t),
        });
        hit != self.negated
    }
}

fn named(name: &str, c: u8) -> bool {
    match name {
        "alnum" => c.is_ascii_alphanumeric(),
        "alpha" => c.is_ascii_alphabetic(),
        "blank" => c == b' ' || c == b'\t',
        "cntrl" => c.is_ascii_control(),
        "digit" => c.is_ascii_digit(),
        "graph" => c.is_ascii_graphic(),
        "lower" => c.is_ascii_lowercase(),
        "print" => c.is_ascii_graphic() || c == b' ',
        "punct" => c.is_ascii_punctuation(),
        "space" => c.is_ascii_whitespace() || c == 0x0b,
        "upper" => c.is_ascii_uppercase(),
        "xdigit" => c.is_ascii_hexdigit(),
        _ => false,
    }
}

const NAMES: [&str; 12] = [
    "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
    "upper", "xdigit",
];

/// Parses the bracket expression at `p[at]`; returns the index after `]` and the class, or `None` if it is unterminated
/// or names an unknown class.
fn parse_class(p: &[u8], at: usize) -> Option<(usize, Class)> {
    let mut i = at + 1;
    let negated = matches!(p.get(i), Some(b'!') | Some(b'^'));
    if negated {
        i += 1;
    }
    let mut items = Vec::new();
    let mut first = true;
    loop {
        let c = *p.get(i)?;
        if c == b']' && !first {
            return Some((i + 1, Class { negated, items }));
        }
        first = false;
        if c == b'[' && p.get(i + 1) == Some(&b':') {
            let inner = p.get(i + 2..)?;
            // As in git, only the first `]` can close the class: `[[:x]y:]` is a set followed by `y:]`.
            let end = inner.iter().position(|b| *b == b']')?;
            if let Some(name) = inner.get(..end)?.strip_suffix(b":") {
                let known = NAMES.iter().find(|n| n.as_bytes() == name)?;
                items.push(Item::Named(known));
                i += end + 3;
                continue;
            }
        }
        let lo = if c == b'\\' {
            i += 1;
            *p.get(i)?
        } else {
            c
        };
        i += 1;
        if p.get(i) == Some(&b'-') && p.get(i + 1).is_some_and(|n| *n != b']') {
            i += 1;
            let mut hi = *p.get(i)?;
            if hi == b'\\' {
                i += 1;
                hi = *p.get(i)?;
            }
            i += 1;
            items.push(Item::Range(lo, hi));
        } else {
            items.push(Item::Char(lo));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str, t: &str) -> bool {
        matches(p.as_bytes(), t.as_bytes(), true)
    }

    fn base(p: &str, t: &str) -> bool {
        matches(p.as_bytes(), t.as_bytes(), false)
    }

    fn steps(p: &str, t: &str, pathname: bool) -> (bool, u64) {
        let mut m = Matcher::new(p.as_bytes(), pathname, false);
        let r = m.walk(0, t.as_bytes()) == Outcome::Match;
        (r, m.steps)
    }

    #[test]
    fn many_stars_against_a_non_matching_name_stay_cheap() {
        let pattern = format!("{}b", "a*".repeat(40));
        let name = "a".repeat(2000);
        for pathname in [false, true] {
            let (hit, n) = steps(&pattern, &name, pathname);
            assert!(!hit);
            assert!(n < 500_000, "{n} steps");
        }
        let pattern = format!("{}/z", "*/".repeat(30));
        let name = format!("{}q", "a/".repeat(500));
        let (hit, n) = steps(&pattern, &name, true);
        assert!(!hit);
        assert!(n < 500_000, "{n} steps");
        let (hit, n) = steps(&"**/a".repeat(30), &"a/".repeat(500), true);
        assert!(!hit);
        assert!(n < 5_000_000, "{n} steps");
    }

    #[test]
    fn repeated_double_star_folders_stay_polynomial() {
        let pattern = "**/".repeat(30) + "z";
        let name = "a/".repeat(60) + "q";
        let (hit, n) = steps(&pattern, &name, true);
        assert!(!hit);
        assert!(n < 5_000_000, "{n} steps");
        let found = "**/a*/".repeat(8) + "**/a*";
        assert!(path(&found, "a/".repeat(40).trim_end_matches('/')));
    }

    #[test]
    fn patterns_nesting_stars_beyond_the_limit_do_not_match() {
        let pattern = "a*".repeat(100_000);
        assert!(!base(&pattern, &"a".repeat(10)));
    }

    #[test]
    fn single_star_and_question_mark_stop_at_slashes_in_paths() {
        assert!(path("src/*.rs", "src/a.rs"));
        assert!(!path("src/*.rs", "src/deep/a.rs"));
        assert!(path("a?c", "abc") && !path("a?c", "a/c"));
        assert!(base("*.log", "x.log") && base("*", "anything"));
        assert!(path("*", "name") && !path("*", "dir/name"));
    }

    #[test]
    fn double_star_spans_folders_only_as_a_whole_segment() {
        assert!(path("**/foo", "foo") && path("**/foo", "a/b/foo"));
        assert!(path("a/**/b", "a/b") && path("a/**/b", "a/x/y/b"));
        assert!(path("a/**", "a/x/y") && !path("a/**", "b/x"));
        assert!(!path("a**b", "a/b") && path("a**b", "axxb"));
        assert!(path("**", "any/thing"));
    }

    #[test]
    fn bracket_classes_ranges_negation_and_names() {
        assert!(path("[abc].txt", "b.txt") && !path("[abc].txt", "d.txt"));
        assert!(path("[a-c]x", "bx") && path("[!a-c]x", "dx") && !path("[!a-c]x", "bx"));
        assert!(path("[^a]x", "bx"));
        assert!(path("[[:digit:]]x", "7x") && !path("[[:digit:]]x", "ax"));
        assert!(path("[]]x", "]x"));
        assert!(!path("[ab", "a"), "an unterminated class never matches");
        assert!(!path("[a-z]", "/"));
    }

    #[test]
    fn an_unknown_class_name_matches_nothing() {
        assert!(
            !path("t[[:foo:]]", "t:]") && !path("t[[:foo:]]", "tf") && !path("t[[:foo:]]", "t")
        );
        assert!(!path("[[:digit:][:spaci:]]", "1") && !path("[[:digit:][:spaci:]]", "1]"));
        assert!(!path("[[::]ab]", "[ab]"), "an empty name is unknown too");
        assert!(!path("[![:foo:]]", "x") && !path("[![:foo:]]", "x]"));
    }

    #[test]
    fn a_class_opening_not_closed_at_the_first_bracket_is_an_ordinary_set() {
        assert!(path("[[:]ab]", "[ab]") && path("[[:]ab]", ":ab]"));
        assert!(path("[[:digit]ab]", "[ab]") && !path("[[:digit]ab]", "1ab]"));
        assert!(path("[[:x]y:]", "xy:]"), "a later `:]` closes no class");
    }

    #[test]
    fn backslash_makes_the_next_character_literal() {
        assert!(path(r"\*.txt", "*.txt") && !path(r"\*.txt", "a.txt"));
        assert!(path(r"\#file", "#file") && path(r"a\ b", "a b"));
        assert!(!path(r"a\", "a"));
    }

    #[test]
    fn every_prefix_of_a_pattern_matches_without_panicking() {
        for p in [
            "a/**/b*[!x-z]?\\",
            "[[:alpha:]-]*/[\\]]x",
            "**/*.[ch]",
            "[[:",
        ] {
            for n in 0..=p.len() {
                for t in ["a/b/bcq", "", "x/y]x", "dir/f.c", "["] {
                    let _ = matches(&p.as_bytes()[..n], t.as_bytes(), true);
                    let _ = matches_fold(&p.as_bytes()[..n], t.as_bytes(), false, true);
                }
            }
        }
    }
}
