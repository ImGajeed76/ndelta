//! The command line: one table of commands and options, from which the arguments are parsed,
//! each command's help is written, unknown names are matched to the nearest known one, and the
//! shell completions are made.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::PathBuf;

use crate::style::Style;

/// The commands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Command {
    Encode,
    Decode,
    Info,
}

/// The commands: name, value, the forms help shows, and what each does.
pub(crate) const COMMANDS: [(&str, Command, &str, &str); 3] = [
    ("encode", Command::Encode, "encode BASE NEW -o DELTA", "write a delta that turns BASE into NEW"),
    ("decode", Command::Decode, "decode BASE DELTA -o NEW", "rebuild NEW from BASE and DELTA"),
    ("info", Command::Info, "info BASE DELTA", "show what DELTA rebuilds and what it needs"),
];

impl Command {
    /// A bit for [`Opt::on`].
    const fn bit(self) -> u8 {
        match self {
            Self::Encode => E,
            Self::Decode => D,
            Self::Info => I,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Encode => "encode",
            Self::Decode => "decode",
            Self::Info => "info",
        }
    }
}

const E: u8 = 1;
const D: u8 = 2;
const I: u8 = 4;
const ALL: u8 = E | D | I;

/// What an option sets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Out,
    Force,
    Delta,
    Threads,
    MaxOutput,
    MaxMemory,
    List,
    Level,
    Stream,
    Layer(Layer),
    ZstdHigh,
    XzHigh,
    NoZstdHigh,
    NoXzHigh,
    Words,
    ZstdAfter,
    BigStreams,
    MaxSlowdown,
    Limit,
    HistoryWindow,
    HistoryBytes,
    HistoryRefs,
    Check,
    Json,
    Quiet,
    Verbose,
    Color,
    Help,
}

/// The encoder's layer switches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Layer {
    Containers,
    Xz,
    Zstd,
    Jvm,
    Corrections,
    Cm,
    Fonts,
    Base64,
    Words,
}

/// An option: its name, the name of its value (if it takes one), the commands it is for, the
/// commands whose help lists it, what it sets, and its help (defaults included), with other
/// wording for some commands (`alt`).
struct Opt {
    name: &'static str,
    value: Option<&'static str>,
    on: u8,
    shown: u8,
    key: Key,
    help: &'static str,
    alt: &'static [(u8, &'static str)],
}

impl Opt {
    /// Its help for `command`.
    fn help_for(&self, command: Command) -> &'static str {
        self.alt.iter().find(|(on, _)| on & command.bit() != 0).map_or(self.help, |a| a.1)
    }
}

/// Every option, in the order help lists them (the layer switches under their own heading). The
/// levels `-0` … `-6` are also options (of encode): help shows them apart.
const OPTS: &[Opt] = &[
    Opt { name: "-o", value: Some("PATH"), on: E | D, shown: E | D, key: Key::Out, alt: &[], help: "write the output to PATH (- for stdout). Default: stdout, but not to a terminal. The file is written whole, then put in place: a failed or interrupted run leaves no file, or the old one as it was" },
    Opt { name: "-f", value: None, on: E | D, shown: E | D, key: Key::Force, alt: &[], help: "replace an existing output file without asking (also --force). Outside a terminal an existing file is refused without it" },
    Opt { name: "--force", value: None, on: E | D, shown: 0, key: Key::Force, alt: &[], help: "the same as -f" },
    Opt { name: "-d", value: Some("DELTA"), on: ALL, shown: ALL, key: Key::Delta, alt: &[], help: "an earlier version of a history, given as the delta that rebuilds it" },
    Opt { name: "--threads", value: Some("N"), on: ALL, shown: ALL, key: Key::Threads, help: "use up to N threads", alt: &[
        (E, "use up to N threads (default: every core); the delta is the same for any N"),
        (D, "use up to N threads (default: one per few milliseconds of decoding work, up to every core)"),
        (I, "use up to N threads to decode after a history (default as for decode)"),
    ] },
    Opt { name: "--max-output", value: Some("SIZE"), on: D | I, shown: D | I, key: Key::MaxOutput, help: "refuse a delta that rebuilds more than SIZE bytes (K, M, G, T for KiB, MiB, GiB, TiB) before decoding it: set with --max-memory for untrusted deltas. Default: no limit", alt: &[
        (I, "refuse a delta that rebuilds more than SIZE bytes (K, M, G, T for KiB, MiB, GiB, TiB) when decoding after a history. Default: no limit"),
    ] },
    Opt { name: "--max-memory", value: Some("SIZE"), on: D | I, shown: D | I, key: Key::MaxMemory, help: "refuse a delta that needs more than SIZE bytes of memory (K, M, G, T for KiB, MiB, GiB, TiB) besides the output, BASE, what the archives in BASE expand to and each thread's fixed tables, before allocating it: expanded archives, the xz and zstd tables to compress them again, copies of BASE made by layers, earlier versions. Set with --max-output for untrusted deltas. Default: no limit", alt: &[
        (I, "refuse a delta that needs more than SIZE bytes of memory (K, M, G, T for KiB, MiB, GiB, TiB) besides the output and fixed tables when decoding after a history. Default: no limit"),
    ] },
    Opt { name: "--list", value: Some("FILE"), on: D, shown: D, key: Key::List, alt: &[], help: "decode each line BASE<TAB>DELTA<TAB>OUT of FILE (- for stdin) in one process, on --threads workers. Every item is tried; a failure is reported as LINE: PATH: ERROR, its output is not written, and the exit status is 1. Outputs are replaced without asking" },
    Opt { name: "--level", value: Some("N"), on: E, shown: E, key: Key::Level, alt: &[], help: "the same as -N" },
    Opt { name: "--stream", value: None, on: E, shown: E, key: Key::Stream, alt: &[], help: "read NEW window by window: bounded memory for huge files, without the archive and executable layers. NEW must be a file" },
    Opt { name: "--xz-high", value: None, on: E, shown: E, key: Key::XzHigh, alt: &[], help: "also expand xz streams (.tar.xz) below -6, as -6 does (from -2: archives are left compressed at -0 and -1): deltas about a tenth of the size, decoded as slowly as xz compresses" },
    Opt { name: "--zstd-high", value: None, on: E, shown: E, key: Key::ZstdHigh, alt: &[], help: "also expand the zstd tool's levels 16-21 (.pkg.tar.zst) below -6, as -6 does: deltas about a third of the size, decoded at a few MB/s" },
    Opt { name: "--no-xz-high", value: None, on: E, shown: E, key: Key::NoXzHigh, alt: &[], help: "-6 without expanding xz streams: decoding at the speed of the other levels" },
    Opt { name: "--no-zstd-high", value: None, on: E, shown: E, key: Key::NoZstdHigh, alt: &[], help: "-6 without expanding the zstd tool's high levels (levels 3 and 4 still are)" },
    Opt { name: "--words", value: None, on: E, shown: E, key: Key::Words, alt: &[], help: "rewrite text with the base's own vocabulary below -5 too, where that makes the delta smaller" },
    Opt { name: "--zstd-after", value: None, on: E, shown: E, key: Key::ZstdAfter, alt: &[], help: "from -1 up, code mostly new binary data (fonts with new outlines) as one zstd frame after the base where clearly smaller, as -2 does" },
    Opt { name: "--big-streams", value: None, on: E, shown: E, key: Key::BigStreams, alt: &[], help: "expand compressed streams of up to 4 GiB of plain text, 4 GiB in all (default 256 MiB, 1 GiB in all; 32-bit builds stay at 256 MiB): smaller deltas of large archives, using a few times their plain size in memory to encode and to decode" },
    Opt { name: "--max-slowdown", value: Some("PCT"), on: E, shown: E, key: Key::MaxSlowdown, alt: &[], help: "take a smaller coding only where it decodes within PCT percent of the fastest one's time (at least 100; none for no cap). Default: 125 at -1 to -3, 150 at -4, 400 at -5, 1000 at -6. -1 to -3 also price slower codings in size; for size first, use -5 or -6 with none" },
    Opt { name: "--limit", value: Some("NAME=VALUE"), on: E, shown: E, key: Key::Limit, alt: &[], help: "raise, lower or remove one of the encoder's limits (below); repeatable" },
    Opt { name: "--history-window", value: Some("N"), on: E, shown: E, key: Key::HistoryWindow, alt: &[], help: "after a history, consider only the last N earlier versions besides the one before (all: every version given, the default). Bounds the encode's time and memory on long histories; a delta may name versions at any distance" },
    Opt { name: "--history-bytes", value: Some("SIZE"), on: E, shown: E, key: Key::HistoryBytes, alt: &[], help: "after a history, consider earlier versions up to SIZE bytes in all, nearest first (K, M, G, T for KiB, MiB, GiB, TiB; all for no limit). Default: 1G, which bounds the encode's memory on huge files" },
    Opt { name: "--history-refs", value: Some("N"), on: E, shown: E, key: Key::HistoryRefs, alt: &[], help: "after a history, name at most N earlier versions besides the one before (all for no limit). Default: 7; each one named costs a little in the delta" },
    Opt { name: "--check", value: None, on: E, shown: E, key: Key::Check, alt: &[], help: "end the delta with a check of the new data (5 bytes): decoded against the wrong base or damaged, it fails instead of giving wrong data; for deltas stored or sent without a hash of their own" },
    Opt { name: "--json", value: None, on: ALL, shown: ALL, key: Key::Json, help: "print one JSON object on stdout, errors too", alt: &[
        (E | D, "print a summary as one JSON object on stdout, errors too (the output must then be a file: -o PATH)"),
        (I, "print one JSON object, errors too: delta_bytes, rebuilds_bytes (null where earlier versions or optional parts are needed), checked, layers, features, versions_needed"),
    ] },
    Opt { name: "-q", value: None, on: ALL, shown: E | D, key: Key::Quiet, alt: &[], help: "no summary line and no notes" },
    Opt { name: "-v", value: None, on: ALL, shown: ALL, key: Key::Verbose, help: "repeated (-vv): what the tool does and why, on stderr (as NDELTA_LOG=debug)", alt: &[
        (E | D, "the summary line also when stderr is not a terminal; -vv also what the tool does and why (as NDELTA_LOG=debug)"),
    ] },
    Opt { name: "--color", value: Some("WHEN"), on: ALL, shown: ALL, key: Key::Color, alt: &[], help: "always, never or auto (the default: color on a terminal, unless NO_COLOR is set)" },
    Opt { name: "-h", value: None, on: ALL, shown: ALL, key: Key::Help, alt: &[], help: "this help (also --help)" },
    Opt { name: "--no-containers", value: None, on: E, shown: E, key: Key::Layer(Layer::Containers), alt: &[], help: "archives and compressed streams left as they are" },
    Opt { name: "--no-xz", value: None, on: E, shown: E, key: Key::Layer(Layer::Xz), alt: &[], help: "xz streams left compressed" },
    Opt { name: "--no-zstd", value: None, on: E, shown: E, key: Key::Layer(Layer::Zstd), alt: &[], help: "zstd frames left compressed" },
    Opt { name: "--no-jvm", value: None, on: E, shown: E, key: Key::Layer(Layer::Jvm), alt: &[], help: "DEX and Java class files not renumbered" },
    Opt { name: "--no-corrections", value: None, on: E, shown: E, key: Key::Layer(Layer::Corrections), alt: &[], help: "only deflate streams zlib wrote are expanded" },
    Opt { name: "--no-cm", value: None, on: E, shown: E, key: Key::Layer(Layer::Cm), alt: &[], help: "-6 without context mixing" },
    Opt { name: "--no-fonts", value: None, on: E, shown: E, key: Key::Layer(Layer::Fonts), alt: &[], help: "TrueType outlines left as they are" },
    Opt { name: "--no-base64", value: None, on: E, shown: E, key: Key::Layer(Layer::Base64), alt: &[], help: "base64 text left encoded" },
    Opt { name: "--no-words", value: None, on: E, shown: E, key: Key::Layer(Layer::Words), alt: &[], help: "-5 and -6 without the base's own vocabulary" },
];

/// Short flags that take no value, which may be combined (`-vq`, `-qf`).
const COMBINABLE: &str = "qvf";

/// Names that are not options but are matched to unknown ones: global options and level flags.
const GLOBAL: [&str; 3] = ["--help", "--version", "--level"];

/// Where the output goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Out {
    /// No `-o`: stdout, unless it is a terminal.
    Default,
    /// `-o -`.
    Stdout,
    File(PathBuf),
}

/// A parsed command line.
#[allow(clippy::struct_excessive_bools)] // independent switches
pub(crate) struct Args {
    pub(crate) command: Command,
    /// Positional arguments (paths; `-` is stdin).
    pub(crate) paths: Vec<PathBuf>,
    /// Which positionals were given with `-d` (deltas of a history).
    pub(crate) deltas: Vec<usize>,
    pub(crate) out: Out,
    pub(crate) level: Option<u8>,
    pub(crate) stream: bool,
    pub(crate) threads: usize,
    pub(crate) max_output: usize,
    pub(crate) max_memory: Option<usize>,
    pub(crate) list: Option<PathBuf>,
    pub(crate) layers_off: Vec<Layer>,
    /// `--xz-high`/`--no-xz-high`, `--zstd-high`/`--no-zstd-high`, `--words`/`--no-words` where given (the last wins).
    pub(crate) zstd_high: Option<bool>,
    pub(crate) xz_high: Option<bool>,
    pub(crate) words: Option<bool>,
    pub(crate) zstd_after: bool,
    pub(crate) big_streams: bool,
    /// `--max-slowdown` where given (`Limit::All`: none).
    pub(crate) max_slowdown: Option<Limit>,
    /// The encoder's limits, with every `--limit` applied, and the names given.
    pub(crate) limits: ndelta::Limits,
    pub(crate) limits_given: Vec<String>,
    /// `--history-window`, `--history-bytes`, `--history-refs` where given.
    pub(crate) history_window: Option<Limit>,
    pub(crate) history_bytes: Option<Limit>,
    pub(crate) history_refs: Option<Limit>,
    pub(crate) check: bool,
    pub(crate) json: bool,
    pub(crate) quiet: bool,
    /// `-v` given this many times (2 and up: debug lines, as `NDELTA_LOG=debug`).
    pub(crate) verbose: u8,
    /// `-f`: replace an existing output without asking.
    pub(crate) force: bool,
    /// Options of another command, accepted as before and ignored: a note each.
    pub(crate) notes: Vec<String>,
}

impl Args {
    /// `command` with nothing given yet.
    fn new(command: Command) -> Self {
        Self {
            command,
            paths: Vec::new(),
            deltas: Vec::new(),
            out: Out::Default,
            level: None,
            stream: false,
            threads: 0,
            max_output: usize::MAX,
            max_memory: None,
            list: None,
            layers_off: Vec::new(),
            zstd_high: None,
            xz_high: None,
            words: None,
            zstd_after: false,
            big_streams: false,
            max_slowdown: None,
            limits: ndelta::Limits::new(),
            limits_given: Vec::new(),
            history_window: None,
            history_bytes: None,
            history_refs: None,
            check: false,
            json: false,
            quiet: false,
            verbose: 0,
            force: false,
            notes: Vec::new(),
        }
    }

    /// The encoder's settings.
    pub(crate) fn options(&self) -> ndelta::Options {
        let mut options = ndelta::Options::level(self.level.unwrap_or(3)).threads(self.threads);
        for layer in &self.layers_off {
            options = match layer {
                Layer::Containers => options.containers(false),
                Layer::Xz => options.xz(false),
                Layer::Zstd => options.zstd(false),
                Layer::Jvm => options.jvm(false),
                Layer::Corrections => options.corrections(false),
                Layer::Cm => options.cm(false),
                Layer::Fonts => options.fonts(false),
                Layer::Base64 => options.base64(false),
                Layer::Words => options.words(false),
            };
        }
        let options = self.xz_high.map_or(options, |on| options.xz_high(on));
        let options = self.zstd_high.map_or(options, |on| options.zstd_high(on));
        let options = self.words.map_or(options, |on| options.words(on));
        let options = if self.zstd_after { options.zstd_after(true) } else { options };
        let options = if self.big_streams { options.big_streams(true) } else { options };
        let options = self.max_slowdown.map_or(options, |cap| options.max_slowdown(cap.value().map(|p| u16::try_from(p).unwrap_or(u16::MAX))));
        let options = if self.limits_given.is_empty() { options } else { options.limits(self.limits) };
        let options = if self.check { options.check(true) } else { options };
        let options = self.history_window.map_or(options, |n| options.history_window(n.value()));
        let options = self.history_bytes.map_or(options, |n| options.history_bytes(n.value()));
        self.history_refs.map_or(options, |n| options.history_refs(n.value()))
    }

    pub(crate) fn decode_options(&self) -> ndelta::DecodeOptions {
        ndelta::DecodeOptions::default().threads(self.threads).max_output(self.max_output).max_memory(self.max_memory)
    }
}

/// A history limit given on the command line: a number, or `all` (none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    At(usize),
    All,
}

impl Limit {
    /// As [`ndelta::Options`] takes it: `None` for no limit.
    pub(crate) const fn value(self) -> Option<usize> {
        match self {
            Self::At(n) => Some(n),
            Self::All => None,
        }
    }
}

/// What the command line asks for.
pub(crate) enum Parsed {
    Run(Box<Args>),
    /// A command's help (or the general help), on stdout.
    Help(Option<Command>),
    Version,
    /// No arguments at all: a short overview, exit status 2.
    Overview,
    /// Hidden: shell completions for the shell named.
    Completions(String),
    /// Hidden: the man page (roff).
    Manpage,
}

/// A usage error: its message, and the command whose help to point to.
pub(crate) struct Usage {
    pub(crate) message: String,
    pub(crate) command: Option<Command>,
}

impl Usage {
    #[cold]
    #[inline(never)]
    pub(crate) fn new(message: impl Into<String>, command: Option<Command>) -> Self {
        Self { message: message.into(), command }
    }
}

/// Whether the arguments ask for JSON (`--json` where an option may be): usage errors are then
/// JSON too.
pub(crate) fn wants_json(args: &[OsString]) -> bool {
    option_places(args).any(|a| a == "--json")
}

/// The arguments in an option's place: not the value of an option that takes one (`-o -h`
/// writes a file named -h), nothing after `--`.
fn option_places(args: &[OsString]) -> impl Iterator<Item = &str> {
    let mut value_next = false;
    args.iter().map(|a| a.to_str().unwrap_or("")).take_while(|&a| a != "--").filter(move |&a| {
        if std::mem::take(&mut value_next) {
            return false;
        }
        if !a.starts_with('-') || a == "-" {
            return false;
        }
        value_next = !a.contains('=') && OPTS.iter().any(|o| o.name == a && o.value.is_some());
        true
    })
}

/// Splits `arg` at its first `=`, returning the UTF-8 option name before `=` and the raw OS
/// value after it (so `--list=<non-utf8>` keeps raw path bytes without `unsafe`).
fn split_option_eq(arg: &std::ffi::OsStr) -> Option<(String, OsString)> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = arg.as_bytes();
        let eq = bytes.iter().position(|&b| b == b'=')?;
        let name = std::str::from_utf8(&bytes[..eq]).ok()?;
        Some((name.to_owned(), std::ffi::OsStr::from_bytes(&bytes[eq + 1..]).to_os_string()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = arg.encode_wide().collect();
        let eq = wide.iter().position(|&w| w == u16::from(b'='))?;
        let name = String::from_utf16(&wide[..eq]).ok()?;
        Some((name, OsString::from_wide(&wide[eq + 1..])))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let (name, value) = arg.to_str()?.split_once('=')?;
        Some((name.to_owned(), OsString::from(value)))
    }
}

/// `--color WHEN` and `--color=WHEN`, wherever an option may be (also before the command), taken
/// out of the arguments: color is decided before anything is parsed or printed. The last one wins.
pub(crate) fn take_color(args: &mut Vec<OsString>) -> Result<Option<crate::style::When>, Usage> {
    let mut when = None;
    let mut k = 0;
    let mut value_next = false;
    while k < args.len() {
        if args[k] == "--" {
            break;
        }
        if std::mem::take(&mut value_next) {
            k += 1;
            continue;
        }
        if let Some((name, val)) = split_option_eq(&args[k]).filter(|(n, _)| n == "--color") {
            let _ = name;
            args.remove(k);
            let v = val.to_string_lossy();
            when = Some(crate::style::When::parse(&v).ok_or_else(|| Usage::new(format!("--color takes always, never or auto, not '{v}'"), None))?);
            continue;
        }
        let a = args[k].to_str().unwrap_or("");
        if !a.starts_with('-') || a == "-" {
            k += 1;
            continue;
        }
        if a == "--color" {
            if k + 1 >= args.len() {
                return Err(Usage::new("--color needs always, never or auto", None));
            }
            let v = args.remove(k + 1);
            args.remove(k);
            let v = v.to_string_lossy();
            when = Some(crate::style::When::parse(&v).ok_or_else(|| Usage::new(format!("--color takes always, never or auto, not '{v}'"), None))?);
            continue;
        }
        value_next = !a.contains('=') && OPTS.iter().any(|o| o.name == a && o.value.is_some());
        k += 1;
    }
    Ok(when)
}

/// Combined short flags (`-vq`) as separate ones, where an option may be.
fn expand_short(args: Vec<OsString>) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut value_next = false;
    let mut options_end = false;
    for arg in args {
        let a = arg.to_str().unwrap_or("");
        if options_end || std::mem::take(&mut value_next) {
            out.push(arg);
            continue;
        }
        if a == "--" {
            options_end = true;
        } else if a.len() > 2 && a.starts_with('-') && !a.starts_with("--") && a[1..].chars().all(|c| COMBINABLE.contains(c)) {
            out.extend(a[1..].chars().map(|c| OsString::from(format!("-{c}"))));
            continue;
        } else {
            value_next = !a.contains('=') && OPTS.iter().any(|o| o.name == a && o.value.is_some());
        }
        out.push(arg);
    }
    out
}

/// Parses the arguments (without the program name).
pub(crate) fn parse(args: Vec<OsString>) -> Result<Parsed, Usage> {
    let Some(first) = args.first() else { return Ok(Parsed::Overview) };
    let first = first.to_str().unwrap_or("");
    let command = COMMANDS.iter().find(|c| c.0 == first).map(|c| c.1);
    // Help in any option's place wins, whatever else is there.
    if option_places(&args).any(|a| a == "-h" || a == "--help") {
        return Ok(Parsed::Help(command));
    }
    let Some(command) = command else {
        return match first {
            "-V" | "--version" => Ok(Parsed::Version),
            "help" => match args.get(1).and_then(|a| a.to_str()) {
                None => Ok(Parsed::Help(None)),
                Some(name) => COMMANDS
                    .iter()
                    .find(|c| c.0 == name)
                    .map(|c| Parsed::Help(Some(c.1)))
                    .ok_or_else(|| unknown_command(name)),
            },
            "completions" => Ok(Parsed::Completions(args.get(1).and_then(|a| a.to_str()).unwrap_or("").to_owned())),
            "manpage" => Ok(Parsed::Manpage),
            _ if first.starts_with('-') => Err(unknown_option(first, None)),
            _ => Err(unknown_command(&args[0].to_string_lossy())),
        };
    };
    let mut a = Args::new(command);
    // The environment's settings, which options override.
    let mut threads_arg: Option<usize> = None;
    if std::env::var("NDELTA_LOG").is_ok_and(|v| matches!(v.as_str(), "debug" | "trace")) {
        a.verbose = 2;
    }
    let mut it = expand_short(args).into_iter().skip(1);
    let mut options_end = false;
    while let Some(arg) = it.next() {
        if !options_end && arg == "--" {
            options_end = true;
            continue;
        }
        let option = if options_end {
            None
        } else if let Some((name, value)) = split_option_eq(&arg).filter(|(n, _)| n.starts_with("--")) {
            Some((name, Some(value)))
        } else {
            arg.to_str().filter(|t| t.len() > 1 && t.starts_with('-')).map(|t| (t.to_owned(), None))
        };
        let Some((name, inline)) = option else {
            a.paths.push(arg.into());
            continue;
        };
        // -0 … -9: levels (of encode).
        if inline.is_none()
            && let Some(digit) = name.strip_prefix('-').filter(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_digit())
        {
            if command == Command::Encode {
                set_level(&mut a, digit, command)?;
            } else {
                a.notes.push(no_effect(&name, command));
            }
            continue;
        }
        let Some(opt) = OPTS.iter().find(|o| o.name == name) else {
            return Err(unknown_option(&name, Some(command)));
        };
        let value = match (opt.value, inline) {
            (None, Some(_)) => return Err(Usage::new(format!("{name} takes no value"), Some(command))),
            (None, None) => None,
            (Some(_), Some(v)) => Some(v),
            (Some(what), None) => Some(it.next().ok_or_else(|| Usage::new(format!("{name} needs {}", article(what)), Some(command)))?),
        };
        // Another command's option: accepted and ignored, as before, with a note.
        if opt.on & command.bit() == 0 {
            a.notes.push(no_effect(&name, command));
            continue;
        }
        set(&mut a, &mut threads_arg, opt.key, &name, value)?;
    }
    a.threads = match threads_arg {
        Some(n) => n,
        None => match std::env::var_os("NDELTA_THREADS").filter(|v| !v.is_empty()) {
            Some(v) => {
                let v = v.to_string_lossy();
                v.trim().parse().map_err(|_| Usage::new(format!("NDELTA_THREADS: not a number: {v}"), Some(command)))?
            }
            None => 0,
        },
    };
    Ok(Parsed::Run(Box::new(a)))
}

/// Applies option `key` (named `name`) with its value to `a`.
fn set(a: &mut Args, threads_arg: &mut Option<usize>, key: Key, name: &str, value: Option<OsString>) -> Result<(), Usage> {
    let command = a.command;
    let utf8 = |v: &OsString| v.to_str().map(str::to_owned).ok_or_else(|| Usage::new(format!("{name}: not a valid value"), Some(command)));
    {
        match key {
            Key::Out => {
                let v = value.unwrap_or_default();
                a.out = if v == "-" { Out::Stdout } else { Out::File(v.into()) };
            }
            Key::Delta => {
                a.deltas.push(a.paths.len());
                a.paths.push(value.unwrap_or_default().into());
            }
            Key::Threads => {
                let v = utf8(&value.unwrap_or_default())?;
                *threads_arg = Some(v.parse().map_err(|_| Usage::new(format!("--threads: not a number: {v}"), Some(command)))?);
            }
            Key::MaxOutput => {
                let v = utf8(&value.unwrap_or_default())?;
                a.max_output = size(&v).ok_or_else(|| Usage::new(format!("--max-output: not a size: {v} (bytes, or with K, M, G or T)"), Some(command)))?;
            }
            Key::MaxMemory => {
                let v = utf8(&value.unwrap_or_default())?;
                a.max_memory = Some(size(&v).ok_or_else(|| Usage::new(format!("--max-memory: not a size: {v} (bytes, or with K, M, G or T)"), Some(command)))?);
            }
            Key::List => a.list = Some(value.unwrap_or_default().into()),
            Key::Level => {
                let v = utf8(&value.unwrap_or_default())?;
                set_level(a, &v, command)?;
            }
            Key::Stream => a.stream = true,
            Key::Layer(Layer::Words) => a.words = Some(false),
            Key::Layer(layer) => a.layers_off.push(layer),
            Key::ZstdHigh => a.zstd_high = Some(true),
            Key::XzHigh => a.xz_high = Some(true),
            Key::NoZstdHigh => a.zstd_high = Some(false),
            Key::NoXzHigh => a.xz_high = Some(false),
            Key::Words => a.words = Some(true),
            Key::ZstdAfter => a.zstd_after = true,
            Key::BigStreams => a.big_streams = true,
            Key::MaxSlowdown => {
                let v = utf8(&value.unwrap_or_default())?;
                a.max_slowdown = Some(if v == "none" {
                    Limit::All
                } else {
                    Limit::At(v.parse::<u16>().ok().filter(|&p| p >= 100).ok_or_else(|| Usage::new(format!("--max-slowdown: a percentage from 100 to 65535, or none, not {v}"), Some(command)))?.into())
                });
            }
            Key::Limit => {
                let v = utf8(&value.unwrap_or_default())?;
                set_limit(a, &v)?;
            }
            Key::HistoryWindow | Key::HistoryRefs => {
                let v = utf8(&value.unwrap_or_default())?;
                let name = if key == Key::HistoryWindow { "--history-window" } else { "--history-refs" };
                let n = if v == "all" { Limit::All } else { Limit::At(v.parse().map_err(|_| Usage::new(format!("{name}: not a number: {v} (or all)"), Some(command)))?) };
                if key == Key::HistoryWindow { a.history_window = Some(n) } else { a.history_refs = Some(n) }
            }
            Key::HistoryBytes => {
                let v = utf8(&value.unwrap_or_default())?;
                let n = if v == "all" { Limit::All } else { Limit::At(size(&v).ok_or_else(|| Usage::new(format!("--history-bytes: not a size: {v} (bytes, or with K, M, G or T; or all)"), Some(command)))?) };
                a.history_bytes = Some(n);
            }
            Key::Check => a.check = true,
            Key::Json => a.json = true,
            Key::Quiet => a.quiet = true,
            Key::Verbose => a.verbose = a.verbose.saturating_add(1),
            Key::Force => a.force = true,
            // Taken out before parsing ([`take_color`]).
            Key::Color => {}
            Key::Help => unreachable!("help is taken first"),
        }
    }
    Ok(())
}

/// `--limit NAME=VALUE`: the limit named set to VALUE (a size with K, M, G or T, a number, or
/// `none`), within its range.
fn set_limit(a: &mut Args, text: &str) -> Result<(), Usage> {
    let command = Some(a.command);
    let names = || ndelta::Limits::ALL.iter().map(|l| l.name).collect::<Vec<_>>().join(", ");
    let Some((name, value)) = text.split_once('=') else {
        return Err(Usage::new(format!("--limit takes NAME=VALUE, not '{text}' (names: {})", names()), command));
    };
    let Some(limit) = ndelta::Limits::ALL.iter().find(|l| l.name == name) else {
        let hint = nearest(name, ndelta::Limits::ALL.iter().map(|l| l.name)).map_or_else(String::new, |n| format!(" (did you mean {n}?)"));
        return Err(Usage::new(format!("--limit: no limit named '{name}'{hint}"), command));
    };
    let parsed = if value == "none" {
        None
    } else if limit.bytes {
        // Past the address space (32-bit targets): as large as it goes.
        Some(size_u64(value).ok_or_else(|| Usage::new(format!("--limit {name}: not a size: {value} (bytes, or with K, M, G or T; or none)"), command))?.min(u64::try_from(usize::MAX).unwrap_or(u64::MAX)))
    } else {
        Some(value.parse::<u64>().map_err(|_| Usage::new(format!("--limit {name}: not a number: {value}"), command))?)
    };
    let range = |(lo, hi): (u64, u64)| {
        let show = |n: u64| if limit.bytes { human(n) } else { n.to_string() };
        if hi == u64::MAX { format!("at least {}", show(lo)) } else { format!("{} to {}", show(lo), show(hi)) }
    };
    a.limits = a.limits.set(name, parsed).map_err(|e| {
        let why = match e {
            ndelta::LimitError::NotRemovable => format!("cannot be none: {}", range(limit.range)),
            _ => format!("{value} is outside {}", range(limit.range)),
        };
        Usage::new(format!("--limit {name}: {why}"), command)
    })?;
    a.limits_given.push(text.to_owned());
    Ok(())
}

/// A size as help and errors write it: whole KiB, MiB, GiB or TiB where it is one.
fn human(n: u64) -> String {
    for (shift, unit) in [(40, "T"), (30, "G"), (20, "M"), (10, "K")] {
        if n >= 1 << shift && n.trailing_zeros() >= shift {
            return format!("{}{unit}", n >> shift);
        }
    }
    n.to_string()
}

#[cold]
#[inline(never)]
fn no_effect(name: &str, command: Command) -> String {
    format!("{name} has no effect on {}", command.name())
}

fn set_level(a: &mut Args, digits: &str, command: Command) -> Result<(), Usage> {
    match digits.parse::<u8>() {
        Ok(level @ 0..=6) => {
            a.level = Some(level);
            Ok(())
        }
        _ => Err(Usage::new(format!("no level {digits}: the levels are -0 to -6"), Some(command))),
    }
}

#[cold]
#[inline(never)]
fn article(what: &str) -> String {
    match what {
        "N" => "a number".to_owned(),
        "SIZE" => "a size".to_owned(),
        "PATH" | "FILE" => format!("a {} (- for std{})", what.to_ascii_lowercase(), if what == "PATH" { "out" } else { "in" }),
        _ => format!("a {}", what.to_ascii_lowercase()),
    }
}

/// A byte count, with an optional K, M, G or T suffix (powers of 1024); past the address space
/// (on 32-bit targets) as large as it goes, which no input reaches.
fn size(s: &str) -> Option<usize> {
    Some(usize::try_from(size_u64(s)?).unwrap_or(usize::MAX))
}

/// [`size`] as a 64-bit count.
fn size_u64(s: &str) -> Option<u64> {
    let (digits, shift) = match s.as_bytes().last()? {
        b'K' | b'k' => (&s[..s.len() - 1], 10),
        b'M' | b'm' => (&s[..s.len() - 1], 20),
        b'G' | b'g' => (&s[..s.len() - 1], 30),
        b'T' | b't' => (&s[..s.len() - 1], 40),
        _ => (s, 0),
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

#[cold]
#[inline(never)]
fn unknown_option(name: &str, command: Option<Command>) -> Usage {
    let known = OPTS.iter().filter(|o| command.is_none_or(|c| o.on & c.bit() != 0)).map(|o| o.name).chain(GLOBAL);
    let hint = nearest(name, known).map_or_else(String::new, |n| format!(" (did you mean {n}?)"));
    Usage::new(format!("unknown option {name}{hint}"), command)
}

#[cold]
#[inline(never)]
fn unknown_command(name: &str) -> Usage {
    let hint = nearest(name, COMMANDS.iter().map(|c| c.0).chain(["help"])).map_or_else(String::new, |n| format!(" (did you mean {n}?)"));
    Usage::new(format!("unknown command '{name}'{hint}"), None)
}

/// The known name nearest to `name` by edit distance, if near enough to be a slip (at most a
/// third of its length, and at least one edit).
#[cold]
#[inline(never)]
pub(crate) fn nearest<'a>(name: &str, known: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let limit = (name.chars().count() / 3).max(1);
    known.map(|k| (distance(name, k), k)).filter(|&(d, _)| d <= limit).min_by_key(|&(d, _)| d).map(|(_, k)| k)
}

/// Levenshtein distance, with a swap of two neighbours as one edit.
#[cold]
#[inline(never)]
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

/// Help's width: every line fits an 80-column terminal.
pub(crate) const WIDTH: usize = 79;

/// The exit statuses, as help states them.
const EXIT: (&str, &str) = ("Exit status:", "0 done, 1 failed (an input, the delta or the output), 2 usage error.");

/// The environment, as help states it.
const ENV: (&str, &str) = (
    "Environment:",
    "NDELTA_COLOR (as --color), NDELTA_THREADS (as --threads), NDELTA_LOG=debug (as -vv), NO_COLOR, CLICOLOR_FORCE. Options win over the environment. There is no config file: what a command does never depends on hidden per-user settings.",
);

/// A help screen being written: plain text wrapped at [`WIDTH`], styled where `st` is on.
struct Page {
    s: String,
    st: Style,
}

impl Page {
    const fn new(st: Style) -> Self {
        Self { s: String::new(), st }
    }

    fn line(&mut self, text: &str) {
        self.s.push_str(text);
        self.s.push('\n');
    }

    fn blank(&mut self) {
        self.s.push('\n');
    }

    fn heading(&mut self, text: &str) {
        let t = self.st.bold(text);
        self.line(&t);
    }

    /// A paragraph, wrapped; `label` (bold) starts it.
    fn para(&mut self, label: &str, text: &str) {
        let joined = if label.is_empty() { text.to_owned() } else { format!("{label} {text}") };
        let wrapped = wrap(&joined, 0, 0, WIDTH);
        let styled = if label.is_empty() { wrapped } else { format!("{}{}", self.st.bold(label), &wrapped[label.len()..]) };
        self.line(&styled);
    }

    /// `  LEFT  RIGHT`: `left` (styled, `left_width` columns), then `right` from column `col`,
    /// wrapped with a hanging indent (dim where `dim`). A left side too wide puts `right` on the
    /// next line.
    fn row(&mut self, left: &str, left_width: usize, col: usize, right: &str, dim: bool) {
        let mut l = format!("  {left}");
        if right.is_empty() {
            self.line(&l);
            return;
        }
        let used = 2 + left_width;
        if used + 1 > col {
            self.line(&l);
            l = " ".repeat(col);
        } else {
            l.push_str(&" ".repeat(col - used));
        }
        let wrapped = wrap(right, col, col, WIDTH);
        let styled: Vec<String> = wrapped
            .split('\n')
            .map(|line| {
                let body = line.trim_start();
                let pad = &line[..line.len() - body.len()];
                format!("{pad}{}", if dim { self.st.dim(body) } else { body.to_owned() })
            })
            .collect();
        l.push_str(&styled.join("\n"));
        self.line(&l);
    }
}

/// Command-line text styled: `ndelta`, command names and options as such, placeholders (`BASE`,
/// `EARLIER...`, `<command>`) underlined.
fn code(st: Style, text: &str) -> String {
    let token = |t: &str| -> String {
        let core = t.trim_start_matches('[').trim_end_matches(']');
        let (pre, post) = (&t[..t.len() - t.trim_start_matches('[').len()], &t[t.trim_end_matches(']').len()..]);
        let name = core.trim_end_matches("...");
        let styled = if core == "ndelta" || COMMANDS.iter().any(|c| c.0 == core) || (core.starts_with('-') && core.len() > 1) {
            st.flag(core)
        } else if (!name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase())) || (core.starts_with('<') && core.ends_with('>')) {
            st.underline(core)
        } else {
            core.to_owned()
        };
        format!("{pre}{styled}{post}")
    };
    text.split(' ').map(token).collect::<Vec<_>>().join(" ")
}

/// `ndelta` alone: a few lines, then exit status 2.
#[cold]
#[inline(never)]
pub(crate) fn overview(st: Style) -> String {
    let mut p = Page::new(st);
    p.para("", "ndelta: small patches that rebuild a new version of a file from an old one.");
    p.blank();
    let width = COMMANDS.iter().map(|c| c.2.len()).max().unwrap_or(0) + 7;
    for (_, _, form, what) in COMMANDS {
        p.row(&code(st, &format!("ndelta {form}")), form.len() + 7, width + 5, what, false);
    }
    p.blank();
    p.para("", "Try 'ndelta --help' for more, or 'ndelta <command> --help'.");
    p.s
}

/// `ndelta --help`: one screen.
#[cold]
#[inline(never)]
pub(crate) fn help(st: Style) -> String {
    let mut p = Page::new(st);
    p.para("", "ndelta: delta compression built for text, usable for anything. Given an old version of a file (the base) and a new one, it writes a small delta that rebuilds the new version from the base.");
    p.blank();
    let usage = format!("{} {}", st.bold("Usage:"), code(st, "ndelta <command> [options] ..."));
    p.line(&usage);
    p.blank();
    p.heading("Commands:");
    let width = COMMANDS.iter().map(|c| c.2.len()).max().unwrap_or(0);
    for (_, _, form, what) in COMMANDS {
        p.row(&code(st, form), form.len(), width + 5, what, false);
    }
    p.blank();
    p.heading("Examples:");
    examples(&mut p, &[
        ("ndelta encode old.txt new.txt -o patch", "level 3, the default (-0 to -6)"),
        ("ndelta decode old.txt patch -o new.txt", ""),
        ("ndelta decode --list items.txt", "many deltas in one process"),
    ]);
    p.blank();
    p.para("", "Each command also takes a history (EARLIER... before NEW or DELTA); 'ndelta <command> --help' lists its options, 'ndelta --version' prints the version.");
    p.blank();
    p.para(ENV.0, "NDELTA_COLOR, NDELTA_THREADS, NDELTA_LOG=debug (as --color, --threads, -vv; options win). No config file: nothing depends on hidden settings.");
    p.blank();
    p.para(EXIT.0, "0 done, 1 failed, 2 usage error.");
    p.s
}

/// Example command lines, their notes dim and aligned.
fn examples(p: &mut Page, rows: &[(&str, &str)]) {
    let width = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
    for &(command, note) in rows {
        p.row(command, command.len(), width + 5, note, true);
    }
}

/// A command's help: forms, examples, then its options with their defaults.
#[cold]
#[inline(never)]
pub(crate) fn command_help(command: Command, st: Style) -> String {
    let mut p = Page::new(st);
    let forms: &[&str] = match command {
        Command::Encode => &["ndelta encode [options] BASE NEW [-o DELTA]", "ndelta encode [options] EARLIER... NEW [-o DELTA]"],
        Command::Decode => &[
            "ndelta decode [options] BASE DELTA [-o NEW]",
            "ndelta decode [options] EARLIER... DELTA [-o NEW]",
            "ndelta decode [options] --list FILE",
        ],
        Command::Info => &["ndelta info [options] BASE DELTA", "ndelta info [options] EARLIER... DELTA"],
    };
    for (k, form) in forms.iter().enumerate() {
        let label = if k == 0 { st.bold("Usage:") } else { "      ".to_owned() };
        p.line(&format!("{label} {}", code(st, form)));
    }
    p.blank();
    match command {
        Command::Encode => {
            p.para("", "Writes a delta that turns BASE into NEW, or that rebuilds NEW after a history.");
            p.blank();
            p.heading("Examples:");
            examples(&mut p, &[
                ("ndelta encode old.txt new.txt -o patch", ""),
                ("ndelta encode -5 v1.tar v2.tar -o v2.nd", "smaller, slower to encode"),
                ("ndelta encode v1.txt -d d2 v3.txt v4.txt -o d4", "after a history"),
                ("ndelta encode old.bin - -o patch < new.bin", "NEW from stdin"),
            ]);
            p.blank();
            p.heading("Levels (the decoder does not need to know the level):");
            for (level, what) in LEVELS {
                p.row(&st.bold(level), 2, 6, what, false);
            }
            p.blank();
            p.para("History:", "EARLIER are the versions before NEW, oldest first, each a file or -d DELTA (the delta that rebuilds it from those before). The encoder considers every version given (or the last N, --history-window) and the delta may copy from any it names, at any distance (the other parent of a merge: list it before the parent merged into). NEW may be - (stdin).");
        }
        Command::Decode => {
            p.para("", "Rebuilds NEW from BASE and DELTA, or after a history.");
            p.blank();
            p.heading("Examples:");
            examples(&mut p, &[
                ("ndelta decode old.txt patch -o new.txt", ""),
                ("ndelta decode v1.txt -d d2 v3.txt d4 -o v4.txt", "after a history"),
                ("ndelta decode --list items.txt", "many deltas in one process"),
                ("curl -s URL | ndelta decode old.bin - -o new.bin", "DELTA from stdin"),
            ]);
            p.blank();
            p.para("History:", "EARLIER are the versions before, oldest first, each a file or -d DELTA. The history must end with the versions the encoder had; only those needed are rebuilt, and an error says how many are missing ('ndelta info' tells). DELTA may be - (stdin).");
        }
        Command::Info => {
            p.para("", "Shows the size DELTA rebuilds, how it is coded, and what a decoder needs for it: optional parts (cargo features) and earlier versions. After a history it decodes the delta to tell its size.");
            p.blank();
            p.heading("Examples:");
            examples(&mut p, &[("ndelta info old.txt patch", ""), ("ndelta info --json old.txt patch", "one JSON object, for scripts")]);
        }
    }
    p.blank();
    p.heading("Options:");
    let shown = |o: &&Opt| o.shown & command.bit() != 0;
    for opt in OPTS.iter().filter(shown).filter(|o| !matches!(o.key, Key::Layer(_))) {
        option_row(&mut p, opt, command);
    }
    if command == Command::Encode {
        p.blank();
        p.heading("For decoders built without a part (--no-PART; ndelta info names the parts):");
        for opt in OPTS.iter().filter(shown).filter(|o| matches!(o.key, Key::Layer(_))) {
            option_row(&mut p, opt, command);
        }
        p.blank();
        p.heading("Limits (--limit NAME=VALUE; sizes with K, M, G, T; * takes none):");
        p.para("", "Each bounds encoding time or memory, never what a delta can hold; the defaults are what the levels were tuned with.");
        for limit in ndelta::Limits::ALL {
            let mark = if limit.none { "*" } else { "" };
            p.row(&format!("{}{mark}", limit.name), limit.name.len() + mark.len(), LIMIT_COLUMN, &format!("{} (default {})", limit.about, limit.default), false);
        }
    }
    p.blank();
    p.para(EXIT.0, EXIT.1);
    p.s
}

/// The levels, as encode's help lists them.
const LEVELS: [(&str, &str); 7] = [
    ("-0", "fastest decoding (raw)"),
    ("-1", "fastest of the compressed levels"),
    ("-2", "as -3, with text coded for fast decoding"),
    ("-3", "the default"),
    ("-4", "between -3 and -5: faster to encode than -5, faster to decode on fonts and images"),
    ("-5", "small"),
    ("-6", "smallest, slower to decode; also expands xz streams and the zstd tool's high levels (see --xz-high, --zstd-high)"),
];

/// Where option descriptions start.
const OPTION_COLUMN: usize = 20;

/// Where limit descriptions start (after the longest name).
const LIMIT_COLUMN: usize = 25;

fn option_row(p: &mut Page, opt: &Opt, command: Command) {
    let head = match opt.value {
        Some(v) => format!("{} {v}", opt.name),
        None => opt.name.to_owned(),
    };
    let styled = code(p.st, &head);
    p.row(&styled, head.len(), OPTION_COLUMN, opt.help_for(command), false);
}

/// `text` wrapped at word boundaries to `width` columns, continuation lines indented by
/// `indent`, the first line starting at column `start`.
fn wrap(text: &str, start: usize, indent: usize, width: usize) -> String {
    crate::style::wrap(text, start, indent, width)
}

/// Hidden `ndelta manpage`: a man page (roff) from the same table.
#[cold]
#[inline(never)]
pub(crate) fn manpage() -> String {
    let esc = |t: &str| {
        let t = t.replace('\\', "\\e").replace('-', "\\-");
        if t.starts_with('.') || t.starts_with('\'') { format!("\\&{t}") } else { t }
    };
    let mut s = String::new();
    let _ = writeln!(s, ".TH NDELTA 1 \"\" \"ndelta {}\" \"User Commands\"", env!("CARGO_PKG_VERSION"));
    s.push_str(".SH NAME\nndelta \\- delta compression built for text, usable for anything\n.SH SYNOPSIS\n");
    for (name, command, ..) in COMMANDS {
        let last = if command == Command::Encode { "NEW" } else { "DELTA" };
        let out = if command == Command::Info { "" } else if command == Command::Encode { " [\\fB\\-o\\fR \\fIDELTA\\fR]" } else { " [\\fB\\-o\\fR \\fINEW\\fR]" };
        let _ = writeln!(s, ".B ndelta {name}\n[\\fIoptions\\fR] \\fIBASE\\fR \\fI{last}\\fR{out}\n.br");
        let _ = writeln!(s, ".B ndelta {name}\n[\\fIoptions\\fR] \\fIEARLIER...\\fR \\fI{last}\\fR{out}\n.br");
        if command == Command::Decode {
            s.push_str(".B ndelta decode\n[\\fIoptions\\fR] \\fB\\-\\-list\\fR \\fIFILE\\fR\n.br\n");
        }
    }
    s.push_str(".SH DESCRIPTION\nGiven an old version of a file (the base) and a new one, ndelta writes a small delta that rebuilds the new version from the base.\n.SH COMMANDS\n");
    for (_, _, form, what) in COMMANDS {
        let _ = writeln!(s, ".TP\n.B {}\n{}", esc(form), esc(what));
    }
    for (name, command, ..) in COMMANDS {
        let _ = writeln!(s, ".SH OPTIONS OF {}", name.to_ascii_uppercase());
        if command == Command::Encode {
            for (level, what) in LEVELS {
                let _ = writeln!(s, ".TP\n.B {}\n{}", esc(level), esc(what));
            }
        }
        for opt in OPTS.iter().filter(|o| o.shown & command.bit() != 0) {
            let head = opt.value.map_or_else(|| format!(".B {}", esc(opt.name)), |v| format!(".BI {} \" {}\"", esc(opt.name), v));
            let _ = writeln!(s, ".TP\n{head}\n{}", esc(opt.help_for(command)));
        }
    }
    s.push_str(".SH LIMITS\nThe encoder's limits, for \\fB\\-\\-limit\\fR \\fINAME\\fR=\\fIVALUE\\fR (sizes with K, M, G or T; \\fBnone\\fR removes those marked *). Each bounds encoding time or memory, never what a delta can hold.\n");
    for limit in ndelta::Limits::ALL {
        let mark = if limit.none { "*" } else { "" };
        let _ = writeln!(s, ".TP\n.B {}{mark}\n{} (default {})", esc(limit.name), esc(limit.about), limit.default);
    }
    let _ = writeln!(s, ".SH ENVIRONMENT\n{}\n.SH EXIT STATUS\n{}", esc(ENV.1), esc(EXIT.1));
    s
}

/// Hidden `ndelta completions bash|zsh|fish`: completions from the same table.
#[cold]
#[inline(never)]
pub(crate) fn completions(shell: &str) -> Option<String> {
    let commands: Vec<&str> = COMMANDS.iter().map(|c| c.0).collect();
    let opts = |c: Command| OPTS.iter().filter(move |o| o.on & c.bit() != 0);
    let mut s = String::new();
    match shell {
        "bash" => {
            s.push_str("_ndelta() {\n  local cur=${COMP_WORDS[COMP_CWORD]}\n  if [ \"$COMP_CWORD\" -eq 1 ]; then\n");
            let _ = writeln!(s, "    COMPREPLY=($(compgen -W \"{} --help --version\" -- \"$cur\")); return", commands.join(" "));
            s.push_str("  fi\n  case \"$cur\" in -*) ;; *) COMPREPLY=($(compgen -f -- \"$cur\")); return;; esac\n  case \"${COMP_WORDS[1]}\" in\n");
            for (name, c, ..) in COMMANDS {
                let mut words: Vec<&str> = opts(c).map(|o| o.name).collect();
                if c == Command::Encode {
                    words.extend(["-0", "-1", "-2", "-3", "-4", "-5", "-6"]);
                }
                let _ = writeln!(s, "    {name}) COMPREPLY=($(compgen -W \"{} --help\" -- \"$cur\"));;", words.join(" "));
            }
            s.push_str("  esac\n}\ncomplete -o default -F _ndelta ndelta\n");
        }
        "zsh" => {
            s.push_str("#compdef ndelta\n_ndelta() {\n  if (( CURRENT == 2 )); then\n");
            let _ = writeln!(s, "    _values command {}", commands.join(" "));
            s.push_str("    return\n  fi\n  case $words[2] in\n");
            for (name, c, ..) in COMMANDS {
                let mut specs: Vec<String> = Vec::new();
                if c == Command::Encode {
                    for (level, what) in LEVELS {
                        specs.push(format!("'{level}[{}]'", first_clause(what)));
                    }
                }
                for o in opts(c) {
                    let desc = first_clause(o.help);
                    let spec = match (o.key, o.value) {
                        (Key::Color, Some(v)) => format!("'{}[{desc}]:{}:(always never auto)'", o.name, v.to_ascii_lowercase()),
                        (Key::Level, Some(v)) => format!("'{}[{desc}]:{}:(0 1 2 3 4 5 6)'", o.name, v.to_ascii_lowercase()),
                        (_, Some(v @ ("PATH" | "FILE" | "DELTA"))) => format!("'{}[{desc}]:{}:_files'", o.name, v.to_ascii_lowercase()),
                        (_, Some(v)) => format!("'{}[{desc}]:{}: '", o.name, v.to_ascii_lowercase()),
                        (_, None) => format!("'{}[{desc}]'", o.name),
                    };
                    specs.push(spec);
                }
                let _ = writeln!(s, "    {name}) _arguments {} '*:file:_files';;", specs.join(" "));
            }
            s.push_str("  esac\n}\ncompdef _ndelta ndelta\n");
        }
        "fish" => {
            for (name, _, _, what) in COMMANDS {
                let _ = writeln!(s, "complete -c ndelta -n __fish_use_subcommand -a {name} -d '{what}'");
            }
            for (name, c, ..) in COMMANDS {
                if c == Command::Encode {
                    for (level, what) in LEVELS {
                        let _ = writeln!(s, "complete -c ndelta -n '__fish_seen_subcommand_from {name}' -s {} -d '{}'", &level[1..], first_clause(what));
                    }
                }
                for o in opts(c) {
                    let flag = o.name.strip_prefix("--").map_or_else(|| format!("-s {}", &o.name[1..]), |long| format!("-l {long}"));
                    let extra = match (o.key, o.value) {
                        (Key::Color, Some(_)) => " -x -a 'always never auto'",
                        (Key::Level, Some(_)) => " -x -a '0 1 2 3 4 5 6'",
                        (_, Some("PATH" | "FILE" | "DELTA")) => " -r",
                        (_, Some(_)) => " -x",
                        (_, None) => "",
                    };
                    let _ = writeln!(s, "complete -c ndelta -n '__fish_seen_subcommand_from {name}' {flag}{extra} -d '{}'", first_clause(o.help));
                }
            }
        }
        _ => return None,
    }
    Some(s)
}

/// An option's help up to its first full stop, comma or parenthesis, without quotes (for
/// completions).
#[cold]
#[inline(never)]
fn first_clause(help: &str) -> String {
    help.split(['.', '(', ':', ';']).next().unwrap_or(help).trim().replace(['\'', '[', ']'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slips_are_matched_to_the_nearest_name() {
        assert_eq!(nearest("--levle", OPTS.iter().map(|o| o.name).chain(GLOBAL)), Some("--level"));
        assert_eq!(nearest("encdoe", COMMANDS.iter().map(|c| c.0)), Some("encode"));
        assert_eq!(nearest("--frobnicate", OPTS.iter().map(|o| o.name)), None);
    }

    #[test]
    fn sizes() {
        assert_eq!(size("12"), Some(12));
        assert_eq!(size("3K"), Some(3 << 10));
        assert_eq!(size("2g"), Some(2 << 30));
        assert_eq!(size("x"), None);
    }

    #[test]
    fn words_and_no_words_last_flag_wins() {
        let parse_args = |args: &[&str]| match parse(args.iter().map(OsString::from).collect()) {
            Ok(Parsed::Run(a)) => a,
            _ => panic!("expected Run"),
        };
        let off = parse_args(&["encode", "--words", "--no-words", "a", "b"]);
        assert_eq!(off.options(), ndelta::Options::level(3).words(false));
        let on = parse_args(&["encode", "--no-words", "--words", "a", "b"]);
        assert_eq!(on.options(), ndelta::Options::level(3).words(true));
    }

    #[test]
    fn threads_max_is_preserved() {
        let max = usize::MAX.to_string();
        let Ok(Parsed::Run(a)) = parse(["encode", "--threads", &max, "a", "b"].into_iter().map(OsString::from).collect()) else {
            panic!("expected Run");
        };
        assert_eq!(a.threads, usize::MAX);
    }
}
