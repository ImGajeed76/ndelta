//! Outputs and messages: files written whole and then put in place, stdout, the summary line,
//! errors in the user's terms, and JSON.

use std::fs;
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cli::{Command, Out};

/// Why a run failed.
pub(crate) enum Failure {
    /// A usage error (exit status 2): one line, then where help is.
    Usage(String, Option<Command>),
    /// Something failed (exit status 1).
    Failed(String),
    /// Stdout was closed by its reader (`ndelta decode a d | head`): a quiet success.
    Closed,
}

impl From<crate::cli::Usage> for Failure {
    fn from(u: crate::cli::Usage) -> Self {
        Self::Usage(u.message, u.command)
    }
}

/// `path` as the user gave it, quoted.
pub(crate) fn quoted(path: &Path) -> String {
    format!("'{}'", path.display())
}

/// An I/O error in words, without the OS's error number.
pub(crate) fn why(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "no such file".to_owned(),
        io::ErrorKind::PermissionDenied => "permission denied".to_owned(),
        io::ErrorKind::IsADirectory => "is a directory".to_owned(),
        io::ErrorKind::NotADirectory => "a part of the path is not a directory".to_owned(),
        io::ErrorKind::StorageFull => "no space left on the device".to_owned(),
        io::ErrorKind::ReadOnlyFilesystem => "the file system is read-only".to_owned(),
        io::ErrorKind::UnexpectedEof => "it ended early".to_owned(),
        _ => {
            let s = e.to_string();
            let s = s.split(" (os error").next().unwrap_or(&s);
            let mut c = s.chars();
            c.next().map_or_else(String::new, |f| f.to_ascii_lowercase().to_string() + c.as_str())
        }
    }
}

/// "cannot read BASE 'x': no such file".
pub(crate) fn cannot_read(role: &str, path: &Path, e: &io::Error) -> Failure {
    if is_dir(path) {
        return Failure::Failed(format!("cannot read {role} {}: is a directory", quoted(path)));
    }
    Failure::Failed(format!("cannot read {role} {}: {}", quoted(path), why(e)))
}

fn is_dir(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// The cargo feature's encoder switch: what makes deltas a decoder without it can read.
fn switch_for(feature: &str) -> &'static str {
    match feature {
        "containers" => "--no-containers",
        "corrections" => "--no-corrections",
        "xz" => "--no-xz",
        "zstd" => "--no-zstd",
        "jvm" => "--no-jvm",
        "fonts" => "--no-fonts",
        "base64" => "--no-base64",
        "words" => "--no-words",
        "cm" => "--no-cm",
        _ => "",
    }
}

/// A library error on decoding `delta` in words, with what to do next. `rebuilds`: the size the
/// delta rebuilds where known (for an output over `--max-output`, `limit`).
pub(crate) fn decode_error(e: &ndelta::Error, delta: &Path, rebuilds: Option<usize>, limit: usize) -> String {
    let d = quoted(delta);
    match e {
        ndelta::Error::NeedsEarlier(n) => format!(
            "{d} needs the {n} versions before it: give them before DELTA, oldest first (files, or -d DELTA); 'ndelta info' tells what a delta needs"
        ),
        ndelta::Error::Truncated => format!("{d} is truncated or does not match the base: check that BASE is the file the delta was made from"),
        ndelta::Error::Corrupt => format!("{d} is damaged or does not match the base: check that BASE is the file the delta was made from"),
        ndelta::Error::TooLarge => match rebuilds {
            Some(n) => format!("{d} rebuilds {} bytes, more than --max-output {}", thousands(n as u64), thousands(limit as u64)),
            None => format!("{d} rebuilds more than --max-output {} bytes", thousands(limit as u64)),
        },
        ndelta::Error::UnsupportedVersion => format!("{d} is not an ndelta delta, or was made by a newer ndelta"),
        ndelta::Error::MissingFeature(f) => {
            let switch = switch_for(f);
            format!("{d} needs the '{f}' feature, which this build of ndelta leaves out: build it with that feature, or encode with {switch}")
        }
        other => format!("{d}: {other}"),
    }
}

/// A library error from rebuilding the earlier versions of a history, in words.
pub(crate) fn history_error(e: &ndelta::Error) -> String {
    match e {
        ndelta::Error::NeedsEarlier(n) => format!("an earlier delta needs the {n} versions before it"),
        e => format!("{e}: check that the earlier versions are given oldest first, each delta after the versions it was made from"),
    }
}

/// The library error inside an I/O error from a streaming decode or encode, if there is one.
pub(crate) fn library_error(e: &io::Error) -> Option<&ndelta::Error> {
    e.get_ref().and_then(|inner| inner.downcast_ref::<ndelta::Error>())
}

/// Where a binary output goes: stdout (refused when it is a terminal, unless asked for by
/// `-o -`), or a file. A file is written to a temporary file in its folder and renamed over it
/// only once complete ([`Output::finish`], after the inputs are unmapped: Windows refuses to
/// rename over a mapped file); on any failure the temporary file is removed and the target is
/// left as it was. Targets that are not regular files (`/dev/null`, a pipe) are written
/// directly.
pub(crate) struct Output {
    sink: Sink,
    /// The name the summary uses.
    pub(crate) name: String,
    /// Stdout's reader went away (a write met a broken pipe).
    closed: bool,
    /// A write failed (as opposed to a read of an input).
    write_failed: bool,
}

enum Sink {
    Stdout(io::BufWriter<io::StdoutLock<'static>>),
    Direct(io::BufWriter<fs::File>),
    Temp { file: Option<io::BufWriter<fs::File>>, temp: PathBuf, target: PathBuf },
}

impl Output {
    pub(crate) fn open(out: &Out, command: Command) -> Result<Self, Failure> {
        let path = match out {
            Out::Default if io::stdout().is_terminal() => {
                let what = if command == Command::Encode { "a delta" } else { "binary data" };
                return Err(Failure::Usage(
                    format!("refusing to write {what} to a terminal: give -o FILE or redirect stdout (-o - writes it anyway)"),
                    Some(command),
                ));
            }
            Out::Default | Out::Stdout => {
                return Ok(Self { sink: Sink::Stdout(io::BufWriter::new(io::stdout().lock())), name: "stdout".to_owned(), closed: false, write_failed: false });
            }
            Out::File(path) => path,
        };
        let name = path.display().to_string();
        let fail = |e: &io::Error| Failure::Failed(format!("cannot write {}: {}", quoted(path), why(e)));
        // A symbolic link is followed: the file it names is replaced, the link kept.
        let target = match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path).unwrap_or_else(|_| path.clone()),
            _ => path.clone(),
        };
        let existing = fs::metadata(&target).ok();
        if existing.as_ref().is_some_and(fs::Metadata::is_dir) {
            return Err(Failure::Failed(format!("cannot write {}: is a directory", quoted(path))));
        }
        if existing.as_ref().is_some_and(|m| !m.is_file()) {
            let file = fs::OpenOptions::new().write(true).truncate(true).open(&target).map_err(|e| fail(&e))?;
            return Ok(Self { sink: Sink::Direct(io::BufWriter::new(file)), name, closed: false, write_failed: false });
        }
        let (file, temp) = temp_beside(&target).map_err(|e| fail(&e))?;
        if let Some(m) = existing {
            // The replaced file's permissions (a decoded executable stays executable).
            let _ = fs::set_permissions(&temp, m.permissions());
        }
        Ok(Self { sink: Sink::Temp { file: Some(io::BufWriter::new(file)), temp, target }, name, closed: false, write_failed: false })
    }

    /// Whether this output's reader went away: the run then ends quietly with success.
    pub(crate) const fn closed(&self) -> bool {
        self.closed
    }

    /// Whether a write to this output failed: an error from the library is then the output's.
    pub(crate) const fn write_failed(&self) -> bool {
        self.write_failed
    }

    /// Flushes the output and puts a file in place. Call it after every input is dropped.
    pub(crate) fn finish(mut self) -> Result<(), Failure> {
        let result = match &mut self.sink {
            Sink::Stdout(w) => w.flush(),
            Sink::Direct(w) => w.flush(),
            Sink::Temp { file, temp, target } => {
                let done = file.take().map_or(Ok(()), |w| w.into_inner().map(drop).map_err(io::IntoInnerError::into_error));
                done.and_then(|()| fs::rename(&*temp, &*target))
            }
        };
        result.map_err(|e| {
            if e.kind() == io::ErrorKind::BrokenPipe && matches!(self.sink, Sink::Stdout(_)) {
                Failure::Closed
            } else {
                Failure::Failed(format!("cannot write {}: {}", quoted(Path::new(&self.name)), why(&e)))
            }
        })
    }

    /// A write error on this output as a failure.
    pub(crate) fn failure(&self, e: &io::Error) -> Failure {
        if self.closed {
            Failure::Closed
        } else {
            Failure::Failed(format!("cannot write {}: {}", quoted(Path::new(&self.name)), why(e)))
        }
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let r = match &mut self.sink {
            Sink::Stdout(w) => w.write(buf),
            Sink::Direct(w) => w.write(buf),
            Sink::Temp { file, .. } => file.as_mut().map_or(Ok(0), |w| w.write(buf)),
        };
        self.note(r)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let r = match &mut self.sink {
            Sink::Stdout(w) => w.write_all(buf),
            Sink::Direct(w) => w.write_all(buf),
            Sink::Temp { file, .. } => file.as_mut().map_or(Ok(()), |w| w.write_all(buf)),
        };
        self.note(r)
    }

    fn flush(&mut self) -> io::Result<()> {
        let r = match &mut self.sink {
            Sink::Stdout(w) => w.flush(),
            Sink::Direct(w) => w.flush(),
            Sink::Temp { file, .. } => file.as_mut().map_or(Ok(()), Write::flush),
        };
        self.note(r)
    }
}

impl Output {
    fn note<T>(&mut self, r: io::Result<T>) -> io::Result<T> {
        if let Err(e) = &r {
            self.write_failed = true;
            if e.kind() == io::ErrorKind::BrokenPipe && matches!(self.sink, Sink::Stdout(_)) {
                self.closed = true;
            }
        }
        r
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Sink::Temp { file, temp, .. } = &mut self.sink
            && file.take().is_some()
        {
            let _ = fs::remove_file(&*temp);
        }
    }
}

/// A new file beside `target` (same folder, so a rename puts it in place): `.NAME.PID-K.ndelta`.
fn temp_beside(target: &Path) -> io::Result<(fs::File, PathBuf)> {
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let name = target.file_name().map_or_else(|| "out".into(), |n| n.to_string_lossy().into_owned());
    let mut k = 0u32;
    loop {
        let temp = dir.join(format!(".{name}.{}-{k}.ndelta", std::process::id()));
        match fs::OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((file, temp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && k < 100 => k += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Writes `data` to the file `path` whole, then puts it in place (the `--list` items).
pub(crate) fn write_whole(path: &Path, data: &[u8]) -> io::Result<()> {
    let target = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    };
    let existing = fs::metadata(&target).ok();
    if existing.as_ref().is_some_and(|m| !m.is_file() && !m.is_dir()) {
        return fs::write(&target, data);
    }
    let (mut file, temp) = temp_beside(&target)?;
    if let Some(m) = existing {
        let _ = fs::set_permissions(&temp, m.permissions());
    }
    let done = file.write_all(data).and_then(|()| {
        drop(file);
        fs::rename(&temp, &target)
    });
    if done.is_err() {
        let _ = fs::remove_file(&temp);
    }
    done
}

/// Whether the summary line is shown: with `-v`, or by default where stderr is a terminal;
/// never with `-q`.
pub(crate) fn summary_wanted(quiet: bool, verbose: bool) -> bool {
    !quiet && (verbose || io::stderr().is_terminal())
}

/// A line on stderr (a closed stderr is no reason to fail).
pub(crate) fn say(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

/// `n` with thousands separators.
pub(crate) fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `part` of `whole` in percent, to two significant digits (at least one decimal).
#[allow(clippy::cast_precision_loss)]
pub(crate) fn percent(part: u64, whole: u64) -> String {
    let p = 100.0 * part as f64 / whole.max(1) as f64;
    let mut decimals = 1usize;
    while decimals < 8 && p > 0.0 && p < 10f64.powi(1 - i32::try_from(decimals).unwrap_or(8)) {
        decimals += 1;
    }
    format!("{p:.decimals$}%")
}

/// A duration as people read it: "12 ms", "0.4 ms", "1.25 s".
pub(crate) fn elapsed(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1e3;
    if ms < 10.0 {
        format!("{ms:.1} ms")
    } else if ms < 1e3 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1e3)
    }
}

/// A JSON string literal.
pub(crate) fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A JSON array of strings.
pub(crate) fn json_strings<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let items: Vec<String> = items.map(json_string).collect();
    format!("[{}]", items.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_people_read_them() {
        assert_eq!(thousands(1_288_897), "1,288,897");
        assert_eq!(thousands(999), "999");
        assert_eq!(percent(3, 1_288_897), "0.00023%");
        assert_eq!(percent(1, 4), "25.0%");
        assert_eq!(percent(1, 30), "3.3%");
        assert_eq!(elapsed(Duration::from_micros(400)), "0.4 ms");
        assert_eq!(elapsed(Duration::from_millis(12)), "12 ms");
    }

    #[test]
    fn json_escapes() {
        assert_eq!(json_string("a\"b\\c\n\u{1}é"), "\"a\\\"b\\\\c\\n\\u0001é\"");
    }
}
