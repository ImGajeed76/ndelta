//! Command-line front end: `ndelta encode|decode|info`.

#![allow(clippy::print_stdout, clippy::print_stderr)]

mod cli;
mod out;
mod sys;

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use cli::{Args, Command, Parsed};
use out::{Failure, Output, cannot_read, decode_error, library_error, quoted, say, thousands};
use sys::Input;

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(panic_line));
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let json = cli::wants_json(&args);
    match run(args) {
        Ok(code) => code,
        Err(Failure::Closed) => ExitCode::SUCCESS,
        Err(Failure::Usage(message, command)) => {
            if json {
                let _ = print_stdout(&format!("{{\"error\":{},\"usage\":true}}\n", out::json_string(&message)));
            } else {
                say(&format!("ndelta: {message}"));
                say(&match command {
                    Some(c) => format!("Try 'ndelta {} --help'.", c.name()),
                    None => "Try 'ndelta --help'.".to_owned(),
                });
            }
            ExitCode::from(2)
        }
        Err(Failure::Failed(message)) => {
            if json {
                let _ = print_stdout(&format!("{{\"error\":{}}}\n", out::json_string(&message)));
            } else {
                say(&format!("ndelta: {message}"));
            }
            ExitCode::FAILURE
        }
    }
}

/// A panic is a bug: one line saying so, not a backtrace.
#[cold]
#[inline(never)]
fn panic_line(info: &std::panic::PanicHookInfo<'_>) {
    let payload = info.payload();
    let message = payload.downcast_ref::<&str>().copied().or_else(|| payload.downcast_ref::<String>().map(String::as_str)).unwrap_or("a panic");
    let at = info.location().map_or_else(String::new, |l| format!(" at {}:{}", l.file(), l.line()));
    say(&format!("ndelta: internal error (a bug): {message}{at}; please report it with the command that caused it"));
}

fn run(args: Vec<OsString>) -> Result<ExitCode, Failure> {
    let a = match cli::parse(args)? {
        Parsed::Overview => {
            let _ = io::stderr().write_all(cli::overview().as_bytes());
            return Ok(ExitCode::from(2));
        }
        Parsed::Help(command) => {
            print_stdout(&command.map_or_else(cli::help, cli::command_help))?;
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
            let script = cli::completions(&shell).ok_or_else(|| Failure::Usage(format!("completions for bash, zsh or fish, not '{shell}'"), None))?;
            print_stdout(&script)?;
            return Ok(ExitCode::SUCCESS);
        }
        Parsed::Run(a) => a,
    };
    if !a.quiet {
        for note in &a.notes {
            say(&format!("ndelta: {note}"));
        }
    }
    if a.list.is_some() && a.command == Command::Decode {
        return decode_list(&a);
    }
    if a.paths.len() > 2 || !a.deltas.is_empty() {
        return after_history(&a).map(|()| ExitCode::SUCCESS);
    }
    let [base, last] = &a.paths[..] else {
        let what = match a.command {
            Command::Encode => "BASE and NEW (or a history: EARLIER... NEW)",
            _ => "BASE and DELTA (or a history: EARLIER... DELTA)",
        };
        let got = if a.paths.is_empty() { "none".to_owned() } else { a.paths.iter().map(|p| quoted(p)).collect::<Vec<_>>().join(" ") };
        return Err(Failure::Usage(format!("{} needs {what}; given: {got}", a.command.name()), Some(a.command)));
    };
    if is_stdin(base) {
        return Err(Failure::Usage("BASE must be a file, not stdin".to_owned(), Some(a.command)));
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
    sys::input_from(&file, len).map_err(|e| cannot_read(role, path, &e))
}

/// All of stdin (for `-` as NEW or DELTA).
fn read_stdin(role: &str) -> Result<Vec<u8>, Failure> {
    let mut data = Vec::new();
    io::stdin().lock().read_to_end(&mut data).map_err(|e| Failure::Failed(format!("cannot read {role} from stdin: {}", out::why(&e))))?;
    Ok(data)
}

fn encode(a: &Args, base_path: &Path, new_path: &Path) -> Result<(), Failure> {
    let options = a.options();
    let mut base_file = input("BASE", base_path)?;
    let base = base_file.bytes();
    let new_input = if is_stdin(new_path) {
        if a.stream {
            return Err(Failure::Usage("--stream reads NEW from a file (it needs its length first), not from stdin".to_owned(), Some(Command::Encode)));
        }
        None
    } else {
        Some(sys::open_input(new_path).map_err(|e| cannot_read("NEW", new_path, &e))?)
    };
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    sys::malloc::tune(base.len() as u64 + new_input.as_ref().map_or(0, |n| n.1));
    let mut out = Output::open(&a.out, Command::Encode, &[base_path, new_path])?;
    let start = Instant::now();
    let (new_len, size) = match new_input {
        Some((file, new_len)) if a.stream => {
            let size = ndelta::encode_stream(&*base, io::BufReader::new(file), new_len, Box::new(&mut out) as Box<dyn Write + '_>, options).map_err(|e| {
                if out.closed() || out.write_failed() { out.failure(&e) } else { cannot_read("NEW", new_path, &e) }
            })?;
            (new_len, size)
        }
        Some((file, new_len)) => {
            let mut new_file = sys::input_from(&file, new_len).map_err(|e| cannot_read("NEW", new_path, &e))?;
            let delta = ndelta::encode_with_mut(base, new_file.bytes(), options);
            out.write_all(&delta).map_err(|e| out.failure(&e))?;
            (new_len, delta.len() as u64)
        }
        None => {
            let mut new = read_stdin("NEW")?;
            let delta = ndelta::encode_with_mut(base, &mut new, options);
            out.write_all(&delta).map_err(|e| out.failure(&e))?;
            (new.len() as u64, delta.len() as u64)
        }
    };
    drop(base_file);
    let name = out.name.clone();
    out.finish()?;
    if out::summary_wanted(a.quiet, a.verbose) {
        say(&format!(
            "wrote {name}: {} -> {} bytes ({} of new) in {}",
            thousands(new_len),
            thousands(size),
            out::percent(size, new_len),
            out::elapsed(start.elapsed())
        ));
    }
    Ok(())
}

fn decode(a: &Args, base_path: &Path, delta_path: &Path) -> Result<(), Failure> {
    let options = a.decode_options();
    let mut base = input("BASE", base_path)?;
    let delta_file = if is_stdin(delta_path) {
        None
    } else {
        Some(fs::File::open(delta_path).map_err(|e| cannot_read("DELTA", delta_path, &e))?)
    };
    let delta_len = delta_file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len());
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let total = base.bytes().len() as u64 + delta_len.unwrap_or(0);
        sys::malloc::tune(total);
        sys::malloc::output_pages(total);
    }
    let mut out = Output::open(&a.out, Command::Decode, &[base_path, delta_path])?;
    let start = Instant::now();
    let base_len = base.bytes().len();
    let done = match &delta_file {
        Some(file) => sys::decode_file(base.bytes(), file, Box::new(&mut out), options),
        None => sys::decode_stream(base.bytes(), Box::new(io::stdin().lock()), Box::new(&mut out), options),
    };
    let written = done.map_err(|e| {
        if out.closed() {
            return Failure::Closed;
        }
        if let Some(le) = library_error(&e) {
            let rebuilds = (matches!(le, ndelta::Error::TooLarge) && delta_file.is_some())
                .then(|| fs::read(delta_path).ok().and_then(|d| ndelta::decoded_len(base_len, &d).ok()))
                .flatten();
            return Failure::Failed(decode_error(le, delta_path, rebuilds, a.max_output));
        }
        if out.write_failed() { out.failure(&e) } else { cannot_read("DELTA", delta_path, &e) }
    })?;
    drop(base);
    drop(delta_file);
    let name = out.name.clone();
    out.finish()?;
    #[cfg(feature = "knobs")]
    if std::env::var_os("NDT_DSTAT").is_some() {
        say(&format!("NDTWORK {}", ndelta::research_decode_work()));
    }
    if out::summary_wanted(a.quiet, a.verbose) {
        let from = delta_len.map_or_else(|| "a delta from stdin".to_owned(), |d| format!("a {}-byte delta", thousands(d)));
        say(&format!("wrote {name}: {} bytes from {from} in {}", thousands(written), out::elapsed(start.elapsed())));
    }
    Ok(())
}

fn info(a: &Args, base_path: &Path, delta_path: &Path) -> Result<(), Failure> {
    let base_len = fs::metadata(base_path).map_err(|e| cannot_read("BASE", base_path, &e))?.len();
    let base_len = usize::try_from(base_len).map_err(|_| Failure::Failed(format!("BASE {} is too large for this system", quoted(base_path))))?;
    let delta = if is_stdin(delta_path) { read_stdin("DELTA")? } else { fs::read(delta_path).map_err(|e| cannot_read("DELTA", delta_path, &e))? };
    let fail = |e: &ndelta::Error| Failure::Failed(decode_error(e, delta_path, None, usize::MAX));
    let (layers, features, back) = ndelta::describe(base_len, &delta).map_err(|e| fail(&e))?;
    let rebuilds = match ndelta::decoded_len(base_len, &delta) {
        Ok(len) => Some(len),
        Err(ndelta::Error::NeedsEarlier(_)) => None,
        Err(e) => return Err(fail(&e)),
    };
    print_info(a.json, delta.len(), rebuilds, &layers, &features, back)
}

/// `info`'s report, as text or JSON.
fn print_info(json: bool, delta_len: usize, rebuilds: Option<usize>, layers: &[String], features: &[&str], back: usize) -> Result<(), Failure> {
    let text = if json {
        format!(
            "{{\"delta_bytes\":{delta_len},\"rebuilds_bytes\":{},\"layers\":{},\"features\":{},\"versions_needed\":{back}}}\n",
            rebuilds.map_or_else(|| "null".to_owned(), |n| n.to_string()),
            out::json_strings(layers.iter().map(String::as_str)),
            out::json_strings(features.iter().copied()),
        )
    } else {
        let size = rebuilds.map_or_else(|| format!("delta {delta_len} bytes\n"), |n| format!("delta {delta_len} bytes, rebuilds {n} bytes\n"));
        let features = if features.is_empty() { "none beyond the core".to_owned() } else { features.join(", ") };
        let versions = if back == 1 { "the base alone".to_owned() } else { format!("the {back} versions before it") };
        format!("{size}layers: {}\ndecoding needs: features {features}; {versions}\n", layers.join(" > "))
    };
    print_stdout(&text)
}

/// `encode`, `decode` or `info` after a history: every path but the last is an earlier version
/// (a delta where `-d` gave it), oldest first.
fn after_history(a: &Args) -> Result<(), Failure> {
    let (last, earlier) = a.paths.split_last().ok_or_else(|| Failure::Usage("no paths".to_owned(), Some(a.command)))?;
    let last_role = if a.command == Command::Encode { "NEW" } else { "DELTA" };
    if earlier.is_empty() || a.deltas.contains(&earlier.len()) {
        return Err(Failure::Usage(format!("the last path is {last_role}: give the earlier versions before it (files, or -d DELTA)"), Some(a.command)));
    }
    if a.stream && a.command == Command::Encode {
        return Err(Failure::Usage("--stream takes one base, not a history".to_owned(), Some(a.command)));
    }
    if earlier.iter().any(|p| is_stdin(p)) {
        return Err(Failure::Usage(format!("earlier versions must be files; only {last_role} may be - (stdin)"), Some(a.command)));
    }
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
    match a.command {
        Command::Encode => {
            let mut out = Output::open(&a.out, Command::Encode, &inputs)?;
            let start = Instant::now();
            let delta = ndelta::encode_with(&history[..], &last_data, options)
                .map_err(|e| Failure::Failed(format!("cannot rebuild the earlier versions: {}", out::history_error(&e))))?;
            out.write_all(&delta).map_err(|e| out.failure(&e))?;
            drop(history);
            drop(files);
            let name = out.name.clone();
            out.finish()?;
            if out::summary_wanted(a.quiet, a.verbose) {
                let n = last_data.len() as u64;
                let size = delta.len() as u64;
                say(&format!("wrote {name}: {} -> {} bytes ({} of new) in {}", thousands(n), thousands(size), out::percent(size, n), out::elapsed(start.elapsed())));
            }
            Ok(())
        }
        Command::Decode | Command::Info => {
            let mut out = if a.command == Command::Decode { Some(Output::open(&a.out, Command::Decode, &inputs)?) } else { None };
            let start = Instant::now();
            let data = ndelta::decode_with(&history[..], &last_data, a.decode_options()).map_err(|e| Failure::Failed(decode_error(&e, last, None, a.max_output)))?;
            let Some(mut out) = out.take() else {
                // The version before DELTA: its length describes the delta (a segmented one's
                // segments); given as a delta, it is rebuilt.
                let previous_len = match history.split_last() {
                    Some((ndelta::Version::Delta(delta), previous)) => ndelta::decode_with(previous, delta, a.decode_options())
                        .map_err(|e| Failure::Failed(format!("cannot rebuild the earlier versions: {}", out::history_error(&e))))?
                        .len(),
                    Some((ndelta::Version::Data(data), _)) => data.len(),
                    _ => 0,
                };
                let (layers, features, back) = ndelta::describe(previous_len, &last_data).map_err(|e| Failure::Failed(decode_error(&e, last, None, usize::MAX)))?;
                return print_info(a.json, last_data.len(), Some(data.len()), &layers, &features, back);
            };
            drop(history);
            drop(files);
            out.write_all(&data).map_err(|e| out.failure(&e))?;
            let name = out.name.clone();
            out.finish()?;
            if out::summary_wanted(a.quiet, a.verbose) {
                say(&format!("wrote {name}: {} bytes from a {}-byte delta in {}", thousands(data.len() as u64), thousands(last_data.len() as u64), out::elapsed(start.elapsed())));
            }
            Ok(())
        }
    }
}

/// `decode --list`: every `BASE<TAB>DELTA<TAB>OUT` line of the list (a file, or `-` for stdin)
/// decoded by `--threads` workers (default one per core), each reusing one decoder: a process
/// per small item paid five times its decoding in start-up, page faults and table set-up. Every
/// item is tried; each failure is reported as `LINE: PATH: ERROR`, and its output is not written.
fn decode_list(a: &Args) -> Result<ExitCode, Failure> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let list = a.list.as_deref().unwrap_or(Path::new("-"));
    if a.command != Command::Decode || !a.paths.is_empty() || !a.deltas.is_empty() || a.out != cli::Out::Default {
        return Err(Failure::Usage("--list takes every path from its file: ndelta decode [--threads N] [--max-output SIZE] --list FILE".to_owned(), Some(Command::Decode)));
    }
    let text = if is_stdin(list) {
        read_stdin("the list")?
    } else {
        fs::read(list).map_err(|e| cannot_read("the list", list, &e))?
    };
    let items: Vec<(usize, &[u8])> = text
        .split(|&b| b == b'\n')
        .enumerate()
        .map(|(n, line)| (n + 1, line.strip_suffix(b"\r").unwrap_or(line)))
        .filter(|(_, line)| !line.is_empty())
        .collect();
    let start = Instant::now();
    let threads = a.threads;
    let cores = || std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let workers = if threads == 0 { cores() } else { threads }.min(items.len()).max(1);
    // Several items at once: one thread each.
    let options = ndelta::DecodeOptions::default().threads(if workers > 1 { 1 } else { threads }).max_output(a.max_output);
    let next = AtomicUsize::new(0);
    let failed = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut decoder = ndelta::Decoder::new();
                let mut data = Vec::new();
                while let Some(&(line, item)) = items.get(next.fetch_add(1, Relaxed)) {
                    if let Err(e) = decode_item(list, item, &mut decoder, &mut data, options) {
                        failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((line, e));
                    }
                }
            });
        }
    });
    let mut failed = failed.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    failed.sort_unstable();
    for (line, e) in &failed {
        say(&format!("{line}: {e}"));
    }
    if !failed.is_empty() {
        return Err(Failure::Failed(format!("{} of {} items failed", failed.len(), items.len())));
    }
    if out::summary_wanted(a.quiet, a.verbose) {
        say(&format!("decoded {} items in {}", thousands(items.len() as u64), out::elapsed(start.elapsed())));
    }
    Ok(ExitCode::SUCCESS)
}

/// A path of a `--list` line (bytes as the file system has them on Unix; UTF-8 elsewhere).
#[cfg_attr(unix, allow(clippy::unnecessary_wraps))] // None elsewhere, for paths not in UTF-8
fn list_path(bytes: &[u8]) -> Option<PathBuf> {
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

/// One `BASE<TAB>DELTA<TAB>OUT` item of `list`, decoded with `decoder` into `data` and written:
/// the output only once decoded whole, and put in place only once written whole.
fn decode_item(list: &Path, item: &[u8], decoder: &mut ndelta::Decoder, data: &mut Vec<u8>, options: ndelta::DecodeOptions) -> Result<(), String> {
    let parts: Vec<&[u8]> = item.split(|&b| b == b'\t').collect();
    let [base, delta, out] = parts[..] else {
        return Err(format!("{}: not BASE<TAB>DELTA<TAB>OUT", list.display()));
    };
    let (Some(base), Some(delta), Some(out)) = (list_path(base), list_path(delta), list_path(out)) else {
        return Err(format!("{}: a path is not valid UTF-8", list.display()));
    };
    let mut base_file = sys::open_input(&base).and_then(|(f, len)| sys::input_from(&f, len)).map_err(|e| format!("{}: {}", base.display(), out::why(&e)))?;
    let delta_bytes = sys::open_input(&delta).and_then(|(f, len)| sys::read_from(&f, len)).map_err(|e| format!("{}: {}", delta.display(), out::why(&e)))?;
    decoder.decode_into(&base_file.bytes()[..], &delta_bytes, options, data).map_err(|e| format!("{}: {e}", delta.display()))?;
    drop(base_file);
    out::write_whole(&out, data, &[&base, &delta]).map_err(|why| format!("{}: {why}", out.display()))
}
