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
#[cold]
#[inline(never)]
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
#[cold]
#[inline(never)]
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
#[cold]
#[inline(never)]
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
#[cold]
#[inline(never)]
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
/// rename over a mapped file); on any failure, and on SIGINT, SIGTERM or SIGHUP, the temporary
/// file is removed and the target is left as it was (interrupt-safe; nothing is synced to disk,
/// so a power loss may still lose either). See [`prepare`] for targets written in place.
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
    Temp { file: Option<io::BufWriter<fs::File>>, temp: Temp },
}

/// A temporary file being written beside its target, recorded for the signal handlers until it
/// is renamed into place or removed (also when dropped unfinished).
pub(crate) struct Temp {
    path: PathBuf,
    target: PathBuf,
    slot: Option<usize>,
    live: bool,
}

impl Temp {
    /// Renames the temporary file over its target; removes it if that fails.
    fn commit(&mut self) -> io::Result<()> {
        let done = fs::rename(&self.path, &self.target);
        self.discard(done.is_err());
        done
    }

    fn discard(&mut self, remove: bool) {
        if self.live {
            if remove {
                let _ = fs::remove_file(&self.path);
            }
            crate::sys::temps::remove(self.slot);
            self.live = false;
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        self.discard(true);
    }
}

/// How an output file is written.
pub(crate) enum Prepared {
    /// To a temporary file, then renamed over the target.
    Temp(fs::File, Temp),
    /// In place: a target that is not a regular file (`/dev/null`, a pipe), or one in a folder
    /// that takes no new files (the target then is not an input).
    Direct(fs::File),
}

/// Prepares to write the file `path`, before any work, so that a path that cannot be written
/// fails at once: its links followed (the file a link names is written, the link kept, as
/// before; a dangling link's target is created), a read-only file refused. `inputs`: the files
/// read, which may not be written in place. The error is why it cannot be written.
#[inline(never)]
pub(crate) fn prepare(path: &Path, inputs: &[&Path]) -> Result<Prepared, String> {
    let fail = |why: &str| why.to_owned();
    let text = path.as_os_str();
    if text.is_empty() {
        return Err(fail("no file name given"));
    }
    if path.file_name().is_none() || text.to_string_lossy().ends_with(std::path::is_separator) {
        return Err(fail("that names a folder, not a file"));
    }
    let target = follow_links(path);
    let existing = fs::metadata(&target).ok();
    if let Some(m) = &existing {
        if m.is_dir() {
            return Err(fail("is a directory"));
        }
        if !m.is_file() {
            return fs::OpenOptions::new().write(true).truncate(true).open(&target).map(Prepared::Direct).map_err(|e| fail(&why(&e)));
        }
        // Writable? (A read-only file was refused by the open that truncated it.)
        if let Err(e) = fs::OpenOptions::new().write(true).open(&target) {
            return Err(if m.permissions().readonly() {
                fail("the file is read-only (make it writable, or write elsewhere)")
            } else {
                fail(&why(&e))
            });
        }
    }
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    match temp_in(dir) {
        Ok((file, temp)) => {
            if let Some(m) = &existing {
                // The replaced file's permissions (a decoded executable stays executable).
                let _ = fs::set_permissions(&temp, m.permissions());
            }
            let slot = crate::sys::temps::add(&temp);
            Ok(Prepared::Temp(file, Temp { path: temp, target, slot, live: true }))
        }
        // A writable file in a folder that takes no new file: written in place, as before,
        // unless it is one of the inputs (it would be destroyed while it is read).
        Err(e) if existing.is_some() && e.kind() == io::ErrorKind::PermissionDenied => {
            if inputs.iter().any(|input| same_file(input, &target)) {
                return Err(fail("it is also an input, and its folder takes no temporary file to write it safely: write to another path"));
            }
            fs::OpenOptions::new().write(true).truncate(true).open(&target).map(Prepared::Direct).map_err(|e| fail(&why(&e)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(fail("its folder does not exist")),
        Err(e) => Err(fail(&why(&e))),
    }
}

/// `path` with its symbolic links followed, also a dangling one (its target is then created,
/// as writing through the link did).
fn follow_links(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                let Ok(to) = fs::read_link(&p) else { break };
                p = if to.is_absolute() { to } else { p.parent().unwrap_or(Path::new("")).join(to) };
            }
            _ => break,
        }
    }
    p
}

/// Whether `a` and `b` are the same file (device and inode on Unix; elsewhere the same
/// canonical path).
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((fs::metadata(a), fs::metadata(b)), (Ok(x), Ok(y)) if x.dev() == y.dev() && x.ino() == y.ino())
    }
    #[cfg(not(unix))]
    {
        matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    }
}

/// A new file in `dir` (where a rename puts it in place): `.ndelta-PID-K.tmp`, short whatever
/// the target's name (a name near the file system's limit still has room).
fn temp_in(dir: &Path) -> io::Result<(fs::File, PathBuf)> {
    let mut k = 0u32;
    loop {
        let temp = dir.join(format!(".ndelta-{}-{k}.tmp", std::process::id()));
        match fs::OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((file, temp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && k < 1000 => k += 1,
            Err(e) => return Err(e),
        }
    }
}

impl Output {
    /// The output `out` of `command`, which reads `inputs` (see [`prepare`]).
    pub(crate) fn open(out: &Out, command: Command, inputs: &[&Path]) -> Result<Self, Failure> {
        let path = match out {
            Out::Default if io::stdout().is_terminal() => return Err(terminal(command)),
            Out::Default | Out::Stdout => {
                return Ok(Self { sink: Sink::Stdout(io::BufWriter::new(io::stdout().lock())), name: "stdout".to_owned(), closed: false, write_failed: false });
            }
            Out::File(path) => path,
        };
        let sink = match prepare(path, inputs).map_err(|why| Failure::Failed(format!("cannot write {}: {why}", quoted(path))))? {
            Prepared::Temp(file, temp) => Sink::Temp { file: Some(io::BufWriter::new(file)), temp },
            Prepared::Direct(file) => Sink::Direct(io::BufWriter::new(file)),
        };
        Ok(Self { sink, name: path.display().to_string(), closed: false, write_failed: false })
    }

    /// Whether this output's reader went away: the run then ends quietly with success.
    pub(crate) const fn closed(&self) -> bool {
        self.closed
    }

    /// Whether a write to this output failed: an error from the library is then the output's.
    pub(crate) const fn write_failed(&self) -> bool {
        self.write_failed
    }

    /// Flushes the output and puts a file in place (its temporary file removed if either
    /// fails). Call it after every input is dropped.
    pub(crate) fn finish(mut self) -> Result<(), Failure> {
        let result = match &mut self.sink {
            Sink::Stdout(w) => w.flush(),
            Sink::Direct(w) => w.flush(),
            Sink::Temp { file, temp } => {
                let flushed = file.take().map_or(Ok(()), |w| w.into_inner().map(drop).map_err(io::IntoInnerError::into_error));
                flushed.and_then(|()| temp.commit())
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
    #[cold]
    pub(crate) fn failure(&self, e: &io::Error) -> Failure {
        if self.closed {
            Failure::Closed
        } else {
            Failure::Failed(format!("cannot write {}: {}", quoted(Path::new(&self.name)), why(e)))
        }
    }
}

/// Refusing binary output to a terminal.
#[cold]
#[inline(never)]
fn terminal(command: Command) -> Failure {
    let what = if command == Command::Encode { "a delta" } else { "binary data" };
    Failure::Usage(format!("refusing to write {what} to a terminal: give -o FILE or redirect stdout (-o - writes it anyway)"), Some(command))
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

/// Writes `data` to the file `path` whole, then puts it in place (the `--list` items; `inputs`
/// as for [`prepare`]). The error is why it could not.
pub(crate) fn write_whole(path: &Path, data: &[u8], inputs: &[&Path]) -> Result<(), String> {
    let fail = |e: &io::Error| why(e);
    match prepare(path, inputs)? {
        Prepared::Direct(mut file) => file.write_all(data).map_err(|e| fail(&e)),
        Prepared::Temp(mut file, mut temp) => {
            file.write_all(data).map_err(|e| fail(&e))?;
            drop(file);
            temp.commit().map_err(|e| fail(&e))
        }
    }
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
#[cold]
#[inline(never)]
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
#[cold]
#[inline(never)]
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
