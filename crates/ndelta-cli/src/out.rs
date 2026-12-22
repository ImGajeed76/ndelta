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
    /// A usage error (exit status 2): one line, then where help is (`bool` = `--help-all`).
    Usage(String, Option<Command>, bool),
    /// Something failed (exit status 1).
    Failed(String),
    /// User declined an interactive prompt (exit status 1, neutral message on terminal).
    Declined(String),
    /// Stdout was closed by its reader (`ndelta decode a d | head`): a quiet success.
    Closed,
}

impl From<crate::cli::Usage> for Failure {
    fn from(u: crate::cli::Usage) -> Self {
        Self::Usage(u.message, u.command, u.help_all)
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
        io::ErrorKind::NotADirectory => "a path component is not a directory".to_owned(),
        io::ErrorKind::StorageFull => "no space left on device".to_owned(),
        io::ErrorKind::ReadOnlyFilesystem => "read-only file system".to_owned(),
        io::ErrorKind::UnexpectedEof => "unexpected end of file".to_owned(),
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
    let hint = if e.kind() == io::ErrorKind::NotFound { similar_name(path).map_or_else(String::new, |n| format!(" (did you mean {}?)", quoted(&n))) } else { String::new() };
    Failure::Failed(format!("cannot read {role} {}: {}{hint}", quoted(path), why(e)))
}

/// The name in `path`'s folder nearest to its own (a slip of the keyboard or of case), if one
/// is near enough.
#[cold]
#[inline(never)]
fn similar_name(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    let names: Vec<String> = fs::read_dir(dir.unwrap_or(Path::new("."))).ok()?.filter_map(|e| e.ok()?.file_name().into_string().ok()).take(10_000).collect();
    let lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let best = crate::cli::nearest(&name, lower.iter().map(String::as_str))?;
    let k = lower.iter().position(|n| n == best)?;
    Some(dir.map_or_else(|| PathBuf::from(&names[k]), |d| d.join(&names[k])))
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
/// delta rebuilds where known (for an output over `--max-output` or memory over
/// `--max-memory`).
#[cold]
#[inline(never)]
pub(crate) fn decode_error(
    e: &ndelta::Error,
    (base, delta, out): (Option<&Path>, &Path, Option<&Path>),
    rebuilds: Option<usize>,
    (max_output, max_memory): (usize, Option<usize>),
) -> String {
    let d = quoted(delta);
    match e {
        ndelta::Error::NeedsEarlier(n) => {
            let earlier = match n {
                2 => "V1".to_owned(),
                _ => format!("V1 ... V{n}", n = n - 1),
            };
            let base = base.map_or_else(|| "BASE".to_owned(), quoted);
            let out = out.map_or_else(|| "NEW".to_owned(), quoted);
            format!("{d} requires {n} earlier versions (oldest first): ndelta decode {earlier} {base} {d} -o {out} (use -d DELTA for delta versions)")
        }
        ndelta::Error::Truncated => match base {
            Some(b) => format!("cannot apply {d} to {}: delta is truncated or was encoded from a different base (use the exact BASE file given to encode)", quoted(b)),
            None => format!("{d} is truncated, or was encoded from a different history"),
        },
        ndelta::Error::Corrupt => match base {
            Some(b) => format!("cannot apply {d} to {}: delta is corrupt or was encoded from a different base (use the exact BASE file given to encode)", quoted(b)),
            None => format!("{d} is corrupt, or was encoded from a different history"),
        },
        ndelta::Error::TooLarge => match rebuilds {
            Some(n) if n > max_output => format!("{d} rebuilds {}, exceeding --max-output {}", bytes_with_exact(n as u64), bytes_with_exact(max_output as u64)),
            Some(n) => {
                if let Some(mem) = max_memory {
                    format!(
                        "{d} rebuilds {}, exceeding --max-memory {} (or a format limit)",
                        bytes_with_exact(n as u64),
                        bytes_with_exact(mem as u64)
                    )
                } else {
                    // Within the caller's limit: a layer inside declares more than the format lets it
                    // hold (FORMAT.md, Limits), which no limit raises.
                    format!(
                        "{d} rebuilds {}, exceeding format size limits (corrupt or not an ndelta file)",
                        bytes_with_exact(n as u64)
                    )
                }
            }
            None => match (max_output != usize::MAX, max_memory) {
                (false, None) => format!("{d} exceeds format size limits (corrupt or not an ndelta file)"),
                (true, None) => format!("{d} exceeds --max-output {}", bytes_with_exact(max_output as u64)),
                (false, Some(mem)) => format!("{d} exceeds --max-memory {}", bytes_with_exact(mem as u64)),
                (true, Some(mem)) => format!(
                    "{d} exceeds --max-output {} or --max-memory {}",
                    bytes_with_exact(max_output as u64),
                    bytes_with_exact(mem as u64)
                ),
            },
        },
        ndelta::Error::UnsupportedVersion => format!("{d} is not a valid ndelta file, or requires a newer version of ndelta"),
        ndelta::Error::Mismatch => format!("{d} failed integrity check (wrong base or corrupt delta)"),
        ndelta::Error::MissingFeature(f) => {
            let switch = switch_for(f);
            format!("{d} requires the '{f}' feature, which is not enabled in this build (rebuild with '{f}', or re-encode with {switch})")
        }
        other => format!("{d}: {other}"),
    }
}

/// A library error from rebuilding the earlier versions of a history, in words.
#[cold]
#[inline(never)]
pub(crate) fn history_error(e: &ndelta::Error) -> String {
    match e {
        ndelta::Error::NeedsEarlier(n) => format!("an earlier delta requires {n} versions before it"),
        e => format!("{e} (pass earlier versions oldest first, each delta after the versions it was built from)"),
    }
}

/// The library error inside an I/O error from a streaming decode or encode, if there is one.
pub(crate) fn library_error(e: &io::Error) -> Option<&ndelta::Error> {
    e.get_ref().and_then(|inner| inner.downcast_ref::<ndelta::Error>())
}

/// Where a binary output goes: stdout (refused when it is a terminal, unless asked for by
/// `-o -`), or a file. A file is written to a temporary file in its folder and renamed over it
/// only once complete ([`Output::finish`], after the inputs are unmapped: Windows refuses to
/// rename over a mapped file); a name that was free when the run began is taken only if it still
/// is (a file made there meanwhile is left as it was and the run fails), unless `-f`; on any
/// failure, and on SIGINT, SIGTERM or SIGHUP, the temporary file is removed and the target is
/// left as it was (interrupt-safe; nothing is synced to disk, so a power loss may still lose
/// either). See [`prepare`] for targets written in place.
pub(crate) struct Output {
    sink: Sink,
    /// The name the summary uses.
    pub(crate) name: String,
    /// Stdout's reader went away (a write met a broken pipe).
    closed: bool,
    /// A write failed (as opposed to a read of an input).
    write_failed: bool,
    /// The last write was interrupted (`ErrorKind::Interrupted`), which the writer may try again:
    /// a failure only if no write succeeds after it.
    interrupted: bool,
    /// Where the bytes written are counted (progress).
    counted: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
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
    /// Whether the target may be replaced: one that existed (and was to be replaced: `-f`, a yes
    /// at the terminal), or any with `-f`. Else it is put in place only where its name is still
    /// free (council round 5: Sol M2: another run's or program's file made meanwhile was replaced).
    replace: bool,
}

impl Temp {
    /// Renames the temporary file over its target (or to it, where it may not replace one);
    /// removes it if that fails.
    pub(crate) fn commit(&mut self) -> io::Result<()> {
        let done = if self.replace {
            fs::rename(&self.path, &self.target).map(|()| None)
        } else {
            crate::sys::rename_new(&self.path, &self.target).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::new(e.kind(), "file was created while running; left untouched (pass -f to overwrite)")
                } else {
                    e
                }
            })
        };
        self.settle(done)
    }

    /// After the target is put in place (`Some` error: by a hard link, the temporary name not
    /// removed) or not.
    fn settle(&mut self, done: io::Result<Option<io::Error>>) -> io::Result<()> {
        match done {
            // The output is written; its temporary name stays recorded, removed again when this
            // is dropped or by a signal, and is told (council round 6: Sol L4: it was left
            // silently).
            Ok(Some(e)) => {
                note(&format!("wrote {}, but could not remove temp file {}: {}", quoted(&self.target), quoted(&self.path), why(&e)));
                Ok(())
            }
            done => {
                self.discard(done.is_err());
                done.map(drop)
            }
        }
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

/// Why [`prepare`] refused an output path.
pub(crate) enum PrepareError {
    /// User declined the interactive overwrite prompt.
    Declined(String),
    /// Existing target refused non-interactively without `-f`.
    Exists(String),
    /// Real I/O or path error.
    CannotWrite(String),
}

impl PrepareError {
    pub(crate) fn into_reason(self) -> String {
        match self {
            Self::Declined(s) | Self::Exists(s) | Self::CannotWrite(s) => s,
        }
    }
}

/// Whether an existing output file is replaced.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Replace {
    /// Yes (`-f`).
    Yes,
    /// After a yes at the terminal.
    Ask,
    /// No: refused (no one at a terminal to ask).
    No,
}

impl Replace {
    /// `-f`, else ask where a person can answer: stdin and stderr terminals, no input read from
    /// stdin.
    pub(crate) fn of(force: bool, inputs: &[&Path]) -> Self {
        if force {
            Self::Yes
        } else if io::stdin().is_terminal() && io::stderr().is_terminal() && !inputs.iter().any(|p| p.as_os_str() == "-") {
            Self::Ask
        } else {
            Self::No
        }
    }
}

/// Asks on the terminal whether to replace `path`: a yes (`y`, `yes`) replaces it.
#[cold]
#[inline(never)]
fn confirm(path: &Path) -> bool {
    let st = crate::style::err();
    let mut stderr = io::stderr();
    let _ = write!(stderr, "{} already exists. Overwrite? [y/N] ", st.bold(&quoted(path)));
    let _ = stderr.flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Prepares to write the file `path`, before any work, so that a path that cannot be written
/// fails at once: its links followed (the file a link names is written, the link kept, as
/// before; a dangling link's target is created), a read-only file refused. `inputs`: the files
/// read, which may not be written in place; `-` among them is stdin where `dash_is_stdin` (the
/// command line), else a file of that name (a `--list` item) (council round 7: Sol L2: a list's
/// file named `-` was taken for stdin, and the command line's `-` for a file of that name). The
/// error is why it cannot be written.
#[inline(never)]
pub(crate) fn prepare(path: &Path, inputs: &[&Path], dash_is_stdin: bool, replace: Replace) -> Result<Prepared, PrepareError> {
    let force = replace == Replace::Yes;
    let fail = |why: &str| PrepareError::CannotWrite(why.to_owned());
    let text = path.as_os_str();
    if text.is_empty() {
        return Err(fail("empty path"));
    }
    if path.file_name().is_none() || text.to_string_lossy().ends_with(std::path::is_separator) {
        return Err(fail("path names a directory, not a file"));
    }
    let target = follow_links(path);
    let mut existing = fs::metadata(&target).ok();
    if existing.as_ref().is_some_and(|m| !m.is_dir() && !m.is_file()) {
        match open_special(&target) {
            Ok(Ok(file)) => return Ok(Prepared::Direct(file)),
            // A regular file put there since: taken as one, below.
            Ok(Err(m)) => existing = Some(m),
            Err(e) => return Err(fail(&why(&e))),
        }
    }
    if let Some(m) = &existing {
        if m.is_dir() {
            return Err(fail("is a directory"));
        }
        // Writable? (A read-only file was refused by the open that truncated it.)
        if let Err(e) = fs::OpenOptions::new().write(true).open(&target) {
            return Err(if m.permissions().readonly() {
                fail("file is read-only (make it writable, or choose another path)")
            } else {
                fail(&why(&e))
            });
        }
        // An existing file is replaced only where asked to (-f) or allowed at the terminal.
        match replace {
            Replace::Yes => {}
            Replace::Ask if confirm(path) => {}
            Replace::Ask => return Err(PrepareError::Declined(format!("kept existing {}; nothing written", quoted(path)))),
            Replace::No => return Err(PrepareError::Exists("already exists (pass -f to overwrite)".to_owned())),
        }
    }
    // The target's folder ("" for the current one: the temporary file's name has no "./").
    let dir = target.parent().unwrap_or(Path::new(""));
    match temp_in(dir) {
        Ok((file, temp, slot)) => {
            if let Some(m) = &existing {
                // The replaced file's permissions (a decoded executable stays executable).
                let _ = fs::set_permissions(&temp, m.permissions());
            }
            Ok(Prepared::Temp(file, Temp { path: temp, target, slot, live: true, replace: force || existing.is_some() }))
        }
        // A writable file in a folder that takes no new file: written in place, as before,
        // unless it is one of the inputs (it would be destroyed while it is read).
        Err(e) if existing.is_some() && e.kind() == io::ErrorKind::PermissionDenied => {
            if inputs.iter().any(|input| if dash_is_stdin && input.as_os_str() == "-" { stdin_is(&target) } else { same_file(input, &target) }) {
                return Err(fail("output is also an input, and its directory does not allow a temporary file (choose another path)"));
            }
            fs::OpenOptions::new().write(true).truncate(true).open(&target).map(Prepared::Direct).map_err(|e| fail(&why(&e)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(fail("parent directory does not exist")),
        Err(e) => Err(fail(&why(&e))),
    }
}

/// Opens the file at `target`, not a regular one when its metadata was read (a pipe, a device),
/// to write in place: not truncated or created, and checked by the handle (`fstat`; on Windows
/// the handle's information) to be no regular file still. A regular file put at the path since
/// is closed untouched: its metadata instead (council round 12, Sol L3: it was opened with
/// truncation, so emptied without `-f`).
fn open_special(target: &Path) -> io::Result<Result<fs::File, fs::Metadata>> {
    let file = fs::OpenOptions::new().write(true).open(target)?;
    match file.metadata() {
        Ok(m) if m.is_file() => Ok(Err(m)),
        _ => Ok(Ok(file)),
    }
}

/// `path` with its symbolic links followed, also a dangling one (its target is then created,
/// as writing through the link did). A link whose text names nothing while the system follows
/// it to a file that is not a regular one (procfs's link to a pipe or socket, `pipe:[N]`:
/// `-o /dev/stdout`, `/dev/fd/N`) is kept: written through, as the system follows it (council
/// round 13, Opus L3: the text, followed by hand, named nothing, and a temporary file was refused
/// in `/proc/self/fd`).
pub(crate) fn follow_links(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                let Ok(to) = fs::read_link(&p) else { break };
                let next = if to.is_absolute() { to } else { p.parent().unwrap_or(Path::new("")).join(to) };
                if fs::symlink_metadata(&next).is_err() && fs::metadata(&p).is_ok_and(|m| !m.is_file() && !m.is_dir()) {
                    break;
                }
                p = next;
            }
            _ => break,
        }
    }
    p
}

/// Whether `a` and `b` are the same file (device and inode on Unix; on Windows volume serial and
/// file index, or the same canonical path; elsewhere the same canonical path). Two hard links to
/// one file are the same file (council round 5: Sol M3: on Windows the canonical paths alone took
/// them for two, and an input was truncated through the other link).
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((fs::metadata(a), fs::metadata(b)), (Ok(x), Ok(y)) if x.dev() == y.dev() && x.ino() == y.ino())
    }
    #[cfg(windows)]
    {
        matches!((crate::sys::file_id(a), crate::sys::file_id(b)), (Some(x), Some(y)) if x == y)
            || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    }
    #[cfg(not(any(unix, windows)))]
    {
        matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    }
}

/// Whether stdin is the file `target` (device and inode on Unix, volume serial and file index on
/// Windows): an input given as `-` on the command line is read from there, also a file redirected
/// to it (council round 6: Sol M1: such an input was written in place before it was read).
fn stdin_is(target: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        use std::os::unix::fs::MetadataExt;
        let stdin = io::stdin().as_fd().try_clone_to_owned().map(fs::File::from);
        matches!((stdin.and_then(|file| file.metadata()), fs::metadata(target)), (Ok(x), Ok(y)) if x.dev() == y.dev() && x.ino() == y.ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        let stdin = io::stdin().as_handle().try_clone_to_owned().map(fs::File::from);
        matches!((stdin.ok().as_ref().and_then(crate::sys::open_file_id), crate::sys::file_id(target)), (Some(x), Some(y)) if x == y)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = target;
        false
    }
}

/// A new file in `dir` (where a rename puts it in place): `.ndelta-PID-R.tmp`, short whatever
/// the target's name (a name near the file system's limit still has room), `R` 64 bits no other
/// program can guess, as `mkstemp`'s are: a count plus 64 bits the system's random source gave
/// once a thread ([`SEED`]), hashed (std's `DefaultHasher`). A file or link at a name chosen
/// beforehand, the output's own or another's, is then never a name taken, and no name needs
/// checking (council round 8: Sol M1: names numbered from 0 were guessed by a link that made two
/// items of a `--list` swap their outputs; Sol M2: their check against every output of a list
/// was quadratic). Reserves a slot and installs the signal handlers before creating the file,
/// then marks the slot live only after `create_new` succeeds so a pre-existing file is never
/// unlinked; fails cleanly if teardown has already started. After 1,000 names in use, the last
/// one's error.
fn temp_in(dir: &Path) -> io::Result<(fs::File, PathBuf, Option<usize>)> {
    use std::hash::BuildHasher;
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let mut seed = SEED.get();
    if seed == 0 {
        let mut bytes = [0; 8];
        let read = cfg!(unix) && fs::File::open("/dev/urandom").and_then(|mut f| io::Read::read_exact(&mut f, &mut bytes)).is_ok();
        seed = if read { u64::from_ne_bytes(bytes) } else { std::hash::RandomState::new().hash_one(0u8) };
        SEED.set(seed);
    }
    let mut tried = 0u32;
    loop {
        let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u64;
        let bits = std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default().hash_one(seed.wrapping_add(count));
        #[cfg(test)]
        let bits = FIXED_BITS.get().unwrap_or(bits);
        // The name made in a buffer (with `format!` each published file cost ~1,100 instructions more).
        let mut name = [0u8; 39];
        name[..8].copy_from_slice(b".ndelta-");
        let pid = std::process::id();
        let end = 9 + pid.checked_ilog10().unwrap_or(0) as usize;
        let mut rest = pid;
        for digit in name[8..end].iter_mut().rev() {
            #[allow(clippy::cast_possible_truncation)] // a digit
            let low = (rest % 10) as u8;
            *digit = b'0' + low;
            rest /= 10;
        }
        name[end] = b'-';
        for (pair, byte) in name[end + 1..end + 17].as_chunks_mut::<2>().0.iter_mut().zip(bits.to_be_bytes()) {
            *pair = [b"0123456789abcdef"[usize::from(byte >> 4)], b"0123456789abcdef"[usize::from(byte & 15)]];
        }
        name[end + 17..end + 21].copy_from_slice(b".tmp");
        let temp = dir.join(std::str::from_utf8(&name[..end + 21]).unwrap_or_default());
        let slot = crate::sys::temps::reserve(&temp)?;
        match fs::OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => {
                if let Err(e) = crate::sys::temps::activate(slot) {
                    drop(file);
                    let _ = fs::remove_file(&temp);
                    return Err(e);
                }
                return Ok((file, temp, slot));
            }
            Err(e) => {
                crate::sys::temps::cancel(slot);
                tried += 1;
                if e.kind() != io::ErrorKind::AlreadyExists || tried > 1000 {
                    return Err(e);
                }
            }
        }
    }
}

thread_local! {
    /// The temporary names' 64 random bits, read once a thread (0: not yet) from `/dev/urandom`
    /// by the file calls every run that writes a file makes, else (Windows; a system without it)
    /// from std's `RandomState`, whose own calls are not in the text order: they cost each run
    /// 128 KB more memory.
    static SEED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The random bits of every temporary name this thread makes, where a test sets them.
    #[cfg(test)]
    static FIXED_BITS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

impl Output {
    /// The output `out` of `command`, which reads `inputs` (see [`prepare`]).
    pub(crate) fn open(out: &Out, command: Command, inputs: &[&Path], force: bool) -> Result<Self, Failure> {
        let path = match out {
            Out::Default if io::stdout().is_terminal() => return Err(terminal(command)),
            Out::Default | Out::Stdout => {
                return Ok(Self { sink: Sink::Stdout(io::BufWriter::new(io::stdout().lock())), name: "stdout".to_owned(), closed: false, write_failed: false, interrupted: false, counted: None });
            }
            Out::File(path) => path,
        };
        let sink = match prepare(path, inputs, true, Replace::of(force, inputs)).map_err(|e| match e {
            PrepareError::Declined(msg) => Failure::Declined(msg),
            PrepareError::Exists(why) => Failure::Failed(format!("{} {why}", quoted(path))),
            PrepareError::CannotWrite(why) => Failure::Failed(format!("cannot write {}: {why}", quoted(path))),
        })? {
            Prepared::Temp(file, temp) => Sink::Temp { file: Some(io::BufWriter::new(file)), temp },
            Prepared::Direct(file) => Sink::Direct(io::BufWriter::new(file)),
        };
        Ok(Self { sink, name: path.display().to_string(), closed: false, write_failed: false, interrupted: false, counted: None })
    }

    /// Counts the bytes written into `counter` (for progress).
    pub(crate) fn count_into(&mut self, counter: std::sync::Arc<std::sync::atomic::AtomicU64>) {
        self.counted = Some(counter);
    }

    /// How the output is written, in words (for `-vv`).
    pub(crate) fn how(&self) -> String {
        match &self.sink {
            Sink::Stdout(_) => "stdout".to_owned(),
            Sink::Direct(_) => format!("{} in place", quoted(Path::new(&self.name))),
            Sink::Temp { temp, .. } => format!("{} via temp {} (atomic rename on completion)", quoted(Path::new(&self.name)), quoted(&temp.path)),
        }
    }

    /// What a decode that failed its check at the end (after writing everything) left here.
    pub(crate) fn after_mismatch(&self) -> String {
        match &self.sink {
            Sink::Temp { .. } => "no output file was written".to_owned(),
            Sink::Stdout(_) => "bytes already written to stdout are invalid; discard them".to_owned(),
            Sink::Direct(_) => format!("bytes already written to {} are invalid; discard them", quoted(Path::new(&self.name))),
        }
    }

    /// Whether this output's reader went away: the run then ends quietly with success.
    pub(crate) const fn closed(&self) -> bool {
        self.closed
    }

    /// Whether a write to this output failed: an error from the library is then the output's. An
    /// interrupted write tried again with success is no failure (council round 4: Sol L2: a later
    /// error reading the delta was put down to the output).
    pub(crate) const fn write_failed(&self) -> bool {
        self.write_failed || self.interrupted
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
    let what = if command == Command::Encode { "a delta" } else { "binary output" };
    Failure::Usage(format!("refusing to write {what} to a terminal; pass -o PATH or redirect stdout (use -o - to force)"), Some(command), false)
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let r = match &mut self.sink {
            Sink::Stdout(w) => w.write(buf),
            Sink::Direct(w) => w.write(buf),
            Sink::Temp { file, .. } => file.as_mut().map_or(Ok(0), |w| w.write(buf)),
        };
        if let (Ok(n), Some(c)) = (&r, &self.counted) {
            c.fetch_add(*n as u64, std::sync::atomic::Ordering::Relaxed);
        }
        self.note(r)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let r = match &mut self.sink {
            Sink::Stdout(w) => w.write_all(buf),
            Sink::Direct(w) => w.write_all(buf),
            Sink::Temp { file, .. } => file.as_mut().map_or(Ok(()), |w| w.write_all(buf)),
        };
        if let (Ok(()), Some(c)) = (&r, &self.counted) {
            c.fetch_add(buf.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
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
        match &r {
            Ok(_) => self.interrupted = false,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => self.interrupted = true,
            Err(e) => {
                self.write_failed = true;
                if e.kind() == io::ErrorKind::BrokenPipe && matches!(self.sink, Sink::Stdout(_)) {
                    self.closed = true;
                }
            }
        }
        r
    }
}

/// Fast read-only pre-check for `--list` items when `!force`: rejects an existing regular file
/// (or directory) before spending CPU encoding or decoding, without creating temp files or
/// truncating in-place targets.
pub(crate) fn check_output_creatable(path: &Path, force: bool) -> Result<(), String> {
    let text = path.as_os_str();
    if text.is_empty() {
        return Err("empty path".to_owned());
    }
    if path.file_name().is_none() || text.to_string_lossy().ends_with(std::path::is_separator) {
        return Err("path names a directory, not a file".to_owned());
    }
    let target = follow_links(path);
    if let Ok(m) = fs::metadata(&target) {
        if m.is_dir() {
            return Err("is a directory".to_owned());
        }
        if !force && m.is_file() {
            return Err("already exists (pass -f to overwrite)".to_owned());
        }
    }
    Ok(())
}

/// Formats an input read error cleanly for `--list` items (recognizing directories on Windows).
#[cold]
#[inline(never)]
pub(crate) fn read_err(path: &Path, e: &io::Error) -> String {
    if is_dir(path) {
        format!("{}: is a directory", path.display())
    } else {
        format!("{}: {}", path.display(), why(e))
    }
}

/// Writes `data` to the file `path` whole, then puts it in place (the `--list` items; `inputs`
/// as for [`prepare`]). Refuses existing outputs unless `force` is true (never prompts in batch
/// mode). Drops the temp file handle before `Temp` on any write error so Windows can unlink it.
pub(crate) fn write_whole(path: &Path, data: &[u8], inputs: &[&Path], force: bool) -> Result<(), String> {
    let fail = |e: &io::Error| why(e);
    let replace = if force { Replace::Yes } else { Replace::No };
    match prepare(path, inputs, false, replace).map_err(PrepareError::into_reason)? {
        Prepared::Direct(mut file) => file.write_all(data).map_err(|e| fail(&e)),
        Prepared::Temp(mut file, mut temp) => {
            let res = file.write_all(data);
            drop(file);
            res.map_err(|e| fail(&e))?;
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

/// A message on stderr: on a terminal `label` (styled) and the message wrapped at words to its
/// width; elsewhere one line, `ndelta: message`, as scripts and logs grep it.
fn message(label: &str, paint: fn(crate::style::Style, &str) -> String, text: &str) {
    if io::stderr().is_terminal() {
        let st = crate::style::err();
        let width = label.len() + 1;
        let styled = bold_suggestion(st, text);
        let text = crate::style::wrap(&styled, width, width, crate::style::columns().saturating_sub(1));
        say(&format!("{} {text}", paint(st, label)));
    } else {
        say(&format!("ndelta: {text}"));
    }
}

/// A neutral status message on stderr (e.g. declined overwrite prompt): plain on a terminal,
/// `ndelta: message` elsewhere.
#[cold]
#[inline(never)]
pub(crate) fn declined(text: &str) {
    if io::stderr().is_terminal() {
        let wrapped = crate::style::wrap(text, 0, 0, crate::style::columns().saturating_sub(1));
        say(&wrapped);
    } else {
        say(&format!("ndelta: {text}"));
    }
}

/// "(did you mean X?)" with X in bold.
fn bold_suggestion(st: crate::style::Style, text: &str) -> String {
    let Some(at) = text.find("(did you mean ") else { return text.to_owned() };
    let from = at + "(did you mean ".len();
    let Some(len) = text[from..].find("?)") else { return text.to_owned() };
    format!("{}{}{}", &text[..from], st.bold(&text[from..from + len]), &text[from + len..])
}

/// An error.
#[cold]
#[inline(never)]
pub(crate) fn error(text: &str) {
    message("error:", crate::style::Style::error, text);
}

/// A note (an option without effect, a setting ignored).
#[cold]
#[inline(never)]
pub(crate) fn note(text: &str) {
    message("note:", crate::style::Style::note, text);
}

/// Where help is, after a usage error (dim on a terminal).
#[cold]
#[inline(never)]
pub(crate) fn try_help(command: Option<Command>, all: bool) {
    let text = match command {
        Some(Command::Encode) if all => "Try 'ndelta encode --help-all'.".to_owned(),
        Some(c) => format!("Try 'ndelta {} --help'.", c.name()),
        None => "Try 'ndelta --help'.".to_owned(),
    };
    say(&crate::style::err().dim(&text));
}

/// Debug lines on (`-vv`, `NDELTA_LOG=debug`), and when the run started.
static DEBUG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Starts the clock debug lines show; turns them on where `on`.
pub(crate) fn debug_from(on: bool) {
    START.get_or_init(std::time::Instant::now);
    DEBUG.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether debug lines are on.
pub(crate) fn debugging() -> bool {
    DEBUG.load(std::sync::atomic::Ordering::Relaxed)
}

/// A debug line: what the tool does and why, with the time since it started.
pub(crate) fn debug(text: impl FnOnce() -> String) {
    if debugging() {
        let st = crate::style::err();
        let t = START.get().map_or(0.0, |s| s.elapsed().as_secs_f64());
        let label = format!("debug {t:7.3} s:");
        let text = text();
        // Wrapped at words on a terminal, one line elsewhere.
        let text = if io::stderr().is_terminal() { crate::style::wrap(&text, label.len() + 1, label.len() + 1, crate::style::columns().saturating_sub(1)) } else { text };
        say(&format!("{} {text}", st.dim(&label)));
    }
}

/// The summary line: "wrote NAME: MIDDLE TAIL" (wrote green, the name bold, the tail dim),
/// wrapped at words on a terminal while keeping `<number> <unit>` pairs intact.
pub(crate) fn wrote(verb: &str, name: &str, middle: &str, tail: &str) {
    let st = crate::style::err();
    let sep = if middle.is_empty() { " " } else { ": " };
    let line = format!("{} {}{sep}{middle}{}", st.done(verb), st.bold(name), st.dim(tail));
    if io::stderr().is_terminal() && crate::style::width_of(&line) >= crate::style::columns() {
        say(&crate::style::wrap(&line, 0, 2, crate::style::columns().saturating_sub(1)));
        return;
    }
    say(&line.replace('\u{00a0}', " "));
}

/// `n` as an IEC byte size with a non-breaking space between number and unit (rendered as a
/// normal ASCII space, never split across wrapped lines).
pub(crate) fn human_bytes_atomic(n: u64) -> String {
    human_bytes(n).replace(' ', "\u{00a0}")
}

/// [`elapsed`] with a non-breaking space between number and unit.
pub(crate) fn elapsed_atomic(d: Duration) -> String {
    elapsed(d).replace(' ', "\u{00a0}")
}

/// A size for reports (`info`, errors): IEC size with exact byte count when >= 1 KiB.
pub(crate) fn bytes_with_exact(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else {
        format!("{} ({} bytes)", human_bytes(n), thousands(n))
    }
}

/// `n` as an IEC byte size (`512 B`, `13.3 KiB`, `2.0 MiB`, `1.25 GiB`, `1.50 TiB`), matching the
/// CLI's binary K/M/G/T size suffixes.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn human_bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    if n < 1024 {
        format!("{n} B")
    } else if n < 1 << 20 {
        format!("{:.1} KiB", n as f64 / KIB)
    } else if n < 1 << 30 {
        format!("{:.1} MiB", n as f64 / MIB)
    } else if n < 1 << 40 {
        format!("{:.2} GiB", n as f64 / GIB)
    } else {
        format!("{:.2} TiB", n as f64 / TIB)
    }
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
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(13_572), "13.3 KiB");
        assert_eq!(human_bytes(2 << 20), "2.0 MiB");
        assert_eq!(human_bytes(3 << 30), "3.00 GiB");
        assert_eq!(human_bytes(2 << 40), "2.00 TiB");
        assert_eq!(bytes_with_exact(512), "512 B");
        assert_eq!(bytes_with_exact(13_572), "13.3 KiB (13,572 bytes)");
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

/// A regular file found by the handle where a special file was is left as it was, not emptied
/// (council round 12, Sol L3: a regular file swapped in after the metadata check was opened with
/// truncation); a special file is opened.
#[cfg(test)]
mod special_file_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn regular_files_are_left_as_they_were() {
        let dir = std::env::temp_dir().join(format!("ndelta-special-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("out");
        fs::write(&file, b"kept").unwrap();
        assert!(matches!(open_special(&file), Ok(Err(m)) if m.is_file() && m.len() == 4));
        assert_eq!(fs::read(&file).unwrap(), b"kept");
        // Nothing is created.
        assert!(open_special(&dir.join("none")).is_err());
        assert!(!dir.join("none").exists());
        #[cfg(unix)]
        assert!(matches!(open_special(Path::new("/dev/null")), Ok(Ok(_))));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A pipe named by its descriptor (`-o /dev/stdout`, `/dev/fd/N`, a process substitution) is
    /// written directly: procfs's link to it reads `pipe:[N]`, not a path, and following that
    /// text by hand found nothing there, so a temporary file was refused in `/proc/self/fd`
    /// ("permission denied"; council round 13, Opus L3).
    #[cfg(target_os = "linux")]
    #[test]
    fn pipes_named_by_their_descriptor_are_written() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        let (mut reader, writer) = io::pipe().unwrap();
        let fd = writer.as_raw_fd();
        for path in [format!("/proc/self/fd/{fd}"), format!("/dev/fd/{fd}")] {
            let Ok(Prepared::Direct(mut file)) = prepare(Path::new(&path), &[], true, Replace::No) else {
                panic!("{path}: not written directly");
            };
            file.write_all(b"piped").unwrap();
            drop(file);
            let mut got = [0u8; 5];
            reader.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"piped", "{path}");
        }
    }
}

/// Hard links are one file (council round 5: Sol M3; the Unix check compared device and inode
/// already).
#[cfg(all(test, any(unix, windows)))]
mod same_file_tests {
    #![allow(clippy::unwrap_used)]

    #[test]
    fn hard_links_are_one_file() {
        let dir = std::env::temp_dir().join(format!("ndelta-same-file-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
        std::fs::write(&a, b"one file").unwrap();
        // A file system without hard links (FAT, exFAT) has no second name to compare (council
        // round 7: Sol L3).
        if let Err(e) = std::fs::hard_link(&a, &b) {
            eprintln!("skipped: no hard link in {} ({e})", dir.display());
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        std::fs::write(&c, b"one file").unwrap();
        assert!(super::same_file(&a, &b));
        assert!(super::same_file(&b, &a));
        assert!(super::same_file(&a, &a));
        assert!(!super::same_file(&a, &c));
        assert!(!super::same_file(&a, &dir.join("none")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod interrupted_tests {
    use super::*;

    /// A write the system interrupts and the writer tries again with success is no failed write:
    /// a later error reading DELTA is DELTA's, not the output's (council round 4: Sol L2). An
    /// interrupted write not tried again, or any other error, is the output's.
    #[test]
    fn an_interrupted_write_tried_again_is_no_failure() {
        // Not beside the slots' tests, which refuse new temporary files while exiting (council
        // round 8: Sol L1, Neon L1).
        #[cfg(unix)]
        let _guard = crate::sys::temps::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = std::env::temp_dir().join(format!("ndelta-interrupted-write-{}", std::process::id()));
        let Ok(mut out) = Output::open(&Out::File(path.clone()), Command::Decode, &[], true) else { panic!("a scratch output") };
        let interrupted = || io::Result::<usize>::Err(io::ErrorKind::Interrupted.into());
        assert!(out.note(interrupted()).is_err());
        assert!(out.write_failed(), "interrupted, not tried again");
        assert_eq!(out.write(b"tried again").ok(), Some(11));
        assert!(!out.write_failed(), "interrupted, then written");
        assert!(out.note(io::Result::<usize>::Err(io::ErrorKind::PermissionDenied.into())).is_err());
        assert!(out.note(Ok(0)).is_ok());
        assert!(out.write_failed(), "a failed write stays failed");
        drop(out);
        let _ = fs::remove_file(&path);
    }
}

/// A temporary name left after its output was put in place by a hard link (its removal refused)
/// stays recorded, and is removed again when the output is dropped (council round 6: Sol L4). The
/// output is a copy here: the file system may make no hard links (council round 7: Sol L3).
#[cfg(test)]
mod left_name_tests {
    #![allow(clippy::unwrap_used)]
    use std::fs;

    #[test]
    fn a_name_left_is_removed_again() {
        // Not beside the slots' tests, whose `remove_all` unlinks every live temporary file.
        #[cfg(unix)]
        let _guard = crate::sys::temps::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!("ndelta-left-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("out");
        let (file, path, slot) = super::temp_in(&dir).unwrap();
        drop(file);
        fs::write(&path, b"new").unwrap();
        fs::copy(&path, &target).unwrap();
        let mut temp = super::Temp { path: path.clone(), target: target.clone(), slot, live: true, replace: false };
        temp.settle(Ok(Some(std::io::ErrorKind::PermissionDenied.into()))).unwrap();
        assert!(temp.live);
        assert!(path.exists());
        drop(temp);
        assert!(!path.exists());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// Where every temporary name a run may take is in use, the run fails with the last one's error,
/// and the file in the way is left (council round 7: Sol L1, Neon L1: the run panicked). The
/// random bits fixed: every name is the one taken.
#[cfg(test)]
mod used_up_tests {
    #![allow(clippy::unwrap_used)]
    use std::fs;

    #[test]
    fn temporary_names_used_up_are_an_error() {
        // Not beside the slots' tests, which refuse new temporary files while exiting.
        #[cfg(unix)]
        let _guard = crate::sys::temps::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!("ndelta-used-up-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let taken = dir.join(format!(".ndelta-{}-{:016x}.tmp", std::process::id(), 7));
        fs::write(&taken, b"taken").unwrap();
        super::FIXED_BITS.set(Some(7));
        let made = super::temp_in(&dir).map(drop);
        super::FIXED_BITS.set(None);
        assert_eq!(made.unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&taken).unwrap(), b"taken");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
