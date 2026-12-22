//! Color and width, decided once at startup for each stream: `--color` (or `NDELTA_COLOR`)
//! wins; else `NO_COLOR` set means none and `CLICOLOR_FORCE` color; else color only where the
//! stream is a terminal and `TERM` is not `dumb`. [`Style`] prints nothing when color is off, so
//! call sites stay readable. Color never carries meaning alone: the words stay.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicU8, Ordering};

/// `--color`'s values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum When {
    Always,
    Never,
    Auto,
}

impl When {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "always" | "yes" | "force" => Some(Self::Always),
            "never" | "no" | "none" => Some(Self::Never),
            "auto" | "tty" | "if-tty" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// Bit 0: stdout in color, bit 1: stderr; bit 7: decided.
static COLOR: AtomicU8 = AtomicU8::new(0);

/// Decides color for stdout and stderr (`when`: `--color`, or `NDELTA_COLOR`, if given).
pub(crate) fn decide(when: Option<When>) {
    let env = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    // `auto` is the default: the environment still decides under it.
    let on = |terminal: bool| match when {
        Some(When::Always) => true,
        Some(When::Never) => false,
        Some(When::Auto) | None if env("NO_COLOR") => false,
        Some(When::Auto) | None if env("CLICOLOR_FORCE") => true,
        Some(When::Auto) | None => terminal && std::env::var_os("TERM").is_none_or(|t| t != "dumb"),
    };
    let bits = u8::from(on(std::io::stdout().is_terminal())) | u8::from(on(std::io::stderr().is_terminal())) << 1;
    COLOR.store(bits | 0x80, Ordering::Relaxed);
}

/// The style for stdout.
pub(crate) fn out() -> Style {
    Style(COLOR.load(Ordering::Relaxed) & 1 != 0)
}

/// The style for stderr.
pub(crate) fn err() -> Style {
    Style(COLOR.load(Ordering::Relaxed) & 2 != 0)
}

/// Text styles, empty when color is off.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Style(pub(crate) bool);

impl Style {
    fn paint(self, code: &str, text: &str) -> String {
        if self.0 && !text.is_empty() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_owned() }
    }
    pub(crate) fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }
    pub(crate) fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }
    /// Errors: bold red.
    pub(crate) fn error(self, text: &str) -> String {
        self.paint("1;31", text)
    }
    /// Notes: yellow.
    pub(crate) fn note(self, text: &str) -> String {
        self.paint("33", text)
    }
    /// Done: green.
    pub(crate) fn done(self, text: &str) -> String {
        self.paint("32", text)
    }
    /// Commands and options in help: cyan.
    pub(crate) fn flag(self, text: &str) -> String {
        self.paint("36", text)
    }
}

/// Columns `text` takes on a terminal: its characters, without escape sequences.
pub(crate) fn width_of(text: &str) -> usize {
    let mut n = 0;
    let mut escape = false;
    for c in text.chars() {
        match (escape, c) {
            (false, '\x1b') => escape = true,
            (true, 'm') => escape = false,
            (true, _) => {}
            (false, _) => n += 1,
        }
    }
    n
}

/// The terminal's width for stderr: `COLUMNS`, else the terminal's own (Unix `TIOCGWINSZ`,
/// Windows' console), else 80.
pub(crate) fn columns() -> usize {
    if let Some(n) = std::env::var("COLUMNS").ok().and_then(|c| c.trim().parse::<usize>().ok()).filter(|&n| n >= 20) {
        return n;
    }
    crate::sys::terminal_width().filter(|&n| n >= 20).unwrap_or(80)
}

/// `text` wrapped at word boundaries to `width` columns, continuation lines indented by
/// `indent` (the first line starts at column `start`). Words longer than a line stay whole.
/// U+00A0 (non-breaking space) keeps adjacent tokens (such as a number and its unit) on the same
/// line and is rendered as a plain ASCII space.
pub(crate) fn wrap(text: &str, start: usize, indent: usize, width: usize) -> String {
    let mut out = String::new();
    let mut col = start;
    let mut first = true;
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let w = width_of(word);
        if !first && col + 1 + w > width {
            out.push('\n');
            out.extend(std::iter::repeat_n(' ', indent));
            col = indent;
        } else if !first {
            out.push(' ');
            col += 1;
        }
        if word.contains('\u{00a0}') {
            out.push_str(&word.replace('\u{00a0}', " "));
        } else {
            out.push_str(word);
        }
        col += w;
        first = false;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_at_words() {
        assert_eq!(wrap("aa bb cc dd", 0, 2, 5), "aa bb\n  cc\n  dd");
        assert_eq!(wrap("in 1.6\u{00a0}ms, ok", 0, 2, 8), "in\n  1.6 ms,\n  ok");
        assert_eq!(width_of("\x1b[1mab\x1b[0m"), 2);
        assert_eq!(Style(false).bold("x"), "x");
        assert_eq!(Style(true).bold("x"), "\x1b[1mx\x1b[0m");
    }
}
