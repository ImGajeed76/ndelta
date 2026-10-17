//! Command-line front end: `ndelta encode|decode|info`.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_precision_loss
)]

use std::fs;
use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "\
usage:
  ndelta encode [-0|-1|-3|-5] [--stream] BASE NEW [-o DELTA]
                                               write a delta that turns BASE into NEW
  ndelta decode BASE DELTA [-o NEW]            rebuild NEW from BASE and DELTA
  ndelta info BASE DELTA                       show the size DELTA rebuilds
Without -o, output goes to stdout. Levels: -0 fastest decoding (raw), -1 fastest compressed,
-3 default, -5 smallest. --stream reads NEW window by window
(bounded memory for huge files), without the archive and executable layers.";

fn read(path: &str) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| format!("{path}: {e}"))
}

/// The output file, or stdout.
fn output(path: Option<&str>) -> Result<Box<dyn Write>, String> {
    Ok(match path {
        Some(p) => Box::new(io::BufWriter::new(
            fs::File::create(p).map_err(|e| format!("{p}: {e}"))?,
        )),
        None => Box::new(io::BufWriter::new(io::stdout().lock())),
    })
}

/// Positional arguments, the `-o` path, the level flag and `--stream`.
type Parsed<'a> = (Vec<&'a str>, Option<&'a str>, Option<u8>, bool);

/// Splits arguments into positional ones, an optional `-o` path and an optional level flag.
fn parse(args: &[String]) -> Result<Parsed<'_>, String> {
    let mut positional = Vec::new();
    let mut out = None;
    let mut level = None;
    let mut stream = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--stream" {
            stream = true;
        } else if arg == "-o" {
            out = Some(it.next().ok_or("-o needs a path")?.as_str());
        } else if let Some(digit) = arg.strip_prefix('-').filter(|d| d.len() == 1) {
            let l: u8 = digit.parse().map_err(|_| format!("unknown option {arg}"))?;
            if l > 6 {
                return Err("level must be -0, -1, -3 or -5".to_owned());
            }
            level = Some(l);
        } else {
            positional.push(arg.as_str());
        }
    }
    Ok((positional, out, level, stream))
}

fn run(args: &[String]) -> Result<(), String> {
    let (command, rest) = args.split_first().ok_or(USAGE)?;
    let (positional, out, level, stream) = parse(rest)?;
    match (command.as_str(), positional.as_slice()) {
        ("encode", [base, new]) => {
            let base = read(base)?;
            let file = fs::File::open(new).map_err(|e| format!("{new}: {e}"))?;
            let new_len = file.metadata().map_err(|e| format!("{new}: {e}"))?.len();
            let options = ndelta::Options::level(level.unwrap_or(3));
            let start = Instant::now();
            let size = if stream {
                ndelta::encode_stream(
                    &base,
                    io::BufReader::new(file),
                    new_len,
                    output(out)?,
                    options,
                )
                .map_err(|e| e.to_string())?
            } else {
                drop(file);
                let delta = ndelta::encode_with(&base, &read(new)?, options);
                let mut sink = output(out)?;
                sink.write_all(&delta)
                    .and_then(|()| sink.flush())
                    .map_err(|e| e.to_string())?;
                delta.len() as u64
            };
            eprintln!(
                "{new_len} -> {size} bytes ({:.3}% of new) in {:.2?}",
                100.0 * size as f64 / new_len.max(1) as f64,
                start.elapsed()
            );
            Ok(())
        }
        ("decode", [base, delta]) => {
            let mut base = read(base)?;
            let file = fs::File::open(delta).map_err(|e| format!("{delta}: {e}"))?;
            ndelta::decode_stream_mut(&mut base, io::BufReader::new(file), output(out)?)
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        ("info", [base, delta]) => {
            let base_len = fs::metadata(base)
                .map_err(|e| format!("{base}: {e}"))?
                .len();
            let delta = read(delta)?;
            let base_len = usize::try_from(base_len).map_err(|e| e.to_string())?;
            let len = ndelta::decoded_len(base_len, &delta).map_err(|e| e.to_string())?;
            println!("delta {} bytes, rebuilds {len} bytes", delta.len());
            Ok(())
        }
        _ => Err(USAGE.to_owned()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ndelta: {e}");
            ExitCode::FAILURE
        }
    }
}
