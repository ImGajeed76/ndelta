//! The command line: one table of commands and options, from which the arguments are parsed,
//! each command's help is written, unknown names are matched to the nearest known one, and the
//! shell completions are made.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::PathBuf;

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
    ("info", Command::Info, "info BASE DELTA", "show what DELTA rebuilds and what decoding it needs"),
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

/// What an option sets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Out,
    Delta,
    Threads,
    MaxOutput,
    List,
    Level,
    Stream,
    Layer(Layer),
    ZstdHigh,
    XzHigh,
    Json,
    Quiet,
    Verbose,
    Help,
}

/// The encoder's layer switches.
#[derive(Clone, Copy, PartialEq, Eq)]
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

/// An option: its name, the name of its value (if it takes one), the commands it is for, what it
/// sets, and its help (defaults included).
struct Opt {
    name: &'static str,
    value: Option<&'static str>,
    on: u8,
    key: Key,
    help: &'static str,
}

/// Every option, in the order help lists them. The levels `-0` … `-6` are also options (of
/// encode): help shows them apart.
const OPTS: &[Opt] = &[
    Opt { name: "-o", value: Some("PATH"), on: E | D, key: Key::Out, help: "write the output to PATH (- for stdout). Default: stdout, refused when it is a terminal. A file is written whole and only then put in place (interrupt-safe; not synced to disk): an output that is also an input, or a failed or interrupted run, leaves the file as it was" },
    Opt { name: "-d", value: Some("DELTA"), on: E | D | I, key: Key::Delta, help: "the next earlier version of a history, given as the delta that rebuilds it from those before" },
    Opt { name: "--threads", value: Some("N"), on: E | D | I, key: Key::Threads, help: "use up to N threads. Encoding: default every core; the delta is the same for every N. Decoding: default one per few milliseconds of decoding work, at most every core (less CPU time; every core decodes large deltas soonest)" },
    Opt { name: "--max-output", value: Some("SIZE"), on: D | I, key: Key::MaxOutput, help: "refuse deltas that rebuild more than SIZE bytes (suffix K, M or G for KiB, MiB, GiB), before decoding them: for deltas from untrusted sources. Default: no limit" },
    Opt { name: "--list", value: Some("FILE"), on: D, key: Key::List, help: "decode every line BASE<TAB>DELTA<TAB>OUT of FILE (- for stdin) in one process: --threads workers (default one per core), each reusing one decoder. Every item is tried; a failure is reported as LINE: PATH: ERROR and its output is not written; the exit status is 1 if any item failed" },
    Opt { name: "--level", value: Some("N"), on: E, key: Key::Level, help: "the same as -N" },
    Opt { name: "--stream", value: None, on: E, key: Key::Stream, help: "read NEW window by window (bounded memory for huge files), without the archive and executable layers; NEW must be a file" },
    Opt { name: "--no-containers", value: None, on: E, key: Key::Layer(Layer::Containers), help: "code gzip, zip, PNG, PDF, xz and zstd contents as they are, not expanded (for decoders built without containers)" },
    Opt { name: "--no-xz", value: None, on: E, key: Key::Layer(Layer::Xz), help: "code xz streams as they are (for decoders built without xz)" },
    Opt { name: "--no-zstd", value: None, on: E, key: Key::Layer(Layer::Zstd), help: "code zstd frames as they are (for decoders built without zstd)" },
    Opt { name: "--xz-high", value: None, on: E, key: Key::XzHigh, help: "also expand xz streams (.tar.xz) at -4 and -5, as -6 does: about a tenth of the size, decoded as slowly as xz compresses (40 .tar.xz updates at -4: 196 s against 0.2 s)" },
    Opt { name: "--zstd-high", value: None, on: E, key: Key::ZstdHigh, help: "also expand zstd frames of the tool's levels 16-21 (.pkg.tar.zst) below -6: about a third of the size, decoded at 1-6 MB/s" },
    Opt { name: "--no-jvm", value: None, on: E, key: Key::Layer(Layer::Jvm), help: "leave DEX and class files unrenumbered (for decoders built without jvm)" },
    Opt { name: "--no-corrections", value: None, on: E, key: Key::Layer(Layer::Corrections), help: "expand only deflate streams zlib wrote (for decoders built without corrections)" },
    Opt { name: "--no-cm", value: None, on: E, key: Key::Layer(Layer::Cm), help: "level 6 without context mixing (for decoders built without cm)" },
    Opt { name: "--no-fonts", value: None, on: E, key: Key::Layer(Layer::Fonts), help: "leave TrueType outlines as they are (for decoders built without fonts)" },
    Opt { name: "--no-base64", value: None, on: E, key: Key::Layer(Layer::Base64), help: "code base64 text as it is, not decoded (for decoders built without base64)" },
    Opt { name: "--no-words", value: None, on: E, key: Key::Layer(Layer::Words), help: "at -5 and -6, code text as it is, not with the base's own vocabulary (for decoders built without words)" },
    Opt { name: "--json", value: None, on: I, key: Key::Json, help: "print the information as one JSON object (errors too): delta_bytes, rebuilds_bytes (null where earlier versions are needed), layers, features, versions_needed" },
    Opt { name: "-q", value: None, on: E | D | I, key: Key::Quiet, help: "no summary line" },
    Opt { name: "-v", value: None, on: E | D, key: Key::Verbose, help: "the summary line on stderr also when it is not a terminal (it is shown by default only there)" },
    Opt { name: "-h", value: None, on: E | D | I, key: Key::Help, help: "this help (also --help)" },
];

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
    pub(crate) list: Option<PathBuf>,
    pub(crate) layers_off: Vec<Layer>,
    pub(crate) zstd_high: bool,
    pub(crate) xz_high: bool,
    pub(crate) json: bool,
    pub(crate) quiet: bool,
    pub(crate) verbose: bool,
    /// Options of another command, accepted as before and ignored: a note each.
    pub(crate) notes: Vec<String>,
}

impl Args {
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
        // Switched on by level (6), only ever switched on here.
        let options = if self.xz_high { options.xz_high(true) } else { options };
        if self.zstd_high { options.zstd_high(true) } else { options }
    }

    pub(crate) fn decode_options(&self) -> ndelta::DecodeOptions {
        ndelta::DecodeOptions::default().threads(self.threads).max_output(self.max_output)
    }
}

/// What the command line asks for.
pub(crate) enum Parsed {
    Run(Args),
    /// A command's help (or the general help), on stdout.
    Help(Option<Command>),
    Version,
    /// No arguments at all: a short overview, exit status 2.
    Overview,
    /// Hidden: shell completions for the shell named.
    Completions(String),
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
            _ if first.starts_with('-') => Err(unknown_option(first, None)),
            _ => Err(unknown_command(&args[0].to_string_lossy())),
        };
    };
    let mut a = Args {
        command,
        paths: Vec::new(),
        deltas: Vec::new(),
        out: Out::Default,
        level: None,
        stream: false,
        threads: 0,
        max_output: usize::MAX,
        list: None,
        layers_off: Vec::new(),
        zstd_high: false,
        xz_high: false,
        json: false,
        quiet: false,
        verbose: false,
        notes: Vec::new(),
    };
    let mut it = args.into_iter().skip(1);
    let mut options_end = false;
    while let Some(arg) = it.next() {
        let text = arg.to_str().filter(|t| !options_end && t.len() > 1 && t.starts_with('-'));
        let Some(text) = text else {
            if !options_end && arg == "--" {
                options_end = true;
            } else {
                a.paths.push(arg.into());
            }
            continue;
        };
        if text == "--" {
            options_end = true;
            continue;
        }
        // -0 … -9: levels (of encode).
        if let Some(digit) = text.strip_prefix('-').filter(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_digit()) {
            if command == Command::Encode {
                set_level(&mut a, digit, command)?;
            } else {
                a.notes.push(no_effect(text, command));
            }
            continue;
        }
        let (name, inline) = match text.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(OsString::from(value))),
            _ => (text, None),
        };
        let Some(opt) = OPTS.iter().find(|o| o.name == name) else {
            return Err(unknown_option(name, Some(command)));
        };
        let value = match (opt.value, inline) {
            (None, Some(_)) => return Err(Usage::new(format!("{name} takes no value"), Some(command))),
            (None, None) => None,
            (Some(_), Some(v)) => Some(v),
            (Some(what), None) => Some(it.next().ok_or_else(|| Usage::new(format!("{name} needs {}", article(what)), Some(command)))?),
        };
        // Another command's option: accepted and ignored, as before, with a note.
        if opt.on & command.bit() == 0 {
            a.notes.push(no_effect(name, command));
            continue;
        }
        set(&mut a, opt.key, name, value)?;
    }
    Ok(Parsed::Run(a))
}

/// Applies option `key` (named `name`) with its value to `a`.
fn set(a: &mut Args, key: Key, name: &str, value: Option<OsString>) -> Result<(), Usage> {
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
                a.threads = v.parse().map_err(|_| Usage::new(format!("--threads: not a number: {v}"), Some(command)))?;
            }
            Key::MaxOutput => {
                let v = utf8(&value.unwrap_or_default())?;
                a.max_output = size(&v).ok_or_else(|| Usage::new(format!("--max-output: not a size: {v} (bytes, or with K, M or G)"), Some(command)))?;
            }
            Key::List => a.list = Some(value.unwrap_or_default().into()),
            Key::Level => {
                let v = utf8(&value.unwrap_or_default())?;
                set_level(a, &v, command)?;
            }
            Key::Stream => a.stream = true,
            Key::Layer(layer) => a.layers_off.push(layer),
            Key::ZstdHigh => a.zstd_high = true,
            Key::XzHigh => a.xz_high = true,
            Key::Json => a.json = true,
            Key::Quiet => a.quiet = true,
            Key::Verbose => a.verbose = true,
            Key::Help => unreachable!("help is taken first"),
        }
    }
    Ok(())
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

/// A byte count, with an optional K, M or G suffix (powers of 1024).
fn size(s: &str) -> Option<usize> {
    let (digits, shift) = match s.as_bytes().last()? {
        b'K' | b'k' => (&s[..s.len() - 1], 10),
        b'M' | b'm' => (&s[..s.len() - 1], 20),
        b'G' | b'g' => (&s[..s.len() - 1], 30),
        _ => (s, 0),
    };
    digits.parse::<usize>().ok()?.checked_mul(1 << shift)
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
fn nearest<'a>(name: &str, known: impl Iterator<Item = &'a str>) -> Option<&'a str> {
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

/// The exit statuses, as help states them.
const EXIT: &str = "Exit status: 0 done, 1 failed (an input, the delta or the output), 2 usage error.";

/// `ndelta` alone: a few lines, then exit status 2.
#[cold]
#[inline(never)]
pub(crate) fn overview() -> String {
    let mut s = String::from("ndelta: small patches that rebuild a new version of a file from an old one.\n\n");
    for (_, _, form, what) in COMMANDS {
        let _ = writeln!(s, "  ndelta {form:<26} {what}");
    }
    s.push_str("\nTry 'ndelta --help' for more, or 'ndelta <command> --help'.\n");
    s
}

/// `ndelta --help`: one screen.
#[cold]
#[inline(never)]
pub(crate) fn help() -> String {
    let mut s = String::from(
        "ndelta: delta compression built for text, usable for anything. Given an old version of a file\n\
         (the base) and a new one, it writes a small delta that rebuilds the new version from the base.\n\n\
         Usage: ndelta <command> [options] ...\n\nCommands:\n",
    );
    for (_, _, form, what) in COMMANDS {
        let _ = writeln!(s, "  {form:<26} {what}");
    }
    s.push_str(
        "\nExamples:\n\
         \x20 ndelta encode old.txt new.txt -o patch     level 3 (default); -0 fastest decoding … -6 smallest\n\
         \x20 ndelta decode old.txt patch -o new.txt\n\
         \x20 ndelta decode --list items.txt             many deltas in one process\n\n\
         Each command reads histories too (EARLIER... before NEW or DELTA): see its help.\n\
         'ndelta <command> --help' shows a command's options; 'ndelta --version' the version.\n",
    );
    s.push_str(EXIT);
    s.push('\n');
    s
}

/// A command's help: forms, examples, then its options with their defaults.
#[cold]
#[inline(never)]
pub(crate) fn command_help(command: Command) -> String {
    let mut s = String::new();
    match command {
        Command::Encode => s.push_str(
            "Usage: ndelta encode [options] BASE NEW [-o DELTA]\n\
             \x20      ndelta encode [options] EARLIER... NEW [-o DELTA]\n\n\
             Writes a delta that turns BASE into NEW, or that rebuilds NEW after a history.\n\n\
             Examples:\n\
             \x20 ndelta encode old.txt new.txt -o patch\n\
             \x20 ndelta encode -5 v1.tar v2.tar -o v2.nd           smaller, slower to encode\n\
             \x20 ndelta encode v1.txt -d d2 v3.txt v4.txt -o d4    after a history\n\
             \x20 ndelta encode old.bin - -o patch < new.bin        NEW from stdin\n\n\
             Levels (the decoder does not need to know the level):\n\
             \x20 -0  fastest decoding (raw)\n\
             \x20 -1  fastest of the compressed levels\n\
             \x20 -2  as -3, with text coded for fast decoding\n\
             \x20 -3  the default\n\
             \x20 -4  between -3 and -5 (faster to encode than -5, faster to decode on fonts and images)\n\
             \x20 -5  small\n\
             \x20 -6  smallest (slower to decode; also expands xz streams and zstd frames of the tool's high\n\
             \x20     levels, see --xz-high and --zstd-high)\n\n\
             A history: EARLIER are the versions before NEW, oldest first, each a file or -d DELTA (the\n\
             delta that rebuilds it from those before). The delta may copy from any of the last 16 (the\n\
             other parent of a merge: list it before the parent merged into). NEW may be - (stdin).\n",
        ),
        Command::Decode => s.push_str(
            "Usage: ndelta decode [options] BASE DELTA [-o NEW]\n\
             \x20      ndelta decode [options] EARLIER... DELTA [-o NEW]\n\
             \x20      ndelta decode [--threads N] [--max-output SIZE] --list FILE\n\n\
             Rebuilds NEW from BASE and DELTA, or after a history.\n\n\
             Examples:\n\
             \x20 ndelta decode old.txt patch -o new.txt\n\
             \x20 ndelta decode v1.txt -d d2 v3.txt d4 -o v4.txt    after a history\n\
             \x20 ndelta decode --list items.txt                    one BASE<TAB>DELTA<TAB>OUT per line\n\
             \x20 curl -s URL | ndelta decode old.bin - -o new.bin  DELTA from stdin\n\n\
             A history: EARLIER are the versions before, oldest first, each a file or -d DELTA. Decoding\n\
             needs the history to end with the versions the encoder had, rebuilds only those it needs, and\n\
             says how many it needs if some are missing ('ndelta info'). DELTA may be - (stdin).\n",
        ),
        Command::Info => s.push_str(
            "Usage: ndelta info [options] BASE DELTA\n\
             \x20      ndelta info [options] EARLIER... DELTA\n\n\
             Shows the size DELTA rebuilds, its layers and what a decoder needs for it (cargo features,\n\
             earlier versions). After a history it decodes the delta to tell its size.\n\n\
             Examples:\n\
             \x20 ndelta info old.txt patch\n\
             \x20 ndelta info --json old.txt patch\n",
        ),
    }
    s.push_str("\nOptions:\n");
    for opt in OPTS.iter().filter(|o| o.on & command.bit() != 0) {
        let head = match opt.value {
            Some(v) => format!("{} {v}", opt.name),
            None => opt.name.to_owned(),
        };
        let _ = writeln!(s, "  {head:<18}{}", wrap(opt.help, 20, 100));
    }
    s.push('\n');
    s.push_str(EXIT);
    s.push('\n');
    s
}

/// `text` wrapped at `width` columns, continuation lines indented by `indent`.
#[cold]
#[inline(never)]
fn wrap(text: &str, indent: usize, width: usize) -> String {
    let mut out = String::new();
    let mut col = indent;
    for word in text.split(' ') {
        if col > indent && col + 1 + word.len() > width {
            out.push('\n');
            out.extend(std::iter::repeat_n(' ', indent));
            col = indent;
        } else if col > indent {
            out.push(' ');
            col += 1;
        }
        out.push_str(word);
        col += word.len();
    }
    out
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
                let specs: Vec<String> = opts(c)
                    .map(|o| match o.value {
                        Some(v) => format!("'{}[{}]:{}:_files'", o.name, first_clause(o.help), v.to_ascii_lowercase()),
                        None => format!("'{}[{}]'", o.name, first_clause(o.help)),
                    })
                    .collect();
                let _ = writeln!(s, "    {name}) _arguments {} '*:file:_files';;", specs.join(" "));
            }
            s.push_str("  esac\n}\ncompdef _ndelta ndelta\n");
        }
        "fish" => {
            for (name, _, _, what) in COMMANDS {
                let _ = writeln!(s, "complete -c ndelta -n __fish_use_subcommand -a {name} -d '{what}'");
            }
            for (name, c, ..) in COMMANDS {
                for o in opts(c) {
                    let flag = o.name.strip_prefix("--").map_or_else(|| format!("-s {}", &o.name[1..]), |long| format!("-l {long}"));
                    let r = if o.value.is_some() { " -r" } else { "" };
                    let _ = writeln!(s, "complete -c ndelta -n '__fish_seen_subcommand_from {name}' {flag}{r} -d '{}'", first_clause(o.help));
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
}
