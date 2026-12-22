//! `--list` manifest parsing (TSV, JSONL, and JSON array) and dependency-aware batch ordering.
//!
//! Supported formats (auto-detected after stripping an optional UTF-8 BOM):
//! - **JSON array** (`[ ... ]`): when the first non-empty line starts with `[` and is not a
//!   3-column TSV path row (or starts with `[{`, `["`, `[[`, `[` alone, `[null`/`[true`/`[false`,
//!   or a comma-terminated first field)
//! - **Line-by-line** (TSV and/or JSONL, freely mixable):
//!   - Lines starting with `{` that are not 3-column TSV path rows (or start with `{` + optional
//!     spaces + `"`): one JSON item object
//!   - All other non-empty lines: `BASE<TAB>NEW<TAB>DELTA`
//!
//! JSON item schema (exact same manifest works for both `encode --list` and `decode --list`):
//! - `{"base": "old", "new": "new", "delta": "patch.nd"}`
//! - `{"earlier": ["v1", "v2"], "new": "v3", "delta": "v3.nd"}`
//! - `{"earlier": ["v1", {"delta": "v2.nd"}], "new": "v3", "delta": "v3.nd"}`

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Condvar, Mutex};

use crate::cli::Command;

/// One earlier version in a manifest item: a full file, or a delta rebuilt from prior entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Earlier {
    pub(crate) path: PathBuf,
    pub(crate) is_delta: bool,
}

/// One parsed manifest item, usable by both `encode --list` and `decode --list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    /// 1-based source line number.
    pub(crate) line: usize,
    /// 1-based item index within the manifest.
    pub(crate) index: usize,
    pub(crate) earlier: Vec<Earlier>,
    pub(crate) new: PathBuf,
    pub(crate) delta: PathBuf,
}

impl Item {
    /// True when the item has a single full-file base (not a multi-version or `-d` history).
    pub(crate) fn is_single_base(&self) -> bool {
        self.earlier.len() == 1 && !self.earlier[0].is_delta
    }

    /// Number of leading full-file earlier versions skipped by `history_window` during `encode`.
    pub(crate) fn encode_skipped(&self, history_window: usize) -> usize {
        if self.earlier.iter().any(|e| e.is_delta) {
            0
        } else {
            self.earlier.len().saturating_sub(history_window)
        }
    }

    /// Active input paths read by `command` (respecting `history_window` on `encode`).
    fn input_paths(&self, command: Command, history_window: usize) -> impl Iterator<Item = &Path> {
        let skipped = if command == Command::Encode { self.encode_skipped(history_window) } else { 0 };
        let last = match command {
            Command::Encode => self.new.as_path(),
            Command::Decode | Command::Info => self.delta.as_path(),
        };
        self.earlier[skipped..].iter().map(|e| e.path.as_path()).chain(std::iter::once(last))
    }

    /// Output path written by `command`.
    fn output_path(&self, command: Command) -> &Path {
        match command {
            Command::Encode => self.delta.as_path(),
            Command::Decode | Command::Info => self.new.as_path(),
        }
    }
}

/// A per-item failure: source line, 1-based item index, and message.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ItemError {
    pub(crate) line: usize,
    pub(crate) index: usize,
    pub(crate) message: String,
}

/// One entry from a parsed manifest: a valid [`Item`], or a per-item parse error.
pub(crate) type Entry = Result<Item, ItemError>;

/// Parsed manifest: whether it came from a top-level JSON array, and its entries.
pub(crate) struct Manifest {
    pub(crate) is_array: bool,
    pub(crate) entries: Vec<Entry>,
}

/// Parses a `--list` manifest (JSON array, JSONL, TSV, or mixed JSONL/TSV).
///
/// Returns `Err` only for top-level structural errors (a malformed JSON array envelope, or a
/// manifest with more items than memory can hold). Per-item syntax or schema errors are returned
/// as `Err(ItemError)` entries so valid items still run.
pub(crate) fn parse_manifest(text: &[u8]) -> Result<Manifest, String> {
    // Strip a leading UTF-8 BOM if present (common from Windows editors/tools).
    let text = text.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(text);
    if looks_like_json_array(text) {
        return parse_json_array(text).map(|entries| Manifest { is_array: true, entries });
    }
    let mut entries = Vec::new();
    for (n, raw) in text.split(|&b| b == b'\n').enumerate() {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.is_empty() {
            continue;
        }
        if entries.len() == entries.capacity() {
            entries.try_reserve(1).map_err(|_| "too many items for this system".to_owned())?;
        }
        let line_no = n + 1;
        let item_idx = entries.len() + 1;
        let trimmed = trim_json_line_ws(line);
        let entry = if looks_like_json_object(line, trimmed) {
            parse_json_line(line_no, item_idx, trimmed)
        } else {
            parse_tsv_line(line_no, item_idx, line)
        };
        entries.push(entry);
    }
    Ok(Manifest { is_array: false, entries })
}

/// True when `line` has exactly 3 non-empty tab-separated fields.
fn is_tsv_three_col(line: &[u8]) -> bool {
    let mut parts = line.splitn(4, |&b| b == b'\t');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None) if !a.is_empty() && !b.is_empty() && !c.is_empty()
    )
}

/// True when the manifest should be parsed as a top-level JSON array.
/// Uses the JSON value grammar on the first non-empty line so any JSON array (including arrays
/// containing formatting tabs like `[1, 2\t,\t{`, `[1, \t2,\t3]`, or `[ \t \t ]`) enters JSON
/// array mode, while literal bracket TSV paths (`[]\t{}\tout.nd`, `[id]/a\tb\tc`, `[1]/a\tb\tc`)
/// remain TSV.
fn looks_like_json_array(text: &[u8]) -> bool {
    for raw in text.split(|&b| b == b'\n') {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        let trimmed = trim_json_line_ws(line);
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with(b"[") {
            return false;
        }
        if !is_tsv_three_col(line) {
            return true;
        }
        let Ok(rest) = std::str::from_utf8(&trimmed[1..]) else {
            return false;
        };
        let mut p = JsonParser::new(rest, 1);
        p.skip_ws();
        if p.peek() == Some(b']') {
            p.bump();
            p.skip_ws();
            return p.pos == p.text.len();
        }
        loop {
            p.skip_ws();
            match p.peek() {
                None => return true,
                // Trailing comma before `]` at end-of-line (e.g. `[1,\t2,\t]`): malformed JSON
                // array rather than a TSV path.
                Some(b']') => {
                    p.bump();
                    p.skip_ws();
                    return p.pos == p.text.len();
                }
                Some(_) => {}
            }
            match p.parse_value(1) {
                Ok(_) => {}
                // A compound value opened cleanly on line 1 and reached end-of-line
                // (continuing on line 2, e.g. `[1, 2\t,\t{` or `[null,\t{},\t{`).
                Err(_) if p.pos == p.text.len() => return true,
                Err(_) => return false,
            }
            p.skip_ws();
            match p.peek() {
                None => return true,
                Some(b',') => p.bump(),
                Some(b']') => {
                    p.bump();
                    p.skip_ws();
                    return p.pos == p.text.len();
                }
                Some(_) => return false,
            }
        }
    }
    false
}

/// True when `trimmed` should be parsed as a JSONL object: starts with `{` and either is not a
/// 3-column TSV row, has `"` right after `{` + whitespace, or is an empty `{ ... }` object with
/// only whitespace inside and after `}`.
fn looks_like_json_object(line: &[u8], trimmed: &[u8]) -> bool {
    if !trimmed.starts_with(b"{") {
        return false;
    }
    if !is_tsv_three_col(line) {
        return true;
    }
    let after_brace = trim_json_line_ws(&trimmed[1..]);
    if after_brace.starts_with(b"\"") {
        return true;
    }
    if let Some(after_close) = after_brace.strip_prefix(b"}") {
        return trim_json_line_ws(after_close).is_empty();
    }
    false
}

fn trim_json_line_ws(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if matches!(first, b' ' | b'\t' | b'\r') {
            b = &b[1..];
        } else {
            break;
        }
    }
    b
}

/// A path of a TSV line (raw OS bytes on Unix; UTF-8 elsewhere).
#[cfg_attr(unix, allow(clippy::unnecessary_wraps))]
fn tsv_path(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

fn parse_tsv_line(line_no: usize, index: usize, line: &[u8]) -> Entry {
    let mut parts = line.splitn(4, |&b| b == b'\t');
    let (Some(base), Some(new), Some(delta), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(ItemError { line: line_no, index, message: "expected BASE<TAB>NEW<TAB>DELTA (or a JSON object)".to_owned() });
    };
    if base.is_empty() || new.is_empty() || delta.is_empty() {
        return Err(ItemError { line: line_no, index, message: "empty path in TSV line".to_owned() });
    }
    let (Some(base), Some(new), Some(delta)) = (tsv_path(base), tsv_path(new), tsv_path(delta)) else {
        return Err(ItemError { line: line_no, index, message: "a path is not valid UTF-8".to_owned() });
    };
    Ok(Item { line: line_no, index, earlier: vec![Earlier { path: base, is_delta: false }], new, delta })
}

fn parse_json_line(line_no: usize, index: usize, line: &[u8]) -> Entry {
    let text = std::str::from_utf8(line).map_err(|_| ItemError { line: line_no, index, message: "invalid UTF-8 in JSON line".to_owned() })?;
    let mut p = JsonParser::new(text, line_no);
    let val = p.parse_value(0).map_err(|(_, e)| ItemError { line: line_no, index, message: format!("invalid JSON: {e}") })?;
    p.skip_ws();
    if p.pos < p.text.len() {
        return Err(ItemError { line: line_no, index, message: "invalid JSON: trailing characters after object".to_owned() });
    }
    item_from_json(line_no, index, val).map_err(|message| ItemError { line: line_no, index, message })
}

fn parse_json_array(raw: &[u8]) -> Result<Vec<Entry>, String> {
    let text = std::str::from_utf8(raw).map_err(|e| {
        let line = raw[..e.valid_up_to()].split(|&b| b == b'\n').count();
        format!("line {line}: invalid UTF-8 in JSON manifest")
    })?;
    let mut p = JsonParser::new(text, 1);
    p.skip_ws();
    if p.peek() != Some(b'[') {
        return Err(format!("line {}: expected '['", p.line));
    }
    p.bump();
    p.skip_ws();
    let mut entries = Vec::new();
    if p.peek() == Some(b']') {
        p.bump();
        p.skip_ws();
        if p.pos < p.text.len() {
            return Err(format!("line {}: trailing characters after JSON array", p.line));
        }
        return Ok(entries);
    }
    loop {
        p.skip_ws();
        let item_line = p.line;
        let item_idx = entries.len() + 1;
        let val = p.parse_value(1).map_err(|(l, e)| format!("line {l}: {e}"))?;
        if entries.len() == entries.capacity() {
            entries.try_reserve(1).map_err(|_| "too many items for this system".to_owned())?;
        }
        entries.push(item_from_json(item_line, item_idx, val).map_err(|message| ItemError { line: item_line, index: item_idx, message }));
        p.skip_ws();
        match p.peek() {
            Some(b',') => p.bump(),
            Some(b']') => {
                p.bump();
                break;
            }
            Some(_) => return Err(format!("line {}: expected ',' or ']'", p.line)),
            None => return Err(format!("line {}: unterminated JSON array", p.line)),
        }
    }
    p.skip_ws();
    if p.pos < p.text.len() {
        return Err(format!("line {}: trailing characters after JSON array", p.line));
    }
    Ok(entries)
}

/// Formats an arbitrary string safely for single-line diagnostics (escaping control characters).
fn safe_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_control() {
            for esc in ch.escape_default() {
                out.push(esc);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Validates a parsed JSON value into a manifest [`Item`].
fn item_from_json(line: usize, index: usize, val: JsonVal) -> Result<Item, String> {
    let JsonVal::Object(fields) = val else {
        return Err("expected a JSON object with base/earlier, new, and delta".to_owned());
    };
    let mut base: Option<String> = None;
    let mut earlier: Option<Vec<Earlier>> = None;
    let mut new: Option<String> = None;
    let mut delta: Option<String> = None;
    for (k, v) in fields {
        match k.as_str() {
            "base" => {
                if base.is_some() {
                    return Err("duplicate field 'base'".to_owned());
                }
                base = Some(expect_path_string("base", v)?);
            }
            "earlier" => {
                if earlier.is_some() {
                    return Err("duplicate field 'earlier'".to_owned());
                }
                earlier = Some(parse_earlier_array(v)?);
            }
            "new" => {
                if new.is_some() {
                    return Err("duplicate field 'new'".to_owned());
                }
                new = Some(expect_path_string("new", v)?);
            }
            "delta" => {
                if delta.is_some() {
                    return Err("duplicate field 'delta'".to_owned());
                }
                delta = Some(expect_path_string("delta", v)?);
            }
            other => {
                return Err(format!("unknown field '{}' (expected base or earlier, new, delta)", safe_label(other)));
            }
        }
    }
    let earlier = match (base, earlier) {
        (Some(_), Some(_)) => return Err("specify either 'base' or 'earlier', not both".to_owned()),
        (None, None) => return Err("missing 'base' (or 'earlier')".to_owned()),
        (Some(b), None) => vec![Earlier { path: PathBuf::from(b), is_delta: false }],
        (None, Some(e)) => e,
    };
    let new = PathBuf::from(new.ok_or_else(|| "missing 'new'".to_owned())?);
    let delta = PathBuf::from(delta.ok_or_else(|| "missing 'delta'".to_owned())?);
    Ok(Item { line, index, earlier, new, delta })
}

fn expect_path_string(field: &str, val: JsonVal) -> Result<String, String> {
    match val {
        JsonVal::String(s) if !s.is_empty() => Ok(s),
        JsonVal::String(_) => Err(format!("field '{field}' must not be empty")),
        _ => Err(format!("field '{field}' must be a string")),
    }
}

fn parse_earlier_array(val: JsonVal) -> Result<Vec<Earlier>, String> {
    let JsonVal::Array(elems) = val else {
        return Err("field 'earlier' must be an array".to_owned());
    };
    if elems.is_empty() {
        return Err("field 'earlier' must not be empty".to_owned());
    }
    let mut out = Vec::with_capacity(elems.len());
    for (idx, elem) in elems.into_iter().enumerate() {
        let entry = match elem {
            JsonVal::String(s) if !s.is_empty() => Earlier { path: PathBuf::from(s), is_delta: false },
            JsonVal::String(_) => return Err(format!("earlier[{idx}] must not be empty")),
            JsonVal::Object(fields) => {
                let mut d: Option<String> = None;
                for (k, v) in fields {
                    if k == "delta" {
                        if d.is_some() {
                            return Err(format!("earlier[{idx}]: duplicate field 'delta'"));
                        }
                        d = Some(expect_path_string("delta", v)?);
                    } else {
                        return Err(format!("earlier[{idx}]: unknown field '{}' (expected only 'delta')", safe_label(&k)));
                    }
                }
                let path = d.ok_or_else(|| format!("earlier[{idx}]: expected {{\"delta\": \"PATH\"}}"))?;
                Earlier { path: PathBuf::from(path), is_delta: true }
            }
            _ => return Err(format!("earlier[{idx}] must be a path string or {{\"delta\": \"PATH\"}}")),
        };
        if idx == 0 && entry.is_delta {
            return Err("earlier[0] must be a full file, not a delta".to_owned());
        }
        out.push(entry);
    }
    Ok(out)
}

/// Minimal zero-dependency RFC 8259 JSON parser (linear time, bounded depth for manifest schemas).
enum JsonVal {
    String(String),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
    Other,
}

const MAX_JSON_DEPTH: usize = 8;

struct JsonParser<'a> {
    text: &'a str,
    pos: usize,
    line: usize,
}

impl<'a> JsonParser<'a> {
    const fn new(text: &'a str, line: usize) -> Self {
        Self { text, pos: 0, line }
    }

    fn bytes(&self) -> &'a [u8] {
        self.text.as_bytes()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes().get(self.pos).copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn bump(&mut self) {
        if self.bytes().get(self.pos) == Some(&b'\n') {
            self.line += 1;
        }
        self.pos += 1;
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonVal, (usize, String)> {
        if depth > MAX_JSON_DEPTH {
            return Err((self.line, "nesting too deep".to_owned()));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.parse_string().map(JsonVal::String),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_object(depth + 1),
            Some(b't') => self.expect_lit(b"true").map(|()| JsonVal::Other),
            Some(b'f') => self.expect_lit(b"false").map(|()| JsonVal::Other),
            Some(b'n') => self.expect_lit(b"null").map(|()| JsonVal::Other),
            Some(b'-' | b'0'..=b'9') => self.skip_number().map(|()| JsonVal::Other),
            Some(_) => {
                let ch = self.peek_char().unwrap_or('\u{FFFD}');
                Err((self.line, format!("unexpected character '{}'", ch.escape_debug())))
            }
            None => Err((self.line, "unexpected end of JSON".to_owned())),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), (usize, String)> {
        if self.bytes()[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err((self.line, "invalid JSON literal".to_owned()))
        }
    }

    fn skip_number(&mut self) -> Result<(), (usize, String)> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err((self.line, "invalid number".to_owned())),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err((self.line, "invalid number".to_owned()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err((self.line, "invalid number".to_owned()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn parse_string(&mut self) -> Result<String, (usize, String)> {
        let start_line = self.line;
        if self.peek() != Some(b'"') {
            return Err((self.line, "expected string".to_owned()));
        }
        self.pos += 1;
        let bytes = self.bytes();
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b >= 0x20 && b != b'"' && b != b'\\' {
                // Ordinary UTF-8 bytes: scan in bulk, guaranteed on UTF-8 char boundaries when we
                // stop at an ASCII byte (< 0x80).
                self.pos += 1;
                continue;
            }
            if self.pos > chunk_start {
                out.push_str(&self.text[chunk_start..self.pos]);
            }
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| (start_line, "unterminated string escape".to_owned()))?;
                    match esc {
                        b'"' => {
                            out.push('"');
                            self.pos += 1;
                        }
                        b'\\' => {
                            out.push('\\');
                            self.pos += 1;
                        }
                        b'/' => {
                            out.push('/');
                            self.pos += 1;
                        }
                        b'b' => {
                            out.push('\u{0008}');
                            self.pos += 1;
                        }
                        b'f' => {
                            out.push('\u{000C}');
                            self.pos += 1;
                        }
                        b'n' => {
                            out.push('\n');
                            self.pos += 1;
                        }
                        b'r' => {
                            out.push('\r');
                            self.pos += 1;
                        }
                        b't' => {
                            out.push('\t');
                            self.pos += 1;
                        }
                        b'u' => {
                            self.pos += 1;
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if !bytes[self.pos..].starts_with(b"\\u") {
                                    return Err((self.line, "unpaired Unicode high surrogate".to_owned()));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err((self.line, "invalid Unicode low surrogate".to_owned()));
                                }
                                let scalar = 0x10000 + ((u32::from(code) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
                                let ch = char::from_u32(scalar).ok_or_else(|| (self.line, "invalid Unicode scalar".to_owned()))?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err((self.line, "unpaired Unicode low surrogate".to_owned()));
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| (self.line, "invalid Unicode escape".to_owned()))?;
                                out.push(ch);
                            }
                        }
                        _ => {
                            let ch = self.peek_char().unwrap_or('\u{FFFD}');
                            return Err((self.line, format!("unknown escape '\\{}'", ch.escape_debug())));
                        }
                    }
                    chunk_start = self.pos;
                }
                _ => return Err((self.line, "unescaped control character in string".to_owned())),
            }
        }
        Err((start_line, "unterminated string".to_owned()))
    }

    fn parse_hex4(&mut self) -> Result<u16, (usize, String)> {
        let hex = self.bytes().get(self.pos..self.pos + 4).ok_or_else(|| (self.line, "short \\u escape".to_owned()))?;
        if !hex.iter().all(u8::is_ascii_hexdigit) {
            return Err((self.line, "invalid \\u hex escape".to_owned()));
        }
        let s = &self.text[self.pos..self.pos + 4];
        self.pos += 4;
        u16::from_str_radix(s, 16).map_err(|_| (self.line, format!("invalid hex escape '\\u{s}'")))
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonVal, (usize, String)> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Array(items));
                }
                Some(_) => return Err((self.line, "expected ',' or ']'".to_owned())),
                None => return Err((self.line, "unterminated array".to_owned())),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonVal, (usize, String)> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut fields = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Object(fields));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err((self.line, "expected ':' after object key".to_owned()));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            fields.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Object(fields));
                }
                Some(_) => return Err((self.line, "expected ',' or '}'".to_owned())),
                None => return Err((self.line, "unterminated object".to_owned())),
            }
        }
    }
}

/// True only for known discard sinks (`/dev/null` on Unix, `NUL` on Windows) where concurrent
/// writes cannot interleave observable output (unlike shared pipes or FIFOs).
fn is_discard_sink(path: &Path) -> bool {
    #[cfg(unix)]
    {
        path == Path::new("/dev/null")
    }
    #[cfg(windows)]
    {
        path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("nul"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        false
    }
}

/// Resolves paths to canonical dependency keys without calling `fs::canonicalize` per regular
/// file: joins relative paths to `cwd`, caches canonicalized parent directories, and calls
/// `symlink_metadata` on the leaf so only symlinks (including dangling symlinks, matching
/// [`crate::out::follow_links`]) follow links. Also reports whether the resolved target is a
/// discard sink (`/dev/null` / `NUL`), which needs no write-ordering serialization.
struct PathResolver {
    cwd: Option<PathBuf>,
    dir_cache: HashMap<PathBuf, PathBuf>,
    key_cache: HashMap<PathBuf, (PathBuf, bool)>,
}

impl PathResolver {
    fn new() -> Self {
        let cwd = std::env::current_dir().ok().map(|d| fs::canonicalize(&d).unwrap_or(d));
        Self { cwd, dir_cache: HashMap::new(), key_cache: HashMap::new() }
    }

    fn key(&mut self, path: &Path) -> (PathBuf, bool) {
        if let Some(cached) = self.key_cache.get(path) {
            return cached.clone();
        }
        let resolved = self.resolve_uncached(path);
        self.key_cache.insert(path.to_path_buf(), resolved.clone());
        resolved
    }

    fn resolve_uncached(&mut self, path: &Path) -> (PathBuf, bool) {
        let joined = self.join_canonical_parent(path);
        match fs::symlink_metadata(&joined) {
            Err(_) => (joined, false),
            Ok(m) if !m.file_type().is_symlink() => {
                let discard = !m.is_file() && !m.is_dir() && is_discard_sink(&joined);
                (joined, discard)
            }
            Ok(_) => {
                // Follow both valid and dangling symlink chains to match `out::prepare`.
                let followed = crate::out::follow_links(&joined);
                let final_key = self.join_canonical_parent(&followed);
                let discard = is_discard_sink(&final_key) && fs::metadata(&final_key).is_ok_and(|m| !m.is_file() && !m.is_dir());
                (final_key, discard)
            }
        }
    }

    fn join_canonical_parent(&mut self, path: &Path) -> PathBuf {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(cwd) = &self.cwd {
            cwd.join(path)
        } else {
            path.to_path_buf()
        };
        if let Some(parent) = abs.parent()
            && let Some(name) = abs.file_name()
            && let Some(canon_parent) = self.canonicalize_cached(parent)
        {
            return canon_parent.join(name);
        }
        lexical_normalize(&abs)
    }

    fn canonicalize_cached(&mut self, dir: &Path) -> Option<PathBuf> {
        if let Some(cached) = self.dir_cache.get(dir) {
            return Some(cached.clone());
        }
        // Walk up until an existing ancestor directory is found (handles non-existent subdirs).
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut cur = dir;
        loop {
            if let Some(cached) = self.dir_cache.get(cur) {
                let mut res = cached.clone();
                for part in tail.into_iter().rev() {
                    res.push(part);
                }
                let res = lexical_normalize(&res);
                self.dir_cache.insert(dir.to_path_buf(), res.clone());
                return Some(res);
            }
            if let Ok(canon) = fs::canonicalize(cur) {
                self.dir_cache.insert(cur.to_path_buf(), canon.clone());
                let mut res = canon;
                for part in tail.into_iter().rev() {
                    res.push(part);
                }
                let res = lexical_normalize(&res);
                self.dir_cache.insert(dir.to_path_buf(), res.clone());
                return Some(res);
            }
            let name = cur.file_name()?;
            tail.push(name.to_os_string());
            cur = cur.parent()?;
        }
    }
}

/// Purely lexical path normalization (strips `.` and collapses `normal/..`).
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                } else if !matches!(stack.last(), Some(Component::RootDir)) {
                    stack.push(comp);
                }
            }
            _ => stack.push(comp),
        }
    }
    if stack.is_empty() {
        PathBuf::from(".")
    } else {
        stack.into_iter().collect()
    }
}

/// Dependency-aware schedule over parsed valid [`Item`]s:
/// - **RAW** (read-after-write): a later reader waits for its producer and is skipped if the producer fails.
/// - **WAR** (write-after-read): a later writer waits for all earlier readers of that path to finish (order-only).
/// - **WAW** (write-after-write): a later writer waits for an earlier writer of the same path (order-only).
///
/// Independent items run in parallel across all workers.
pub(crate) struct Schedule {
    items: Vec<Item>,
    /// For each item `j`, its dependent `(child, data_dep_path)`: `Some(path)` means `child`
    /// reads `j`'s output (propagates failure); `None` is ordering-only (WAR or WAW).
    dependents: Vec<Vec<(usize, Option<PathBuf>)>>,
    has_deps: bool,
    state: Mutex<QueueState>,
    wake: Condvar,
}

struct QueueState {
    ready: VecDeque<usize>,
    remaining_deps: Vec<usize>,
    failed_dep: Vec<Option<(usize, PathBuf)>>,
    pending_total: usize,
    aborted: bool,
}

/// RAII guard for a checked-out scheduled item: if the worker panics before calling
/// [`ScheduleGuard::complete`], [`Drop`] aborts the schedule and wakes all waiting workers so
/// sibling threads never hang on the condvar.
pub(crate) struct ScheduleGuard<'a> {
    schedule: &'a Schedule,
    idx: usize,
    done: bool,
}

impl ScheduleGuard<'_> {
    pub(crate) const fn index(&self) -> usize {
        self.idx
    }

    pub(crate) fn complete(mut self, succeeded: bool) {
        self.done = true;
        self.schedule.complete(self.idx, succeeded);
    }
}

impl Drop for ScheduleGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.schedule.abort();
        }
    }
}

impl Schedule {
    pub(crate) fn build(items: Vec<Item>, command: Command, history_window: usize) -> Self {
        let n = items.len();
        let mut resolver = PathResolver::new();
        let mut producer: HashMap<PathBuf, usize> = HashMap::new();
        let mut readers: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        let mut dependents: Vec<Vec<(usize, Option<PathBuf>)>> = vec![Vec::new(); n];
        let mut remaining_deps = vec![0usize; n];
        let mut has_deps = false;
        // O(1) predecessor deduplication per item via a reusable slot table.
        let mut dep_slot = vec![usize::MAX; n];
        let mut deps: Vec<(usize, Option<PathBuf>)> = Vec::new();
        let mut input_keys: Vec<PathBuf> = Vec::new();

        for (idx, item) in items.iter().enumerate() {
            deps.clear();
            input_keys.clear();
            // 1. Read-after-write (RAW): wait for the latest earlier writer of each active input.
            for input in item.input_paths(command, history_window) {
                let (key, is_special) = resolver.key(input);
                if !is_special {
                    if let Some(&j) = producer.get(&key) {
                        let slot = dep_slot[j];
                        if slot == usize::MAX {
                            dep_slot[j] = deps.len();
                            deps.push((j, Some(input.to_path_buf())));
                        } else if deps[slot].1.is_none() {
                            deps[slot].1 = Some(input.to_path_buf());
                        }
                    }
                    input_keys.push(key);
                }
            }
            let (out_key, out_special) = resolver.key(item.output_path(command));
            if !out_special {
                // 2. Write-after-write (WAW): wait for the latest earlier writer of the output path.
                if let Some(&j) = producer.get(&out_key)
                    && dep_slot[j] == usize::MAX
                {
                    dep_slot[j] = deps.len();
                    deps.push((j, None));
                }
                // 3. Write-after-read (WAR): wait for all earlier readers of `out_key` since its last write.
                if let Some(prev_readers) = readers.remove(&out_key) {
                    for r in prev_readers {
                        if dep_slot[r] == usize::MAX {
                            dep_slot[r] = deps.len();
                            deps.push((r, None));
                        }
                    }
                }
            }
            remaining_deps[idx] = deps.len();
            if !deps.is_empty() {
                has_deps = true;
                for (pred, reason) in deps.drain(..) {
                    dep_slot[pred] = usize::MAX;
                    dependents[pred].push((idx, reason));
                }
            }
            // Record this item as a reader of its regular inputs (excluding self-overwrite)
            // and as the latest producer of its regular output.
            for key in input_keys.drain(..) {
                if out_special || key != out_key {
                    readers.entry(key).or_default().push(idx);
                }
            }
            if !out_special {
                producer.insert(out_key, idx);
            }
        }
        let ready: VecDeque<usize> = (0..n).filter(|&i| remaining_deps[i] == 0).collect();
        let state = QueueState {
            ready,
            remaining_deps,
            failed_dep: vec![None; n],
            pending_total: n,
            aborted: false,
        };
        Self { items, dependents, has_deps, state: Mutex::new(state), wake: Condvar::new() }
    }

    pub(crate) const fn has_deps(&self) -> bool {
        self.has_deps
    }

    pub(crate) fn items(&self) -> &[Item] {
        &self.items
    }

    /// Takes the next ready item guard and any upstream data-dependency failure `(line, path)`.
    /// Returns `None` once all items have completed (or the schedule was aborted by a panic).
    pub(crate) fn next_ready(&self) -> Option<(ScheduleGuard<'_>, Option<(usize, PathBuf)>)> {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if st.aborted {
                return None;
            }
            if let Some(idx) = st.ready.pop_front() {
                let fail = st.failed_dep[idx].take();
                return Some((ScheduleGuard { schedule: self, idx, done: false }, fail));
            }
            if st.pending_total == 0 {
                return None;
            }
            st = self.wake.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn complete(&self, idx: usize, succeeded: bool) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.pending_total -= 1;
        let line = self.items[idx].line;
        for (child, data_dep) in &self.dependents[idx] {
            if !succeeded
                && let Some(path) = data_dep
                && st.failed_dep[*child].is_none()
            {
                st.failed_dep[*child] = Some((line, path.clone()));
            }
            st.remaining_deps[*child] -= 1;
            if st.remaining_deps[*child] == 0 {
                st.ready.push_back(*child);
            }
        }
        if !st.ready.is_empty() || st.pending_total == 0 {
            self.wake.notify_all();
        }
    }

    fn abort(&self) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.aborted = true;
        self.wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tsv_jsonl_and_json_array_with_bom_and_brackets() {
        let mixed = b"\xef\xbb\xbfa\tb\tc\n\n[id]/page.tsx\t{slug}/page.tsx\td.nd\n{\"base\":\"x\",\"new\":\"y\",\"delta\":\"z\"}\r\n{\"earlier\":[\"v1\",{\"delta\":\"d2\"}],\"new\":\"v3\",\"delta\":\"d3\"}\n";
        let manifest = parse_manifest(mixed).expect("mixed");
        assert!(!manifest.is_array);
        assert_eq!(manifest.entries.len(), 4);
        assert_eq!(
            manifest.entries[0],
            Ok(Item { line: 1, index: 1, earlier: vec![Earlier { path: "a".into(), is_delta: false }], new: "b".into(), delta: "c".into() })
        );
        assert_eq!(
            manifest.entries[1],
            Ok(Item {
                line: 3,
                index: 2,
                earlier: vec![Earlier { path: "[id]/page.tsx".into(), is_delta: false }],
                new: "{slug}/page.tsx".into(),
                delta: "d.nd".into(),
            })
        );
        assert_eq!(
            manifest.entries[2],
            Ok(Item { line: 4, index: 3, earlier: vec![Earlier { path: "x".into(), is_delta: false }], new: "y".into(), delta: "z".into() })
        );
        assert_eq!(
            manifest.entries[3],
            Ok(Item {
                line: 5,
                index: 4,
                earlier: vec![Earlier { path: "v1".into(), is_delta: false }, Earlier { path: "d2".into(), is_delta: true }],
                new: "v3".into(),
                delta: "d3".into(),
            })
        );

        let arr = b"\xef\xbb\xbf[\n  {\"base\": \"dir/a b.txt\", \"new\": \"dir/c\\td.txt\", \"delta\": \"dir/e.nd\"},\n  {\"earlier\": [\"v1\", {\"delta\": \"d2\"}], \"new\": \"v3\", \"delta\": \"d3\"}\n]";
        let manifest = parse_manifest(arr).expect("array");
        assert!(manifest.is_array);
        assert_eq!(manifest.entries.len(), 2);
        let first = manifest.entries[0].as_ref().expect("entry 0");
        assert_eq!((first.line, first.index), (2, 1));
        assert_eq!(first.new, PathBuf::from("dir/c\td.txt"));
        let second = manifest.entries[1].as_ref().expect("entry 1");
        assert_eq!((second.line, second.index), (3, 2));

        // JSON with literal formatting tabs between fields is still detected as JSON,
        // and malformed arrays with formatting tabs abort as JSON arrays.
        let tabbed_arr = b"[{\"base\":\"v1\",\t\"new\":\"v2\",\t\"delta\":\"t.nd\"}]\n";
        assert!(parse_manifest(tabbed_arr).expect("tabbed array").is_array);
        let tabbed_obj = b"{ \"base\":\"v1\",\t\"new\":\"v2\",\t\"delta\":\"t.nd\"}\n";
        let m = parse_manifest(tabbed_obj).expect("tabbed obj");
        assert_eq!(m.entries[0].as_ref().expect("obj").delta, PathBuf::from("t.nd"));
        let bad_tabbed = b"[null,\t{},\t{\n{\"base\":\"v1\",\"new\":\"v2\",\"delta\":\"t.nd\"}\n";
        assert!(parse_manifest(bad_tabbed).is_err(), "malformed JSON array with tabs must fail top-level parse");
        let bad_num_tabbed = b"[1\t,\t{\n{\"base\":\"v1\",\"new\":\"v2\",\"delta\":\"t.nd\"}\n";
        assert!(parse_manifest(bad_num_tabbed).is_err(), "malformed numeric JSON array with tabs must fail top-level parse");
        let bad_multi_num = b"[1, 2\t,\t{\n{\"base\":\"v1\",\"new\":\"v2\",\"delta\":\"t.nd\"}\n";
        assert!(parse_manifest(bad_multi_num).is_err(), "malformed multi-value JSON array with tabs must fail top-level parse");
        let bad_trailing_comma = b"[1,\t2,\t]\n{\"base\":\"v1\",\"new\":\"v2\",\"delta\":\"t.nd\"}\n";
        assert!(parse_manifest(bad_trailing_comma).is_err(), "trailing-comma JSON array with tabs must fail top-level parse");
        let valid_num_arr = parse_manifest(b"[1, \t2,\t3]\n").expect("valid JSON array of non-objects");
        assert!(valid_num_arr.is_array && valid_num_arr.entries.len() == 3);
        let empty_obj_tabs = parse_manifest(b"{ \t \t }\n{\r \t \t }\n").expect("empty JSON objects with ws");
        assert!(empty_obj_tabs.entries[0].as_ref().expect_err("schema error 0").message.contains("missing 'base'"));
        assert!(empty_obj_tabs.entries[1].as_ref().expect_err("schema error 1").message.contains("missing 'base'"));
        for tsv_path in ["[1]/a.txt", "[1,old]/a.txt", "[1,{}]/a.txt"] {
            let line = format!("{tsv_path}\t{{}}\td.nd\n");
            let m = parse_manifest(line.as_bytes()).expect("bracket TSV as first row");
            assert!(!m.is_array, "{tsv_path}");
            assert_eq!(m.entries[0].as_ref().expect("tsv").earlier[0].path, Path::new(tsv_path));
        }
    }

    #[test]
    fn json_string_escapes_surrogates_and_strict_hex() {
        let line = br#"{"base":"a\/b\\c\"d","new":"caf\u00e9","delta":"\uD83D\uDE00.nd"}"#;
        let manifest = parse_manifest(line).expect("parsed");
        let item = manifest.entries[0].as_ref().expect("entry 0");
        assert_eq!(item.earlier[0].path, PathBuf::from("a/b\\c\"d"));
        assert_eq!(item.new, PathBuf::from("café"));
        assert_eq!(item.delta, PathBuf::from("😀.nd"));

        // RFC 8259: `\u+041` must be rejected (no leading `+`).
        let plus_hex = br#"{"base":"\u+041","new":"b","delta":"c"}"#;
        let err = parse_manifest(plus_hex).expect("line").entries[0].as_ref().expect_err("reject +hex").message.clone();
        assert!(err.contains("hex"), "{err}");
    }

    #[test]
    fn large_json_array_parses_in_linear_time() {
        use std::fmt::Write as _;
        let mut json = String::from("[\n");
        for i in 0..5000 {
            if i > 0 {
                json.push_str(",\n");
            }
            let _ = write!(json, r#"  {{"base":"dir/base_{i:05}.bin","new":"dir/new_{i:05}.bin","delta":"dir/d_{i:05}.nd"}}"#);
        }
        json.push_str("\n]\n");
        let start = std::time::Instant::now();
        let manifest = parse_manifest(json.as_bytes()).expect("5k array");
        assert_eq!(manifest.entries.len(), 5000);
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "quadratic regression: {:?}", start.elapsed());
    }

    #[test]
    fn rejects_invalid_schema_and_empty_tsv_fields() {
        let bad = br#"{"base":"a","earlier":["a"],"new":"b","delta":"c"}
{"earlier":[{"delta":"d1"}],"new":"b","delta":"c"}
{"base":"a","new":"b","delta":"c","extra":1}
{"base":"a","out":"b","delta":"c"}
a		c
"#;
        let manifest = parse_manifest(bad).expect("lines");
        assert_eq!(manifest.entries.len(), 5);
        assert!(manifest.entries[0].as_ref().expect_err("err 0").message.contains("not both"));
        assert!(manifest.entries[1].as_ref().expect_err("err 1").message.contains("full file"));
        assert!(manifest.entries[2].as_ref().expect_err("err 2").message.contains("unknown field 'extra'"));
        assert!(manifest.entries[3].as_ref().expect_err("err 3").message.contains("unknown field 'out'"));
        assert!(manifest.entries[4].as_ref().expect_err("err 4").message.contains("empty path"));
    }

    #[test]
    fn schedule_orders_raw_war_and_waw_dependencies() {
        let items = vec![
            Item { line: 1, index: 1, earlier: vec![Earlier { path: "v1".into(), is_delta: false }], new: "v2".into(), delta: "d2".into() },
            Item {
                line: 2,
                index: 2,
                earlier: vec![Earlier { path: "v1".into(), is_delta: false }, Earlier { path: "./v2".into(), is_delta: false }],
                new: "v3".into(),
                delta: "d3".into(),
            },
            // Line 3 overwrites v1 (read by lines 1 & 2) -> WAR! Must wait for BOTH 1 and 2.
            Item { line: 3, index: 3, earlier: vec![Earlier { path: "x1".into(), is_delta: false }], new: "v1".into(), delta: "d1".into() },
            // Line 4 is completely independent.
            Item { line: 4, index: 4, earlier: vec![Earlier { path: "y1".into(), is_delta: false }], new: "y2".into(), delta: "dy".into() },
        ];
        let sched = Schedule::build(items, Command::Decode, usize::MAX);
        assert!(sched.has_deps());
        // Only items 0 and 3 are initially ready (item 1 waits on 0; item 2 waits on 0 and 1).
        let (g0, f0) = sched.next_ready().expect("0");
        assert_eq!((g0.index(), f0), (0, None));
        let (g3, f3) = sched.next_ready().expect("3");
        assert_eq!((g3.index(), f3), (3, None));
        g0.complete(true);
        // Now item 1 unlocks (item 2 still waits on item 1!).
        let (g1, f1) = sched.next_ready().expect("1");
        assert_eq!((g1.index(), f1), (1, None));
        g1.complete(true);
        // Now item 2 unlocks!
        let (g2, f2) = sched.next_ready().expect("2");
        assert_eq!((g2.index(), f2), (2, None));
        g2.complete(true);
        g3.complete(true);
        assert!(sched.next_ready().is_none());
    }
}
