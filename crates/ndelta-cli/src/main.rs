//! Command-line front end: `ndelta encode|decode|info`.

#![allow(clippy::print_stdout, clippy::print_stderr)]

mod cli;
mod list;
mod out;
mod progress;
mod style;
mod sys;

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use cli::{Args, Command, Parsed};
use out::{Failure, Output, cannot_read, debug, decode_error, library_error, quoted, thousands};
use progress::{Progress, Unit};
use sys::Input;

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(panic_line));
    out::debug_from(false);
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let json = cli::wants_json(&args);
    let color = cli::take_color(&mut args);
    // --color, else NDELTA_COLOR (a value not understood is noted and ignored); never in JSON.
    let env = std::env::var("NDELTA_COLOR").ok().filter(|v| !v.is_empty());
    let from_env = env.as_deref().and_then(style::When::parse);
    let when = match &color {
        Ok(Some(w)) => Some(*w),
        _ => from_env,
    };
    style::decide(if json { Some(style::When::Never) } else { when });
    if let (Some(v), None) = (&env, from_env) {
        out::note(&format!("NDELTA_COLOR={v} is not always, never or auto: ignored"));
    }
    match color.map_err(Failure::from).and_then(|_| run(args)) {
        Ok(code) => code,
        Err(Failure::Closed) => ExitCode::SUCCESS,
        Err(Failure::Usage(message, command, all)) => {
            if json {
                let _ = print_stdout(&format!("{{\"error\":{},\"usage\":true}}\n", out::json_string(&message)));
            } else {
                out::error(&message);
                out::try_help(command, all);
            }
            ExitCode::from(2)
        }
        Err(Failure::Declined(message)) => {
            if json {
                let _ = print_stdout(&format!("{{\"error\":{}}}\n", out::json_string(&message)));
            } else {
                out::declined(&message);
            }
            ExitCode::FAILURE
        }
        Err(Failure::Failed(message)) => {
            if json {
                let _ = print_stdout(&format!("{{\"error\":{}}}\n", out::json_string(&message)));
            } else {
                out::error(&message);
            }
            ExitCode::FAILURE
        }
    }
}

/// A panic is a bug: one line saying so, not a backtrace. Temporary outputs are removed here (as
/// the signal handlers do), and again by their `Drop` as the panic unwinds; the first suffices
/// under `panic = "abort"` too.
#[cold]
#[inline(never)]
fn panic_line(info: &std::panic::PanicHookInfo<'_>) {
    #[cfg(any(unix, windows))]
    sys::temps::remove_all();
    let payload = info.payload();
    let message = payload.downcast_ref::<&str>().copied().or_else(|| payload.downcast_ref::<String>().map(String::as_str)).unwrap_or("a panic");
    let at = info.location().map_or_else(String::new, |l| format!(" at {}:{}", l.file(), l.line()));
    out::error(&format!("internal error (a bug): {message}{at}; please report it with the command that caused it"));
}

fn run(args: Vec<OsString>) -> Result<ExitCode, Failure> {
    let a = match cli::parse(args)? {
        Parsed::Overview => {
            let _ = io::stderr().write_all(cli::overview(style::err()).as_bytes());
            return Ok(ExitCode::from(2));
        }
        Parsed::Help(command, all) => {
            let st = style::out();
            print_stdout(&command.map_or_else(|| cli::help(st), |c| cli::command_help(c, all, st)))?;
            return Ok(ExitCode::SUCCESS);
        }
        Parsed::Version => {
            let line = match option_env!("NDELTA_COMMIT") {
                Some(commit) => format!("ndelta {} ({commit})\n", env!("CARGO_PKG_VERSION")),
                None => format!("ndelta {}\n", env!("CARGO_PKG_VERSION")),
            };
            print_stdout(&line)?;
            return Ok(ExitCode::SUCCESS);
        }
        Parsed::Completions(shell) => {
            let script = cli::completions(&shell).ok_or_else(|| Failure::Usage(format!("completions for bash, zsh or fish, not '{shell}'"), None, false))?;
            print_stdout(&script)?;
            return Ok(ExitCode::SUCCESS);
        }
        Parsed::Manpage => {
            print_stdout(&cli::manpage())?;
            return Ok(ExitCode::SUCCESS);
        }
        Parsed::Run(a) => *a,
    };
    out::debug_from(a.verbose >= 2);
    if !a.quiet {
        for note in &a.notes {
            out::note(note);
        }
    }
    // A JSON summary goes to stdout: the output must then be a file.
    if a.json && a.command != Command::Info && a.list.is_none() && !matches!(a.out, cli::Out::File(_)) {
        return Err(Failure::Usage("--json prints a summary on stdout: write the output to a file with -o PATH".to_owned(), Some(a.command), false));
    }
    if a.list.is_some() && matches!(a.command, Command::Encode | Command::Decode) {
        return run_list(&a);
    }
    if a.command == Command::Info && !a.decode {
        if a.paths.len() > 2 || !a.deltas.is_empty() {
            return Err(Failure::Usage(
                "pass --decode when inspecting a history (or pass [BASE] DELTA for header-only info)".to_owned(),
                Some(Command::Info),
                false,
            ));
        }
        if !a.quiet {
            if a.threads_set {
                out::note("--threads has no effect on info without --decode");
            }
            if a.max_output != usize::MAX {
                out::note("--max-output has no effect on info without --decode");
            }
            if a.max_memory.is_some() {
                out::note("--max-memory has no effect on info without --decode");
            }
        }
    }
    if a.command == Command::Info && a.paths.len() == 1 && a.deltas.is_empty() {
        if a.decode {
            return Err(Failure::Usage(
                "info --decode needs BASE and DELTA (or a history: EARLIER... DELTA)".to_owned(),
                Some(Command::Info),
                false,
            ));
        }
        return info_delta_only(&a, &a.paths[0]).map(|()| ExitCode::SUCCESS);
    }
    if a.paths.len() > 2 || !a.deltas.is_empty() {
        return after_history(&a).map(|()| ExitCode::SUCCESS);
    }
    let [base, last] = &a.paths[..] else {
        let what = match a.command {
            Command::Encode => "BASE and NEW (or a history: EARLIER... NEW)",
            Command::Decode => "BASE and DELTA (or a history: EARLIER... DELTA)",
            Command::Info => "[BASE] DELTA (or --decode with a history: EARLIER... DELTA)",
        };
        let got = if a.paths.is_empty() { "none".to_owned() } else { a.paths.iter().map(|p| quoted(p)).collect::<Vec<_>>().join(" ") };
        return Err(Failure::Usage(format!("{} needs {what}; given: {got}", a.command.name()), Some(a.command), false));
    };
    if is_stdin(base) {
        return Err(Failure::Usage("BASE must be a file, not stdin".to_owned(), Some(a.command), false));
    }
    match a.command {
        Command::Encode => encode(&a, base, last),
        Command::Decode => decode(&a, base, last),
        Command::Info => info(&a, base, last),
    }
    .map(|()| ExitCode::SUCCESS)
}

/// Text on stdout (a closed stdout is a quiet end).
fn print_stdout(text: &str) -> Result<(), Failure> {
    let mut stdout = io::stdout().lock();
    match stdout.write_all(text.as_bytes()).and_then(|()| stdout.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(Failure::Closed),
        Err(e) => Err(Failure::Failed(format!("cannot write to stdout: {}", out::why(&e)))),
        Ok(()) => Ok(()),
    }
}

fn is_stdin(path: &Path) -> bool {
    path.as_os_str() == "-"
}

/// The input at `path` (in the role `role`), mapped or read.
fn input(role: &str, path: &Path) -> Result<Input, Failure> {
    let (file, len) = sys::open_input(path).map_err(|e| cannot_read(role, path, &e))?;
    let mut input = sys::input_from(&file, len).map_err(|e| cannot_read(role, path, &e))?;
    debug(|| format!("{role} {}: {} bytes, {}", quoted(path), thousands(input.bytes().len() as u64), input.how()));
    Ok(input)
}

/// Deltas above this size are not opened a second time for `-vv` or progress totals, nor read
/// into memory on 32-bit targets when `TooLarge` asks for the declared output size.
const INSPECT_READ_MAX: u64 = 64 << 20;

/// The delta file at `path`, mapped or read a second time to look at its headers (`-vv`, the
/// progress line's total, a too-large delta's size), if it is a regular file (a pipe cannot be
/// read twice). Mapped from `MAP_MIN` bytes on on 64-bit targets, so a large one is not read
/// into memory; on 32-bit targets files over `INSPECT_READ_MAX` are left unread.
fn delta_again(path: &Path) -> Option<Input> {
    let (file, len) = sys::open_input(path).ok()?;
    let len = len?;
    if !sys::CAN_MAP && len > INSPECT_READ_MAX {
        return None;
    }
    sys::input_from(&file, Some(len)).ok()
}

/// All of stdin (for `-` as NEW or DELTA).
fn read_stdin(role: &str) -> Result<Vec<u8>, Failure> {
    let mut data = Vec::new();
    io::stdin().lock().read_to_end(&mut data).map_err(|e| Failure::Failed(format!("cannot read {role} from stdin: {}", out::why(&e))))?;
    debug(|| format!("{role} from stdin: {} bytes, read", thousands(data.len() as u64)));
    Ok(data)
}

/// The settings in effect, for `-vv`.
fn settings(a: &Args) -> String {
    let threads = match a.threads {
        0 => format!("threads: default ({} cores)", std::thread::available_parallelism().map_or(1, std::num::NonZero::get)),
        n => format!("threads: {n}"),
    };
    if a.command != Command::Encode {
        let max = if a.max_output == usize::MAX { "no limit".to_owned() } else { format!("{} bytes", thousands(a.max_output as u64)) };
        let mem = a.max_memory.map_or_else(|| "no limit".to_owned(), |m| format!("{} bytes", thousands(m as u64)));
        return format!("{}, {threads}, max output {max}, max memory {mem}", a.command.name());
    }
    let mut parts = vec![format!("encode at level {}", a.level.unwrap_or(3)), threads];
    if !a.layers_off.is_empty() {
        let off: Vec<String> = a.layers_off.iter().map(|l| format!("{l:?}").to_lowercase()).collect();
        parts.push(format!("without {}", off.join(", ")));
    }
    for (on, what) in [(a.xz_high, "xz-high"), (a.zstd_high, "zstd-high"), (a.words, "words")] {
        if let Some(on) = on {
            parts.push(if on { what.to_owned() } else { format!("no {what}") });
        }
    }
    for (on, what) in [(a.zstd_after, "zstd-after"), (a.big_streams, "big streams"), (a.stream, "streamed")] {
        if on {
            parts.push(what.to_owned());
        }
    }
    if let Some(cap) = a.max_slowdown {
        parts.push(cap.value().map_or_else(|| "no slowdown cap".to_owned(), |p| format!("max slowdown {p}%")));
    }
    if !a.limits_given.is_empty() {
        parts.push(format!("limits {}", a.limits_given.join(", ")));
    }
    parts.join(", ")
}

/// What a delta is made of, outermost first, for `-vv`.
fn layers_of(base_len: usize, delta: &[u8]) -> String {
    ndelta::describe(base_len, delta).map_or_else(|e| format!("not described ({e})"), |(layers, ..)| layers.join(" > "))
}

/// The summary of an encode: human (on a terminal or with -v) or JSON.
fn encoded(a: &Args, name: &str, sizes: (u64, u64, u64), seconds: f64) -> Result<(), Failure> {
    let (base_len, new_len, size) = sizes;
    #[allow(clippy::cast_precision_loss)]
    let ratio = size as f64 / new_len.max(1) as f64;
    if a.json {
        return print_stdout(&format!(
            "{{\"output\":{},\"base_bytes\":{base_len},\"new_bytes\":{new_len},\"delta_bytes\":{size},\"ratio\":{ratio:.6},\"seconds\":{seconds:.6},\"level\":{}}}\n",
            out::json_string(name),
            a.level.unwrap_or(3)
        ));
    }
    if out::summary_wanted(a.quiet, a.verbose > 0) {
        let tail = format!(
            " ({} of {}) in\u{00a0}{}",
            out::percent(size, new_len),
            out::human_bytes_atomic(new_len),
            out::elapsed_atomic(std::time::Duration::from_secs_f64(seconds))
        );
        out::wrote("wrote", name, &out::human_bytes_atomic(size), &tail);
    }
    Ok(())
}

/// The summary of a decode: human (on a terminal or with -v) or JSON.
fn decoded(a: &Args, name: &str, sizes: (Option<u64>, Option<u64>, u64), from_stdin: bool, checked: bool, seconds: f64) -> Result<(), Failure> {
    let (base_len, delta_len, written) = sizes;
    if a.json {
        let base = base_len.map_or_else(|| "null".to_owned(), |b| b.to_string());
        let delta = delta_len.map_or_else(|| "null".to_owned(), |d| d.to_string());
        return print_stdout(&format!(
            "{{\"output\":{},\"base_bytes\":{base},\"delta_bytes\":{delta},\"new_bytes\":{written},\"seconds\":{seconds:.6}}}\n",
            out::json_string(name)
        ));
    }
    if out::summary_wanted(a.quiet, a.verbose > 0) {
        let from = delta_len.map_or_else(
            || if from_stdin { "stdin" } else { "pipe" }.to_owned(),
            |d| format!("{} delta", out::human_bytes_atomic(d)),
        );
        let check = if checked { ", check ok" } else { "" };
        let tail = format!(" from {from} in\u{00a0}{}{check}", out::elapsed_atomic(std::time::Duration::from_secs_f64(seconds)));
        out::wrote("wrote", name, &out::human_bytes_atomic(written), &tail);
    }
    Ok(())
}

fn encode(a: &Args, base_path: &Path, new_path: &Path) -> Result<(), Failure> {
    debug(|| settings(a));
    let options = a.options();
    let mut base_file = input("BASE", base_path)?;
    let base = base_file.bytes();
    let base_len = base.len() as u64;
    let new_input = if is_stdin(new_path) {
        if a.stream {
            return Err(Failure::Usage("--stream reads NEW from a file (it needs its length first), not from stdin".to_owned(), Some(Command::Encode), false));
        }
        None
    } else {
        let (file, len) = sys::open_input(new_path).map_err(|e| cannot_read("NEW", new_path, &e))?;
        if a.stream && len.is_none() {
            return Err(Failure::Usage(
                format!("--stream reads NEW from a regular file (it needs its length first), not from a pipe: {}", quoted(new_path)),
                Some(Command::Encode),
                false,
            ));
        }
        Some((file, len))
    };
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    sys::malloc::tune(base.len() as u64 + new_input.as_ref().and_then(|n| n.1).unwrap_or(0));
    let mut out = Output::open(&a.out, Command::Encode, &[base_path, new_path], a.force)?;
    debug(|| format!("output: {}", out.how()));
    // Research (knobs builds): a panic with the temporary output open and partly written, to check that
    // the panic hook removes it (under the dist profile's panic = "abort", nothing unwinds).
    #[cfg(ndelta_knobs)]
    if std::env::var_os("NDT_CLI_PANIC").is_some() {
        let _ = out.write_all(b"partial");
        let _ = out.flush();
        panic!("NDT_CLI_PANIC");
    }
    let progress_what = match (&new_input, is_stdin(new_path)) {
        (Some((_, Some(len))), false) => format!("encoding {} ({}) at level {}", new_path.display(), out::human_bytes(*len), a.level.unwrap_or(3)),
        (_, false) => format!("encoding {} at level {}", new_path.display(), a.level.unwrap_or(3)),
        (_, true) => format!("encoding stdin at level {}", a.level.unwrap_or(3)),
    };
    let mut progress = Progress::start(!a.quiet, progress_what, Arc::new(AtomicU64::new(0)), None, Unit::Bytes);
    let start = Instant::now();
    let (new_len, size) = match new_input {
        Some((file, Some(new_len))) if a.stream => {
            debug(|| format!("NEW {}: {} bytes, streamed", quoted(new_path), thousands(new_len)));
            if usize::try_from(new_len).is_err() {
                return Err(Failure::Failed(format!("NEW {} is too large for this system", quoted(new_path))));
            }
            // An error is the output's, NEW's where reading it failed or it ended early, else the
            // encoder's own.
            let mut new = Reading { inner: io::BufReader::new(file), failed: false };
            let size = ndelta::encode_stream(&*base, &mut new, new_len, Box::new(&mut out) as Box<dyn Write + '_>, options).map_err(|e| {
                if out.closed() || out.write_failed() {
                    out.failure(&e)
                } else if new.failed || e.kind() == io::ErrorKind::UnexpectedEof {
                    cannot_read("NEW", new_path, &e)
                } else {
                    Failure::Failed(format!("cannot encode NEW {}: {}", quoted(new_path), out::why(&e)))
                }
            })?;
            (new_len, size)
        }
        Some((file, len)) => {
            let mut new_file = sys::input_from(&file, len).map_err(|e| cannot_read("NEW", new_path, &e))?;
            let new_len = new_file.bytes().len() as u64;
            debug(|| format!("NEW {}: {} bytes, {}", quoted(new_path), thousands(new_len), new_file.how()));
            let delta = ndelta::encode_with_mut(base, new_file.bytes(), options);
            debug(|| format!("encoded in {}: {} bytes; {}", out::elapsed(start.elapsed()), thousands(delta.len() as u64), layers_of(base.len(), &delta)));
            out.write_all(&delta).map_err(|e| out.failure(&e))?;
            (new_len, delta.len() as u64)
        }
        None => {
            let mut new = read_stdin("NEW")?;
            let delta = ndelta::encode_with_mut(base, &mut new, options);
            debug(|| format!("encoded in {}: {} bytes; {}", out::elapsed(start.elapsed()), thousands(delta.len() as u64), layers_of(base.len(), &delta)));
            out.write_all(&delta).map_err(|e| out.failure(&e))?;
            (new.len() as u64, delta.len() as u64)
        }
    };
    drop(base_file);
    let name = out.name.clone();
    out.finish()?;
    progress.finish();
    debug(|| format!("written and in place after {}", out::elapsed(start.elapsed())));
    encoded(a, &name, (base_len, new_len, size), start.elapsed().as_secs_f64())
}

fn decode(a: &Args, base_path: &Path, delta_path: &Path) -> Result<(), Failure> {
    debug(|| settings(a));
    let options = a.decode_options();
    let mut base = input("BASE", base_path)?;
    let delta_file = if is_stdin(delta_path) {
        None
    } else {
        Some(fs::File::open(delta_path).map_err(|e| cannot_read("DELTA", delta_path, &e))?)
    };
    // A regular file's length (a pipe's is not known, and it is read once, as stdin).
    let delta_len = delta_file.as_ref().and_then(|f| f.metadata().ok()).filter(fs::Metadata::is_file).map(|m| m.len());
    if let Some(len) = delta_len {
        debug(|| {
            let base_len = base.bytes().len();
            let layers = (len <= INSPECT_READ_MAX)
                .then(|| delta_again(delta_path))
                .flatten()
                .map_or_else(|| "not read twice".to_owned(), |mut d| layers_of(base_len, d.bytes()));
            format!("DELTA {}: {} bytes, {}; {layers}", quoted(delta_path), thousands(len), if sys::CAN_MAP && len >= sys::MAP_MIN { "mapped" } else { "read" })
        });
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let total = base.bytes().len() as u64 + delta_len.unwrap_or(0);
        sys::malloc::tune(total);
        sys::malloc::output_pages(total);
    }
    let mut out = Output::open(&a.out, Command::Decode, &[base_path, delta_path], a.force)?;
    debug(|| format!("output: {}", out.how()));
    let base_len = base.bytes().len();
    let written_so_far = Arc::new(AtomicU64::new(0));
    out.count_into(Arc::clone(&written_so_far));
    // How much the delta rebuilds, found only once the line shows (a delta read a second time).
    let total = delta_len.filter(|&len| len <= INSPECT_READ_MAX).map(|_| {
        let path = delta_path.to_path_buf();
        Box::new(move || delta_again(&path).and_then(|mut d| ndelta::decoded_len(base_len, d.bytes()).ok()).map(|n| n as u64)) as progress::Total
    });
    let mut progress = Progress::start(!a.quiet, "decoding".to_owned(), written_so_far, total, Unit::Bytes);
    let start = Instant::now();
    let done = match &delta_file {
        Some(file) => sys::decode_file(base.bytes(), file, Box::new(&mut out), options),
        None => sys::decode_stream(base.bytes(), Box::new(io::stdin().lock()), Box::new(&mut out), options),
    };
    let written = done.map_err(|e| {
        if out.closed() {
            return Failure::Closed;
        }
        if let Some(le) = library_error(&e) {
            // Mapped, not read: a delta of several gigabytes stays out of memory.
            let rebuilds = (matches!(le, ndelta::Error::TooLarge) && delta_len.is_some())
                .then(|| delta_again(delta_path).and_then(|mut d| ndelta::decoded_len(base_len, d.bytes()).ok()))
                .flatten();
            let out_path = match &a.out {
                cli::Out::File(p) => Some(p.as_path()),
                _ => None,
            };
            let mut message = decode_error(le, (Some(base_path), delta_path, out_path), rebuilds, (a.max_output, a.max_memory));
            if matches!(le, ndelta::Error::Mismatch) {
                message = format!("{message}; {}", out.after_mismatch());
            }
            return Failure::Failed(message);
        }
        if out.write_failed() { out.failure(&e) } else { cannot_read("DELTA", delta_path, &e) }
    })?;
    debug(|| format!("decoded in {}: {} bytes", out::elapsed(start.elapsed()), thousands(written)));
    let from_stdin = delta_file.is_none();
    drop(base);
    drop(delta_file);
    let name = out.name.clone();
    out.finish()?;
    progress.finish();
    #[cfg(ndelta_knobs)]
    if std::env::var_os("NDT_DSTAT").is_some() {
        out::say(&format!("NDTWORK {}", ndelta::research_decode_work()));
    }
    debug(|| format!("written and in place after {}", out::elapsed(start.elapsed())));
    let checked = !a.json
        && out::summary_wanted(a.quiet, a.verbose > 0)
        && delta_len.is_some_and(|len| len <= INSPECT_READ_MAX)
        && delta_again(delta_path).and_then(|mut d| ndelta::inspect(base_len, d.bytes()).ok()).is_some_and(|i| i.checked);
    decoded(a, &name, (Some(base_len as u64), delta_len, written), from_stdin, checked, start.elapsed().as_secs_f64())
}

/// NEW as the stream encoder reads it, noting whether a read failed (an interrupted one is tried
/// again).
struct Reading<R> {
    inner: R,
    failed: bool,
}

impl<R: Read> Read for Reading<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                read => return read.inspect_err(|_| self.failed = true),
            }
        }
    }
}

/// What `info` knew about a delta's rebuilt size from `ndelta::decoded_len`: `None` when
/// earlier versions or an optional part (Cargo feature) are needed instead of failing. `info`
/// now reads both from `ndelta::inspect`'s report; kept for the unit test that pins the meaning.
#[cfg(test)]
fn info_rebuilds(result: Result<usize, ndelta::Error>) -> Result<(Option<usize>, bool), ndelta::Error> {
    match result {
        Ok(len) => Ok((Some(len), false)),
        Err(ndelta::Error::NeedsEarlier(_)) => Ok((None, false)),
        Err(ndelta::Error::MissingFeature(_)) => Ok((None, true)),
        Err(e) => Err(e),
    }
}

/// Rebuilt-size status reported by `ndelta info`.
#[derive(Clone, Copy)]
enum Rebuilds {
    Known(usize),
    NeedsHistory,
    NeedsFeature,
    NeedsBase,
}

fn info_delta_only(a: &Args, delta_path: &Path) -> Result<(), Failure> {
    debug(|| settings(a));
    let delta = if is_stdin(delta_path) { read_stdin("DELTA")? } else { fs::read(delta_path).map_err(|e| cannot_read("DELTA", delta_path, &e))? };
    let fail = |e: &ndelta::Error| {
        let msg = match e {
            ndelta::Error::Truncated => format!("{} is truncated or corrupt", quoted(delta_path)),
            ndelta::Error::Corrupt => format!("{} is corrupt (or not an ndelta file)", quoted(delta_path)),
            other => decode_error(other, (None, delta_path, None), None, (usize::MAX, None)),
        };
        Failure::Failed(msg)
    };
    let (info, layers, missing_feature) = ndelta::describe_delta(&delta).map_err(|e| fail(&e))?;
    let rebuilds = match info.output_len {
        Some(n) => Rebuilds::Known(n),
        None if info.versions_needed > 1 => Rebuilds::NeedsHistory,
        None if missing_feature => Rebuilds::NeedsFeature,
        None => Rebuilds::NeedsBase,
    };
    print_info(a.json, delta.len(), rebuilds, &layers, &info.features, info.versions_needed)
}

fn info(a: &Args, base_path: &Path, delta_path: &Path) -> Result<(), Failure> {
    debug(|| settings(a));
    if a.decode {
        let mut base = input("BASE", base_path)?;
        let delta = if is_stdin(delta_path) { read_stdin("DELTA")? } else { fs::read(delta_path).map_err(|e| cannot_read("DELTA", delta_path, &e))? };
        let data = ndelta::decode_with(&base.bytes()[..], &delta, a.decode_options())
            .map_err(|e| Failure::Failed(decode_error(&e, (Some(base_path), delta_path, None), None, (a.max_output, a.max_memory))))?;
        let base_len = base.bytes().len();
        let fail = |e: &ndelta::Error| Failure::Failed(decode_error(e, (Some(base_path), delta_path, None), None, (usize::MAX, None)));
        let info = ndelta::inspect(base_len, &delta).map_err(|e| fail(&e))?;
        let (layers, ..) = ndelta::describe(base_len, &delta).map_err(|e| fail(&e))?;
        return print_info(a.json, delta.len(), Rebuilds::Known(data.len()), &layers, &info.features, info.versions_needed);
    }
    // Open BASE before DELTA so named-pipe producers writing BASE then DELTA never deadlock,
    // and missing BASE is reported before reading DELTA (or consuming stdin).
    let (mut base_file, base_len) = sys::open_input(base_path).map_err(|e| cannot_read("BASE", base_path, &e))?;
    let base_len = match base_len {
        Some(len) => len,
        None => io::copy(&mut base_file, &mut io::sink()).map_err(|e| cannot_read("BASE", base_path, &e))?,
    };
    let base_len = usize::try_from(base_len).map_err(|_| Failure::Failed(format!("BASE {} is too large for this system", quoted(base_path))))?;
    let delta = if is_stdin(delta_path) { read_stdin("DELTA")? } else { fs::read(delta_path).map_err(|e| cannot_read("DELTA", delta_path, &e))? };
    let fail = |e: &ndelta::Error| Failure::Failed(decode_error(e, (Some(base_path), delta_path, None), None, (usize::MAX, None)));
    let info = ndelta::inspect(base_len, &delta).map_err(|e| fail(&e))?;
    let (layers, ..) = ndelta::describe(base_len, &delta).map_err(|e| fail(&e))?;
    let rebuilds = match info.output_len {
        Some(n) => Rebuilds::Known(n),
        None if info.versions_needed > 1 => Rebuilds::NeedsHistory,
        None => Rebuilds::NeedsFeature,
    };
    print_info(a.json, delta.len(), rebuilds, &layers, &info.features, info.versions_needed)
}

/// A layer as `ndelta::describe` names it, in plain truthful words aligned with `--no-<feature>`.
fn plain_layer(layer: &str) -> String {
    if let Some(table) = layer.strip_prefix("filter: ") {
        return format!("{table} filter");
    }
    if let Some(rest) = layer.strip_prefix("segmented (") {
        return format!("parallel copies and literals ({})", rest.trim_end_matches(')'));
    }
    if layer.starts_with("history (versions ") && layer.ends_with(" back)") {
        return "history".to_owned();
    }
    match layer {
        "splice" => "single splice".to_owned(),
        "inline layout" | "separated layout" => "copies and literals".to_owned(),
        "fast layout" => "fast copies and literals".to_owned(),
        "level 0" => "uncompressed copies and literals".to_owned(),
        "level 0, segmented" => "uncompressed parallel copies and literals".to_owned(),
        "compressed containers" => "containers (expanded archives/streams)".to_owned(),
        "word layer" => "words (dictionary)".to_owned(),
        other => other.to_owned(),
    }
}

/// `info`'s report, formatted as text or JSON.
fn format_info(json: bool, delta_len: usize, rebuilds: Rebuilds, layers: &[String], features: &[&str], back: usize) -> String {
    // A checked delta's value is named first.
    let checked = layers.first().is_some_and(|l| l == "check value");
    if json {
        let rebuilds_json = match rebuilds {
            Rebuilds::Known(n) => n.to_string(),
            Rebuilds::NeedsHistory | Rebuilds::NeedsFeature | Rebuilds::NeedsBase => "null".to_owned(),
        };
        format!(
            "{{\"delta_bytes\":{delta_len},\"rebuilds_bytes\":{rebuilds_json},\"checked\":{checked},\"layers\":{},\"features\":{},\"versions_needed\":{back}}}\n",
            out::json_strings(layers.iter().map(String::as_str)),
            out::json_strings(features.iter().copied()),
        )
    } else {
        let st = style::out();
        let label = |l: &str| st.dim(&format!("{l:<10}"));
        let rebuilds = match rebuilds {
            Rebuilds::Known(n) => out::bytes_with_exact(n as u64),
            Rebuilds::NeedsHistory => "unknown (pass --decode with earlier versions)".to_owned(),
            Rebuilds::NeedsFeature => "unknown (needs optional features)".to_owned(),
            Rebuilds::NeedsBase => "unknown (pass BASE to compute)".to_owned(),
        };
        let raw_layers = &layers[usize::from(checked)..];
        let format_text = if raw_layers.len() == 1 && raw_layers[0].starts_with("history (versions ") {
            "history (exact copy of earlier version)".to_owned()
        } else {
            raw_layers.iter().map(|l| plain_layer(l)).collect::<Vec<_>>().join(", ")
        };
        let check = if checked { "yes (verified on decode)" } else { "none" };
        let requires = match (back > 1, features.is_empty()) {
            (false, true) => "base file only".to_owned(),
            (false, false) => format!("base file; features: {}", features.join(", ")),
            (true, true) => format!("{back} earlier versions"),
            (true, false) => format!("{back} earlier versions; features: {}", features.join(", ")),
        };
        let format_line = style::wrap(&format_text, 10, 10, cli::WIDTH);
        let requires_line = style::wrap(&requires, 10, 10, cli::WIDTH);
        format!(
            "{}{}\n{}{rebuilds}\n{}{check}\n{}{format_line}\n{}{requires_line}\n",
            label("delta"),
            out::bytes_with_exact(delta_len as u64),
            label("rebuilds"),
            label("check"),
            label("format"),
            label("requires")
        )
    }
}

/// `info`'s report, as text or JSON.
fn print_info(json: bool, delta_len: usize, rebuilds: Rebuilds, layers: &[String], features: &[&str], back: usize) -> Result<(), Failure> {
    print_stdout(&format_info(json, delta_len, rebuilds, layers, features, back))
}

/// The byte length of the version immediately before NEW or DELTA (rebuilt if given as `-d DELTA`).
fn previous_len(history: &[ndelta::Version<'_>], options: ndelta::DecodeOptions) -> Result<usize, Failure> {
    match history.split_last() {
        Some((ndelta::Version::Delta(delta), previous)) => ndelta::decode_with(previous, delta, options)
            .map_err(|e| Failure::Failed(format!("cannot rebuild the earlier versions: {}", out::history_error(&e))))
            .map(|v| v.len()),
        Some((ndelta::Version::Data(data), _)) => Ok(data.len()),
        None => Ok(0),
    }
}

/// `encode`, `decode` or `info` after a history: every path but the last is an earlier version
/// (a delta where `-d` gave it), oldest first.
fn after_history(a: &Args) -> Result<(), Failure> {
    let (last, earlier) = a.paths.split_last().ok_or_else(|| Failure::Usage("no paths".to_owned(), Some(a.command), false))?;
    let last_role = if a.command == Command::Encode { "NEW" } else { "DELTA" };
    if earlier.is_empty() || a.deltas.contains(&earlier.len()) {
        return Err(Failure::Usage(format!("the last path is {last_role}: give the earlier versions before it (files, or -d DELTA)"), Some(a.command), false));
    }
    if a.stream && a.command == Command::Encode {
        return Err(Failure::Usage("--stream takes one base, not a history".to_owned(), Some(a.command), false));
    }
    if earlier.iter().any(|p| is_stdin(p)) {
        return Err(Failure::Usage(format!("earlier versions must be files; only {last_role} may be - (stdin)"), Some(a.command), false));
    }
    debug(|| settings(a));
    let options = a.options();
    // An encode after whole versions uses only the last few: older ones are not even opened
    // (a long history's encode read them all each time).
    let skipped = if a.command == Command::Encode && a.deltas.is_empty() {
        earlier.len().saturating_sub(ndelta::history_window(options))
    } else {
        0
    };
    let mut files = earlier[skipped..]
        .iter()
        .enumerate()
        .map(|(k, path)| input(if a.deltas.contains(&(k + skipped)) { "earlier DELTA" } else { "earlier version" }, path))
        .collect::<Result<Vec<_>, _>>()?;
    let last_data = if is_stdin(last) {
        read_stdin(last_role)?
    } else {
        let (file, len) = sys::open_input(last).map_err(|e| cannot_read(last_role, last, &e))?;
        sys::read_from(&file, len).map_err(|e| cannot_read(last_role, last, &e))?
    };
    // Rebuilt versions are allocated and freed one after another: the tuned allocator reuses
    // their memory instead of mapping and zeroing fresh pages for each (200 versions of 1 MB:
    // most of the time was page faults).
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    sys::malloc::tune(files.iter_mut().map(|file| file.bytes().len() as u64).sum::<u64>() + last_data.len() as u64);
    let inputs: Vec<&Path> = a.paths.iter().map(PathBuf::as_path).collect();
    let history: Vec<ndelta::Version> = files
        .iter_mut()
        .enumerate()
        .map(|(k, file)| {
            let data = &*file.bytes();
            if a.deltas.contains(&(k + skipped)) { ndelta::Version::Delta(data) } else { ndelta::Version::Data(data) }
        })
        .collect();
    let version_noun = if history.len() == 1 { "version" } else { "versions" };
    match a.command {
        Command::Encode => {
            let mut out = Output::open(&a.out, Command::Encode, &inputs, a.force)?;
            debug(|| format!("output: {}", out.how()));
            let what = format!("encoding at level {} after {} earlier {version_noun}", a.level.unwrap_or(3), history.len());
            let mut progress = Progress::start(!a.quiet, what, Arc::new(AtomicU64::new(0)), None, Unit::Bytes);
            let start = Instant::now();
            let delta = ndelta::encode_with(&history[..], &last_data, options)
                .map_err(|e| Failure::Failed(format!("cannot rebuild the earlier versions: {}", out::history_error(&e))))?;
            debug(|| format!("encoded in {}: {} bytes", out::elapsed(start.elapsed()), thousands(delta.len() as u64)));
            out.write_all(&delta).map_err(|e| out.failure(&e))?;
            // Only `--json` prints `base_bytes`; rebuild the last `-d DELTA` only when needed.
            let base_len = if a.json { previous_len(&history, a.decode_options())? as u64 } else { 0 };
            drop(history);
            drop(files);
            let name = out.name.clone();
            out.finish()?;
            progress.finish();
            encoded(a, &name, (base_len, last_data.len() as u64, delta.len() as u64), start.elapsed().as_secs_f64())
        }
        Command::Decode | Command::Info => {
            let mut out = if a.command == Command::Decode { Some(Output::open(&a.out, Command::Decode, &inputs, a.force)?) } else { None };
            if let Some(out) = &out {
                debug(|| format!("output: {}", out.how()));
            }
            let what = format!("decoding after {} earlier {version_noun}", history.len());
            let mut progress = Progress::start(!a.quiet && out.is_some(), what, Arc::new(AtomicU64::new(0)), None, Unit::Bytes);
            let start = Instant::now();
            let out_path = match &a.out {
                cli::Out::File(p) => Some(p.as_path()),
                _ => None,
            };
            let data = ndelta::decode_with(&history[..], &last_data, a.decode_options()).map_err(|e| Failure::Failed(decode_error(&e, (None, last, out_path), None, (a.max_output, a.max_memory))))?;
            progress.finish();
            let Some(mut out) = out.take() else {
                // The version before DELTA: its length describes a segmented delta's segments.
                // If an intervening `-d DELTA` was not referenced by `last_data` and cannot be
                // rebuilt, fall back to 0 so a successful `decode_with` never fails here.
                let previous_len = previous_len(&history, a.decode_options()).unwrap_or(0);
                let fail = |e: ndelta::Error| Failure::Failed(decode_error(&e, (None, last, None), None, (usize::MAX, None)));
                let info = ndelta::inspect(previous_len, &last_data).map_err(fail)?;
                let (layers, ..) = ndelta::describe(previous_len, &last_data).map_err(fail)?;
                return print_info(a.json, last_data.len(), Rebuilds::Known(data.len()), &layers, &info.features, info.versions_needed);
            };
            debug(|| format!("decoded in {}: {} bytes", out::elapsed(start.elapsed()), thousands(data.len() as u64)));
            let base_len = if a.json { previous_len(&history, a.decode_options()).ok().map(|n| n as u64) } else { None };
            let checked = !a.json
                && out::summary_wanted(a.quiet, a.verbose > 0)
                && matches!(history.last(), Some(ndelta::Version::Data(d)) if ndelta::inspect(d.len(), &last_data).is_ok_and(|i| i.checked));
            drop(history);
            drop(files);
            out.write_all(&data).map_err(|e| out.failure(&e))?;
            let name = out.name.clone();
            out.finish()?;
            progress.finish();
            decoded(a, &name, (base_len, Some(last_data.len() as u64), data.len() as u64), false, checked, start.elapsed().as_secs_f64())
        }
    }
}

/// `encode --list` and `decode --list`: TSV (`BASE<TAB>NEW<TAB>DELTA`) and/or JSON/JSONL
/// manifest (with optional `"earlier"` histories and `{"delta": "..."}` entries), processed by
/// `--threads` workers (default one per core), each reusing one encoder or decoder. Independent
/// items run in parallel; dependent chains (a later item reading an earlier item's output) wait
/// automatically. Every item is tried; each failure is reported as `LIST:LINE: ERROR`, and its
/// output is not written.
fn run_list(a: &Args) -> Result<ExitCode, Failure> {
    let list_path = a.list.as_deref().unwrap_or(Path::new("-"));
    if !matches!(a.command, Command::Encode | Command::Decode) || !a.paths.is_empty() || !a.deltas.is_empty() || a.out != cli::Out::Default {
        return Err(Failure::Usage(
            format!("--list takes every path from its file: ndelta {} [options] --list FILE", a.command.name()),
            Some(a.command),
            false,
        ));
    }
    let list_label = if is_stdin(list_path) { "stdin".to_owned() } else { list_path.display().to_string() };
    let text = if is_stdin(list_path) {
        read_stdin("the list")?
    } else {
        fs::read(list_path).map_err(|e| cannot_read("the list", list_path, &e))?
    };
    let manifest = list::parse_manifest(&text).map_err(|e| {
        let who = if is_stdin(list_path) { "stdin".to_owned() } else { quoted(list_path) };
        Failure::Failed(format!("cannot parse list {who}: {e}"))
    })?;
    drop(text);
    let is_array = manifest.is_array;
    let total_items = manifest.entries.len();
    let mut valid_items = Vec::with_capacity(total_items);
    let mut failed: Vec<list::ItemError> = Vec::new();
    for entry in manifest.entries {
        match entry {
            Ok(item) => valid_items.push(item),
            Err(err) => failed.push(err),
        }
    }
    debug(|| format!("{}; list {}: {} items ({} valid)", settings(a), quoted(list_path), total_items, valid_items.len()));
    let start = Instant::now();
    let history_window = if a.command == Command::Encode { ndelta::history_window(a.options()) } else { usize::MAX };
    let schedule = list::Schedule::build(valid_items, a.command, history_window);
    let finished = Arc::new(AtomicU64::new(failed.len() as u64));
    let count = total_items as u64;
    let what = if a.command == Command::Encode { "encoding list" } else { "decoding list" };
    let mut progress = Progress::start(!a.quiet, what.to_owned(), Arc::clone(&finished), Some(Box::new(move || Some(count))), Unit::Items);
    let run_failed = execute_schedule(a, &schedule, &finished);
    progress.finish();
    failed.extend(run_failed);
    failed.sort_unstable();
    if a.json {
        let errors: Vec<String> = failed
            .iter()
            .map(|e| {
                if is_array {
                    format!("{{\"line\":{},\"item\":{},\"error\":{}}}", e.line, e.index, out::json_string(&e.message))
                } else {
                    format!("{{\"line\":{},\"error\":{}}}", e.line, out::json_string(&e.message))
                }
            })
            .collect();
        print_stdout(&format!("{{\"items\":{total_items},\"failed\":[{}],\"seconds\":{:.6}}}\n", errors.join(","), start.elapsed().as_secs_f64()))?;
        return Ok(if failed.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE });
    }
    for e in &failed {
        if is_array {
            out::error(&format!("{list_label}:{} (item {}): {}", e.line, e.index, e.message));
        } else {
            out::error(&format!("{list_label}:{}: {}", e.line, e.message));
        }
    }
    if !failed.is_empty() {
        let written = total_items - failed.len();
        let detail = if written > 0 && !a.force {
            format!("{written} written; pass -f to overwrite on retry")
        } else {
            format!("{written} written")
        };
        return Err(Failure::Failed(format!("{} of {total_items} items failed ({detail})", failed.len())));
    }
    if out::summary_wanted(a.quiet, a.verbose > 0) {
        let label = if total_items == 1 { "1 item".to_owned() } else { format!("{} items", thousands(total_items as u64)) };
        let verb = if a.command == Command::Encode { "encoded" } else { "decoded" };
        out::wrote(verb, &label, "", &format!("in\u{00a0}{}", out::elapsed_atomic(start.elapsed())));
    }
    Ok(ExitCode::SUCCESS)
}

/// Runs all valid items in `schedule` across worker threads (lock-free atomic queue when there
/// are no cross-item dependencies; dependency-gated queue otherwise).
fn execute_schedule(a: &Args, schedule: &list::Schedule, finished: &Arc<AtomicU64>) -> Vec<list::ItemError> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let n = schedule.items().len();
    if n == 0 {
        return Vec::new();
    }
    let threads = a.threads;
    let cores = || std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let workers = if threads == 0 { cores() } else { threads }.min(n).max(1);
    let item_threads = if workers > 1 { 1 } else { threads };
    let next = AtomicUsize::new(0);
    let failed = std::sync::Mutex::new(Vec::new());
    let force = a.force;
    let run_one = |item: &list::Item, enc: &mut Option<ndelta::Encoder>, dec: &mut Option<ndelta::Decoder>, data: &mut Vec<u8>| -> Result<(), String> {
        if a.command == Command::Encode {
            let options = a.options().threads(item_threads);
            let encoder = enc.get_or_insert_with(ndelta::Encoder::new);
            encode_item(item, encoder, data, options, a.stream, force)
        } else {
            let options = ndelta::DecodeOptions::default()
                .threads(item_threads)
                .max_output(a.max_output)
                .max_memory(a.max_memory);
            let decoder = dec.get_or_insert_with(ndelta::Decoder::new);
            decode_item(item, decoder, data, options, (a.max_output, a.max_memory), force)
        }
    };
    run_workers(workers, || {
        let mut enc = None;
        let mut dec = None;
        let mut data = Vec::new();
        if schedule.has_deps() {
            while let Some((guard, dep_fail)) = schedule.next_ready() {
                let item = &schedule.items()[guard.index()];
                let res = match dep_fail {
                    Some((dep_line, dep_path)) => Err(format!("skipped: depends on failed line {dep_line} ({})", quoted(&dep_path))),
                    None => run_one(item, &mut enc, &mut dec, &mut data),
                };
                let ok = res.is_ok();
                if let Err(message) = res {
                    failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(list::ItemError { line: item.line, index: item.index, message });
                }
                finished.fetch_add(1, Relaxed);
                guard.complete(ok);
            }
        } else {
            while let Some(item) = schedule.items().get(next.fetch_add(1, Relaxed)) {
                if let Err(message) = run_one(item, &mut enc, &mut dec, &mut data) {
                    failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(list::ItemError { line: item.line, index: item.index, message });
                }
                finished.fetch_add(1, Relaxed);
            }
        }
    });
    failed.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Spawns up to `workers` scoped threads running `work`; if the OS refuses a thread, this thread
/// runs `work` alongside those already started.
fn run_workers(workers: usize, work: impl Fn() + Sync) {
    std::thread::scope(|scope| {
        for _ in 0..workers {
            if std::thread::Builder::new().spawn_scoped(scope, &work).is_err() {
                work();
                break;
            }
        }
    });
}

/// Encodes one manifest [`list::Item`] (single-base or multi-version history) and writes
/// `item.delta` atomically. When `!force`, existing outputs fail fast before encoding.
fn encode_item(
    item: &list::Item,
    encoder: &mut ndelta::Encoder,
    data: &mut Vec<u8>,
    options: ndelta::Options,
    stream: bool,
    force: bool,
) -> Result<(), String> {
    if !item.is_single_base() {
        return encode_history_item(item, encoder, data, options, stream, force);
    }
    let base = &item.earlier[0].path;
    let new = &item.new;
    let delta = &item.delta;
    let mut base_file = sys::open_input(base).and_then(|(f, len)| sys::input_from(&f, len)).map_err(|e| out::read_err(base, &e))?;
    let (new_handle, new_len) = sys::open_input(new).map_err(|e| out::read_err(new, &e))?;
    if stream {
        let Some(new_len) = new_len else {
            return Err(format!("{}: --stream reads NEW from a regular file, not a pipe", new.display()));
        };
        if usize::try_from(new_len).is_err() {
            return Err(format!("{}: too large for this system", new.display()));
        }
        let replace = if force { out::Replace::Yes } else { out::Replace::No };
        let prepared = out::prepare(delta, &[base, new], false, replace).map_err(|e| format!("{}: {}", delta.display(), e.into_reason()))?;
        let mut reader = Reading { inner: io::BufReader::new(new_handle), failed: false };
        // Bind `temp` before `writer` so on early error return `writer` drops and closes its
        // handle before `Temp::drop` unlinks the file (required on Windows).
        let (mut temp, mut writer) = match prepared {
            out::Prepared::Direct(file) => (None, io::BufWriter::new(file)),
            out::Prepared::Temp(file, temp) => (Some(temp), io::BufWriter::new(file)),
        };
        if let Err(e) = ndelta::encode_stream(&*base_file.bytes(), &mut reader, new_len, Box::new(&mut writer) as Box<dyn Write + '_>, options) {
            return Err(if reader.failed || e.kind() == io::ErrorKind::UnexpectedEof {
                format!("{}: {}", new.display(), out::why(&e))
            } else {
                format!("{}: {}", delta.display(), out::why(&e))
            });
        }
        let file = writer.into_inner().map_err(|e| format!("{}: {}", delta.display(), out::why(&e.into_error())))?;
        drop(file);
        drop(reader);
        drop(base_file);
        if let Some(mut temp) = temp.take() {
            temp.commit().map_err(|e| format!("{}: {}", delta.display(), out::why(&e)))?;
        }
        return Ok(());
    }
    out::check_output_creatable(delta, force).map_err(|why| format!("{}: {why}", delta.display()))?;
    let mut new_file = sys::input_from(&new_handle, new_len).map_err(|e| out::read_err(new, &e))?;
    drop(new_handle);
    encoder
        .encode_into(&base_file.bytes()[..], &new_file.bytes()[..], options, data)
        .map_err(|e| format!("{}: {e}", delta.display()))?;
    drop(new_file);
    drop(base_file);
    out::write_whole(delta, data, &[base, new], force).map_err(|why| format!("{}: {why}", delta.display()))
}

/// Encodes one multi-version history [`list::Item`] and writes `item.delta` atomically.
fn encode_history_item(
    item: &list::Item,
    encoder: &mut ndelta::Encoder,
    data: &mut Vec<u8>,
    options: ndelta::Options,
    stream: bool,
    force: bool,
) -> Result<(), String> {
    if stream {
        return Err("--stream takes one base, not a history".to_owned());
    }
    let delta = &item.delta;
    let new = &item.new;
    let has_deltas = item.earlier.iter().any(|e| e.is_delta);
    let skipped = item.encode_skipped(ndelta::history_window(options));
    let mut earlier_files: Vec<(bool, Input)> = item.earlier[skipped..]
        .iter()
        .map(|entry| {
            let inp = sys::open_input(&entry.path)
                .and_then(|(f, len)| sys::input_from(&f, len))
                .map_err(|e| out::read_err(&entry.path, &e))?;
            Ok((entry.is_delta, inp))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut new_file = sys::open_input(new).and_then(|(f, len)| sys::input_from(&f, len)).map_err(|e| out::read_err(new, &e))?;
    out::check_output_creatable(delta, force).map_err(|why| format!("{}: {why}", delta.display()))?;
    let history: Vec<ndelta::Version> = earlier_files
        .iter_mut()
        .map(|(is_delta, inp)| {
            let bytes = &*inp.bytes();
            if *is_delta { ndelta::Version::Delta(bytes) } else { ndelta::Version::Data(bytes) }
        })
        .collect();
    encoder.encode_into(&history[..], &new_file.bytes()[..], options, data).map_err(|e| {
        if has_deltas {
            format!("{}: cannot rebuild earlier versions: {}", delta.display(), out::history_error(&e))
        } else {
            format!("{}: {e}", delta.display())
        }
    })?;
    drop(history);
    drop(earlier_files);
    drop(new_file);
    let inputs: Vec<&Path> = item.earlier[skipped..].iter().map(|e| e.path.as_path()).chain(std::iter::once(new.as_path())).collect();
    out::write_whole(delta, data, &inputs, force).map_err(|why| format!("{}: {why}", delta.display()))
}

/// Decodes one manifest [`list::Item`] (single-base or multi-version history) and writes
/// `item.new` atomically once decoded whole. When `!force`, existing outputs fail fast before
/// decoding.
fn decode_item(
    item: &list::Item,
    decoder: &mut ndelta::Decoder,
    data: &mut Vec<u8>,
    options: ndelta::DecodeOptions,
    limits: (usize, Option<usize>),
    force: bool,
) -> Result<(), String> {
    let new = &item.new;
    let delta = &item.delta;
    if item.is_single_base() {
        let base = &item.earlier[0].path;
        let mut base_file = sys::open_input(base).and_then(|(f, len)| sys::input_from(&f, len)).map_err(|e| out::read_err(base, &e))?;
        let delta_bytes = sys::open_input(delta).and_then(|(f, len)| sys::read_from(&f, len)).map_err(|e| out::read_err(delta, &e))?;
        out::check_output_creatable(new, force).map_err(|why| format!("{}: {why}", new.display()))?;
        decoder
            .decode_into(&base_file.bytes()[..], &delta_bytes, options, data)
            .map_err(|e| decode_error(&e, (Some(base), delta, Some(new)), None, limits))?;
        drop(base_file);
        return out::write_whole(new, data, &[base, delta], force).map_err(|why| format!("{}: {why}", new.display()));
    }
    let mut earlier_files: Vec<(bool, Input)> = item
        .earlier
        .iter()
        .map(|entry| {
            let inp = sys::open_input(&entry.path)
                .and_then(|(f, len)| sys::input_from(&f, len))
                .map_err(|e| out::read_err(&entry.path, &e))?;
            Ok((entry.is_delta, inp))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let delta_bytes = sys::open_input(delta).and_then(|(f, len)| sys::read_from(&f, len)).map_err(|e| out::read_err(delta, &e))?;
    out::check_output_creatable(new, force).map_err(|why| format!("{}: {why}", new.display()))?;
    let history: Vec<ndelta::Version> = earlier_files
        .iter_mut()
        .map(|(is_delta, inp)| {
            let bytes = &*inp.bytes();
            if *is_delta { ndelta::Version::Delta(bytes) } else { ndelta::Version::Data(bytes) }
        })
        .collect();
    decoder
        .decode_into(&history[..], &delta_bytes, options, data)
        .map_err(|e| decode_error(&e, (None, delta, Some(new)), None, limits))?;
    drop(history);
    drop(earlier_files);
    let inputs: Vec<&Path> = item.earlier.iter().map(|e| e.path.as_path()).chain(std::iter::once(delta.as_path())).collect();
    out::write_whole(new, data, &inputs, force).map_err(|why| format!("{}: {why}", new.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list's items are its non-empty lines, numbered from 1 (CR-LF too).
    #[test]
    fn list_items_are_the_non_empty_lines() {
        let manifest = list::parse_manifest(b"a\tb\tc\n\nd\te\tf\r\n").expect("parsed");
        assert_eq!(manifest.entries.len(), 2);
        assert_eq!(manifest.entries[0].as_ref().expect("entry 0").line, 1);
        assert_eq!(manifest.entries[1].as_ref().expect("entry 1").line, 3);
    }

    /// A list of 180 M one-byte lines has more items than a `Vec` holds on 32-bit targets: none,
    /// a clean failure (it panicked with "capacity overflow"; C20 sweep N13). Run alone.
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "360 MB of list, 1.5 GB of items: run alone"]
    fn lists_past_what_a_vec_holds_have_no_items() {
        let text = b"a\n".repeat(180 << 20);
        assert!(list::parse_manifest(&text).is_err());
    }

    #[test]
    fn info_reports_missing_feature_instead_of_failing() {
        assert_eq!(info_rebuilds(Ok(42)), Ok((Some(42), false)));
        assert_eq!(info_rebuilds(Err(ndelta::Error::NeedsEarlier(2))), Ok((None, false)));
        assert_eq!(info_rebuilds(Err(ndelta::Error::MissingFeature("zstd"))), Ok((None, true)));
        assert_eq!(info_rebuilds(Err(ndelta::Error::Corrupt)), Err(ndelta::Error::Corrupt));

        let layers = vec!["compressed containers".to_owned()];
        let json = format_info(true, 128, Rebuilds::NeedsFeature, &layers, &["containers", "zstd"], 1);
        assert!(json.contains("\"rebuilds_bytes\":null"), "{json}");
        assert!(json.contains("\"features\":[\"containers\",\"zstd\"]"), "{json}");
        let text = format_info(false, 128, Rebuilds::NeedsFeature, &layers, &["containers", "zstd"], 1);
        assert!(text.contains("unknown (needs optional features)\n"), "{text}");
        assert!(text.contains("base file; features: containers, zstd"), "{text}");
        let no_base = format_info(false, 16, Rebuilds::NeedsBase, &[String::from("fast layout")], &[], 1);
        assert!(no_base.contains("unknown (pass BASE to compute)\n"), "{no_base}");
    }
}

#[cfg(test)]
mod reading_tests {
    use super::*;

    /// A read the system interrupts is tried again: it is no failed read of NEW, which would
    /// name NEW for a later error of the encoder's (council round 3: Opus nit).
    #[test]
    fn an_interrupted_read_is_tried_again() {
        struct Interrupting(bool);
        impl Read for Interrupting {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if std::mem::replace(&mut self.0, false) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                buf[0] = 7;
                Ok(1)
            }
        }
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        }
        let mut new = Reading { inner: Interrupting(true), failed: false };
        let mut buf = [0u8; 4];
        assert_eq!(new.read(&mut buf).ok(), Some(1));
        assert!(!new.failed);
        let mut new = Reading { inner: Failing, failed: false };
        assert!(new.read(&mut buf).is_err());
        assert!(new.failed);
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    /// An input whose length cannot be held is an input that cannot be read (out of memory),
    /// not a panic: on 32-bit targets a regular file of 2 GiB (it may be sparse) asked a `Vec`
    /// for more than it holds before a byte was read (council round 14, Sol M2). A length past
    /// what a `Vec` holds on any target; a sparse file of 2 GiB on 32-bit ones.
    #[test]
    fn inputs_whose_length_cannot_be_held_cannot_be_read() {
        let path = std::env::temp_dir().join(format!("ndelta-input-too-large-{}", std::process::id()));
        let file = fs::File::create(&path).expect("created");
        let e = sys::read_from(&file, Some(isize::MAX.unsigned_abs() as u64 + 1)).expect_err("past what a Vec holds");
        assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
        #[cfg(target_pointer_width = "32")]
        {
            file.set_len(1 << 31).expect("a sparse file");
            match input("BASE", &path) {
                Err(Failure::Failed(why)) => assert!(why.starts_with("cannot read BASE ") && why.ends_with(": out of memory"), "{why}"),
                _ => panic!("read"),
            }
        }
        drop(file);
        fs::remove_file(&path).expect("removed");
    }
}
