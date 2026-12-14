//! Colour for every command: whether to paint (the flag, `NO_COLOR`, `CLICOLOR_FORCE`, git's settings, the terminal),
//! git's colour settings and the painting helpers. Escapes are only ever built here; callers hand over text.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

pub const RESET: &str = "\x1b[m";

/// What `--color[=<when>]` and `--no-color` asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Choice {
    /// Neither flag: `color.diff`, then `color.ui`.
    #[default]
    Config,
    Always,
    Never,
    Auto,
}

/// The escape sequence for a color setting such as `bold red` or `#ff8800`; `None` when it does not parse.
pub fn parse_color(spec: &str) -> Option<String> {
    if spec.trim().eq_ignore_ascii_case("reset") {
        return Some(RESET.to_string());
    }
    let mut attrs = 0u32;
    let mut colors: Vec<Option<String>> = Vec::new();
    for word in spec.split_whitespace() {
        if let Some(c) = parse_hue(word) {
            if colors.len() == 2 {
                return None;
            }
            colors.push(c);
        } else {
            attrs |= 1 << parse_attr(word)?;
        }
    }
    let mut parts: Vec<String> = (0..32)
        .filter(|i| attrs & (1 << i) != 0)
        .map(|i| i.to_string())
        .collect();
    for (n, color) in colors.iter().enumerate() {
        if let Some(code) = color {
            parts.push(code_of(code, if n == 0 { '3' } else { '4' }));
        }
    }
    Some(if parts.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", parts.join(";"))
    })
}

/// `Some(None)` is `normal`, which prints nothing.
fn parse_hue(word: &str) -> Option<Option<String>> {
    const NAMES: [&str; 8] = [
        "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    ];
    let lower = word.to_ascii_lowercase();
    if lower == "normal" {
        return Some(None);
    }
    if let Some(i) = NAMES.iter().position(|n| *n == lower) {
        return Some(Some(i.to_string()));
    }
    if let Some(i) = lower
        .strip_prefix("bright")
        .and_then(|n| NAMES.iter().position(|x| *x == n))
    {
        return Some(Some(format!("b{i}")));
    }
    if let Some(hex) = lower.strip_prefix('#')
        && hex.len() == 6
        && hex.chars().all(|c| c.is_ascii_hexdigit())
    {
        let n = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
        return Some(Some(format!("rgb;{};{};{}", n(0)?, n(2)?, n(4)?)));
    }
    let n: i64 = lower.parse().ok()?;
    match n {
        -1 => Some(None),
        0..=7 => Some(Some(n.to_string())),
        8..=15 => Some(Some(format!("b{}", n - 8))),
        16..=255 => Some(Some(format!("8;5;{n}"))),
        _ => None,
    }
}

fn code_of(hue: &str, base: char) -> String {
    if let Some(rest) = hue.strip_prefix("rgb;") {
        return format!("{base}8;2;{rest}");
    }
    if let Some(bright) = hue.strip_prefix('b') {
        return if base == '3' {
            format!("9{bright}")
        } else {
            format!("10{bright}")
        };
    }
    if hue.starts_with("8;5;") {
        return format!("{base}{hue}");
    }
    format!("{base}{hue}")
}

fn parse_attr(word: &str) -> Option<u32> {
    let lower = word.to_ascii_lowercase();
    let (negated, name) = match lower
        .strip_prefix("no-")
        .or_else(|| lower.strip_prefix("no"))
    {
        Some(n) if !n.is_empty() => (true, n),
        _ => (false, lower.as_str()),
    };
    let code = match name {
        "bold" => 1,
        "dim" => 2,
        "italic" => 3,
        "ul" => 4,
        "blink" => 5,
        "reverse" => 7,
        "strike" => 9,
        _ => return None,
    };
    Some(if !negated {
        code
    } else if code <= 2 {
        22
    } else {
        code + 20
    })
}

/// The output stream a decision is for: they are looked at apart, so `pyn status | less` keeps a red error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

/// What the process and its terminal say about colour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Env {
    pub terminal: bool,
    /// `TERM=dumb`, or no `TERM` at all outside Windows, as git reads it.
    pub dumb: bool,
    /// `NO_COLOR` set to something.
    pub no_color: bool,
    /// `CLICOLOR_FORCE` set to something other than `0`.
    pub force: bool,
}

impl Env {
    pub fn read(stream: Stream) -> Self {
        let terminal = match stream {
            Stream::Out => std::io::stdout().is_terminal(),
            Stream::Err => std::io::stderr().is_terminal(),
        } && CONSOLE.load(Ordering::Relaxed);
        Self::from_vars(
            &|name| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()),
            terminal,
        )
    }

    pub fn from_vars(var: &dyn Fn(&str) -> Option<String>, terminal: bool) -> Self {
        Self {
            terminal,
            dumb: match var("TERM").as_deref() {
                Some("dumb") => true,
                None => !cfg!(windows),
                Some(_) => false,
            },
            no_color: var("NO_COLOR").is_some_and(|v| !v.is_empty()),
            force: var("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0"),
        }
    }

    fn auto(&self) -> bool {
        self.terminal && !self.dumb
    }
}

/// Whether a Windows console took the switch to ANSI sequences; anywhere else always true.
static CONSOLE: AtomicBool = AtomicBool::new(true);

pub fn set_console(works: bool) {
    CONSOLE.store(works, Ordering::Relaxed);
}

/// The `--color` or `--no-color` on the command line, whichever command it is.
static FLAG: AtomicU8 = AtomicU8::new(0);

pub fn set_flag(choice: Choice) {
    FLAG.store(
        match choice {
            Choice::Config => 0,
            Choice::Always => 1,
            Choice::Never => 2,
            Choice::Auto => 3,
        },
        Ordering::Relaxed,
    );
}

fn flag() -> Choice {
    match FLAG.load(Ordering::Relaxed) {
        1 => Choice::Always,
        2 => Choice::Never,
        3 => Choice::Auto,
        _ => Choice::Config,
    }
}

/// The last `--color[=<when>]` or `--no-color` among `args`, up to a bare `--`; a value that is not a `<when>` is left to
/// the command's own parser to refuse.
pub fn flag_from_args(args: &[OsString]) -> Choice {
    let mut found = Choice::Config;
    for arg in args.iter().skip(1) {
        let Some(arg) = arg.to_str() else { continue };
        match arg {
            "--" => break,
            "--no-color" => found = Choice::Never,
            "--color" => found = Choice::Always,
            _ => {
                if let Some(when) = arg.strip_prefix("--color=")
                    && let Some(choice) = parse_when(when)
                {
                    found = choice;
                }
            }
        }
    }
    found
}

/// The `<when>` of `--color=<when>`.
pub fn parse_when(when: &str) -> Option<Choice> {
    match when {
        "always" | "true" => Some(Choice::Always),
        "never" | "false" => Some(Choice::Never),
        "auto" => Some(Choice::Auto),
        _ => None,
    }
}

/// What a `color.*` setting says, as git reads a colour boolean; `Config` is the setting that defers to the terminal.
fn setting_choice(value: &str) -> Choice {
    match value.to_ascii_lowercase().as_str() {
        "always" => Choice::Always,
        "never" | "false" | "no" | "off" | "0" => Choice::Never,
        _ => Choice::Auto,
    }
}

/// Whether to paint: the flag, then `NO_COLOR` (none) and `CLICOLOR_FORCE` (always), then the first of `keys` that is
/// set (`color.status`, then `color.ui`), else whether the terminal can show it. `flag` is already the command's own or
/// the global one.
pub fn decide(
    flag: Choice,
    keys: &[&str],
    setting: &dyn Fn(&str) -> Option<String>,
    env: &Env,
) -> bool {
    match flag {
        Choice::Always => return true,
        Choice::Never => return false,
        Choice::Auto => return env.auto(),
        Choice::Config => {}
    }
    if env.no_color {
        return false;
    }
    if env.force {
        return true;
    }
    for key in keys {
        if let Some(value) = setting(key) {
            return match setting_choice(&value) {
                Choice::Always => true,
                Choice::Never => false,
                _ => env.auto(),
            };
        }
    }
    env.auto()
}

/// [`decide`] for the running process: `choice` is the command's own flag, else the global one, and the settings are
/// those of the repository the command runs in. Never on for `--json`.
pub fn on_with(
    stream: Stream,
    choice: Choice,
    keys: &[&str],
    setting: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if crate::json_out::on() {
        return false;
    }
    let choice = if choice == Choice::Config {
        flag()
    } else {
        choice
    };
    decide(choice, keys, setting, &Env::read(stream))
}

/// [`on_with`] reading the settings of the repository here.
pub fn on(stream: Stream, keys: &[&str]) -> bool {
    on_with(stream, Choice::Config, keys, &setting)
}

static CONFIG: OnceLock<pyn_git::Config> = OnceLock::new();
static LOADING: AtomicBool = AtomicBool::new(false);

/// A git setting of the repository the command runs in (git's files and the store's), else of the user.
pub fn setting(key: &str) -> Option<String> {
    let config = CONFIG.get_or_init(|| {
        LOADING.store(true, Ordering::Relaxed);
        let config = load_config();
        LOADING.store(false, Ordering::Relaxed);
        config
    });
    config.get(key).map(str::to_string)
}

fn load_config() -> pyn_git::Config {
    let Ok(cwd) = std::env::current_dir() else {
        return pyn_git::Config::default();
    };
    if let Ok(Some(git)) = crate::git_home::detect(&cwd) {
        return git.config().clone();
    }
    let store = crate::workspace::Workspace::discover(&cwd)
        .and_then(|ws| crate::local_store::LocalStore::open(&ws));
    match store {
        Some(store) => crate::git_home::effective_store_readable(&store.config_file()),
        None => crate::git_home::effective_readable(std::path::Path::new("")),
    }
}

/// Whether standard error is painted: decided once, and never while the settings are still being read.
pub fn stderr_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    if let Some(on) = ON.get() {
        return *on;
    }
    if LOADING.load(Ordering::Relaxed) {
        return false;
    }
    *ON.get_or_init(|| on(Stream::Err, &["color.ui"]))
}

/// The escape sequence of the slot `key` (`color.status.changed`), else of `default`, a git colour such as `bold red`.
pub fn slot(setting: &dyn Fn(&str) -> Option<String>, key: &str, default: &str) -> String {
    setting(key)
        .and_then(|v| parse_color(&v))
        .or_else(|| parse_color(default))
        .unwrap_or_default()
}

/// The color of a table cell or word that is, whole, one of the states and modes pyn names the same everywhere.
pub fn word(text: &str) -> Option<String> {
    let (key, default) = match text {
        "shared" => ("color.lock.shared", "green"),
        "exclusive" => ("color.lock.exclusive", "yellow"),
        "open" | "active" | "approved" => ("color.state.open", "green"),
        "merged" => ("color.state.merged", "magenta"),
        "closed" | "expired" | "revoked" | "failed" => ("color.state.closed", "red"),
        "draft" => ("color.state.draft", "brightblack"),
        _ => return None,
    };
    Some(slot(&setting, key, default))
}

/// A table cell painted as the state or mode it is; only in a column of those, so a file named `open` stays plain.
pub fn state_cell(heading: &str, text: &str) -> Option<String> {
    matches!(heading, "MODE" | "STATE" | "STATUS" | "REVIEW")
        .then(|| word(text))
        .flatten()
        .map(|c| paint(&c, text))
}

/// The color of a lock held by you or by someone else, or of one that ends within the hour.
pub fn lock(mine: bool, ends_soon: bool) -> String {
    let (key, default) = match (mine, ends_soon) {
        (_, true) => ("color.lock.expiring", "red"),
        (true, false) => ("color.lock.mine", "cyan"),
        (false, false) => ("color.lock.theirs", "magenta"),
    };
    slot(&setting, key, default)
}

/// The color of the table heading.
pub fn heading() -> String {
    slot(&setting, "color.table.heading", "bold")
}

/// `text` in `color` and a reset; as it is when there is no colour.
pub fn paint(color: &str, text: &str) -> String {
    if color.is_empty() {
        text.to_string()
    } else {
        format!("{color}{text}{RESET}")
    }
}

/// `text` without its escape sequences.
#[cfg(test)]
pub fn strip(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// What goes to standard error: the same bytes as `eprintln!`, with the word that opens a message painted when
/// standard error is.
pub fn say(args: std::fmt::Arguments<'_>) {
    let text = std::fmt::format(args);
    if stderr_on() {
        std::eprintln!("{}", words(&text));
    } else {
        std::eprintln!("{text}");
    }
}

const WORDS: [(&str, &str, &str); 4] = [
    ("error:", "color.message.error", "red"),
    ("fatal:", "color.message.fatal", "red"),
    ("warning:", "color.message.warning", "yellow"),
    ("hint:", "color.message.hint", "brightblack"),
];

/// Each line of `text` that opens with `error:`, `fatal:`, `warning:` or `hint:`, with only that word painted.
pub fn words(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            out.push('\n');
        }
        match WORDS.iter().find(|(word, ..)| line.starts_with(word)) {
            Some((word, key, default)) => {
                out.push_str(&paint(&slot(&setting, key, default), word));
                out.push_str(line.get(word.len()..).unwrap_or_default());
            }
            None => out.push_str(line),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_spell_the_escape_sequences_git_does() {
        assert_eq!(parse_color("red").unwrap(), "\x1b[31m");
        assert_eq!(parse_color("bold red").unwrap(), "\x1b[1;31m");
        assert_eq!(parse_color("red blue").unwrap(), "\x1b[31;44m");
        assert_eq!(
            parse_color("#ff0000 brightcyan ul").unwrap(),
            "\x1b[4;38;2;255;0;0;106m"
        );
        assert_eq!(parse_color("202").unwrap(), "\x1b[38;5;202m");
        assert_eq!(parse_color("reset").unwrap(), "\x1b[m");
        assert_eq!(parse_color("normal").unwrap(), "");
        assert!(parse_color("loud").is_none());
        assert!(parse_color("red green blue").is_none());
    }

    #[test]
    fn a_state_is_painted_only_in_a_column_of_states() {
        assert!(state_cell("STATE", "open").is_some());
        assert!(state_cell("MODE", "shared").is_some());
        for heading in ["PATH", "REPOSITORY", "USER", "TEAM", "NAME", ""] {
            assert_eq!(state_cell(heading, "open"), None, "{heading}");
        }
        assert_eq!(state_cell("STATE", "elsewhere"), None);
    }

    fn settings<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    fn env(terminal: bool, term: Option<&str>, vars: &[(&str, &str)]) -> Env {
        let var = |name: &str| match name {
            "TERM" => term.map(str::to_string),
            _ => vars
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string()),
        };
        Env::from_vars(&var, terminal)
    }

    const KEYS: [&str; 2] = ["color.status", "color.ui"];

    #[test]
    fn the_order_is_flag_then_environment_then_settings_then_terminal() {
        let tty = env(true, Some("xterm"), &[]);
        let pipe = env(false, Some("xterm"), &[]);
        let none = settings(&[]);
        // (flag, env, settings, painted)
        type Case<'a> = (Choice, Env, Vec<(&'a str, &'a str)>, bool);
        let cases: Vec<Case> = vec![
            (Choice::Config, tty, vec![], true),
            (Choice::Config, pipe, vec![], false),
            (Choice::Always, pipe, vec![("color.ui", "never")], true),
            (Choice::Never, tty, vec![("color.ui", "always")], false),
            (Choice::Auto, tty, vec![("color.ui", "never")], true),
            (Choice::Auto, pipe, vec![("color.ui", "always")], false),
            (
                Choice::Always,
                env(false, None, &[("NO_COLOR", "1")]),
                vec![],
                true,
            ),
            (
                Choice::Never,
                env(true, None, &[("CLICOLOR_FORCE", "1")]),
                vec![],
                false,
            ),
            (
                Choice::Config,
                env(true, Some("xterm"), &[("NO_COLOR", "1")]),
                vec![],
                false,
            ),
            (
                Choice::Config,
                env(true, Some("xterm"), &[("NO_COLOR", "1")]),
                vec![("color.ui", "always")],
                false,
            ),
            (
                Choice::Config,
                env(false, Some("xterm"), &[("CLICOLOR_FORCE", "1")]),
                vec![],
                true,
            ),
            (
                Choice::Config,
                env(false, Some("xterm"), &[("CLICOLOR_FORCE", "1")]),
                vec![("color.ui", "never")],
                true,
            ),
            (
                Choice::Config,
                env(false, Some("xterm"), &[("CLICOLOR_FORCE", "0")]),
                vec![],
                false,
            ),
            (
                Choice::Config,
                env(
                    false,
                    Some("xterm"),
                    &[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")],
                ),
                vec![],
                false,
            ),
            (
                Choice::Config,
                env(true, Some("xterm"), &[("NO_COLOR", "")]),
                vec![],
                true,
            ),
            (Choice::Config, pipe, vec![("color.ui", "always")], true),
            (Choice::Config, tty, vec![("color.ui", "never")], false),
            (Choice::Config, tty, vec![("color.ui", "false")], false),
            (Choice::Config, tty, vec![("color.ui", "0")], false),
            (Choice::Config, tty, vec![("color.ui", "auto")], true),
            (Choice::Config, pipe, vec![("color.ui", "auto")], false),
            (Choice::Config, tty, vec![("color.ui", "true")], true),
            (Choice::Config, tty, vec![("color.ui", "bogus")], true),
            (Choice::Config, pipe, vec![("color.ui", "ALWAYS")], true),
            (
                Choice::Config,
                pipe,
                vec![("color.ui", "always"), ("color.status", "auto")],
                false,
            ),
            (
                Choice::Config,
                tty,
                vec![("color.ui", "always"), ("color.status", "never")],
                false,
            ),
            (
                Choice::Config,
                pipe,
                vec![("color.ui", "never"), ("color.status", "always")],
                true,
            ),
            (Choice::Config, env(true, Some("dumb"), &[]), vec![], false),
            (
                Choice::Config,
                env(true, Some("dumb"), &[]),
                vec![("color.ui", "always")],
                true,
            ),
            (
                Choice::Config,
                env(true, Some("dumb"), &[]),
                vec![("color.ui", "auto")],
                false,
            ),
            (Choice::Auto, env(true, Some("dumb"), &[]), vec![], false),
            (Choice::Always, env(true, Some("dumb"), &[]), vec![], true),
        ];
        let _ = none;
        for (n, (flag, env, pairs, want)) in cases.into_iter().enumerate() {
            let setting = settings(&pairs);
            assert_eq!(
                decide(flag, &KEYS, &setting, &env),
                want,
                "case {n}: {flag:?} {env:?} {pairs:?}"
            );
        }
    }

    #[test]
    fn a_missing_term_is_dumb_except_on_windows() {
        let unset = env(true, None, &[]);
        assert_eq!(unset.dumb, !cfg!(windows));
        assert!(!env(true, Some("xterm"), &[]).dumb);
    }

    #[test]
    fn the_flags_of_the_command_line_are_read_last_wins() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(flag_from_args(&args(&["pyn", "status"])), Choice::Config);
        assert_eq!(
            flag_from_args(&args(&["pyn", "--color", "status"])),
            Choice::Always
        );
        assert_eq!(
            flag_from_args(&args(&["pyn", "log", "--color=never"])),
            Choice::Never
        );
        assert_eq!(
            flag_from_args(&args(&["pyn", "log", "--color=auto"])),
            Choice::Auto
        );
        assert_eq!(
            flag_from_args(&args(&["pyn", "log", "--no-color", "--color=always"])),
            Choice::Always
        );
        assert_eq!(
            flag_from_args(&args(&["pyn", "log", "--color", "--no-color"])),
            Choice::Never
        );
        assert_eq!(
            flag_from_args(&args(&["pyn", "log", "--", "--no-color"])),
            Choice::Config
        );
        assert_eq!(
            flag_from_args(&args(&["pyn", "log", "--color=bogus"])),
            Choice::Config
        );
    }

    #[test]
    fn escape_sequences_come_out() {
        assert_eq!(strip("\x1b[1;31mabc\x1b[m"), "abc");
        assert_eq!(strip("\x1b[32mgo\x1b[m ok"), "go ok");
    }

    #[test]
    fn only_the_word_that_opens_a_message_is_painted() {
        assert_eq!(
            words("error: it broke\nhint: try again\nplain error: x"),
            "\x1b[31merror:\x1b[m it broke\n\x1b[90mhint:\x1b[m try again\nplain error: x"
        );
        assert_eq!(words("warning:"), "\x1b[33mwarning:\x1b[m");
        assert_eq!(
            strip(&words("fatal: no\nwarning: yes")),
            "fatal: no\nwarning: yes"
        );
    }

    #[test]
    fn a_slot_reads_its_setting_or_falls_back() {
        let set = settings(&[("color.status.changed", "blue")]);
        assert_eq!(slot(&set, "color.status.changed", "red"), "\x1b[34m");
        assert_eq!(slot(&set, "color.status.untracked", "red"), "\x1b[31m");
        let bad = settings(&[("color.status.changed", "loud")]);
        assert_eq!(slot(&bad, "color.status.changed", "red"), "\x1b[31m");
        assert_eq!(paint("", "x"), "x");
        assert_eq!(paint("\x1b[31m", "x"), "\x1b[31mx\x1b[m");
    }
}
