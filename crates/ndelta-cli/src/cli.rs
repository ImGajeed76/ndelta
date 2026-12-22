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
    ("encode", Command::Encode, "encode BASE NEW -o DELTA", "create a delta from BASE to NEW"),
    ("decode", Command::Decode, "decode BASE DELTA -o NEW", "rebuild NEW from BASE and DELTA"),
    ("info", Command::Info, "info [BASE] DELTA", "show size, format, and requirements"),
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
    Decode,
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
    HelpAll,
}

/// Which section of help an option belongs to (only `Common` is shown in default `--help`;
/// `--help-all` adds `Tuning`, `History`, and `Feature` on `encode`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum OptGroup {
    Common,
    Tuning,
    History,
    Feature,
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

/// An option: its name, optional displayed long alias (e.g. `--force` for `-f`), the name of its
/// value (if it takes one), the commands it is for, the commands whose help lists it, its help
/// group, what it sets, and its help (defaults included), with other wording for some commands
/// (`alt`).
struct Opt {
    name: &'static str,
    alias: Option<&'static str>,
    value: Option<&'static str>,
    on: u8,
    shown: u8,
    group: OptGroup,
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

/// Every option, in the order help lists them within each group. The levels `-0` … `-6` are also
/// options of `encode`: help shows them in their own table.
const OPTS: &[Opt] = &[
    Opt { name: "-o", alias: None, value: Some("PATH"), on: E | D, shown: E | D, group: OptGroup::Common, key: Key::Out, alt: &[], help: "write output atomically to PATH (- or piped: stdout)" },
    Opt { name: "-f", alias: Some("--force"), value: None, on: E | D, shown: E | D, group: OptGroup::Common, key: Key::Force, alt: &[], help: "overwrite existing output without asking (required to overwrite when not in a terminal, and for --list)" },
    Opt { name: "--force", alias: None, value: None, on: E | D, shown: 0, group: OptGroup::Common, key: Key::Force, alt: &[], help: "same as -f" },
    Opt { name: "--decode", alias: None, value: None, on: I, shown: I, group: OptGroup::Common, key: Key::Decode, alt: &[], help: "decode DELTA (and earlier versions) to compute exact rebuilt size" },
    Opt { name: "-d", alias: None, value: Some("DELTA"), on: ALL, shown: ALL, group: OptGroup::Common, key: Key::Delta, alt: &[], help: "pass an earlier version as a delta instead of a full file" },
    Opt { name: "--check", alias: None, value: None, on: E, shown: E, group: OptGroup::Common, key: Key::Check, alt: &[], help: "append a 5-byte integrity check verified on decode" },
    Opt { name: "--threads", alias: None, value: Some("N"), on: ALL, shown: ALL, group: OptGroup::Common, key: Key::Threads, help: "use up to N worker threads", alt: &[
        (E, "use up to N threads (default: all cores; output is identical for any N)"),
        (D, "use up to N threads (default: auto, up to all cores)"),
        (I, "use up to N threads (default: auto, up to all cores)"),
    ] },
    Opt { name: "--max-output", alias: None, value: Some("SIZE"), on: D | I, shown: D | I, group: OptGroup::Common, key: Key::MaxOutput, help: "refuse deltas rebuilding more than SIZE (K/M/G/T = KiB..TiB; default: unlimited)", alt: &[
        (I, "refuse deltas rebuilding more than SIZE (K/M/G/T; default: unlimited)"),
    ] },
    Opt { name: "--max-memory", alias: None, value: Some("SIZE"), on: D | I, shown: D | I, group: OptGroup::Common, key: Key::MaxMemory, help: "cap extra decode memory to SIZE (K/M/G/T; default: unlimited; pair with --max-output for untrusted deltas)", alt: &[
        (I, "cap extra decode memory to SIZE (K/M/G/T; default: unlimited)"),
    ] },
    Opt { name: "--list", alias: None, value: Some("FILE"), on: E | D, shown: E | D, group: OptGroup::Common, key: Key::List, help: "batch-encode from a TSV (BASE<TAB>NEW<TAB>DELTA) or JSON/JSONL manifest (FILE or -); requires -f to overwrite", alt: &[
        (D, "batch-decode from a TSV (BASE<TAB>NEW<TAB>DELTA) or JSON/JSONL manifest (FILE or -); requires -f to overwrite"),
    ] },
    Opt { name: "--stream", alias: None, value: None, on: E, shown: E, group: OptGroup::Common, key: Key::Stream, alt: &[], help: "encode NEW in bounded-memory windows for huge files (NEW must be a regular file)" },
    Opt { name: "--json", alias: None, value: None, on: ALL, shown: ALL, group: OptGroup::Common, key: Key::Json, help: "print one JSON object on stdout, including errors", alt: &[
        (E | D, "print a JSON summary on stdout, including errors (requires -o PATH, except with --list)"),
        (I, "print one JSON object on stdout, including errors"),
    ] },
    Opt { name: "-q", alias: None, value: None, on: ALL, shown: E | D, group: OptGroup::Common, key: Key::Quiet, alt: &[], help: "suppress summary, progress, and notes" },
    Opt { name: "-v", alias: None, value: None, on: ALL, shown: ALL, group: OptGroup::Common, key: Key::Verbose, help: "print debug trace on stderr (same as NDELTA_LOG=debug)", alt: &[
        (E | D, "print summary even when stderr is not a terminal (-vv for debug trace)"),
    ] },
    Opt { name: "--color", alias: None, value: Some("WHEN"), on: ALL, shown: ALL, group: OptGroup::Common, key: Key::Color, alt: &[], help: "color output: always, never, or auto (default: auto)" },
    Opt { name: "-h", alias: Some("--help"), value: None, on: ALL, shown: ALL, group: OptGroup::Common, key: Key::Help, alt: &[], help: "show this help" },
    Opt { name: "--help-all", alias: None, value: None, on: E, shown: E, group: OptGroup::Common, key: Key::HelpAll, alt: &[], help: "show tuning, history limits, feature switches, and --limit" },
    // Advanced encoder tuning (shown with `encode --help-all`).
    Opt { name: "--level", alias: None, value: Some("N"), on: E, shown: E, group: OptGroup::Tuning, key: Key::Level, alt: &[], help: "set compression level 0-6 (same as -0..-6; default: 3)" },
    Opt { name: "--xz-high", alias: None, value: None, on: E, shown: E, group: OptGroup::Tuning, key: Key::XzHigh, alt: &[], help: "expand .xz streams at -2..-5 (default at -6)" },
    Opt { name: "--zstd-high", alias: None, value: None, on: E, shown: E, group: OptGroup::Tuning, key: Key::ZstdHigh, alt: &[], help: "expand zstd 16-21 streams at -2..-5 (default at -6)" },
    Opt { name: "--no-xz-high", alias: None, value: None, on: E, shown: E, group: OptGroup::Tuning, key: Key::NoXzHigh, alt: &[], help: "at -6, skip expanding .xz streams (faster decode)" },
    Opt { name: "--no-zstd-high", alias: None, value: None, on: E, shown: E, group: OptGroup::Tuning, key: Key::NoZstdHigh, alt: &[], help: "at -6, skip expanding zstd level 16-21 streams" },
    Opt { name: "--words", alias: None, value: None, on: E, shown: E, group: OptGroup::Tuning, key: Key::Words, alt: &[], help: "enable word-dictionary text rewriting at levels -1 to -4 (on at -5..-6)" },
    Opt { name: "--zstd-after", alias: None, value: None, on: E, shown: E, group: OptGroup::Tuning, key: Key::ZstdAfter, alt: &[], help: "from -1, code mostly new binary data as one zstd frame after the base (default at -2)" },
    Opt { name: "--big-streams", alias: None, value: None, on: E, shown: E, group: OptGroup::Tuning, key: Key::BigStreams, alt: &[], help: "expand compressed streams up to 4 GiB each / 4 GiB total (default: 256 MiB / 1 GiB; 32-bit stays 256 MiB)" },
    Opt { name: "--max-slowdown", alias: None, value: Some("PCT"), on: E, shown: E, group: OptGroup::Tuning, key: Key::MaxSlowdown, alt: &[], help: "only pick a smaller coding if decode stays within PCT% of fastest (min 100, or none; default: 125 at -1..-3, 150 at -4, 400 at -5, 1000 at -6)" },
    Opt { name: "--limit", alias: None, value: Some("NAME=VALUE"), on: E, shown: E, group: OptGroup::Tuning, key: Key::Limit, alt: &[], help: "override an advanced encoder limit (see below; repeatable)" },
    // History limits (shown with `encode --help-all`).
    Opt { name: "--history-window", alias: None, value: Some("N"), on: E, shown: E, group: OptGroup::History, key: Key::HistoryWindow, alt: &[], help: "consider only the last N earlier versions besides the previous one (default: all)" },
    Opt { name: "--history-bytes", alias: None, value: Some("SIZE"), on: E, shown: E, group: OptGroup::History, key: Key::HistoryBytes, alt: &[], help: "cap total earlier-version bytes considered, newest first (K/M/G/T, or all; default: 1G)" },
    Opt { name: "--history-refs", alias: None, value: Some("N"), on: E, shown: E, group: OptGroup::History, key: Key::HistoryRefs, alt: &[], help: "reference at most N earlier versions besides the previous one (or all; default: 7)" },
    // Feature switches (shown with `encode --help-all`).
    Opt { name: "--no-containers", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Containers), alt: &[], help: "leave archives and compressed streams unexpanded" },
    Opt { name: "--no-xz", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Xz), alt: &[], help: "leave xz streams compressed" },
    Opt { name: "--no-zstd", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Zstd), alt: &[], help: "leave zstd frames compressed" },
    Opt { name: "--no-jvm", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Jvm), alt: &[], help: "do not normalize DEX and Java class files" },
    Opt { name: "--no-corrections", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Corrections), alt: &[], help: "only expand standard zlib deflate streams" },
    Opt { name: "--no-cm", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Cm), alt: &[], help: "disable context mixing at -6" },
    Opt { name: "--no-fonts", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Fonts), alt: &[], help: "leave TrueType font outlines unchanged" },
    Opt { name: "--no-base64", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Base64), alt: &[], help: "leave base64 text encoded" },
    Opt { name: "--no-words", alias: None, value: None, on: E, shown: E, group: OptGroup::Feature, key: Key::Layer(Layer::Words), alt: &[], help: "disable word-dictionary text rewriting at -5 and -6" },
];

/// Short flags that take no value, which may be combined (`-vq`, `-qf`).
const COMBINABLE: &str = "qvf";

/// Names that are not options but are matched to unknown ones: global options and level flags.
const GLOBAL: [&str; 4] = ["--help", "--help-all", "--version", "--level"];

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
    pub(crate) threads_set: bool,
    pub(crate) max_output: usize,
    pub(crate) max_memory: Option<usize>,
    pub(crate) list: Option<PathBuf>,
    pub(crate) decode: bool,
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
            threads_set: false,
            max_output: usize::MAX,
            max_memory: None,
            list: None,
            decode: false,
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
    /// A command's help (or the general help), on stdout (`all` = `--help-all`).
    Help(Option<Command>, bool),
    Version,
    /// No arguments at all: a short overview, exit status 2.
    Overview,
    /// Hidden: shell completions for the shell named.
    Completions(String),
    /// Hidden: the man page (roff).
    Manpage,
}

/// A usage error: its message, the command whose help to point to, and whether `--help-all`
/// documents the option involved.
pub(crate) struct Usage {
    pub(crate) message: String,
    pub(crate) command: Option<Command>,
    pub(crate) help_all: bool,
}

impl Usage {
    #[cold]
    #[inline(never)]
    pub(crate) fn new(message: impl Into<String>, command: Option<Command>) -> Self {
        Self { message: message.into(), command, help_all: false }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn all(message: impl Into<String>, command: Option<Command>) -> Self {
        Self { message: message.into(), command, help_all: true }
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
    if option_places(&args).any(|a| a == "--help-all") {
        return Ok(Parsed::Help(command, true));
    }
    if option_places(&args).any(|a| a == "-h" || a == "--help") {
        return Ok(Parsed::Help(command, false));
    }
    let Some(command) = command else {
        return match first {
            "-V" | "--version" => Ok(Parsed::Version),
            "help" => match args.get(1).and_then(|a| a.to_str()) {
                None => Ok(Parsed::Help(None, false)),
                Some(name) => COMMANDS
                    .iter()
                    .find(|c| c.0 == name)
                    .map(|c| Parsed::Help(Some(c.1), false))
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
        let help_all = matches!(opt.group, OptGroup::Tuning | OptGroup::History | OptGroup::Feature);
        let mk = |msg: String| if help_all { Usage::all(msg, Some(command)) } else { Usage::new(msg, Some(command)) };
        let value = match (opt.value, inline) {
            (None, Some(_)) => return Err(mk(format!("{name} takes no value"))),
            (None, None) => None,
            (Some(_), Some(v)) => Some(v),
            (Some(what), None) => Some(it.next().ok_or_else(|| mk(format!("{name} needs {}", article(what))))?),
        };
        // Another command's option: accepted and ignored, as before, with a note.
        if opt.on & command.bit() == 0 {
            a.notes.push(no_effect(&name, command));
            continue;
        }
        set(&mut a, &mut threads_arg, opt.key, &name, value)?;
    }
    a.threads_set = threads_arg.is_some();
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
            Key::Decode => a.decode = true,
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
                    Limit::At(v.parse::<u16>().ok().filter(|&p| p >= 100).ok_or_else(|| Usage::all(format!("--max-slowdown: a percentage from 100 to 65535, or none, not {v}"), Some(command)))?.into())
                });
            }
            Key::Limit => {
                let v = utf8(&value.unwrap_or_default())?;
                set_limit(a, &v)?;
            }
            Key::HistoryWindow | Key::HistoryRefs => {
                let v = utf8(&value.unwrap_or_default())?;
                let name = if key == Key::HistoryWindow { "--history-window" } else { "--history-refs" };
                let n = if v == "all" { Limit::All } else { Limit::At(v.parse().map_err(|_| Usage::all(format!("{name}: not a number: {v} (or all)"), Some(command)))?) };
                if key == Key::HistoryWindow { a.history_window = Some(n) } else { a.history_refs = Some(n) }
            }
            Key::HistoryBytes => {
                let v = utf8(&value.unwrap_or_default())?;
                let n = if v == "all" { Limit::All } else { Limit::At(size(&v).ok_or_else(|| Usage::all(format!("--history-bytes: not a size: {v} (bytes, or with K, M, G or T; or all)"), Some(command)))?) };
                a.history_bytes = Some(n);
            }
            Key::Check => a.check = true,
            Key::Json => a.json = true,
            Key::Quiet => a.quiet = true,
            Key::Verbose => a.verbose = a.verbose.saturating_add(1),
            Key::Force => a.force = true,
            // Taken out before parsing ([`take_color`]).
            Key::Color => {}
            Key::Help | Key::HelpAll => unreachable!("help is taken first"),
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
        return Err(Usage::all(format!("--limit takes NAME=VALUE, not '{text}' (names: {})", names()), command));
    };
    let Some(limit) = ndelta::Limits::ALL.iter().find(|l| l.name == name) else {
        let hint = nearest(name, ndelta::Limits::ALL.iter().map(|l| l.name)).map_or_else(String::new, |n| format!(" (did you mean {n}?)"));
        return Err(Usage::all(format!("--limit: no limit named '{name}'{hint}"), command));
    };
    let parsed = if value == "none" {
        None
    } else if limit.bytes {
        // Past the address space (32-bit targets): as large as it goes.
        Some(size_u64(value).ok_or_else(|| Usage::all(format!("--limit {name}: not a size: {value} (bytes, or with K, M, G or T; or none)"), command))?.min(u64::try_from(usize::MAX).unwrap_or(u64::MAX)))
    } else {
        Some(value.parse::<u64>().map_err(|_| Usage::all(format!("--limit {name}: not a number: {value}"), command))?)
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
        Usage::all(format!("--limit {name}: {why}"), command)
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
    if name == "--check" && command == Command::Decode {
        return "decode verifies checked deltas automatically (--check is an encode option)".to_owned();
    }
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
const EXIT: (&str, &str) = ("Exit status:", "0 ok, 1 error (input, delta, or output), 2 usage error.");
const EXIT_INFO: &str = "0 ok, 1 error (input or delta), 2 usage error.";

/// The environment, as help states it.
const ENV: (&str, &str) = (
    "Environment:",
    "NO_COLOR, CLICOLOR_FORCE, NDELTA_COLOR (as --color), NDELTA_THREADS (as --threads), NDELTA_LOG=debug (as -vv). Flags override env.",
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

/// Command-line text styled: `ndelta`, command names, and flags in cyan; placeholders (`BASE`,
/// `EARLIER...`, `<command>`) left plain so there is one clear visual accent.
fn code(st: Style, text: &str) -> String {
    let token = |t: &str| -> String {
        let core = t.trim_start_matches('[').trim_end_matches(&[']', ','][..]);
        let pre = &t[..t.len() - t.trim_start_matches('[').len()];
        let post = &t[pre.len() + core.len()..];
        let styled = if core == "ndelta" || COMMANDS.iter().any(|c| c.0 == core) || (core.starts_with('-') && core.len() > 1) {
            st.flag(core)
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
    p.para("", "ndelta: encode, decode, and inspect small deltas between file versions.");
    p.blank();
    let width = COMMANDS.iter().map(|c| c.2.len()).max().unwrap_or(0) + 7;
    for (_, _, form, what) in COMMANDS {
        p.row(&code(st, &format!("ndelta {form}")), form.len() + 7, width + 5, what, false);
    }
    p.blank();
    p.para("", "Run 'ndelta --help' for details, or 'ndelta <command> --help'.");
    p.s
}

/// `ndelta --help`: one screen.
#[cold]
#[inline(never)]
pub(crate) fn help(st: Style) -> String {
    let mut p = Page::new(st);
    p.para("", "ndelta: encode, decode, and inspect small deltas between file versions.");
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
        ("ndelta encode old.txt new.txt -o patch.nd", "# default level -3 (-0 to -6)"),
        ("ndelta decode old.txt patch.nd -o new.txt", "# rebuild new.txt"),
        ("ndelta decode --list items.txt", "# batch from a list (also encode)"),
    ]);
    p.blank();
    p.para("History:", "Pass multiple earlier versions in place of BASE (oldest first).");
    p.blank();
    p.para(ENV.0, "NO_COLOR, NDELTA_COLOR, NDELTA_THREADS, NDELTA_LOG=debug (flags override env).");
    p.blank();
    p.para(EXIT.0, "0 ok, 1 error, 2 usage error.");
    p.blank();
    p.para("", "Run 'ndelta <command> --help' for command options.");
    p.s
}

/// Example command lines, their `# ` comments dim and aligned.
fn examples(p: &mut Page, rows: &[(&str, &str)]) {
    let width = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
    for &(command, note) in rows {
        p.row(command, command.len(), width + 5, note, true);
    }
}

/// A command's help: forms, examples, then its options with their defaults.
/// When `all` is true on `encode`, also lists advanced tuning, history limits, feature switches,
/// and advanced `--limit` knobs.
#[cold]
#[inline(never)]
pub(crate) fn command_help(command: Command, all: bool, st: Style) -> String {
    let mut p = Page::new(st);
    let forms: &[&str] = match command {
        Command::Encode => &[
            "ndelta encode [options] BASE NEW [-o DELTA]",
            "ndelta encode [options] EARLIER... NEW [-o DELTA]",
            "ndelta encode [options] --list FILE",
        ],
        Command::Decode => &[
            "ndelta decode [options] BASE DELTA [-o NEW]",
            "ndelta decode [options] EARLIER... DELTA [-o NEW]",
            "ndelta decode [options] --list FILE",
        ],
        Command::Info => &[
            "ndelta info [options] [BASE] DELTA",
            "ndelta info --decode [options] EARLIER... DELTA",
        ],
    };
    for (k, form) in forms.iter().enumerate() {
        let label = if k == 0 { st.bold("Usage:") } else { "      ".to_owned() };
        p.line(&format!("{label} {}", code(st, form)));
    }
    p.blank();
    match command {
        Command::Encode => {
            p.para("", "Create a delta from BASE to NEW, or after a version history.");
            p.blank();
            p.heading("Examples:");
            examples(&mut p, &[
                ("ndelta encode old.txt new.txt -o patch.nd", "# default level -3"),
                ("ndelta encode -5 v1.tar v2.tar -o v2.nd", "# smaller, slower encode"),
                ("ndelta encode v1.txt -d v2.nd v3.txt -o v3.nd", "# from version history"),
                ("ndelta encode --list items.txt", "# batch from TSV/JSON"),
                ("ndelta encode old.bin - -o patch.nd < new.bin", "# read NEW from stdin"),
            ]);
            p.blank();
            p.heading("Levels (-0 to -6, or --level N):");
            for (level, what) in LEVELS {
                p.row(&st.flag(level), 2, 7, what, false);
            }
            p.blank();
            p.para("History:", "Pass EARLIER versions oldest first (each a full file, or -d DELTA).");
        }
        Command::Decode => {
            p.para("", "Rebuild NEW from BASE and DELTA, or after a version history.");
            p.blank();
            p.heading("Examples:");
            examples(&mut p, &[
                ("ndelta decode old.txt patch.nd -o new.txt", ""),
                ("ndelta decode v1.txt -d v2.nd v3.nd -o v3.txt", "# from version history"),
                ("ndelta decode --list items.txt", "# batch from TSV/JSON"),
                ("ndelta decode old.bin - -o new.bin < patch.nd", "# read DELTA from stdin"),
            ]);
            p.blank();
            p.para("History:", "Pass EARLIER versions oldest first (each a full file, or -d DELTA). Only versions referenced by DELTA are rebuilt; run 'ndelta info' to check.");
        }
        Command::Info => {
            p.para("", "Show the size DELTA rebuilds, its format, and what a decoder needs. Fast and header-only by default (BASE is optional); pass --decode to decode a history.");
            p.blank();
            p.heading("Examples:");
            examples(&mut p, &[
                ("ndelta info patch.nd", "# inspect delta headers alone"),
                ("ndelta info old.txt patch.nd", "# also compute rebuilt size"),
                ("ndelta info --json patch.nd", "# one JSON object, for scripts"),
                ("ndelta info --decode v1.txt -d v2.nd v3.nd", "# decode history for exact size"),
            ]);
        }
    }
    p.blank();
    let shown = |o: &&Opt| o.shown & command.bit() != 0;
    let is_info_decode = |o: &&Opt| command == Command::Info && matches!(o.key, Key::Delta | Key::Threads | Key::MaxOutput | Key::MaxMemory);
    let include = |o: &&Opt| shown(o) && (all || o.group == OptGroup::Common || is_info_decode(o));
    let col = option_column(OPTS.iter().filter(include), command);
    p.heading("Options:");
    for opt in OPTS.iter().filter(shown).filter(|o| o.group == OptGroup::Common && !is_info_decode(o)) {
        option_row(&mut p, opt, command, col);
    }
    if command == Command::Info {
        p.blank();
        p.heading("With --decode:");
        for opt in OPTS.iter().filter(shown).filter(is_info_decode) {
            option_row(&mut p, opt, command, col);
        }
    }
    if command == Command::Encode && all {
        encode_all_sections(&mut p, col);
    }
    p.blank();
    p.para(EXIT.0, if command == Command::Info { EXIT_INFO } else { EXIT.1 });
    p.s
}

/// The extra sections appended to `ndelta encode --help-all`.
#[cold]
#[inline(never)]
fn encode_all_sections(p: &mut Page, col: usize) {
    let shown = |o: &&Opt| o.shown & Command::Encode.bit() != 0;
    for (title, group) in [
        ("Tuning:", OptGroup::Tuning),
        ("History limits:", OptGroup::History),
        ("Disable features (--no-<feature>; see 'ndelta info'):", OptGroup::Feature),
    ] {
        p.blank();
        p.heading(title);
        for opt in OPTS.iter().filter(shown).filter(|o| o.group == group) {
            option_row(p, opt, Command::Encode, col);
        }
    }
    p.blank();
    p.heading("Advanced limits (--limit NAME=VALUE):");
    p.para("", "Bound encoding time or memory without changing format compatibility. Sizes accept K/M/G/T; names marked * accept 'none'.");
    for limit in ndelta::Limits::ALL {
        let mark = if limit.none { "*" } else { "" };
        let head = format!("{}{mark}", limit.name);
        let styled = format!("{}{mark}", p.st.flag(limit.name));
        p.row(&styled, head.len(), LIMIT_COLUMN, &format!("{} (default: {})", limit.about, limit.default), false);
    }
}

/// The levels, as encode's help lists them.
const LEVELS: [(&str, &str); 7] = [
    ("-0", "fastest decode, largest deltas (uncompressed)"),
    ("-1", "fastest compressed encode and decode"),
    ("-2", "faster decode than -3 (especially binaries and archives)"),
    ("-3", "balanced size and speed (default)"),
    ("-4", "smaller than -3; faster decode than -5 on fonts and images"),
    ("-5", "smaller than -4, slower to encode"),
    ("-6", "smallest deltas, slowest to decode (expands xz and high-level zstd)"),
];

/// Where limit descriptions start (2-space indent + longest 21-char name + 3-space gutter).
const LIMIT_COLUMN: usize = 26;

fn option_head(opt: &Opt, command: Command) -> String {
    if command == Command::Info && opt.key == Key::Verbose {
        return "-vv".to_owned();
    }
    let names = match opt.alias {
        Some(alias) => format!("{}, {alias}", opt.name),
        None => opt.name.to_owned(),
    };
    match opt.value {
        Some(v) => format!("{names} {v}"),
        None => names,
    }
}

/// Column where option descriptions start: 2-space indent + longest flag + 3-space gutter
/// (at least 18, capped at 24).
fn option_column<'a>(opts: impl Iterator<Item = &'a Opt>, command: Command) -> usize {
    let max_head = opts.map(|o| option_head(o, command).len()).max().unwrap_or(0);
    (2 + max_head + 3).clamp(18, 24)
}

fn option_row(p: &mut Page, opt: &Opt, command: Command, col: usize) {
    let head = option_head(opt, command);
    let styled = code(p.st, &head);
    p.row(&styled, head.len(), col, opt.help_for(command), false);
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
    s.push_str(".SH NAME\nndelta \\- encode, decode, and inspect small deltas between file versions\n.SH SYNOPSIS\n");
    for (name, command, ..) in COMMANDS {
        let base_arg = if command == Command::Info { "[\\fIBASE\\fR]" } else { "\\fIBASE\\fR" };
        let last = if command == Command::Encode { "NEW" } else { "DELTA" };
        let out = if command == Command::Info { "" } else if command == Command::Encode { " [\\fB\\-o\\fR \\fIDELTA\\fR]" } else { " [\\fB\\-o\\fR \\fINEW\\fR]" };
        let _ = writeln!(s, ".B ndelta {name}\n[\\fIoptions\\fR] {base_arg} \\fI{last}\\fR{out}\n.br");
        if command == Command::Info {
            let _ = writeln!(s, ".B ndelta info\n\\fB\\-\\-decode\\fR [\\fIoptions\\fR] \\fIEARLIER...\\fR \\fIDELTA\\fR\n.br");
        } else {
            let _ = writeln!(s, ".B ndelta {name}\n[\\fIoptions\\fR] \\fIEARLIER...\\fR \\fI{last}\\fR{out}\n.br");
        }
        if matches!(command, Command::Encode | Command::Decode) {
            let _ = writeln!(s, ".B ndelta {name}\n[\\fIoptions\\fR] \\fB\\-\\-list\\fR \\fIFILE\\fR\n.br");
        }
    }
    s.push_str(".SH DESCRIPTION\nGiven an old version of a file (BASE) and a new one (NEW), ndelta writes a compact delta that rebuilds NEW from BASE.\n.SH COMMANDS\n");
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
            let names = match opt.alias {
                Some(alias) => format!("{}, {alias}", opt.name),
                None if command == Command::Info && opt.key == Key::Verbose => "-vv".to_owned(),
                None => opt.name.to_owned(),
            };
            let head = opt.value.map_or_else(|| format!(".B {}", esc(&names)), |v| format!(".BI {} \" {}\"", esc(&names), v));
            let suffix = if command == Command::Info && matches!(opt.key, Key::Delta | Key::Threads | Key::MaxOutput | Key::MaxMemory) {
                " (requires --decode)"
            } else {
                ""
            };
            let _ = writeln!(s, ".TP\n{head}\n{}{}", esc(opt.help_for(command)), esc(suffix));
        }
    }
    s.push_str(".SH LIMITS\nAdvanced encoder limits, for \\fB\\-\\-limit\\fR \\fINAME\\fR=\\fIVALUE\\fR (sizes with K, M, G or T; \\fBnone\\fR removes those marked *). Each bounds encoding time or memory without changing format compatibility.\n");
    for limit in ndelta::Limits::ALL {
        let mark = if limit.none { "*" } else { "" };
        let _ = writeln!(s, ".TP\n.B {}{mark}\n{} (default: {})", esc(limit.name), esc(limit.about), limit.default);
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
                    let desc = first_clause(o.help_for(c));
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
                    let _ = writeln!(s, "complete -c ndelta -n '__fish_seen_subcommand_from {name}' {flag}{extra} -d '{}'", first_clause(o.help_for(c)));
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
