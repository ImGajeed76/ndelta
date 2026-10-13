//! Command-line front end: `ndelta encode|decode|info`.

#![allow(clippy::print_stdout, clippy::print_stderr, clippy::cast_precision_loss)]

use std::fs;
use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "\
usage:
  ndelta encode [-1..-5] BASE NEW [-o DELTA]   write a delta that turns BASE into NEW
  ndelta decode BASE DELTA [-o NEW]            rebuild NEW from BASE and DELTA
  ndelta info BASE DELTA                       show the size DELTA rebuilds
Without -o, output goes to stdout. Level 3 is the default.";

fn read(path: &str) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| format!("{path}: {e}"))
}

fn write(path: Option<&str>, data: &[u8]) -> Result<(), String> {
    match path {
        Some(p) => fs::write(p, data).map_err(|e| format!("{p}: {e}")),
        None => io::stdout().write_all(data).map_err(|e| format!("stdout: {e}")),
    }
}

/// Positional arguments, the `-o` path and the level flag.
type Parsed<'a> = (Vec<&'a str>, Option<&'a str>, Option<u8>);

/// Splits arguments into positional ones, an optional `-o` path and an optional level flag.
fn parse(args: &[String]) -> Result<Parsed<'_>, String> {
    let mut positional = Vec::new();
    let mut out = None;
    let mut level = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "-o" {
            out = Some(it.next().ok_or("-o needs a path")?.as_str());
        } else if let Some(digit) = arg.strip_prefix('-').filter(|d| d.len() == 1) {
            let l: u8 = digit.parse().map_err(|_| format!("unknown option {arg}"))?;
            if !(1..=ndelta::Options::MAX_LEVEL).contains(&l) {
                return Err(format!("level must be 1..={}", ndelta::Options::MAX_LEVEL));
            }
            level = Some(l);
        } else {
            positional.push(arg.as_str());
        }
    }
    Ok((positional, out, level))
}

fn run(args: &[String]) -> Result<(), String> {
    let (command, rest) = args.split_first().ok_or(USAGE)?;
    let (positional, out, level) = parse(rest)?;
    match (command.as_str(), positional.as_slice()) {
        ("encode", [base, new]) => {
            let (base, new) = (read(base)?, read(new)?);
            let options = ndelta::Options::level(level.unwrap_or(3));
            let start = Instant::now();
            let delta = ndelta::encode_with(&base, &new, options);
            let took = start.elapsed();
            write(out, &delta)?;
            eprintln!(
                "{} -> {} bytes ({:.3}% of new) in {took:.2?}",
                new.len(),
                delta.len(),
                100.0 * delta.len() as f64 / new.len().max(1) as f64
            );
            Ok(())
        }
        ("decode", [base, delta]) => {
            let (base, delta) = (read(base)?, read(delta)?);
            let new = ndelta::decode(&base, &delta).map_err(|e| e.to_string())?;
            write(out, &new)
        }
        ("info", [base, delta]) => {
            let base_len = fs::metadata(base).map_err(|e| format!("{base}: {e}"))?.len();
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
